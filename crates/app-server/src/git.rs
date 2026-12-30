//! Git client RPC surface for the Git workbench (checkout switching, branch commit logs,
//! single-commit diff inspection, file-level stage/unstage/discard, commit/amend, fetch/pull/push).
use super::*;

type IdempotentKey = (String, String);

struct GitMutationSpec<'a> {
    method: &'static str,
    user_action_error: &'static str,
    lock: Option<(&'static str, Option<&'a str>)>,
    request_deliveries: bool,
    notify_on_error: bool,
    verify_terminal_root: bool,
}

pub(super) struct CheckoutResolution {
    pub project: Option<Project>,
    pub cwd: String,
    pub is_project_root: bool,
    pub card_id: Option<String>,
}

impl AppServer {
    pub(super) fn git_call(&self, method: &str, p: Value) -> Result<Value> {
        match method {
            "git.open" => {
                let root = self.resolve_git_repository(&p, true)?;
                Ok(json!({"cwd": root}))
            }
            "git.refs" => self.git_refs_rpc(p),
            "git.compare" => self.git_compare(p),
            "git.file_lines" => self.git_file_lines_rpc(p),
            "git.log" => self.git_log_rpc(p),
            "git.commit_detail" => self.git_commit_detail_rpc(p),
            "git.stage" => self.git_stage_rpc(p),
            "git.unstage" => self.git_unstage_rpc(p),
            "git.discard" => self.git_discard_rpc(p),
            "git.commit" => self.git_commit_rpc(p),
            "git.fetch" => self.git_fetch_rpc(p),
            "git.pull" => self.git_pull_rpc(p),
            "git.push" => self.git_push_rpc(p),
            "git.sync" => self.git_sync_rpc(p),
            _ => bail!("Unknown Git operation: {method}"),
        }
    }

    fn resolve_git_repository(&self, p: &Value, allow_subdirectory: bool) -> Result<String> {
        let path = strp(p, "repository_path")?;
        ensure!(
            p["execution"].is_null()
                && p["project_id"].is_null()
                && p["card_id"].is_null()
                && p["card"].is_null()
                && p["cwd"].is_null(),
            "Opening a Git repository requires a direct request with one checkout target"
        );
        let _permit = self.check();
        let ops = self.ops();
        let expanded;
        let path = if path == "~" || path.starts_with("~/") {
            expanded = PathBuf::from(ops.host.home()?).join(path.get(2..).unwrap_or(""));
            expanded.as_path()
        } else {
            Path::new(path)
        };
        let root = ops.git_worktree_root(path)?;
        ensure!(
            allow_subdirectory || ops.host.canonical(path)? == root,
            "The Git worktree root changed; reopen the repository",
        );
        Ok(root
            .to_str()
            .context("Invalid Git worktree path")?
            .to_owned())
    }

    /// Resolve a standalone Git root or validate a checkout belonging to a Project.
    pub(super) fn resolve_git_checkout(&self, p: &Value) -> Result<CheckoutResolution> {
        if p["repository_path"].is_string() {
            return Ok(CheckoutResolution {
                project: None,
                cwd: self.resolve_git_repository(p, false)?,
                is_project_root: false,
                card_id: None,
            });
        }
        let (project, card_from_param, cards, managed) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let (proj, card_opt) = if p["card_id"].as_str().is_some_and(|s| !s.trim().is_empty())
                || super::parse_card_number(&p["card"]).is_some()
            {
                let c = super::resolve_card(db, p)?;
                let base_proj: Project = db.get(&c.project_id)?;
                let bound = self.bound_project(&base_proj, &c);
                (bound, Some(c))
            } else {
                let pid = super::resolve_project_id(db, strp(p, "project_id")?)?;
                let proj: Project = db.get(&pid)?;
                (proj, None)
            };
            let proj_id = proj.id.clone();
            let cards: Vec<Card> = db
                .list::<Card>()?
                .into_iter()
                .filter(|c| c.project_id == proj_id && c.removed_at.is_none())
                .collect();
            let managed: Vec<ManagedWorktree> = db
                .list::<ManagedWorktree>()?
                .into_iter()
                .filter(|w| w.project_id == proj_id)
                .collect();
            (proj, card_opt, cards, managed)
        };

        let ops = self.ops();
        let requested_cwd = p["cwd"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                card_from_param
                    .as_ref()
                    .and_then(|c| c.checkout())
                    .map(|co| co.path)
            });

        let (resolved_cwd, matched_card) = if let Some(req) = requested_cwd {
            let _permit = self.check();
            let Some(resolved) = ops.resolve_project_checkout(&project, &cards, &managed, req)?
            else {
                bail!(
                    "Directory '{req}' is outside registered checkouts for Project {}",
                    project.name
                );
            };
            (resolved.path, resolved.card_id)
        } else {
            (
                project.directory.clone(),
                card_from_param.as_ref().map(|c| c.id.clone()),
            )
        };

        let is_project_root = ops.paths_match(&resolved_cwd, &project.directory);
        let card_id = matched_card.or_else(|| card_from_param.map(|c| c.id));

        Ok(CheckoutResolution {
            project: Some(project),
            cwd: resolved_cwd,
            is_project_root,
            card_id,
        })
    }

    fn lock_git_checkout(
        &self,
        ctx: &CheckoutResolution,
        action: &str,
        branch: Option<&str>,
    ) -> Result<Option<delivery_gates::GateGuard>> {
        match &ctx.project {
            Some(project) if ctx.is_project_root => {
                let holder = self.checkout_holder_label(action, project, branch);
                self.try_lock_checkout(project, holder)
                    .map(Some)
                    .map_err(anyhow::Error::msg)
            }
            None => self
                .gates
                .checkout
                .gate(PathBuf::from(&ctx.cwd))
                .try_lock(action)
                .map(Some)
                .map_err(|holder| {
                    anyhow::anyhow!(delivery_gates::format_checkout_busy_message(
                        holder.as_deref()
                    ))
                }),
            Some(_) => Ok(None),
        }
    }

    fn check_idempotent_operation(
        &self,
        method: &str,
        p: &Value,
    ) -> Result<(Option<IdempotentKey>, Option<Value>)> {
        let Some(key) = p["request_key"].as_str().filter(|s| !s.is_empty()) else {
            return Ok((None, None));
        };
        let fingerprint = canban_context::digest(&serde_json::to_vec(&json!([method, p]))?);
        let existing = self
            .store
            .lock()
            .unwrap()
            .db()
            .conn
            .query_row(
                "SELECT fingerprint,result FROM operations WHERE id=?1",
                [key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((old_fp, res_str)) = existing {
            ensure!(
                old_fp == fingerprint,
                "request_key_conflict: same key, different payload"
            );
            return Ok((None, Some(serde_json::from_str(&res_str)?)));
        }
        Ok((Some((key.to_owned(), fingerprint)), None))
    }

    fn save_idempotent_operation(&self, op: Option<IdempotentKey>, result: &Value) -> Result<()> {
        if let Some((key, fingerprint)) = op {
            let encoded = serde_json::to_string(result)?;
            self.store.lock().unwrap().write(|db| {
                db.conn.execute(
                    "INSERT OR REPLACE INTO operations(id,fingerprint,result) VALUES(?1,?2,?3)",
                    params![key, fingerprint, encoded],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn git_refs_rpc(&self, p: Value) -> Result<Value> {
        let ctx = self.resolve_git_checkout(&p)?;
        let overlay = if let Some(project) = ctx.project.as_ref() {
            let store = self.store.lock().unwrap();
            let db = store.db();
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
            Some((cards, managed))
        } else {
            None
        };
        let _permit = self.check();
        let ops = self.ops();
        let (sync_remote, github_default) = match ctx.project.as_ref() {
            Some(project) => (
                Some(self.resolve_sync_remote(&ops, project)),
                self.cached_github_default_branch(project),
            ),
            None => (
                ops.resolve_remote_name(None, Path::new(&ctx.cwd), None)
                    .ok(),
                None,
            ),
        };
        let mut resp = ops.git_refs_at(
            &ctx.cwd,
            ctx.project.as_ref(),
            sync_remote.as_deref(),
            github_default.as_deref(),
        )?;
        let checkouts = match (ctx.project.as_ref(), overlay.as_ref()) {
            (Some(project), Some((cards, managed))) => {
                ops.list_project_checkouts(project, cards, managed)
            }
            _ => ops.list_standalone_checkouts(&ctx.cwd, resp["current_branch"].as_str()),
        };
        // Match on this host's canonical checkout path, never on a branch name.
        // Multiple active Cards sharing a directory are deliberately unassigned.
        let related_card_id = checkouts
            .iter()
            .find(|co| ops.paths_match(&co.path, &ctx.cwd))
            .and_then(|co| co.card_id.clone());
        resp["related_card_id"] = match related_card_id {
            Some(id) => json!(id),
            None => Value::Null,
        };
        resp["checkouts"] = serde_json::to_value(checkouts)?;
        Ok(resp)
    }

    fn git_log_rpc(&self, p: Value) -> Result<Value> {
        let ctx = self.resolve_git_checkout(&p)?;
        let _permit = self.check();
        let rev = p["rev"].as_str();
        let skip = p["skip"].as_u64().unwrap_or(0) as usize;
        let limit = p["limit"].as_u64().unwrap_or(40) as usize;
        let query = p["query"].as_str();
        self.ops()
            .git_log(Path::new(&ctx.cwd), rev, skip, limit, query)
    }

    fn git_commit_detail_rpc(&self, p: Value) -> Result<Value> {
        let ctx = self.resolve_git_checkout(&p)?;
        let _permit = self.check();
        let sha = strp(&p, "sha")?;
        let parent_index = p["parent_index"].as_u64().unwrap_or(0) as usize;
        self.ops()
            .git_commit_detail(Path::new(&ctx.cwd), sha, parent_index)
    }

    fn git_file_lines_rpc(&self, p: Value) -> Result<Value> {
        let ctx = self.resolve_git_checkout(&p)?;
        let _permit = self.check();
        let path = strp(&p, "path")?;
        let source = p["source"].as_str().unwrap_or("workdir");
        let rev = p["rev"].as_str();
        let start_line = p["start_line"].as_u64().map(|n| n as usize);
        let end_line = p["end_line"].as_u64().map(|n| n as usize);
        self.ops()
            .git_file_lines(canban_workspaces::compare::FileLinesRequest {
                dir: Path::new(&ctx.cwd),
                path,
                source,
                rev,
                start_line,
                end_line,
            })
    }

    fn run_git_mutation_rpc(
        &self,
        spec: GitMutationSpec<'_>,
        p: &Value,
        op: impl FnOnce(&CheckoutResolution, &canban_workspaces::Ops) -> Result<Value>,
    ) -> Result<Value> {
        ensure!(p["execution"].is_null(), "{}", spec.user_action_error);
        let (idem, cached) = self.check_idempotent_operation(spec.method, p)?;
        if let Some(res) = cached {
            return Ok(res);
        }
        let ctx = self.resolve_git_checkout(p)?;
        if spec.verify_terminal_root
            && ctx.project.is_none()
            && let Some(terminal_id) = p["terminal_id"].as_str()
        {
            let context = self.terminal_context(json!({"terminal_id": terminal_id}))?;
            ensure!(
                context["git"]["root"].as_str() == Some(ctx.cwd.as_str()),
                "The terminal's Git checkout changed. Retry from the current terminal."
            );
        }
        let _gate = match spec.lock {
            Some((action, branch)) => self.lock_git_checkout(&ctx, action, branch)?,
            None => None,
        };
        let res = {
            let _permit = self.check();
            let ops = self.ops();
            op(&ctx, &ops)
        };
        let res = match res {
            Ok(res) => res,
            Err(err) => {
                if spec.notify_on_error {
                    // Even if pull/push failed (e.g. diverged branches), fetch may have updated
                    // remote tracking refs so Terminals ahead/behind counts should refresh immediately.
                    self.git_changed();
                    drop(_gate);
                    self.emit("review", ctx.card_id);
                }
                return Err(err);
            }
        };
        self.save_idempotent_operation(idem, &res)?;
        self.git_changed();
        drop(_gate);
        if spec.request_deliveries {
            self.request_deliveries();
        }
        self.emit("review", ctx.card_id);
        Ok(res)
    }

    fn git_stage_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.stage",
                user_action_error: "Staging files in Git requires a direct user action",
                lock: None,
                request_deliveries: false,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                let paths = strings(&p, "paths");
                let all = p["all"].as_bool().unwrap_or(false);
                ops.git_stage(Path::new(&ctx.cwd), &paths, all)
            },
        )
    }

    fn git_unstage_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.unstage",
                user_action_error: "Unstaging files in Git requires a direct user action",
                lock: None,
                request_deliveries: false,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                let paths = strings(&p, "paths");
                let all = p["all"].as_bool().unwrap_or(false);
                ops.git_unstage(Path::new(&ctx.cwd), &paths, all)
            },
        )
    }

    fn git_discard_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.discard",
                user_action_error: "Discarding working tree changes requires a direct user action",
                lock: None,
                request_deliveries: true,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                let paths = strings(&p, "paths");
                ops.git_discard(Path::new(&ctx.cwd), &paths)
            },
        )
    }

    fn git_commit_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.commit",
                user_action_error: "Committing from Git requires a direct user action",
                lock: Some(("Git commit", None)),
                request_deliveries: true,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                let message = strp(&p, "message")?;
                let amend = p["amend"].as_bool().unwrap_or(false);
                let stage_all = p["stage_all"].as_bool().unwrap_or(false);
                let and_push = p["push"].as_bool().unwrap_or(false);
                let mut res = ops.git_commit(Path::new(&ctx.cwd), message, amend, stage_all)?;
                if and_push {
                    match ops.git_push(
                        ctx.project.as_ref(),
                        Path::new(&ctx.cwd),
                        p["remote"].as_str(),
                        p["set_upstream"].as_bool().unwrap_or(false),
                    ) {
                        Ok(push_res) => {
                            res["pushed"] = json!(true);
                            res["push"] = push_res;
                        }
                        Err(e) => {
                            res["pushed"] = json!(false);
                            res["push_error"] = json!(format!("{e:#}"));
                        }
                    }
                }
                if res.get("pushed").is_none() {
                    res["pushed"] = json!(false);
                }
                Ok(res)
            },
        )
    }

    fn git_fetch_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.fetch",
                user_action_error: "Git fetch requires a direct user action",
                lock: None,
                request_deliveries: true,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                let prune = p["prune"].as_bool().unwrap_or(true);
                ops.git_fetch(
                    ctx.project.as_ref(),
                    Path::new(&ctx.cwd),
                    p["remote"].as_str(),
                    prune,
                )
            },
        )
    }

    fn git_pull_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.pull",
                user_action_error: "Git pull requires a direct user action",
                lock: Some(("Git pull", p["branch"].as_str())),
                request_deliveries: true,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                ops.git_pull(
                    ctx.project.as_ref(),
                    Path::new(&ctx.cwd),
                    p["remote"].as_str(),
                    p["branch"].as_str(),
                )
            },
        )
    }

    fn git_push_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.push",
                user_action_error: "Git push requires a direct user action",
                lock: None,
                request_deliveries: false,
                notify_on_error: false,
                verify_terminal_root: false,
            },
            &p,
            |ctx, ops| {
                let set_upstream = p["set_upstream"].as_bool().unwrap_or(false);
                ops.git_push(
                    ctx.project.as_ref(),
                    Path::new(&ctx.cwd),
                    p["remote"].as_str(),
                    set_upstream,
                )
            },
        )
    }

    fn git_sync_rpc(&self, p: Value) -> Result<Value> {
        self.run_git_mutation_rpc(
            GitMutationSpec {
                method: "git.sync",
                user_action_error: "Git sync requires a direct user action",
                lock: Some(("Git sync", None)),
                request_deliveries: true,
                notify_on_error: true,
                verify_terminal_root: true,
            },
            &p,
            |ctx, ops| {
                let dir = Path::new(&ctx.cwd);
                if let Some(expected) = p["expected_branch"].as_str() {
                    ensure!(
                        ops.current_branch(&ctx.cwd).as_deref() == Some(expected),
                        "The Git branch changed before sync. Retry from the current terminal."
                    );
                }
                ops.git_sync(ctx.project.as_ref(), dir, p["remote"].as_str())
            },
        )
    }
}
