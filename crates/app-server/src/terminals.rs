//! Independent terminals share Herdr transport, never Scheduler admission.
use super::*;

pub(super) const DEFAULT_LAUNCH_TERMINAL_COLS: u16 = 120;
pub(super) const DEFAULT_LAUNCH_TERMINAL_ROWS: u16 = 36;

fn sanitize_command_label(raw: &str) -> String {
    raw.trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .chars()
        .take(32)
        .collect()
}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\r' {
            continue;
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

pub(super) fn shell_command_from_record(
    value: &Value,
    previous: Option<&ShellCommand>,
) -> Option<ShellCommand> {
    let rec = value
        .get("records")
        .and_then(|r| r.get("canban-shell"))
        .filter(|v| v.is_object())?;
    let state = rec.get("state").and_then(Value::as_str)?;
    let record_label = rec
        .get("title")
        .and_then(Value::as_str)
        .map(sanitize_command_label)
        .filter(|s| !s.is_empty());
    let prev_label = previous
        .map(|p| sanitize_command_label(&p.label))
        .filter(|s| !s.is_empty());
    match state {
        "working" | "running" => Some(ShellCommand {
            label: record_label.unwrap_or_default(),
            exit_code: None,
        }),
        "done" => Some(ShellCommand {
            label: record_label.or(prev_label).unwrap_or_default(),
            exit_code: Some(0),
        }),
        "error" => {
            let code = rec
                .get("msg")
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse::<i32>().ok())
                .unwrap_or(1);
            Some(ShellCommand {
                label: record_label.or(prev_label).unwrap_or_default(),
                exit_code: Some(code),
            })
        }
        _ => None,
    }
}

impl AppServer {
    pub(super) fn parse_terminal_size(value: &Value) -> Option<canban_herdr::TerminalSize> {
        let cols = u16::try_from(value.get("cols")?.as_u64()?).ok()?;
        let rows = u16::try_from(value.get("rows")?.as_u64()?).ok()?;
        canban_herdr::TerminalSize::normalized(cols, rows)
    }

    pub(super) fn record_terminal_size(&self, size: canban_herdr::TerminalSize, persist: bool) {
        *self.last_terminal_size.lock().unwrap() = Some(size);
        if persist {
            let _ = self.utilities.save_terminal_size(&self.home, size);
        }
    }

    pub(super) fn resolve_launch_terminal_size(
        &self,
        explicit: Option<canban_herdr::TerminalSize>,
    ) -> canban_herdr::TerminalSize {
        if let Some(sz) = explicit {
            return sz;
        }
        if let Some(sz) = *self.last_terminal_size.lock().unwrap() {
            return sz;
        }
        canban_herdr::TerminalSize {
            cols: DEFAULT_LAUNCH_TERMINAL_COLS,
            rows: DEFAULT_LAUNCH_TERMINAL_ROWS,
        }
    }

    fn find_orphan_terminal_binding(
        &self,
        terminal_id: &str,
        expected_core: Option<&str>,
    ) -> Option<(String, String)> {
        let (observed_core, values) = self.runtime_inventory().ok()?;
        if expected_core.is_some_and(|core| core != observed_core) {
            return None;
        }
        let value = values.into_iter().find(|v| {
            v["state"] != "finished"
                && (v["labels"]["canban.terminal"].as_str() == Some(terminal_id)
                    || v["labels"]["canban.configuration"].as_str() == Some(terminal_id))
        })?;
        let address = value["address"].as_str().filter(|s| !s.is_empty())?;
        Some((observed_core, address.to_owned()))
    }

    /// Close is a product lifecycle operation, independent of UI tab shortcuts.
    pub(super) fn close_terminal(&self, p: Value) -> Result<Value> {
        let _gate = self.terminal_gate.lock().unwrap();
        ensure!(
            p["execution"].is_null(),
            "Closing a terminal requires a user action"
        );
        let terminal_id = strp(&p, "terminal_id")?;
        let orphan_target = {
            let existing = self
                .store
                .lock()
                .unwrap()
                .db()
                .get::<TerminalEntry>(terminal_id)
                .ok();
            let expected_core = existing.as_ref().and_then(|item| {
                if let Some(run) = &item.agent {
                    (!run.finished() && run.terminal.is_none() && run.state != "starting")
                        .then(|| run.core_id.clone())
                } else if let Some(rt) = &item.runtime {
                    (rt.state != "finished" && rt.terminal.is_none()).then(|| rt.core_id.clone())
                } else {
                    None
                }
            });
            expected_core
                .and_then(|core| self.find_orphan_terminal_binding(terminal_id, core.as_deref()))
        };
        let mut target = None;
        let mut closing_agent = false;
        let saved = self.mutate("terminal.close", &p, |db| {
            let mut item: TerminalEntry = db.get(terminal_id)?;
            if let Ok(mut batch) = db.get::<canban_types::MergeBatch>(terminal_id)
                && batch.active()
            {
                self.cancel_batch_from_terminal_close(db, &mut batch, &mut item)?;
            }
            if let Ok(mut sched) = db.get::<canban_types::ScheduledRun>(terminal_id)
                && !sched.creates_card
                && (sched.active() || sched.state == "blocked")
            {
                self.cancel_scheduled_run_from_terminal_close(db, &mut sched, &mut item)?;
            }
            if let Ok(mut configuration) = db.get::<ConfigurationSession>(terminal_id)
                && matches!(configuration.state.as_str(), "queued" | "unknown")
            {
                let was_queued = configuration.state == "queued";
                configuration.state = "cancelled".into();
                db.save(&configuration)?;
                if was_queued {
                    item.runtime = Some(TerminalRuntime {
                        core_id: None,
                        terminal: None,
                        state: "finished".into(),
                        connection: "connected".into(),
                        error: None,
                        agent_status: None,
                        agent_turn: None,
                        observed_agent: None,
                        waiting: None,
                        command: None,
                    });
                    db.save(&item)?;
                }
            }
            if let Some(run) = &mut item.agent {
                if !run.finished() && run.terminal.is_some() {
                    let now_ms = self.now_ms();
                    let card_id = run.card_id.clone();
                    let run_num = run.number;
                    if run.connection_state == "replaced" {
                        // Original Core was replaced; detach locally without ever sending
                        // `terminal.kill` to the new Core.
                        run.state = "cancelled".into();
                        run.close_state = "closed".into();
                        run.close_requested_at = Some(now_ms);
                        db.save(&item)?;
                        if let Ok(card) = db.get::<Card>(&card_id) {
                            log(
                                db,
                                &card,
                                "execution.close_requested",
                                "user",
                                "Detached terminal from replaced Herdr Core",
                                Some(item.id.clone()),
                                json!({"run_number":run_num,"core_replaced":true}),
                                now_ms,
                            )?;
                        }
                    } else {
                        let core = run
                            .core_id
                            .clone()
                            .context("Original Core binding unavailable")?;
                        let terminal = run
                            .terminal
                            .clone()
                            .context("Terminal is still starting; wait before closing")?;
                        target = Some((core, terminal));
                        run.close_state = "closing".into();
                        run.close_requested_at = Some(now_ms);
                        db.save(&item)?;
                        let card: Card = db.get(&card_id)?;
                        log(
                            db,
                            &card,
                            "execution.close_requested",
                            "user",
                            "Terminal closed by user",
                            Some(item.id.clone()),
                            json!({"run_number":run_num}),
                            now_ms,
                        )?;
                        closing_agent = true;
                    }
                } else if !run.finished() {
                    ensure!(
                        run.state != "starting",
                        "Terminal is still starting; wait before closing"
                    );
                    let card_id = run.card_id.clone();
                    let run_num = run.number;
                    let now_ms = self.now_ms();
                    if let Some((core, terminal)) = orphan_target.clone() {
                        run.core_id = Some(core.clone());
                        run.terminal = Some(terminal.clone());
                        target = Some((core, terminal));
                        run.close_state = "closing".into();
                        run.close_requested_at = Some(now_ms);
                        closing_agent = true;
                    } else {
                        run.state = "cancelled".into();
                        run.close_state = "closed".into();
                        run.close_requested_at = Some(now_ms);
                    }
                    db.save(&item)?;
                    if let Ok(card) = db.get::<Card>(&card_id) {
                        log(
                            db,
                            &card,
                            "execution.close_requested",
                            "user",
                            "Terminal closed by user",
                            Some(item.id.clone()),
                            json!({"run_number":run_num}),
                            now_ms,
                        )?;
                    }
                }
            } else if let Some(runtime) = &mut item.runtime
                && runtime.state != "finished"
            {
                if runtime.connection == "replaced" {
                    // Original Core was replaced; detach locally without ever sending
                    // `terminal.kill` to the new Core.
                    runtime.state = "finished".into();
                    runtime.agent_status = None;
                    runtime.agent_turn = None;
                    runtime.observed_agent = None;
                    runtime.waiting = None;
                    runtime.command = None;
                } else if let Some(terminal) = runtime.terminal.clone() {
                    let core = runtime
                        .core_id
                        .clone()
                        .context("Original Core binding unavailable")?;
                    target = Some((core, terminal));
                    runtime.state = "closing".into();
                } else if let Some((core, terminal)) = orphan_target.clone() {
                    runtime.core_id = Some(core.clone());
                    runtime.terminal = Some(terminal.clone());
                    target = Some((core, terminal));
                    runtime.state = "closing".into();
                } else {
                    runtime.state = "finished".into();
                    runtime.agent_status = None;
                    runtime.agent_turn = None;
                    runtime.observed_agent = None;
                    runtime.waiting = None;
                }
                db.save(&item)?;
            }
            Ok(if target.is_some() {
                json!({
                    "state": "closing",
                    "terminal_id": terminal_id,
                    "message": "Terminal close is still in progress; inspect before retrying"
                })
            } else {
                json!({"state": "closed", "terminal_id": terminal_id})
            })
        })?;
        let Some((core, terminal)) = target else {
            if saved["state"] == "closing" {
                return self.reconcile_replayed_closing_receipt(
                    terminal_id,
                    p["request_key"].as_str(),
                    saved,
                );
            }
            self.wake_runtime();
            return Ok(saved);
        };
        let client = self.herdr_client();
        let result = (|| -> Result<Value> {
            ensure!(
                self.verified_core_id()? == core,
                "Original Herdr core is unavailable"
            );
            client.call("terminal.kill", json!({"terminal":terminal}))
        })();
        let value = match &result {
            Ok(_) => json!({"state":"closed","terminal_id":terminal_id}),
            Err(e) => {
                json!({"state":"unknown","terminal_id":terminal_id,"message":format!("{e:#}; inspect before retrying close")})
            }
        };
        self.store.lock().unwrap().write_topic("terminals", |db| {
            if let Some(key) = p["request_key"].as_str() {
                db.conn.execute(
                    "UPDATE operations SET result=?2 WHERE id=?1",
                    params![key, serde_json::to_string(&value)?],
                )?;
            }
            if closing_agent {
                if let Err(e) = &result {
                    let mut item: TerminalEntry = db.get(terminal_id)?;
                    if let Some(run) = &mut item.agent {
                        run.close_state = "error".into();
                        run.error = Some(format!("Terminal close failed: {e:#}"));
                        db.save(&item)?;
                    }
                }
            } else if let Err(_e) = &result {
                let mut item: TerminalEntry = db.get(terminal_id)?;
                if let Some(r) = &mut item.runtime {
                    r.state = "unknown".into();
                    r.connection = "unavailable".into();
                    r.error = Some(value["message"].as_str().unwrap_or("").into());
                }
                db.save(&item)?;
            } else {
                let mut item: TerminalEntry = db.get(terminal_id)?;
                if let Some(r) = &mut item.runtime {
                    r.state = "finished".into();
                }
                db.save(&item)?;
            }
            Ok(())
        })?;
        self.emit("terminals", None);
        Ok(value)
    }

    /// Reconcile a replayed in-progress `terminal.close` receipt when the original runtime
    /// already finished (e.g. an interrupted close killed the daemon mid-flight) without
    /// ever sending a new `terminal.kill`.
    fn reconcile_replayed_closing_receipt(
        &self,
        terminal_id: &str,
        request_key: Option<&str>,
        saved: Value,
    ) -> Result<Value> {
        let Ok(item) = self
            .store
            .lock()
            .unwrap()
            .db()
            .get::<TerminalEntry>(terminal_id)
        else {
            return Ok(saved);
        };
        let (confirmed_closed, mark_runtime_finished) = if let Some(run) = &item.agent {
            if run.finished() {
                (true, false)
            } else if run.close_state == "closing"
                && let (Some(core), Some(addr)) = (&run.core_id, &run.terminal)
                && self.verified_core_id().ok().as_deref() == Some(core.as_str())
            {
                let finished = self
                    .herdr_client()
                    .get(addr)
                    .is_ok_and(|obs| obs["state"] == "finished");
                (finished, false)
            } else {
                (false, false)
            }
        } else if let Some(rt) = &item.runtime {
            if rt.state == "finished" {
                (true, false)
            } else if rt.state == "closing"
                && let (Some(core), Some(addr)) = (&rt.core_id, &rt.terminal)
                && self.verified_core_id().ok().as_deref() == Some(core.as_str())
            {
                let finished = self
                    .herdr_client()
                    .get(addr)
                    .is_ok_and(|obs| obs["state"] == "finished");
                (finished, finished)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        };
        if !confirmed_closed {
            return Ok(saved);
        }
        let closed = json!({"state": "closed", "terminal_id": terminal_id});
        self.store.lock().unwrap().write_topic("terminals", |db| {
            if let Some(key) = request_key {
                db.conn.execute(
                    "UPDATE operations SET result=?2 WHERE id=?1",
                    params![key, serde_json::to_string(&closed)?],
                )?;
            }
            if mark_runtime_finished {
                let mut current: TerminalEntry = db.get(terminal_id)?;
                if let Some(r) = &mut current.runtime
                    && r.state == "closing"
                {
                    r.state = "finished".into();
                    db.save(&current)?;
                }
            }
            Ok(())
        })?;
        self.emit("terminals", None);
        Ok(closed)
    }

    /// Resolve the owning Core + PTY binding for either a Card-role Agent or an independent terminal.
    pub(super) fn terminal_binding(
        _s: &Snapshot,
        item: &TerminalEntry,
    ) -> Option<(String, String)> {
        if let Some(a) = &item.agent {
            return Some((a.core_id.clone()?, a.terminal.clone()?));
        }
        let r = item.runtime.as_ref()?;
        Some((r.core_id.clone()?, r.terminal.clone()?))
    }
    /// Resolves the Git remote (or fallback GitHub URLs) for a PR repository.
    /// Prefers `project.workflow.workspace.remote` when it points to `repo`,
    /// otherwise selects another local remote matching `repo` (e.g. `upstream`
    /// in a fork workflow). When the preferred remote points to a different
    /// GitHub repository and no local remote matches `repo`, falls back to
    /// direct GitHub repository URLs instead of fetching from the wrong fork.
    pub(super) fn resolve_pr_remote(
        &self,
        ops: &canban_workspaces::Ops,
        project: &Project,
        repo: &str,
    ) -> Option<canban_workspaces::compare::PrRemoteSource> {
        let repo = canban_github::repository(repo).ok()?;
        let preferred = if project.workflow.workspace.remote.trim().is_empty() {
            "origin"
        } else {
            project.workflow.workspace.remote.trim()
        };
        let remotes = ops.fetch_remote_urls(&project.directory, preferred);
        if let Some((remote, _)) = remotes.iter().find(|(_, url)| {
            canban_github::remote_repository(url).is_ok_and(|r| r.eq_ignore_ascii_case(&repo))
        }) {
            return Some(canban_workspaces::compare::PrRemoteSource::Named(
                remote.clone(),
            ));
        }
        let preferred_github_url = remotes
            .iter()
            .find(|(name, _)| name == preferred)
            .filter(|(_, url)| canban_github::remote_repository(url).is_ok())
            .map(|(_, url)| url.as_str());
        if let Some(url) = preferred_github_url {
            let prefer_ssh = url.starts_with("git@") || url.starts_with("ssh://");
            let ssh_url = format!("git@github.com:{repo}.git");
            let https_url = format!("https://github.com/{repo}.git");
            let urls = if prefer_ssh {
                vec![ssh_url, https_url]
            } else {
                vec![https_url, ssh_url]
            };
            return Some(canban_workspaces::compare::PrRemoteSource::Urls(urls));
        }
        None
    }

    pub(super) fn resolve_sync_remote_for_repo(
        &self,
        ops: &canban_workspaces::Ops,
        directory: &str,
        configured_remote: &str,
        github_repo: Option<&str>,
    ) -> String {
        let preferred = if configured_remote.trim().is_empty() || configured_remote.starts_with('-')
        {
            "origin"
        } else {
            configured_remote.trim()
        };
        if let Some(repo) = github_repo.and_then(|raw| canban_github::repository(raw).ok()) {
            let remotes = ops.fetch_remote_urls(directory, preferred);
            if let Some((remote, _)) = remotes.iter().find(|(_, url)| {
                canban_github::remote_repository(url).is_ok_and(|r| r.eq_ignore_ascii_case(&repo))
            }) {
                return remote.clone();
            }
        }
        let dir = Path::new(directory);
        if !ops.has_remote(dir, preferred) && ops.has_remote(dir, "upstream") {
            return "upstream".into();
        }
        preferred.to_owned()
    }

    pub(super) fn resolve_sync_remote(
        &self,
        ops: &canban_workspaces::Ops,
        project: &Project,
    ) -> String {
        self.resolve_sync_remote_for_repo(
            ops,
            &project.directory,
            &project.workflow.workspace.remote,
            project.github.as_ref().map(|g| g.repository.as_str()),
        )
    }

    pub(super) fn cached_github_default_branch(&self, project: &Project) -> Option<String> {
        let repo_raw = project.github.as_ref()?.repository.as_str();
        let repo = canban_github::repository(repo_raw).ok()?;
        let info = self
            .github_cached_client()
            .ok()?
            .cached::<Value>(&format!("/repos/{repo}"))?;
        info["default_branch"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub(super) fn prepare_pr_card_source(
        &self,
        card: &Card,
        project: &mut Project,
        ops: &canban_workspaces::Ops,
    ) -> Result<Option<canban_workspaces::compare::PrTrackingTarget>> {
        let pr_source = if card.is_github_pr() {
            card.github_issue().map(|src| {
                (
                    src.repository.clone(),
                    src.number,
                    None::<String>,
                    None::<String>,
                )
            })
        } else {
            card.pull_request
                .as_ref()
                .filter(|pr| pr.number > 0)
                .map(|pr| {
                    (
                        pr.repository.clone(),
                        pr.number,
                        Some(pr.head_branch.clone()),
                        Some(pr.base_branch.clone()),
                    )
                })
        };
        let Some((repo, pr_number, fallback_head, fallback_base)) = pr_source else {
            return Ok(None);
        };
        let pr_json = self
            .github_cached_client()
            .ok()
            .and_then(|c| c.cached::<Value>(&format!("/repos/{repo}/pulls/{pr_number}")))
            .or_else(|| {
                self.github_read(&format!("/repos/{repo}/pulls/{pr_number}"), false, false)
                    .ok()
                    .map(|r| r.data)
            });
        let head_ref = pr_json
            .as_ref()
            .and_then(|v| v["head"]["ref"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback_head.filter(|s| !s.trim().is_empty()));
        let base_ref = pr_json
            .as_ref()
            .and_then(|v| v["base"]["ref"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback_base.filter(|s| !s.trim().is_empty()));
        if let Some(base) = base_ref {
            project.target_branch = Some(base.clone());
            project.workflow.workspace.base_branch = Some(base);
        }
        let same_repo = if let Some(v) = &pr_json {
            let head_repo = v["head"]["repo"]["full_name"].as_str();
            let base_repo = v["base"]["repo"]["full_name"].as_str().unwrap_or(&repo);
            head_repo.is_some_and(|hr| hr.eq_ignore_ascii_case(base_repo))
        } else {
            !card.is_github_pr()
        };
        if card.worktree.is_some() || card.branch.is_some() {
            return Ok(None);
        }
        let remote = self.resolve_pr_remote(ops, project, &repo);
        ops.seed_pr_for_card(
            project,
            &card.id,
            &canban_workspaces::compare::PrCheckoutSpec {
                pr_number,
                head_ref,
                same_repo,
                remote,
            },
        )
    }

    pub(super) fn ensure_card_worktree(
        &self,
        card_id: &str,
        terminal_id: Option<String>,
    ) -> Result<(Card, Project)> {
        let (card, mut project) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let c: Card = db.get(card_id)?;
            let proj: Project = db.get(&c.project_id)?;
            let mut bound = self.bound_project(&proj, &c);
            if let Some(wf_run) = db
                .list::<WorkflowRun>()?
                .into_iter()
                .find(|r| r.card_id.as_deref() == Some(c.id.as_str()) && r.active())
            {
                bound.workflow.workspace = wf_run.definition.workspace;
            } else if let Some(primary) = db
                .list::<WorkflowSource>()?
                .into_iter()
                .filter(|f| f.project_id == proj.id)
                .find(|f| f.filename == "development.yaml")
                && let Ok(rev) = db.get::<WorkflowRevision>(&primary.revision_id)
            {
                bound.workflow.workspace = rev.definition.workspace;
            }
            (c, bound)
        };
        if !card.active() || card.resolved() {
            return Ok((card, project));
        }
        let directory = card
            .workspace
            .as_ref()
            .map(|w| w.directory.clone())
            .unwrap_or_else(|| project.directory.clone());
        let ops = self.ops();
        if let Some(wt) = card.worktree.as_deref().filter(|s| !s.is_empty())
            && card.branch.as_deref().is_some_and(|b| !b.is_empty())
            && card
                .workspace
                .as_ref()
                .is_some_and(|w| w.directory == directory && w.path == wt)
            && ops.host.is_dir(Path::new(wt))
        {
            return Ok((card, project));
        }
        project.directory = directory.clone();
        let source_dir = Path::new(&directory);
        if project.workflow.workspace.create_worktree
            && project.workflow.workspace.sync_base
            && (!ops.has_push_remote(&project) || ops.current_branch(&directory).is_none())
        {
            project.workflow.workspace.sync_base = false;
        }
        let mut prepared = card.clone();
        let pr_tracking = if prepared.worktree.is_none() && prepared.branch.is_none() {
            self.prepare_pr_card_source(&prepared, &mut project, &ops)?
        } else {
            None
        };
        let cwd = ops.prepare(&self.home, &project, &prepared)?;
        let _ = source_dir;
        let cwd_str = cwd.to_string_lossy().into_owned();
        if card.worktree.as_deref() != Some(cwd_str.as_str()) {
            self.git_changed();
        }
        prepared.worktree = Some(cwd_str.clone());
        let (branch, base_commit) = ops.workspace_head_meta(&cwd, &prepared);
        if let Some(target) = &pr_tracking
            && cwd != Path::new(&directory)
            && let Some(branch) = branch.as_deref().filter(|b| !b.is_empty())
        {
            ops.configure_pr_tracking(&cwd, branch, target)?;
        }
        let workspace = WorkspaceBinding {
            directory: directory.clone(),
            path: cwd_str,
            branch,
            base_commit,
            target_branch: project.target_branch.clone(),
        };
        let created_worktree = cwd != Path::new(&directory);
        let mut saved_card = card;
        if created_worktree || saved_card.worktree.is_some() {
            self.store.lock().unwrap().write(|db| {
                let mut current: Card = db.get(&saved_card.id)?;
                if current.workspace.as_ref() != Some(&workspace) {
                    if let Some(old) = current.workspace.replace(workspace.clone())
                        && old.directory != workspace.directory
                    {
                        current.workspace_history.push(old);
                        current.delivery = None;
                    }
                    current.worktree = Some(workspace.path.clone());
                    current.branch = workspace.branch.clone();
                    current.base_commit = workspace.base_commit.clone();
                    log(
                        db,
                        &current,
                        "workspace.prepared",
                        "system",
                        "Card workspace prepared",
                        terminal_id,
                        json!({"workspace":workspace}),
                        self.now_ms(),
                    )?;
                    db.save(&current)?;
                }
                saved_card = current;
                Ok(())
            })?;
        }
        Ok((saved_card, project))
    }
    /// Read the current Herdr-observed `cwd` for `terminal_id` (fenced by original Core)
    /// even while background directory/Git context discovery is still updating.
    fn live_terminal_cwd(&self, terminal_id: &str) -> Option<String> {
        let s = self.store.lock().unwrap().db().terminal_snapshot().ok()?;
        let item = s.terminals.iter().find(|t| t.id == terminal_id)?;
        let (core, terminal) = Self::terminal_binding(&s, item)?;
        #[cfg(test)]
        if !self.observer_running.load(Ordering::SeqCst) {
            let client = self.herdr_client();
            if client.status().ok()?["core"]["id"] != core {
                return None;
            }
            let value = client.get(&terminal).ok()?;
            return canban_herdr::cwd(&value)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        let (observed_core, values) = self.runtime_inventory().ok()?;
        if observed_core != core {
            return None;
        }
        let value = values.iter().find(|v| v["address"] == terminal)?;
        canban_herdr::cwd(value)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub(super) fn create_terminal(&self, p: Value) -> Result<Value> {
        let _gate = self.terminal_gate.lock().unwrap();
        let explicit_size = Self::parse_terminal_size(&p["size"]);
        if let Some(sz) = explicit_size {
            self.record_terminal_size(sz, true);
        }
        let inherit_terminal_id = p["inherit_terminal_id"]
            .as_str()
            .filter(|id| !id.is_empty());
        let inherited = inherit_terminal_id
            .map(|id| self.terminal_context(json!({"terminal_id": id})))
            .transpose()?;
        let inherited_cwd = inherited
            .as_ref()
            .and_then(|v| v["cwd"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| inherit_terminal_id.and_then(|id| self.live_terminal_cwd(id)));
        let explicit_profile = p["profile_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let want_agent = p["agent"] == true || explicit_profile.is_some();
        if want_agent {
            ensure!(
                p["execution"].is_null(),
                "Standalone Agent CLI launch requires a user action"
            );
        }
        let explicit_project_arg = p["project_id"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
        let explicit_card_arg = p["card_id"].as_str().is_some_and(|s| !s.trim().is_empty())
            || super::parse_card_number(&p["card"]).is_some();
        let host = canban_herdr::host::Host::with_runner(self.config(), self.exec_runner.clone());
        let valid_dir = |path: &str| Path::new(path).is_absolute() && host.is_dir(Path::new(path));
        let inherited_dir = inherited_cwd
            .as_deref()
            .filter(|d| valid_dir(d))
            .or_else(|| {
                inherited
                    .as_ref()
                    .and_then(|v| v["directory_root"].as_str())
                    .filter(|d| valid_dir(d))
            })
            .map(str::to_owned);
        // Prepare the Card's dedicated worktree upfront (outside the SQLite write lock)
        // whenever opening a Terminal from an active unmerged Card without an explicit cwd
        // or inherited working directory.
        let pre_card_id = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            if explicit_card_arg {
                Some(super::resolve_card(db, &p)?.id)
            } else if !explicit_project_arg && inherited_dir.is_none() {
                inherited
                    .as_ref()
                    .and_then(|v| v["card_id"].as_str())
                    .filter(|s| !s.is_empty())
                    .and_then(|cid| {
                        db.get::<Card>(cid)
                            .ok()
                            .filter(|c| c.archived_at.is_none())
                            .map(|c| c.id)
                    })
            } else {
                None
            }
        };
        if p["cwd"].as_str().is_none_or(|s| s.is_empty())
            && p["setup_argv"].is_null()
            && let Some(cid) = &pre_card_id
        {
            let check_card: Card = self.store.lock().unwrap().db().get(cid)?;
            if check_card.active() && !check_card.resolved() {
                let _ = self.ensure_card_worktree(cid, None)?;
            }
        }
        let mut launch = None;
        let saved = self.mutate("terminal.create", &p, |db| {
            let mut project = p["project_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| db.get::<Project>(id))
                .transpose()?;
            let mut card = if explicit_card_arg {
                Some(super::resolve_card(db, &p)?)
            } else {
                None
            };
            if card.is_none()
                && let Some(cid) = inherited.as_ref().and_then(|v| v["card_id"].as_str())
                && !cid.is_empty()
            {
                card = db.get::<Card>(cid).ok().filter(|c| c.archived_at.is_none());
            }
            if project.is_none() {
                if let Some(c) = &card {
                    project = db.get::<Project>(&c.project_id).ok();
                } else if let Some(pid) = inherited.as_ref().and_then(|v| v["project_id"].as_str())
                    && !pid.is_empty()
                {
                    project = db.get::<Project>(pid).ok();
                }
            }
            if let Some(c) = &card {
                ensure!(
                    project.as_ref().is_none_or(|p| c.project_id == p.id),
                    "Card belongs to another Project"
                );
                ensure!(
                    c.archived_at.is_none(),
                    "Restore this Card before opening a terminal"
                );
            }
            let directory = card
                .as_ref()
                .and_then(|c| c.workspace.as_ref().map(|w| w.directory.clone()))
                .or_else(|| project.as_ref().map(|p| p.directory.clone()));
            let cwd = p["cwd"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    (!explicit_card_arg && !explicit_project_arg)
                        .then(|| inherited_dir.clone())
                        .flatten()
                })
                .or_else(|| {
                    card.as_ref()
                        .and_then(|c| c.worktree.clone())
                        .filter(|wt| valid_dir(wt))
                })
                .or(directory)
                .or_else(|| inherited_dir.clone())
                .unwrap_or(host.home()?);
            ensure!(
                Path::new(&cwd).is_absolute() && host.is_dir(Path::new(&cwd)),
                "Terminal directory no longer exists"
            );
            let custom_name = p["name"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned);
            if let Some(n) = &custom_name {
                ensure!(
                    n.chars().count() <= 80 && !n.chars().any(char::is_control),
                    "Use at most 80 printable characters"
                );
            }
            let agent_profile = if want_agent {
                let cfg = self.config();
                Some(canban_scheduler::select_in_project(
                    &cfg,
                    project.as_ref(),
                    explicit_profile.as_deref(),
                )?)
            } else {
                None
            };
            let agent_engine = agent_profile.as_ref().map(|prof| {
                let cmd = prof.command_name();
                match cmd.as_str() {
                    "codex" | "claude" => cmd,
                    _ => prof.preset.clone().unwrap_or(cmd),
                }
            });
            let origin_card_id = if explicit_card_arg {
                card.as_ref().map(|c| c.id.clone())
            } else {
                None
            };
            if project.is_none() {
                if let Some(wt) = db
                    .list::<ManagedWorktree>()?
                    .into_iter()
                    .find(|w| super::path_within(&w.path, &cwd))
                {
                    project = db.get::<Project>(&wt.project_id).ok();
                } else if let Some(c) = db
                    .list::<Card>()?
                    .into_iter()
                    .filter(|c| c.archived_at.is_none())
                    .find(|c| {
                        c.worktree
                            .as_deref()
                            .is_some_and(|wt| super::path_within(wt, &cwd))
                    })
                {
                    project = db.get::<Project>(&c.project_id).ok();
                } else {
                    let mut best: Option<(usize, Project)> = None;
                    for proj in db.list::<Project>()? {
                        if super::path_within(&proj.directory, &cwd) {
                            let len = proj.directory.len();
                            if best.as_ref().is_none_or(|(b, _)| len > *b) {
                                best = Some((len, proj));
                            }
                        }
                    }
                    project = best.map(|(_, p)| p);
                }
            }
            let initial_project_id = project.as_ref().map(|p| p.id.clone());
            let resolved_name = match custom_name {
                Some(n) => Some(n),
                None => {
                    let mut snap = db.terminal_snapshot()?;
                    snap.terminal_contexts = self.terminal_contexts.lock().unwrap().clone();
                    Some(snap.next_terminal_label(
                        initial_project_id.as_deref(),
                        agent_engine.as_deref(),
                        None,
                    ))
                }
            };
            let prefix = if want_agent { "agent" } else { "shell" };
            let item = TerminalEntry {
                id: format!("{prefix}-{}", self.next_id()),
                conversation_id: None,
                number: db.counter("terminal-number")?,
                name: resolved_name,
                origin_card_id,
                agent_engine,
                created_at: self.now_ms(),
                runtime: Some(TerminalRuntime {
                    core_id: None,
                    terminal: None,
                    state: "starting".into(),
                    connection: "checking".into(),
                    error: None,
                    agent_status: None,
                    agent_turn: None,
                    observed_agent: None,
                    waiting: None,
                    command: None,
                }),
                agent: None,
            };
            db.save(&item)?;
            let project_dir = project
                .as_ref()
                .map(|proj| proj.directory.clone())
                .unwrap_or_else(|| cwd.clone());
            // Seed an initial TerminalContext before emitting the `starting` snapshot so
            // newly created project/worktree terminals appear directly under their Project
            // in the sidebar instead of transiently landing in Other until discovery runs.
            let managed_wt = db
                .list::<ManagedWorktree>()
                .ok()
                .and_then(|wts| wts.into_iter().find(|w| super::path_within(&w.path, &cwd)));
            let initial_context = if managed_wt.is_some() || card.is_some() || project.is_some() {
                let (directory_root, ctx_project_id, ctx_card_id, ctx_worktree_id, ctx_branch) =
                    if let Some(wt) = &managed_wt {
                        (
                            Some(wt.path.clone()),
                            Some(wt.project_id.clone()),
                            None,
                            Some(wt.id.clone()),
                            Some(wt.branch.clone()),
                        )
                    } else if let Some(c) = &card
                        && c.worktree
                            .as_deref()
                            .is_some_and(|w| !w.is_empty() && super::path_within(w, &cwd))
                    {
                        (
                            c.worktree.clone(),
                            Some(c.project_id.clone()),
                            Some(c.id.clone()),
                            None,
                            c.branch.clone(),
                        )
                    } else if let Some(proj) = &project {
                        (
                            Some(proj.directory.clone()),
                            Some(proj.id.clone()),
                            None,
                            None,
                            proj.target_branch.clone(),
                        )
                    } else {
                        (Some(cwd.clone()), None, None, None, None)
                    };
                let seeded = TerminalContext {
                    terminal_id: item.id.clone(),
                    core_id: String::new(),
                    terminal: String::new(),
                    cwd: Some(cwd.clone()),
                    directory_root,
                    project_id: ctx_project_id,
                    card_id: ctx_card_id,
                    worktree_id: ctx_worktree_id,
                    branch: ctx_branch,
                    ..Default::default()
                };
                self.upsert_terminal_context(seeded.clone());
                Some(seeded)
            } else {
                None
            };
            // Persist the launch intent before network IO, but cwd is only an argument.
            launch = Some((
                item.clone(),
                cwd,
                project_dir,
                agent_profile,
                project,
                card,
                initial_context,
            ));
            Ok(serde_json::to_value(item)?)
        })?;
        let Some((mut item, cwd, project_dir, agent_profile, project, card, initial_context)) =
            launch
        else {
            return Ok(serde_json::to_value(TerminalEntry::from_json(saved)?)?);
        };
        let runtime = item.runtime.as_mut().unwrap();
        let client = self.herdr_client();
        let result = (|| -> Result<()> {
            let core_id = self.fresh_core_id()?;
            runtime.core_id = Some(core_id.clone());
            let is_setup = p["setup_argv"].is_array();
            let mut env = std::collections::BTreeMap::new();
            let mut labels =
                std::collections::BTreeMap::from([("canban.terminal".into(), item.id.clone())]);
            if !is_setup {
                env.insert(
                    "CANBAN_HOME".into(),
                    self.home.to_string_lossy().into_owned(),
                );
                env.insert(
                    "CANBAN_ENDPOINT".into(),
                    self.endpoint().to_string_lossy().into_owned(),
                );
                env.insert("CANBAN_CLI".into(), self.cli.to_string_lossy().into_owned());
                if let Some(proj) = &project {
                    env.insert("CANBAN_PROJECT".into(), proj.id.clone());
                    labels.insert("canban.project".into(), proj.id.clone());
                }
                if let Some(c) = &card {
                    env.entry("CANBAN_PROJECT".into())
                        .or_insert_with(|| c.project_id.clone());
                    labels
                        .entry("canban.project".into())
                        .or_insert_with(|| c.project_id.clone());
                    env.insert("CANBAN_CARD".into(), c.number.to_string());
                    env.insert("CARD_ID".into(), c.id.clone());
                    labels.insert("canban.card".into(), c.number.to_string());
                    labels.insert("canban.card_id".into(), c.id.clone());
                    let scratch = canban_context::scratch_dir(&self.home, &c.project_id, c.number);
                    let _ = std::fs::create_dir_all(&scratch);
                    env.insert(
                        "CANBAN_RUN_DIR".into(),
                        scratch.to_string_lossy().into_owned(),
                    );
                }
            }
            let argv = if let Some(profile) = &agent_profile {
                env.insert("CANBAN_PROFILE_ID".into(), profile.id.clone());
                let session_id = profile
                    .command()
                    .iter()
                    .any(|s| s.contains("{session_id}"))
                    .then(|| self.next_uuid());
                if let Some(sid) = &session_id {
                    env.insert("CANBAN_SESSION_ID".into(), sid.clone());
                }
                let mut argv = if let Some(prompt) = p["prompt"].as_str().filter(|s| !s.is_empty())
                {
                    canban_profiles::command(
                        profile,
                        session_id.as_deref(),
                        true,
                        &[
                            ("home", &self.home.to_string_lossy()),
                            ("cwd", &cwd),
                            ("project_dir", &project_dir),
                            ("prompt", prompt),
                            ("cli", &self.cli.to_string_lossy()),
                        ],
                    )?
                } else {
                    canban_profiles::interactive_command(
                        profile,
                        session_id.as_deref(),
                        &[
                            ("home", &self.home.to_string_lossy()),
                            ("cwd", &cwd),
                            ("project_dir", &project_dir),
                            ("cli", &self.cli.to_string_lossy()),
                        ],
                    )?
                };
                let is_herdr_template = profile
                    .preset
                    .as_deref()
                    .is_some_and(|s| s.starts_with("herdr:"));
                if !argv.is_empty() && !is_herdr_template {
                    argv[0] = canban_profiles::executable_with_runner(
                        &argv[0],
                        &client.config.hc_env,
                        self.exec_runner.as_ref(),
                    );
                }
                argv
            } else {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
                if let Some(argv) = p["setup_argv"].as_array() {
                    let c = self.config();
                    env.extend(c.hc_env);
                    env.insert("HC_SESSION".into(), c.hc_session);
                    argv.iter()
                        .map(|v| Ok(v.as_str().context("Invalid command")?.to_owned()))
                        .collect::<Result<Vec<_>>>()?
                } else if self.exec_runner.is_system()
                    && let Ok(dir) = crate::shell_integration::install(&self.home)
                    && let user_zdotdir = std::env::var("ZDOTDIR").ok()
                    && let Some((hook_argv, hook_env)) =
                        crate::shell_integration::plan(&shell, &dir, user_zdotdir.as_deref())
                {
                    env.extend(hook_env);
                    hook_argv
                } else {
                    vec![shell, "-l".into()]
                }
            };
            let receipt = if is_setup {
                let spec = canban_profiles::prepare_launch(canban_profiles::LaunchRequest {
                    profile: agent_profile.as_ref(),
                    argv,
                    env,
                    cwd: cwd.clone(),
                })?;
                let receipt = client.launch_with_policy_unset_and_size(
                    spec.argv,
                    &spec.cwd,
                    spec.env,
                    labels,
                    canban_exec::shell_env::LocalEnvPolicy::MinimalPathOnly,
                    &std::collections::BTreeSet::new(),
                    Some(self.resolve_launch_terminal_size(explicit_size)),
                )?;
                self.check_failpoint(canban_types::FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB)?;
                receipt
            } else {
                let trust = card.as_ref().map(Card::trust_level);
                self.launch_herdr_with_env(crate::env::HerdrLaunchRequest {
                    profile: agent_profile.as_ref(),
                    project: project.as_ref(),
                    protected_context: &env,
                    workflow_env: None,
                    source_trust: trust,
                    argv,
                    cwd: cwd.clone(),
                    labels,
                    size: explicit_size,
                })?
                .receipt
            };
            let core_id = self.resolve_launched_core_id(core_id, &receipt);
            runtime.core_id = Some(core_id);
            let address = receipt["address"]
                .as_str()
                .context("Terminal launch receipt has no address")?
                .to_owned();
            runtime.terminal = Some(address.clone());
            // Seed the in-memory inventory immediately so an observe_terminals pass
            // racing ahead of Herdr's async "created" subscription event does not
            // transiently downgrade connection -> "unavailable" (read_only = true).
            {
                let mut inv = self.inventory.lock().unwrap();
                if let Some(core_id) = &runtime.core_id
                    && inv.core == *core_id
                {
                    inv.records.entry(address.clone()).or_insert_with(|| {
                        let mut seeded = receipt.clone();
                        seeded["address"] = json!(address);
                        if seeded["state"].is_null() {
                            seeded["state"] = json!("live");
                        }
                        if seeded["cwd"].is_null() {
                            seeded["cwd"] = json!(cwd);
                        }
                        seeded
                    });
                }
            }
            Ok(())
        })();
        match &result {
            Ok(()) => {
                runtime.state = "running".into();
                runtime.connection = "connected".into();
            }
            Err(e) => {
                runtime.state = "unknown".into();
                runtime.connection = "unavailable".into();
                runtime.error = Some(format!(
                    "{e:#}. Launch was not replayed; inspect Herdr before creating another terminal."
                ));
            }
        }
        self.store.lock().unwrap().write(|db| {
            let mut current: TerminalEntry = db.get(&item.id)?;
            current.runtime = item.runtime.clone();
            item = current;
            db.save(&item)?;
            if let Some(key) = p["request_key"].as_str() {
                db.conn.execute(
                    "UPDATE operations SET result=?2 WHERE id=?1",
                    params![key, serde_json::to_string(&item)?],
                )?;
            }
            Ok(())
        })?;
        // Publish an actual Core observation before selecting the new tab,
        // avoiding a temporary Other group when its directory is already known.
        if result.is_ok() {
            if let Ok(value) = self.terminal_context(json!({"terminal_id":item.id}))
                && let Ok(context) = serde_json::from_value::<TerminalContext>(value)
                && (context.cwd.is_some() || context.project_id.is_some())
            {
                self.upsert_terminal_context(context);
            } else if let Some(mut seeded) = initial_context {
                if let Some(rt) = &item.runtime {
                    seeded.core_id = rt.core_id.clone().unwrap_or_default();
                    seeded.terminal = rt.terminal.clone().unwrap_or_default();
                }
                self.upsert_terminal_context(seeded);
            }
        } else {
            let mut contexts = self.terminal_contexts.lock().unwrap();
            contexts.retain(|c| c.terminal_id != item.id);
        }
        self.emit("terminals", None);
        Ok(serde_json::to_value(item)?)
    }
    pub(super) fn rename_terminal(&self, p: Value) -> Result<Value> {
        self.mutate("terminal.rename", &p, |db| {
            let mut item: TerminalEntry = db.get(strp(&p, "terminal_id")?)?;
            let name = strp(&p, "name")?.trim();
            ensure!(
                name.chars().count() <= 80 && !name.chars().any(char::is_control),
                "Use at most 80 printable characters"
            );
            item.name = if !name.is_empty() {
                Some(name.into())
            } else if item.conversation_id.is_none() {
                let mut snap = db.terminal_snapshot()?;
                snap.terminal_contexts = self.terminal_contexts.lock().unwrap().clone();
                let pid = snap.terminal_project_id(&item).map(str::to_owned);
                Some(snap.next_terminal_label(
                    pid.as_deref(),
                    item.agent_engine.as_deref(),
                    Some(&item.id),
                ))
            } else {
                None
            };
            db.save(&item)?;
            Ok(serde_json::to_value(item)?)
        })
    }
    pub(super) fn control_terminal(&self, p: Value, end: bool) -> Result<Value> {
        let item_check: TerminalEntry = self
            .store
            .lock()
            .unwrap()
            .db()
            .get(strp(&p, "terminal_id")?)?;
        if item_check.agent.is_some() {
            return self.control_agent(p, end);
        }
        let _gate = self.terminal_gate.lock().unwrap();
        let item = item_check;
        let runtime = item
            .runtime
            .as_ref()
            .context("Select an independent terminal")?;
        let core = runtime
            .core_id
            .as_ref()
            .context("Terminal has no Core binding")?;
        let terminal = runtime
            .terminal
            .as_ref()
            .context("Terminal has no runtime binding")?;
        ensure!(runtime.state != "finished", "Terminal has already ended");
        let client = self.herdr_client();
        ensure!(
            self.verified_core_id()? == *core,
            "Original Herdr core is unavailable"
        );
        let is_plain_shell = !item.has_active_agent();
        let method = if end {
            "terminal.end"
        } else {
            "terminal.interrupt"
        };
        let mut send = false;
        let saved = self.mutate(method, &p, |_| {
            send = true;
            Ok(json!({"state":"unknown","message":"Control requested; inspect before retrying"}))
        })?;
        if !send {
            return Ok(saved);
        }
        let (rpc_method, rpc_params) = if end {
            ("terminal.kill", json!({"terminal": terminal}))
        } else if is_plain_shell {
            // Once a plain shell emits namespaced OSC 7501 (`reported: true`), Herdr's
            // `terminal.interrupt` sends Esc instead of Ctrl+C; send `ctrl+c` directly.
            (
                "terminal.keys",
                json!({"terminal": terminal, "keys": ["ctrl+c"]}),
            )
        } else {
            ("terminal.interrupt", json!({"terminal": terminal}))
        };
        let result = match client.call(rpc_method, rpc_params) {
            Ok(value) => json!({"state":"sent","result":value}),
            Err(e) => {
                json!({"state":"unknown","message":format!("{e:#}; inspect before retrying")})
            }
        };
        self.store.lock().unwrap().write_topic("terminals", |db| {
            if let Some(key) = p["request_key"].as_str() {
                db.conn.execute(
                    "UPDATE operations SET result=?2 WHERE id=?1",
                    params![key, serde_json::to_string(&result)?],
                )?;
            }
            Ok(())
        })?;
        self.emit("terminals", None);
        Ok(result)
    }
    #[cfg(test)]
    fn directory_context(
        &self,
        s: &Snapshot,
        id: &str,
        core: &str,
        terminal: &str,
        value: &Value,
    ) -> TerminalContext {
        let cwd = canban_herdr::cwd(value).map(str::to_owned);
        let resolved = cwd
            .as_ref()
            .map(|d| self.ops().directory_context_full(s, d))
            .unwrap_or_default();
        TerminalContext {
            terminal_id: id.into(),
            core_id: core.into(),
            terminal: terminal.into(),
            cwd,
            directory_root: resolved.directory_root,
            git: resolved.git,
            project_id: resolved.project_id,
            card_id: resolved.card_id,
            worktree_id: resolved.worktree_id,
            branch: resolved.branch,
            dirty: resolved.dirty,
            additions: resolved.additions,
            deletions: resolved.deletions,
            ahead: resolved.ahead,
            behind: resolved.behind,
        }
    }
    pub(super) fn terminal_context(&self, p: Value) -> Result<Value> {
        let s = self.store.lock().unwrap().db().terminal_snapshot()?;
        let key = strp(&p, "terminal_id")?;
        let item = s
            .terminals
            .iter()
            .find(|t| t.id == key)
            .context("Terminal not found")?;
        let result = (|| -> Result<TerminalContext> {
            let (core, terminal) =
                Self::terminal_binding(&s, item).context("No runtime binding")?;
            #[cfg(test)]
            if !self.observer_running.load(Ordering::SeqCst) {
                let client = self.herdr_client();
                ensure!(
                    client.status()?["core"]["id"] == core,
                    "Original Core unavailable"
                );
                return Ok(self.directory_context(
                    &s,
                    key,
                    &core,
                    &terminal,
                    &client.get(&terminal)?,
                ));
            }
            let (observed_core, values) = self.runtime_inventory()?;
            ensure!(observed_core == core, "Original Core unavailable");
            let value = values
                .iter()
                .find(|v| v["address"] == terminal)
                .context("Terminal is not in the current inventory")?;
            if p["refresh"] == true {
                self.invalidate_contexts();
            }
            self.refresh_context(&s, key, &core, &terminal, value)
        })();
        match result {
            Ok(context) => Ok(serde_json::to_value(context)?),
            // Never present the task/launch directory as a live observation.
            Err(e) => Ok(
                json!({"terminal_id":key,"cwd":null,"project_id":null,"card_id":null,"branch":null,"error":format!("{e:#}")}),
            ),
        }
    }
    pub(super) fn observe_terminals(&self) -> Result<()> {
        let snapshot = self.terminal_snapshot()?;
        if snapshot.terminals.is_empty() {
            return Ok(());
        }
        let observed = self.runtime_inventory();
        let mut contexts = Vec::new();
        let mut wanted = std::collections::BTreeSet::new();
        for mut item in snapshot.terminals.clone() {
            let before = item.clone();
            let binding = Self::terminal_binding(&snapshot, &item);
            let value = binding.as_ref().and_then(|(core, terminal)| {
                let (observed_core, values) = observed.as_ref().ok()?;
                (core == observed_core)
                    .then(|| values.iter().find(|v| v["address"] == *terminal))
                    .flatten()
            });
            let already_ended = item.agent.as_ref().is_some_and(AgentRun::finished)
                || item.runtime.as_ref().is_some_and(|r| r.state == "finished");
            if !already_ended
                && let (Some((core, terminal)), Some(value)) = (&binding, value)
                && value["state"] != "finished"
            {
                #[cfg(test)]
                if !self.observer_running.load(Ordering::SeqCst) {
                    contexts
                        .push(self.directory_context(&snapshot, &item.id, core, terminal, value));
                }
                wanted.insert(item.id.clone());
                self.queue_context(&snapshot, &item.id, core, terminal, value);
                if let Some(context) =
                    self.cached_context(&item.id, core, terminal, canban_herdr::cwd(value))
                {
                    contexts.push(context);
                }
            }
            let is_special_agent = item.is_special_session()
                || snapshot
                    .configuration_sessions
                    .iter()
                    .any(|c| c.id == item.id)
                || snapshot.merge_batches.iter().any(|b| b.id == item.id);
            if let Some(runtime) = &mut item.runtime {
                match (&observed, value) {
                    (Ok(_), Some(v)) => {
                        runtime.connection = "connected".into();
                        runtime.error = None;
                        if v["state"] == "finished" {
                            runtime.state = "finished".into();
                            runtime.agent_status = None;
                            runtime.agent_turn = None;
                            runtime.observed_agent = None;
                            runtime.waiting = None;
                            runtime.command = None;
                        } else {
                            runtime.command =
                                shell_command_from_record(v, runtime.command.as_ref());
                            let observed_agent =
                                canban_profiles::identify_herdr_agent(v).map(str::to_owned);
                            runtime.observed_agent = observed_agent.clone();
                            let has_agent = item.agent_engine.is_some()
                                || observed_agent.is_some()
                                || is_special_agent;
                            if has_agent {
                                let status = v["status"]["state"].as_str().map(str::to_owned);
                                runtime.agent_turn = v["turn"].as_u64();
                                if status.as_deref() == Some("blocked") {
                                    let kind =
                                        v["status"]["kind"].as_str().unwrap_or("input").to_owned();
                                    let title = v["status"]["title"]
                                        .as_str()
                                        .unwrap_or("Agent needs input")
                                        .to_owned();
                                    let message =
                                        v["status"]["msg"].as_str().unwrap_or("").to_owned();
                                    let old = runtime.waiting.as_ref();
                                    if old.is_none_or(|w| {
                                        w.kind != kind || w.title != title || w.message != message
                                    }) {
                                        runtime.waiting = Some(RuntimeWait {
                                            id: old
                                                .map(|w| w.id.clone())
                                                .unwrap_or_else(|| self.next_id()),
                                            since: old
                                                .map(|w| w.since)
                                                .unwrap_or_else(|| self.now_ms()),
                                            kind,
                                            title,
                                            message,
                                        });
                                    }
                                } else {
                                    runtime.waiting = None;
                                }
                                runtime.agent_status = status;
                            } else {
                                // Clear stale PTY OSC 7501 state once a manual shell returns to zsh/bash.
                                runtime.agent_status = None;
                                runtime.agent_turn = None;
                                runtime.waiting = None;
                            }
                        }
                    }
                    (Ok((core, _)), _) if runtime.core_id.as_ref().is_some_and(|id| id != core) => {
                        runtime.connection = "replaced".into();
                        runtime.observed_agent = None;
                        runtime.waiting = None;
                        runtime.command = None;
                        runtime.error = Some(
                            "Original Core identity changed; this terminal was not replaced".into(),
                        );
                    }
                    (Err(e), _) => {
                        runtime.connection = "unavailable".into();
                        runtime.observed_agent = None;
                        runtime.waiting = None;
                        runtime.command = None;
                        runtime.error = Some(format!("{e:#}"));
                    }
                    _ if runtime.state != "finished" => {
                        // Guard against async subscription lag immediately after launch.
                        let fresh_launch = runtime.connection == "connected"
                            && self.now_ms().saturating_sub(item.created_at) < 3_000;
                        if !fresh_launch {
                            runtime.connection = "unavailable".into();
                            runtime.observed_agent = None;
                            runtime.waiting = None;
                            runtime.command = None;
                        }
                    }
                    _ => {}
                }
            }
            if item != before {
                self.store.lock().unwrap().write_topic("terminals", |db| {
                    let mut current: TerminalEntry = db.get(&item.id)?;
                    // A launch receipt may have arrived after this observation
                    // began. Never erase its binding with an older starting row.
                    if current.runtime == before.runtime {
                        current.runtime = item.runtime.clone();
                        db.save(&current)?;
                    }
                    Ok(())
                })?;
                self.emit("terminals", None);
            }
            let entry_ended = item.agent.as_ref().is_some_and(AgentRun::finished)
                || item.runtime.as_ref().is_some_and(|r| r.state == "finished");
            // Preserve a confirmed location for the same binding while the entry is still live,
            // or the seeded project/worktree context while a brand-new terminal is still `starting`
            // / within its launch grace window before Herdr discovery catches up.
            if !entry_ended && !contexts.iter().any(|c| c.terminal_id == item.id) {
                let is_starting = item.runtime.as_ref().is_some_and(|r| r.state == "starting");
                let is_fresh_launch = item
                    .runtime
                    .as_ref()
                    .is_some_and(|r| r.connection == "connected")
                    && self.now_ms().saturating_sub(item.created_at) < 3_000;
                if let Some((core, terminal)) = &binding
                    && !observed
                        .as_ref()
                        .is_ok_and(|(observed_core, _)| observed_core != core)
                    && let Some(previous) = snapshot.terminal_contexts.iter().find(|c| {
                        c.terminal_id == item.id
                            && ((c.core_id == *core && c.terminal == *terminal)
                                || (is_fresh_launch && c.terminal.is_empty()))
                    })
                {
                    let mut kept = previous.clone();
                    if kept.terminal.is_empty() {
                        kept.core_id = core.clone();
                        kept.terminal = terminal.clone();
                    }
                    contexts.push(kept);
                } else if is_starting
                    && let Some(previous) = snapshot
                        .terminal_contexts
                        .iter()
                        .find(|c| c.terminal_id == item.id)
                {
                    contexts.push(previous.clone());
                }
            }
        }
        if observed.is_ok() {
            let mut q = self.contexts.lock().unwrap();
            q.retain_targets(&wanted);
        }
        contexts.sort_by(|a, b| a.terminal_id.cmp(&b.terminal_id));
        let changed = {
            let mut current = self.terminal_contexts.lock().unwrap();
            if *current == contexts {
                false
            } else {
                *current = contexts;
                true
            }
        };
        if changed {
            self.emit("terminals", None);
        }
        Ok(())
    }
    /// Read-only bounded tail preview of any live or finished terminal (Card Agent or standalone).
    pub(super) fn preview_terminal(&self, p: Value) -> Result<Value> {
        let terminal_id = strp(&p, "terminal_id")?;
        let max_lines = p["lines"].as_u64().unwrap_or(16).clamp(1, 80) as usize;
        let snapshot = self.snapshot()?;
        let entry = snapshot
            .terminals
            .iter()
            .find(|t| t.id == terminal_id)
            .context("Terminal no longer exists")?;
        let ctx = snapshot
            .terminal_contexts
            .iter()
            .find(|c| c.terminal_id == entry.id);
        let cwd = ctx
            .and_then(|c| c.cwd.clone())
            .or_else(|| entry.agent.as_ref().and_then(|a| a.directory.clone()));
        let project_id = snapshot.terminal_project_id(entry).map(str::to_owned);
        let (raw_text, source, observed_at) = if let Some(run) = &entry.agent {
            if run.finished() {
                if let Some(path) = run.output_path.as_deref() {
                    let saved = self.read_resource(&run.card_id, path)?;
                    let body = saved["body"].as_str().unwrap_or("").to_owned();
                    (body, "saved", None)
                } else {
                    (String::new(), "closed", None)
                }
            } else {
                let client = self.herdr_client();
                let core_ok = client
                    .status()
                    .ok()
                    .and_then(|v| v["core"]["id"].as_str().map(str::to_owned))
                    == run.core_id;
                if core_ok && let Some(term) = run.terminal.as_deref() {
                    let screen = client.call(
                        "terminal.read",
                        json!({ "terminal": term, "lines": max_lines.saturating_mul(3).max(40) }),
                    )?;
                    let text = screen["text"].as_str().unwrap_or("").to_owned();
                    (text, "live", Some(self.now_ms()))
                } else {
                    (String::new(), "offline", None)
                }
            }
        } else if let Some(rt) = &entry.runtime {
            if rt.state == "finished" {
                (String::new(), "closed", None)
            } else {
                let client = self.herdr_client();
                let core_ok = client
                    .status()
                    .ok()
                    .and_then(|v| v["core"]["id"].as_str().map(str::to_owned))
                    == rt.core_id;
                if core_ok && let Some(term) = rt.terminal.as_deref() {
                    let screen = client.call(
                        "terminal.read",
                        json!({ "terminal": term, "lines": max_lines.saturating_mul(3).max(40) }),
                    )?;
                    let text = screen["text"].as_str().unwrap_or("").to_owned();
                    (text, "live", Some(self.now_ms()))
                } else {
                    (String::new(), "offline", None)
                }
            }
        } else {
            (String::new(), "unknown", None)
        };

        let cleaned = strip_ansi_sequences(&raw_text);
        let non_empty: Vec<String> = cleaned
            .lines()
            .map(|l| l.trim_end().to_owned())
            .filter(|l| !l.trim().is_empty())
            .collect();
        let start = non_empty.len().saturating_sub(max_lines);
        let lines = non_empty[start..].to_vec();
        let text = lines.join("\n");
        Ok(json!({
            "terminal_id": entry.id,
            "status": entry.herdr_status().label(),
            "cwd": cwd,
            "project_id": project_id,
            "source": source,
            "observed_at": observed_at,
            "lines": lines,
            "text": text,
        }))
    }

    /// Send inline user input directly to a live terminal (used by Daily Inbox quick reply).
    pub(super) fn send_terminal_input(&self, p: Value) -> Result<Value> {
        ensure!(
            p["execution"].is_null(),
            "Sending terminal input requires a user action"
        );
        let terminal_id = strp(&p, "terminal_id")?;
        let text = strp(&p, "text")?;
        ensure!(
            !text.is_empty() && text.len() <= 16_384,
            "text must be between 1 and 16384 bytes"
        );
        let submit = p["submit"].as_bool().unwrap_or(true);
        let entry: TerminalEntry = self.store.lock().unwrap().db().get(terminal_id)?;
        let (core, terminal, is_agent) = if let Some(run) = &entry.agent {
            ensure!(!run.finished(), "Terminal has already finished");
            let core = run
                .core_id
                .clone()
                .context("Original Core binding unavailable")?;
            let term = run
                .terminal
                .clone()
                .context("Terminal is not attached yet")?;
            (core, term, true)
        } else if let Some(rt) = &entry.runtime {
            ensure!(rt.state != "finished", "Terminal has already finished");
            let core = rt
                .core_id
                .clone()
                .context("Original Core binding unavailable")?;
            let term = rt
                .terminal
                .clone()
                .context("Terminal is not attached yet")?;
            (core, term, false)
        } else {
            bail!("Terminal has no active runtime binding");
        };
        let verified = self.verified_core_id()?;
        ensure!(verified == core, "Original Herdr core is unavailable");
        let payload = if submit && !text.ends_with('\r') && !text.ends_with('\n') {
            format!("{text}\r")
        } else {
            text.to_owned()
        };
        self.herdr_client().call(
            "terminal.send",
            json!({ "terminal": terminal, "text": payload }),
        )?;
        let now_ms = self.now_ms();
        if is_agent {
            let _ = self.store.lock().unwrap().write_topic("terminals", |db| {
                let mut current: TerminalEntry = db.get(terminal_id)?;
                if let Some(run) = &mut current.agent {
                    run.lifecycle.last_interaction_at = Some(now_ms);
                    run.updated_at = now_ms;
                    db.save(&current)?;
                }
                Ok(())
            });
            self.emit("terminals", None);
        }
        Ok(json!({
            "accepted": true,
            "terminal_id": terminal_id,
            "sent_at": now_ms,
        }))
    }

    /// Any independent terminal in this checkout protects it, regardless of origin.
    pub(super) fn terminal_retains_worktree(&self, card: &Card) -> Result<bool> {
        let Some(worktree) = &card.worktree else {
            return Ok(false);
        };
        self.observe_terminals()?;
        let s = self.snapshot()?;
        Ok(s.terminals
            .iter()
            .filter(|t| {
                t.conversation_id.is_none()
                    && !t.id.starts_with("merge-queue:")
                    && !t.id.starts_with("configuration:")
                    && !t.id.starts_with("scheduled:")
            })
            .any(|t| {
                let live = t
                    .runtime
                    .as_ref()
                    .is_some_and(|r| r.state != "finished" && r.terminal.is_some());
                live && s
                    .terminal_contexts
                    .iter()
                    .find(|c| c.terminal_id == t.id)
                    .and_then(|c| c.cwd.as_deref())
                    .is_none_or(|cwd| self.ops().c_contains(worktree, cwd))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_terminals_keeps_card_agent_context_until_agent_is_marked_finished() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppServer::open(dir.path().join("home"), PathBuf::from("/bin/echo")).unwrap();
        app.observer_running.store(true, Ordering::SeqCst);

        let proj_dir = dir.path().join("project");
        let worktree_dir = dir.path().join("worktree");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&worktree_dir).unwrap();
        let project: Project = serde_json::from_value(json!({
            "id": "p1",
            "name": "Project",
            "directory": proj_dir.to_string_lossy(),
            "target_branch": "main",
            "workflow": Workflow::default(),
            "created_at": 1
        }))
        .unwrap();
        let card: Card = serde_json::from_value(json!({
            "id": "c1",
            "project_id": "p1",
            "number": 1,
            "title": "Test card",
            "body": "",
            "stage": "develop",
            "worktree": worktree_dir.to_string_lossy(),
            "branch": "canban/1",
            "revision": 1,
            "created_at": 1
        }))
        .unwrap();
        let profile = Config::default().profiles[0].clone();
        let mut run = canban_scheduler::agent_run(
            "p1",
            "c1",
            1,
            "develop",
            "interactive",
            profile,
            "work".into(),
            None,
        );
        run.state = "completed".into();
        run.core_id = Some("core-1".into());
        run.terminal = Some("pty-agent".into());
        run.connection_state = "connected".into();
        run.observed = Some(json!({"state": "live", "status": {"state": "idle"}}));
        let agent_id = Conversation::key("c1", &run.profile.id);
        let agent_entry = TerminalEntry {
            id: agent_id.clone(),
            conversation_id: Some(agent_id.clone()),
            number: 1,
            name: None,
            origin_card_id: Some("c1".into()),
            agent_engine: Some("codex".into()),
            created_at: now().saturating_sub(10_000),
            runtime: None,
            agent: Some(run),
        };
        let shell_entry = TerminalEntry {
            id: "shell-1".into(),
            conversation_id: None,
            number: 2,
            name: Some("Shell".into()),
            origin_card_id: None,
            agent_engine: None,
            created_at: now().saturating_sub(10_000),
            runtime: Some(TerminalRuntime {
                core_id: Some("core-1".into()),
                terminal: Some("pty-shell".into()),
                state: "running".into(),
                connection: "connected".into(),
                error: None,
                agent_status: None,
                agent_turn: None,
                observed_agent: None,
                waiting: None,
                command: None,
            }),
            agent: None,
        };
        app.store
            .lock()
            .unwrap()
            .write(|db| {
                db.save(&project)?;
                db.save(&card)?;
                db.save(&agent_entry)?;
                db.save(&shell_entry)
            })
            .unwrap();

        let confirmed_agent_ctx = TerminalContext {
            terminal_id: agent_id.clone(),
            core_id: "core-1".into(),
            terminal: "pty-agent".into(),
            cwd: Some(worktree_dir.to_string_lossy().into_owned()),
            directory_root: Some(worktree_dir.to_string_lossy().into_owned()),
            project_id: Some("p1".into()),
            card_id: Some("c1".into()),
            ..Default::default()
        };
        let confirmed_shell_ctx = TerminalContext {
            terminal_id: "shell-1".into(),
            core_id: "core-1".into(),
            terminal: "pty-shell".into(),
            cwd: Some(proj_dir.to_string_lossy().into_owned()),
            directory_root: Some(proj_dir.to_string_lossy().into_owned()),
            project_id: Some("p1".into()),
            ..Default::default()
        };
        *app.terminal_contexts.lock().unwrap() =
            vec![confirmed_agent_ctx.clone(), confirmed_shell_ctx];

        // 1. Herdr reports `finished` on both PTYs before tick() reconciles the Card Agent.
        // The Card Agent is still unfinished in SQLite, so its confirmed context is preserved;
        // the independent shell transitions to `runtime.state == "finished"` and clears its context.
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.core = "core-1".into();
            inv.last_at = now();
            inv.records.insert(
                "pty-agent".into(),
                json!({"address": "pty-agent", "state": "finished"}),
            );
            inv.records.insert(
                "pty-shell".into(),
                json!({"address": "pty-shell", "state": "finished"}),
            );
        }
        app.observe_terminals().unwrap();
        let s1 = app.snapshot().unwrap();
        assert_eq!(s1.terminal_contexts, vec![confirmed_agent_ctx.clone()]);
        assert_eq!(
            s1.terminals
                .iter()
                .find(|t| t.id == "shell-1")
                .unwrap()
                .runtime
                .as_ref()
                .unwrap()
                .state,
            "finished"
        );

        // 2. Herdr removes the PTY record completely while the Card Agent is still unfinished.
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.last_at = now();
            inv.records.remove("pty-agent");
        }
        app.observe_terminals().unwrap();
        assert_eq!(
            app.snapshot().unwrap().terminal_contexts,
            vec![confirmed_agent_ctx]
        );

        // 3. Once SQLite marks the Card Agent finished, observe_terminals drops its context.
        app.store
            .lock()
            .unwrap()
            .write(|db| {
                let mut saved: TerminalEntry = db.get(&agent_id)?;
                let a = saved.agent.as_mut().unwrap();
                a.observed = Some(json!({"state": "finished"}));
                a.close_state = "closed".into();
                db.save(&saved)
            })
            .unwrap();
        app.observe_terminals().unwrap();
        assert!(app.snapshot().unwrap().terminal_contexts.is_empty());
    }

    #[test]
    fn terminal_contexts_stay_canonically_sorted_without_spurious_emit() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppServer::open_with_env(
            dir.path().join("home"),
            PathBuf::from("/usr/bin/false"),
            ServerRuntimeEnv {
                fs_durability: FsDurability::NoSync,
                sqlite_synchronous_off: true,
                disable_os_watchers: true,
                ..ServerRuntimeEnv::default()
            },
        )
        .unwrap();
        app.observer_running.store(true, Ordering::SeqCst);

        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let project: Project = serde_json::from_value(json!({
            "id": "p-sort",
            "name": "SortProj",
            "directory": repo.to_string_lossy(),
            "target_branch": "main",
            "workflow": Workflow::default(),
            "created_at": 1
        }))
        .unwrap();
        let card: Card = serde_json::from_value(json!({
            "id": "c-sort",
            "project_id": "p-sort",
            "number": 1,
            "title": "SortCard",
            "body": "",
            "stage": "develop",
            "revision": 1,
            "created_at": 1
        }))
        .unwrap();

        let make_term = |id: &str, num: u64, pty: &str, created_at: u64| TerminalEntry {
            id: id.into(),
            conversation_id: None,
            number: num,
            name: Some(id.into()),
            origin_card_id: Some(card.id.clone()),
            agent_engine: None,
            runtime: Some(TerminalRuntime {
                core_id: Some("core-sort".into()),
                terminal: Some(pty.into()),
                state: "running".into(),
                connection: "connected".into(),
                error: None,
                agent_status: None,
                agent_turn: None,
                observed_agent: None,
                waiting: None,
                command: None,
            }),
            agent: None,
            created_at,
        };

        // Create z-term earlier (created_at=100) and a-term later (created_at=200) so
        // snapshot.terminals creation order differs from lexicographic terminal_id order.
        let t_z = make_term("z-term", 1, "pty-z", 100);
        let t_a = make_term("a-term", 2, "pty-a", 200);
        app.store
            .lock()
            .unwrap()
            .write(|db| {
                db.save(&project)?;
                db.save(&card)?;
                db.save(&t_z)?;
                db.save(&t_a)
            })
            .unwrap();
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.core = "core-sort".into();
            inv.last_at = app.now_ms();
            inv.records.insert(
                "pty-z".into(),
                json!({"address": "pty-z", "state": "live", "cwd": repo.to_string_lossy()}),
            );
            inv.records.insert(
                "pty-a".into(),
                json!({"address": "pty-a", "state": "live", "cwd": repo.to_string_lossy()}),
            );
        }

        let ctx_z = TerminalContext {
            terminal_id: "z-term".into(),
            core_id: "core-sort".into(),
            terminal: "pty-z".into(),
            cwd: Some(repo.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let ctx_a = TerminalContext {
            terminal_id: "a-term".into(),
            core_id: "core-sort".into(),
            terminal: "pty-a".into(),
            cwd: Some(repo.to_string_lossy().into_owned()),
            ..Default::default()
        };
        app.upsert_terminal_context(ctx_z);
        app.upsert_terminal_context(ctx_a);

        let ids: Vec<String> = app
            .terminal_contexts
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.terminal_id.clone())
            .collect();
        assert_eq!(ids, vec!["a-term".to_owned(), "z-term".to_owned()]);

        let rev_before = app.state_revision.load(Ordering::SeqCst);
        app.observe_terminals().unwrap();
        let rev_after = app.state_revision.load(Ordering::SeqCst);
        assert_eq!(
            rev_before, rev_after,
            "observe_terminals must not emit spurious terminals event when contexts match"
        );
    }

    #[test]
    fn shell_command_from_record_parses_states_codes_and_label_carryover() {
        assert_eq!(shell_command_from_record(&json!({}), None), None);

        let working = json!({
            "records": {
                "canban-shell": {
                    "state": "working",
                    "app": "shell",
                    "title": "/usr/local/bin/cargo_very_long_binary_name_exceeding_32"
                }
            }
        });
        let running = shell_command_from_record(&working, None).unwrap();
        assert_eq!(running.exit_code, None);
        assert_eq!(running.label, "cargo_very_long_binary_name_exce");

        let done = json!({
            "records": {
                "canban-shell": {
                    "state": "done",
                    "app": "shell",
                    "msg": "0"
                }
            }
        });
        let succeeded = shell_command_from_record(&done, Some(&running)).unwrap();
        assert_eq!(
            succeeded,
            ShellCommand {
                label: "cargo_very_long_binary_name_exce".into(),
                exit_code: Some(0),
            }
        );

        let err_num = json!({
            "records": {
                "canban-shell": {
                    "state": "error",
                    "app": "shell",
                    "msg": "130"
                }
            }
        });
        assert_eq!(
            shell_command_from_record(&err_num, Some(&running)),
            Some(ShellCommand {
                label: "cargo_very_long_binary_name_exce".into(),
                exit_code: Some(130),
            })
        );

        let err_bad = json!({
            "records": {
                "canban-shell": {
                    "state": "error",
                    "app": "shell",
                    "msg": "not-a-number"
                }
            }
        });
        assert_eq!(
            shell_command_from_record(&err_bad, None),
            Some(ShellCommand {
                label: String::new(),
                exit_code: Some(1),
            })
        );
    }

    #[test]
    fn observe_terminals_tracks_shell_command_layer_and_agent_override() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppServer::open(dir.path().join("home"), PathBuf::from("/bin/echo")).unwrap();
        app.observer_running.store(true, Ordering::SeqCst);
        let entry = TerminalEntry {
            id: "shell-cmd".into(),
            conversation_id: None,
            number: 1,
            name: Some("Terminal 1".into()),
            origin_card_id: None,
            agent_engine: None,
            created_at: now().saturating_sub(10_000),
            runtime: Some(TerminalRuntime {
                core_id: Some("core-1".into()),
                terminal: Some("t1".into()),
                state: "running".into(),
                connection: "connected".into(),
                error: None,
                agent_status: None,
                agent_turn: None,
                observed_agent: None,
                waiting: None,
                command: None,
            }),
            agent: None,
        };
        app.store
            .lock()
            .unwrap()
            .write(|db| db.save(&entry))
            .unwrap();

        // 1. Plain shell starts running `cargo` -> command Running("cargo"), no agent layer.
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.core = "core-1".into();
            inv.last_at = now();
            inv.records.insert(
                "t1".into(),
                json!({
                    "address": "t1",
                    "state": "live",
                    "records": {"canban-shell": {"state": "working", "app": "shell", "title": "cargo"}},
                    "foreground": {"pid": 100, "name": "cargo", "argv": ["cargo", "test"], "cwd": "/tmp"}
                }),
            );
        }
        app.observe_terminals().unwrap();
        let t = app.snapshot().unwrap().terminals[0].clone();
        assert_eq!(t.herdr_status(), HerdrStatus::PlainShell);
        assert_eq!(
            t.shell_command(),
            Some(&ShellCommand {
                label: "cargo".into(),
                exit_code: None,
            })
        );

        // 2. Command exits with code 2 -> Exited(2) with label carried over.
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.last_at = now();
            inv.records.insert(
                "t1".into(),
                json!({
                    "address": "t1",
                    "state": "live",
                    "records": {"canban-shell": {"state": "error", "app": "shell", "msg": "2"}},
                    "foreground": {"pid": 99, "name": "zsh", "argv": ["/bin/zsh", "-l"], "cwd": "/tmp"}
                }),
            );
        }
        app.observe_terminals().unwrap();
        let t = app.snapshot().unwrap().terminals[0].clone();
        assert_eq!(
            t.shell_command(),
            Some(&ShellCommand {
                label: "cargo".into(),
                exit_code: Some(2),
            })
        );

        // 3. User launches `codex` -> agent layer overrides shell_command(), herdr_status is Working.
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.last_at = now();
            inv.records.insert(
                "t1".into(),
                json!({
                    "address": "t1",
                    "state": "live",
                    "status": {"state": "working", "app": "codex"},
                    "records": {"canban-shell": {"state": "working", "app": "shell", "title": "codex"}},
                    "foreground": {"pid": 101, "name": "codex", "argv": ["codex"], "cwd": "/tmp"}
                }),
            );
        }
        app.observe_terminals().unwrap();
        let t = app.snapshot().unwrap().terminals[0].clone();
        assert_eq!(t.herdr_status(), HerdrStatus::Working);
        assert_eq!(t.shell_command(), None);

        // 4. Agent exits with status 1 back to zsh -> shell_command() surfaces Exited(1).
        {
            let mut inv = app.inventory.lock().unwrap();
            inv.last_at = now();
            inv.records.insert(
                "t1".into(),
                json!({
                    "address": "t1",
                    "state": "live",
                    "status": {"state": "done", "app": "codex"},
                    "records": {"canban-shell": {"state": "error", "app": "shell", "msg": "1"}},
                    "foreground": {"pid": 99, "name": "zsh", "argv": ["/bin/zsh", "-l"], "cwd": "/tmp"}
                }),
            );
        }
        app.observe_terminals().unwrap();
        let t = app.snapshot().unwrap().terminals[0].clone();
        assert_eq!(t.herdr_status(), HerdrStatus::PlainShell);
        assert_eq!(
            t.shell_command(),
            Some(&ShellCommand {
                label: "codex".into(),
                exit_code: Some(1),
            })
        );
    }
}
