//! Standalone and external Git branch/worktree lifecycle operations.
use super::*;

struct ResolvedWorktreeDescriptor {
    project: Project,
    managed_worktree_id: Option<String>,
    path: Option<String>,
    branch: Option<String>,
    base_branch: Option<String>,
    base_commit: Option<String>,
    is_project_root: bool,
    active_card_id: Option<String>,
}

impl AppServer {
    pub(super) fn worktree_call(&self, method: &str, p: Value) -> Result<Value> {
        if method != "worktree.gc" {
            ensure!(
                p["execution"].is_null(),
                "Managed worktree operations require a direct user action"
            );
        }
        match method {
            "worktree.create" => self.create_managed_worktree(p),
            "worktree.status" => self.managed_worktree_status(p),
            "worktree.promote" => self.promote_managed_worktree(p),
            "worktree.remove" => self.remove_managed_worktree(p),
            "worktree.gc" => self.gc_worktrees(p),
            _ => bail!("Unknown worktree operation: {method}"),
        }
    }

    fn create_managed_worktree(&self, p: Value) -> Result<Value> {
        let project_id = strp(&p, "project_id")?;
        let branch = strp(&p, "branch")?.trim();
        ensure!(!branch.is_empty(), "Branch name is required");
        let base_branch = p["base_branch"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sync_base = p["sync_base"].as_bool().unwrap_or(false);

        let project: Project = self.store.lock().unwrap().db().get(project_id)?;

        // Check duplicate managed worktree branch in same project
        {
            let db = self.store.lock().unwrap();
            let existing = db.db().list::<ManagedWorktree>()?;
            ensure!(
                !existing
                    .iter()
                    .any(|w| w.project_id == project.id && w.branch == branch),
                "A managed worktree for branch `{branch}` already exists in {}",
                project.name
            );
        }

        let ops = self.ops();
        let sync_remote = self.resolve_sync_remote(&ops, &project);
        let github_default = self.cached_github_default_branch(&project);
        let (path_buf, resolved_base, base_commit) = {
            let _permit = self.check();
            ops.create_branch_worktree_with_options(
                &self.home,
                &project,
                branch,
                base_branch,
                sync_base,
                canban_workspaces::WorktreeBaseOptions {
                    preferred_remote: Some(sync_remote.as_str()),
                    github_default_branch: github_default.as_deref(),
                },
            )?
        };
        let path_str = path_buf.to_string_lossy().into_owned();
        let created_by_thread_id = p
            .get("created_by_thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| crate::bots::canonical_thread_id(s).to_owned());
        let wt = ManagedWorktree {
            id: format!("wt-{}", self.next_id()),
            project_id: project.id.clone(),
            branch: branch.to_owned(),
            base_branch: resolved_base,
            base_commit: Some(base_commit),
            path: path_str.clone(),
            directory: project.directory.clone(),
            created_by_thread_id,
            created_at: self.now_ms(),
        };

        let saved_wt: ManagedWorktree =
            serde_json::from_value(self.mutate("worktree.create", &p, |db| {
                db.save(&wt)?;
                Ok(serde_json::to_value(&wt)?)
            })?)?;
        self.git_changed();

        let launch_mode = p["launch"].as_str().unwrap_or("shell");
        let terminal = if launch_mode == "none" {
            None
        } else {
            let mut launch_params = json!({
                "project_id": project.id,
                "cwd": path_str,
            });
            if launch_mode == "agent" {
                let profile_id = p["runtime_id"]
                    .as_str()
                    .or_else(|| p["profile_id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.default_acp_agent());
                let runtime_label = canban_runtimes::display_name(&profile_id)
                    .map(str::to_owned)
                    .unwrap_or_else(|| profile_id.clone());
                launch_params["profile_id"] = json!(profile_id);
                launch_params["name"] = json!(format!("{} · {runtime_label}", saved_wt.branch));
            } else {
                launch_params["name"] = json!(saved_wt.branch.clone());
            }
            Some(self.create_terminal(launch_params)?)
        };

        Ok(json!({
            "worktree": saved_wt,
            "terminal": terminal,
        }))
    }

    fn resolve_worktree_descriptor(&self, p: &Value) -> Result<ResolvedWorktreeDescriptor> {
        let arg_str = |key: &str| {
            p.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let ops = self.ops();
        if let Some(wt_id) = arg_str("worktree_id") {
            let (wt, project) = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                let wt: ManagedWorktree = db.get(wt_id)?;
                let project: Project = db.get(&wt.project_id)?;
                (wt, project)
            };
            return Ok(ResolvedWorktreeDescriptor {
                project,
                managed_worktree_id: Some(wt.id),
                path: Some(wt.path),
                branch: (!wt.branch.trim().is_empty()).then_some(wt.branch),
                base_branch: (!wt.base_branch.trim().is_empty()).then_some(wt.base_branch),
                base_commit: wt.base_commit,
                is_project_root: false,
                active_card_id: None,
            });
        }

        let raw_pid = strp(p, "project_id")?;
        let (project, cards, managed) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let pid = super::resolve_project_id(db, raw_pid)?;
            let project: Project = db.get(&pid)?;
            let cards: Vec<Card> = db
                .list::<Card>()?
                .into_iter()
                .filter(|c| c.project_id == project.id && c.removed_at.is_none())
                .collect();
            let managed: Vec<ManagedWorktree> = db
                .list::<ManagedWorktree>()?
                .into_iter()
                .filter(|w| w.project_id == project.id)
                .collect();
            (project, cards, managed)
        };

        let req_path = arg_str("path").or_else(|| arg_str("cwd"));
        let req_branch = arg_str("branch");
        ensure!(
            req_path.is_some() || req_branch.is_some(),
            "Provide worktree_id, or project_id with path/cwd or branch"
        );

        let from_managed = |wt: &ManagedWorktree, project: Project| ResolvedWorktreeDescriptor {
            project,
            managed_worktree_id: Some(wt.id.clone()),
            path: Some(wt.path.clone()),
            branch: (!wt.branch.trim().is_empty()).then(|| wt.branch.clone()),
            base_branch: (!wt.base_branch.trim().is_empty()).then(|| wt.base_branch.clone()),
            base_commit: wt.base_commit.clone(),
            is_project_root: false,
            active_card_id: None,
        };

        if let Some(raw_path) = req_path {
            let resolved = {
                let _permit = self.check();
                ops.resolve_project_checkout(&project, &cards, &managed, raw_path)?
            }
            .with_context(|| {
                format!(
                    "Path '{raw_path}' does not belong to any Git worktree of Project '{}'",
                    project.name
                )
            })?;
            if let Some(wt_id) = resolved.managed_worktree_id.as_deref()
                && let Some(wt) = managed.iter().find(|w| w.id == wt_id)
            {
                return Ok(from_managed(wt, project));
            }
            let active_card_id = cards
                .iter()
                .find(|c| {
                    c.active()
                        && c.checkout()
                            .is_some_and(|co| ops.paths_match(co.path, &resolved.path))
                })
                .map(|c| c.id.clone());
            let is_project_root = resolved.kind == canban_types::ProjectCheckoutKind::Project
                || ops.paths_match(&resolved.path, &project.directory);
            return Ok(ResolvedWorktreeDescriptor {
                base_branch: project.target_branch.clone(),
                project,
                managed_worktree_id: None,
                path: Some(resolved.path),
                branch: resolved.branch,
                base_commit: None,
                is_project_root,
                active_card_id,
            });
        }

        let branch = ops.parse_branch_name(req_branch.unwrap())?.to_owned();
        if let Some(wt) = managed.iter().find(|w| w.branch == branch) {
            return Ok(from_managed(wt, project));
        }

        let checkouts = {
            let _permit = self.check();
            ops.list_project_checkouts(&project, &cards, &managed)
        };
        if let Some(co) = checkouts.iter().find(|co| {
            co.kind != canban_types::ProjectCheckoutKind::Project
                && co.branch.as_deref() == Some(branch.as_str())
        }) {
            if let Some(wt_id) = co.managed_worktree_id.as_deref()
                && let Some(wt) = managed.iter().find(|w| w.id == wt_id)
            {
                return Ok(from_managed(wt, project));
            }
            let active_card_id = cards
                .iter()
                .find(|c| {
                    c.active()
                        && c.checkout()
                            .is_some_and(|cc| ops.paths_match(cc.path, &co.path))
                })
                .map(|c| c.id.clone());
            return Ok(ResolvedWorktreeDescriptor {
                base_branch: project.target_branch.clone(),
                project,
                managed_worktree_id: None,
                path: Some(co.path.clone()),
                branch: Some(branch),
                base_commit: None,
                is_project_root: false,
                active_card_id,
            });
        }

        // Verify local branch exists when no dedicated worktree is checked out for it.
        let branch_exists = {
            let _permit = self.check();
            let branch_ref = format!("refs/heads/{branch}");
            let spec = canban_exec::CommandSpec::new("git")
                .args(["rev-parse", "--verify", &branch_ref])
                .cwd(Path::new(&project.directory));
            self.platform
                .exec_runner
                .run(&spec)
                .map(|out| out.success())
                .unwrap_or(false)
        };
        ensure!(
            branch_exists,
            "Branch '{branch}' does not exist in Project '{}'",
            project.name
        );

        let active_card_id = cards
            .iter()
            .find(|c| {
                c.active()
                    && c.checkout()
                        .and_then(|co| co.branch)
                        .or(c.branch.as_deref())
                        == Some(branch.as_str())
            })
            .map(|c| c.id.clone());

        Ok(ResolvedWorktreeDescriptor {
            base_branch: project.target_branch.clone(),
            project,
            managed_worktree_id: None,
            path: None,
            branch: Some(branch),
            base_commit: None,
            is_project_root: false,
            active_card_id,
        })
    }

    fn managed_worktree_status(&self, p: Value) -> Result<Value> {
        let desc = self.resolve_worktree_descriptor(&p)?;
        let Some(ref path) = desc.path else {
            return Ok(json!({
                "worktree_id": desc.managed_worktree_id,
                "project_id": desc.project.id,
                "state": "branch_only",
                "dirty": false,
                "branch": desc.branch,
                "path": Value::Null,
                "base_branch": desc.base_branch,
            }));
        };
        let _permit = self.check();
        let (state, dirty, live_branch) = self.ops().worktree_status(Path::new(path))?;
        Ok(json!({
            "worktree_id": desc.managed_worktree_id,
            "project_id": desc.project.id,
            "state": state,
            "dirty": dirty,
            "branch": live_branch.or(desc.branch),
            "path": path,
            "base_branch": desc.base_branch,
        }))
    }

    fn promote_managed_worktree(&self, p: Value) -> Result<Value> {
        if let Some(cached) = self.cached_operation("worktree.promote", &p)? {
            return Ok(cached);
        }
        let title = strp(&p, "title")?.trim();
        ensure!(!title.is_empty(), "Card title is required");
        let body = p["body"].as_str().unwrap_or("");
        let desc = self.resolve_worktree_descriptor(&p)?;
        let ops = self.ops();

        ensure!(
            !desc.is_project_root
                && desc
                    .path
                    .as_deref()
                    .is_none_or(|path| !ops.paths_match(path, &desc.project.directory)),
            "Refusing to promote the main repository directory as a Card worktree"
        );
        ensure!(
            desc.active_card_id.is_none(),
            "This checkout or branch is already bound to an active Card"
        );

        let (resolved_branch, resolved_base_branch, resolved_base_commit) =
            if let Some(ref wt_path) = desc.path {
                let _permit = self.check();
                let (_, _, live_branch) = ops.worktree_status(Path::new(wt_path))?;
                let branch = live_branch
                    .or_else(|| desc.branch.clone())
                    .filter(|b| !b.trim().is_empty())
                    .context("Cannot promote a detached HEAD worktree without a branch")?;
                let base_branch = desc
                    .base_branch
                    .clone()
                    .filter(|b| !b.trim().is_empty())
                    .or_else(|| {
                        let main_branch = ops.current_branch(&desc.project.directory)?;
                        (!main_branch.trim().is_empty()).then_some(main_branch)
                    });
                let base_commit = desc.base_commit.clone().or_else(|| {
                    let base_ref = base_branch.as_deref()?;
                    let spec = canban_exec::CommandSpec::new("git")
                        .args(["merge-base", base_ref, "HEAD"])
                        .cwd(Path::new(wt_path));
                    let out = self.platform.exec_runner.run(&spec).ok()?;
                    out.success()
                        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                        .filter(|s| !s.is_empty())
                });
                (branch, base_branch, base_commit)
            } else {
                let branch = desc
                    .branch
                    .clone()
                    .filter(|b| !b.trim().is_empty())
                    .context("Branch name is required")?;
                let default_branch = {
                    let _permit = self.check();
                    desc.project
                        .target_branch
                        .as_deref()
                        .map(|tb| {
                            ops.strip_remote_branch_prefix(Path::new(&desc.project.directory), tb)
                        })
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            ops.current_branch(&desc.project.directory)
                                .filter(|s| !s.trim().is_empty())
                        })
                };
                ensure!(
                    default_branch.as_deref() != Some(branch.as_str()),
                    "Cannot promote the project's default branch `{branch}` as a Card branch"
                );
                (branch, default_branch, None)
            };

        let promoted_target = resolved_base_branch.as_deref().and_then(|base| {
            let stripped = ops.strip_remote_branch_prefix(Path::new(&desc.project.directory), base);
            (!stripped.is_empty()).then_some(stripped)
        });

        let project_id = desc.project.id.clone();
        let managed_wt_id = desc.managed_worktree_id.clone();
        let adopt_path = desc.path.clone();

        let card_val = self.mutate("worktree.promote", &p, |db| {
            let project: Project = db.get(&project_id)?;
            if let Some(ref wt_id) = managed_wt_id {
                let _: ManagedWorktree = db.get(wt_id)?;
            }
            // Re-verify active Card ownership inside the write transaction to prevent TOCTOU races.
            let active_cards: Vec<Card> = db
                .list::<Card>()?
                .into_iter()
                .filter(|c| c.project_id == project.id && c.removed_at.is_none() && c.active())
                .collect();
            if let Some(ref path) = adopt_path {
                ensure!(
                    !active_cards.iter().any(|c| {
                        c.checkout()
                            .is_some_and(|co| ops.paths_match(co.path, path))
                    }),
                    "Worktree `{path}` is already bound to an active Card"
                );
            } else {
                ensure!(
                    !active_cards.iter().any(|c| {
                        c.checkout()
                            .and_then(|co| co.branch)
                            .or(c.branch.as_deref())
                            == Some(resolved_branch.as_str())
                    }),
                    "Branch `{resolved_branch}` is already bound to an active Card"
                );
            }

            let now_ms = self.now_ms();
            let card_id = self.next_id();
            let mut card = canban_kanban::create_with_id_at(
                db,
                &project,
                title,
                body,
                "user",
                Some(&card_id),
                now_ms,
            )?;
            card.created_by = self.active_github_login().unwrap_or_else(|| "Local".into());
            card.branch = Some(resolved_branch.clone());
            card.base_commit = resolved_base_commit.clone();
            if let Some(ref path) = adopt_path {
                card.worktree = Some(path.clone());
                card.workspace = Some(WorkspaceBinding {
                    directory: project.directory.clone(),
                    path: path.clone(),
                    branch: Some(resolved_branch.clone()),
                    base_commit: resolved_base_commit.clone(),
                    target_branch: promoted_target
                        .clone()
                        .or_else(|| resolved_base_branch.clone()),
                });
            }
            db.save(&card)?;
            log(
                db,
                &card,
                crate::CardEvent {
                    kind: "workspace.promoted",
                    actor: "user",
                    message: &format!(
                        "Promoted worktree/branch `{}` to Card #{}",
                        resolved_branch, card.number
                    ),
                    terminal_id: None,
                    data: json!({
                        "branch": resolved_branch,
                        "path": adopt_path,
                        "base_branch": resolved_base_branch,
                    }),
                },
                now_ms,
            )?;
            if let Some(ref wt_id) = managed_wt_id {
                db.conn
                    .execute("DELETE FROM managed_worktrees WHERE id=?1", params![wt_id])?;
            }
            let mut val = serde_json::to_value(card)?;
            if let Some(ref wt_id) = managed_wt_id {
                val["promoted_from_worktree_id"] = json!(wt_id);
            }
            Ok(val)
        })?;
        self.invalidate_contexts();
        Ok(card_val)
    }

    fn remove_managed_worktree(&self, p: Value) -> Result<Value> {
        let wt_id = strp(&p, "worktree_id")?;
        let force = p["force"].as_bool().unwrap_or(false);
        let (wt, snapshot) = {
            let wt: ManagedWorktree = self.store.lock().unwrap().db().get(wt_id)?;
            let snap = self.terminal_snapshot()?;
            (wt, snap)
        };

        // Ensure no live terminal PTY is currently inside this worktree
        let ops = self.ops();
        for ctx in &snapshot.terminal_contexts {
            if let Some(cwd) = &ctx.cwd
                && ops.c_contains(&wt.path, cwd)
            {
                let live = snapshot.terminals.iter().any(|t| {
                    t.id == ctx.terminal_id
                        && t.runtime.as_ref().is_some_and(|r| r.state != "finished")
                });
                ensure!(
                    !live,
                    "Close live Terminal tabs running inside `{}` before deleting this worktree",
                    wt.branch
                );
            }
        }

        {
            let _permit = self.check();
            ops.remove_worktree(
                &self.home,
                Path::new(&wt.directory),
                Path::new(&wt.path),
                force,
            )?;
        }
        self.evict_live_sessions_under_dir(Path::new(&wt.path));

        let mut cleared_threads = 0usize;
        let res = self.mutate("worktree.remove", &p, |db| {
            db.conn
                .execute("DELETE FROM managed_worktrees WHERE id=?1", params![wt.id])?;
            cleared_threads = db.clear_selected_worktree_path(&wt.path)?;
            Ok(json!({"removed": true, "worktree_id": wt.id}))
        })?;
        self.git_changed();
        if cleared_threads > 0 {
            self.emit("chat", None);
        }
        Ok(res)
    }

    fn parse_duration_ms(raw: &str) -> Result<u64> {
        let s = raw.trim().to_ascii_lowercase();
        ensure!(!s.is_empty(), "Empty duration");
        if let Some(num) = s.strip_suffix('d') {
            let days: u64 = num.trim().parse().context("Invalid days duration")?;
            return Ok(days.saturating_mul(24 * 60 * 60 * 1_000));
        }
        if let Some(num) = s.strip_suffix('h') {
            let hours: u64 = num.trim().parse().context("Invalid hours duration")?;
            return Ok(hours.saturating_mul(60 * 60 * 1_000));
        }
        if let Some(num) = s.strip_suffix('m') {
            let mins: u64 = num.trim().parse().context("Invalid minutes duration")?;
            return Ok(mins.saturating_mul(60 * 1_000));
        }
        if let Some(num) = s.strip_suffix('s') {
            let secs: u64 = num.trim().parse().context("Invalid seconds duration")?;
            return Ok(secs.saturating_mul(1_000));
        }
        let secs: u64 = s
            .parse()
            .context("Invalid duration; use e.g. 7d, 24h, 30m")?;
        Ok(secs.saturating_mul(1_000))
    }

    fn gc_worktrees(&self, p: Value) -> Result<Value> {
        let dry_run = p["dry_run"].as_bool().unwrap_or(false);
        let merged_before_ms = if let Some(ms) = p["merged_before_ms"].as_u64() {
            ms
        } else if let Some(raw) = p["merged_before"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Self::parse_duration_ms(raw)?
        } else {
            7 * 24 * 60 * 60 * 1_000
        };

        let snapshot = self.snapshot()?;
        let filter_pid = if let Some(raw) = p["project_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let store = self.store.lock().unwrap();
            Some(super::resolve_project_id(store.db(), raw)?)
        } else {
            None
        };

        let now_ms = self.now_ms();
        let cutoff = now_ms.saturating_sub(merged_before_ms);
        let mut removed = Vec::<Value>::new();
        let mut dirty = Vec::<Value>::new();
        let mut skipped = Vec::<Value>::new();
        let mut cleared_card_ids = Vec::<String>::new();
        let mut removed_wt_ids = Vec::<String>::new();
        let mut changed = false;

        let has_live_terminal = |path: &str, ops: &canban_workspaces::Ops| -> bool {
            snapshot.terminal_contexts.iter().any(|ctx| {
                ctx.cwd
                    .as_deref()
                    .is_some_and(|cwd| ops.c_contains(path, cwd))
                    && snapshot.terminals.iter().any(|t| {
                        t.id == ctx.terminal_id
                            && t.runtime.as_ref().is_some_and(|r| r.state != "finished")
                    })
            })
        };

        for card in &snapshot.cards {
            if filter_pid
                .as_deref()
                .is_some_and(|pid| card.project_id != pid)
            {
                continue;
            }
            let Some(wt_path) = card.worktree.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            if !card.resolved() {
                continue;
            }
            let resolved_at = card
                .resolved_at()
                .or(card.archived_at)
                .unwrap_or(card.created_at);
            if resolved_at > cutoff {
                skipped.push(json!({
                    "kind": "card",
                    "card_id": card.id,
                    "card_number": card.number,
                    "project_id": card.project_id,
                    "path": wt_path,
                    "reason": "merged_within_retention",
                }));
                continue;
            }
            let Some(project) = snapshot.projects.iter().find(|pr| pr.id == card.project_id) else {
                continue;
            };
            let source_dir = card
                .workspace
                .as_ref()
                .map(|w| w.directory.as_str())
                .unwrap_or(project.directory.as_str());
            let ops = self.ops();
            if has_live_terminal(wt_path, &ops) {
                dirty.push(json!({
                    "kind": "card",
                    "card_id": card.id,
                    "card_number": card.number,
                    "project_id": card.project_id,
                    "project_name": project.name,
                    "branch": card.branch,
                    "path": wt_path,
                    "reason": "live_terminal_open",
                }));
                continue;
            }
            let (state, is_dirty, branch) = ops.worktree_status(Path::new(wt_path))?;
            if state == "missing" {
                if !dry_run {
                    cleared_card_ids.push(card.id.clone());
                }
                removed.push(json!({
                    "kind": "card",
                    "card_id": card.id,
                    "card_number": card.number,
                    "project_id": card.project_id,
                    "project_name": project.name,
                    "branch": branch.or_else(|| card.branch.clone()),
                    "path": wt_path,
                    "dry_run": dry_run,
                    "missing": true,
                }));
                continue;
            }
            if is_dirty {
                dirty.push(json!({
                    "kind": "card",
                    "card_id": card.id,
                    "card_number": card.number,
                    "project_id": card.project_id,
                    "project_name": project.name,
                    "branch": branch.or_else(|| card.branch.clone()),
                    "path": wt_path,
                    "reason": "uncommitted_changes",
                }));
                continue;
            }
            if !dry_run {
                if let Err(err) = ops.remove_worktree(
                    &self.home,
                    Path::new(source_dir),
                    Path::new(wt_path),
                    false,
                ) {
                    dirty.push(json!({
                        "kind": "card",
                        "card_id": card.id,
                        "card_number": card.number,
                        "project_id": card.project_id,
                        "project_name": project.name,
                        "branch": branch.or_else(|| card.branch.clone()),
                        "path": wt_path,
                        "reason": format!("{err:#}"),
                    }));
                    continue;
                }
                self.evict_live_sessions_for_card(&card.id);
                self.evict_live_sessions_under_dir(Path::new(wt_path));
                cleared_card_ids.push(card.id.clone());
                changed = true;
            }
            removed.push(json!({
                "kind": "card",
                "card_id": card.id,
                "card_number": card.number,
                "project_id": card.project_id,
                "project_name": project.name,
                "branch": branch.or_else(|| card.branch.clone()),
                "path": wt_path,
                "dry_run": dry_run,
            }));
        }

        for wt in &snapshot.worktrees {
            if filter_pid
                .as_deref()
                .is_some_and(|pid| wt.project_id != pid)
            {
                continue;
            }
            if wt.created_at > cutoff {
                continue;
            }
            let ops = self.ops();
            let (state, is_dirty, branch) = ops.worktree_status(Path::new(&wt.path))?;
            if state == "missing" {
                if !dry_run {
                    removed_wt_ids.push(wt.id.clone());
                }
                removed.push(json!({
                    "kind": "managed_worktree",
                    "worktree_id": wt.id,
                    "project_id": wt.project_id,
                    "branch": branch.unwrap_or_else(|| wt.branch.clone()),
                    "path": wt.path,
                    "dry_run": dry_run,
                    "missing": true,
                }));
                continue;
            }
            // Only collect standalone managed worktrees whose HEAD is already merged into base_branch.
            let merged_into_base =
                ops.branch_merged(Path::new(&wt.directory), &wt.branch, &wt.base_branch);
            if !merged_into_base {
                continue;
            }
            if has_live_terminal(&wt.path, &ops) {
                dirty.push(json!({
                    "kind": "managed_worktree",
                    "worktree_id": wt.id,
                    "project_id": wt.project_id,
                    "branch": wt.branch,
                    "path": wt.path,
                    "reason": "live_terminal_open",
                }));
                continue;
            }
            if is_dirty {
                dirty.push(json!({
                    "kind": "managed_worktree",
                    "worktree_id": wt.id,
                    "project_id": wt.project_id,
                    "branch": wt.branch,
                    "path": wt.path,
                    "reason": "uncommitted_changes",
                }));
                continue;
            }
            if !dry_run {
                if let Err(err) = ops.remove_worktree(
                    &self.home,
                    Path::new(&wt.directory),
                    Path::new(&wt.path),
                    false,
                ) {
                    dirty.push(json!({
                        "kind": "managed_worktree",
                        "worktree_id": wt.id,
                        "project_id": wt.project_id,
                        "branch": wt.branch,
                        "path": wt.path,
                        "reason": format!("{err:#}"),
                    }));
                    continue;
                }
                self.evict_live_sessions_under_dir(Path::new(&wt.path));
                removed_wt_ids.push(wt.id.clone());
                changed = true;
            }
            removed.push(json!({
                "kind": "managed_worktree",
                "worktree_id": wt.id,
                "project_id": wt.project_id,
                "branch": wt.branch,
                "path": wt.path,
                "dry_run": dry_run,
            }));
        }

        if !dry_run && (!cleared_card_ids.is_empty() || !removed_wt_ids.is_empty()) {
            let mut cleared_threads = 0usize;
            self.store.lock().unwrap().write(|db| {
                for cid in &cleared_card_ids {
                    if let Ok(mut card) = db.get::<Card>(cid) {
                        if let Some(ref wt_path) = card.worktree {
                            cleared_threads += db.clear_selected_worktree_path(wt_path)?;
                        }
                        card.worktree = None;
                        db.save(&card)?;
                    }
                }
                for wid in &removed_wt_ids {
                    if let Ok(wt) = db.get::<ManagedWorktree>(wid) {
                        cleared_threads += db.clear_selected_worktree_path(&wt.path)?;
                    }
                    db.conn
                        .execute("DELETE FROM managed_worktrees WHERE id=?1", params![wid])?;
                }
                Ok(())
            })?;
            if changed {
                self.git_changed();
            }
            if cleared_threads > 0 {
                self.emit("chat", None);
            }
            self.emit("application", None);
        }

        Ok(json!({
            "dry_run": dry_run,
            "merged_before_ms": merged_before_ms,
            "removed": removed,
            "dirty": dirty,
            "skipped": skipped,
        }))
    }
}
