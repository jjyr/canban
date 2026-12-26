use super::*;
fn setup() -> (tempfile::TempDir, Arc<AppServer>, Project, Card) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let app = AppServer::open(home, PathBuf::from("/bin/echo")).unwrap();
    let p: Project = serde_json::from_value(
        app.call(
            "project.create",
            json!({"name":"Example","directory":dir.path().join("source")}),
        )
        .unwrap(),
    )
    .unwrap();
    let c: Card = serde_json::from_value(
        app.call(
            "card.create",
            json!({"view":"full","project_id":p.id,"title":"Implement change","body":"Task context"}),
        )
        .unwrap(),
    )
    .unwrap();
    (dir, app, p, c)
}
fn admit(app: &AppServer, queued: &TerminalEntry) -> TerminalEntry {
    app.store
        .lock()
        .unwrap()
        .write(|db| {
            let mut entry: TerminalEntry = db.get(&queued.id)?;
            let run = entry.agent.as_mut().unwrap();
            if run.pending.is_some() {
                run.promote_pending();
                run.number += 1;
            }
            if run.number == 0 {
                run.number = 1;
            }
            run.state = "running".into();
            run.core_id = Some("core-test".into());
            run.terminal = Some("t1".into());
            run.cwd = "/tmp".into();
            db.save(&entry)?;
            Ok(entry)
        })
        .unwrap()
}
#[test]
fn resource_cannot_escape_card_directory() {
    let (_d, app, _p, c) = setup();
    assert!(
        app.call(
            "resource.read",
            json!({"card_id":c.id,"path":"projects/../../config/agents.json"})
        )
        .is_err()
    );
}
#[test]
fn ipc_preserves_large_context_and_report_frames() {
    let (_dir, app, project, initial_card) = setup();
    let body = "large context 中文\n".repeat(12000);
    let profile = app.config().runtimes[0].clone();
    let run = canban_scheduler::AgentRunSpec::new(
        &project.id,
        &initial_card.id,
        "backlog",
        "comment:test",
        profile.clone(),
        "Report only",
    )
    .build();
    let cid = Conversation::key(&initial_card.id, &profile.id);
    let queued = TerminalEntry {
        id: cid.clone(),
        conversation_id: Some(cid),
        number: 1,
        name: None,
        origin_card_id: Some(initial_card.id.clone()),
        agent_engine: None,
        runtime: None,
        created_at: run.updated_at,
        agent: Some(run),
    };
    app.store
        .lock()
        .unwrap()
        .write(|db| db.save(&queued))
        .unwrap();
    let mut admitted = admit(&app, &queued);
    if let Some(a) = admitted.agent.as_mut() {
        a.terminal = None;
        a.core_id = None;
    }
    app.store
        .lock()
        .unwrap()
        .write(|db| db.save(&admitted))
        .unwrap();
    let running = app.start().unwrap();
    let card = rpc(
        &app.endpoint(),
        "card.create",
        json!({"view":"full","project_id":project.id,"title":"Large body","body":body}),
    )
    .unwrap();
    assert_eq!(card["body"].as_str().unwrap(), body);
    let snapshot = rpc(&app.endpoint(), "app.snapshot", json!({})).unwrap();
    assert!(
        snapshot["cards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["body"].as_str() == Some(&body))
    );
    let accepted=rpc(&app.endpoint(),"execution.report",json!({"request_key":"large-report","project_id":project.id,"card":initial_card.number,"state":"completed","body":body})).unwrap();
    assert_eq!(accepted["accepted"], true);
    let reports = app.snapshot().unwrap().reports;
    assert_eq!(
        std::fs::read_to_string(app.home.join(reports[0].path.as_ref().unwrap())).unwrap(),
        body
    );
    drop(running);
}

#[test]
fn upgrading_existing_notes_retains_current_revision_without_inventing_history() {
    let (d, app, project, _) = setup();
    let n: Note = serde_json::from_value(
        app.call(
            "note.save",
            json!({"project_id":project.id,"title":"Existing","body":"Keep me"}),
        )
        .unwrap(),
    )
    .unwrap();
    let db = rusqlite::Connection::open(d.path().join("home/canban.sqlite")).unwrap();
    db.execute_batch("DROP TABLE note_events; DROP TABLE note_revisions; DROP TABLE terminals; DROP TABLE card_reads; DROP TABLE github_issues; DROP INDEX github_card_source; DROP TABLE editor_drafts; PRAGMA user_version=2;")
        .unwrap();
    drop(db);
    drop(app);
    let store = Store::open(&d.path().join("home")).unwrap();
    let saved: Note = store.db().get(&n.id).unwrap();
    assert_eq!(saved.body, "Keep me");
    let rev: NoteRevision = store.db().get(&format!("{}:1", n.id)).unwrap();
    assert_eq!(rev.body, saved.body);
    assert!(store.db().list::<NoteEvent>().unwrap().is_empty());
}

#[test]
fn removed_routing_fields_are_rejected_without_mutating_cards() {
    let (_dir, app, project, card) = setup();
    for tags in [json!([]), json!(["claude"])] {
        let error = app
            .call(
                "card.create",
                json!({"view":"full","project_id":project.id,"title":"Old client","tags":tags}),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Routing tags are no longer supported")
        );
        let error = app
            .call(
                "card.update",
                json!({"view":"full","card_id":card.id,"revision":1,"title":"Changed","tags":tags}),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Routing tags are no longer supported")
        );
    }
    let snapshot = app.snapshot().unwrap();
    assert_eq!(snapshot.cards.len(), 1);
    assert_eq!(snapshot.cards[0], card);
    assert!(snapshot.terminals.is_empty());
}

#[path = "tests/terminals.rs"]
mod terminal_cases;

mod project_bundle_cases;
mod projects_cases;

#[test]
fn reminder_upgrade_baselines_existing_history_without_changing_cards() {
    let (_dir, app, _, card) = setup();
    app.store
        .lock()
        .unwrap()
        .write(|db| {
            db.append(canban_timeline::event(
                &card.project_id,
                &card.id,
                "comment.replied",
                "agent:developer",
                "Historical reply",
                json!({}),
            ))?;
            Ok(())
        })
        .unwrap();
    let before = app.snapshot().unwrap();
    let before_events = app.events().unwrap();
    let home = app.home.clone();
    drop(app);
    let conn = rusqlite::Connection::open(home.join("canban.sqlite")).unwrap();
    conn.execute_batch("DROP TABLE card_reads; DROP TABLE editor_drafts; PRAGMA user_version=7;")
        .unwrap();
    drop(conn);
    let upgraded = AppServer::open(home, PathBuf::from("/bin/echo")).unwrap();
    let after = upgraded.snapshot().unwrap();
    assert_eq!(before.cards, after.cards);
    assert_eq!(before_events, upgraded.events().unwrap());
    assert!(canban_notifications::reminders(&after).is_empty());
    assert!(canban_notifications::read_sequence(&after, &card.id) > 0);
}

#[test]
fn agent_callbacks_cannot_install_desktop_updates() {
    let (_dir, app, _, _) = setup();
    let error = app
        .call(
            "update.install",
            json!({"execution":{"agent":true,"profile_id":"codex"}}),
        )
        .unwrap_err();
    assert!(error.to_string().contains("explicit user action"));
    assert!(!app.home.join("updates/install.json").exists());
}

mod github;

mod workflows;

mod multi_host;

#[test]
fn herdr_check_and_install_support_isolated_missing_failure_and_ready_progression() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let app = AppServer::open(home.clone(), PathBuf::from("/bin/echo")).unwrap();
    let _running = app.start().unwrap();

    let check = app.call("herdr.check", json!({})).unwrap();
    assert_eq!(check["installed"], true);
    assert_eq!(check["ready"], true);
    assert_eq!(check["builtin"], true);
    assert_eq!(check["version"], "builtin-pty");

    let status = app.call("herdr.status", json!({})).unwrap();
    assert_eq!(status["installed"], true);
    assert_eq!(status["ready"], true);
    assert_eq!(status["builtin"], true);
    assert_eq!(status["version"], "builtin-pty");
    assert!(!status["core"]["id"].as_str().unwrap_or("").is_empty());

    let install = app.call("herdr.install", json!({"wait": true})).unwrap();
    assert_eq!(install["installed"], true);
    assert_eq!(install["ready"], true);
    assert_eq!(install["builtin"], true);
    assert_eq!(install["install"]["phase"], "succeeded");
}

#[test]
fn short_ids_card_number_paths_and_legacy_alias_resolution() {
    let (_d, app, p, c) = setup();
    assert_eq!(p.id.len(), 8);
    assert!(p.id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(c.id.len(), 8);
    assert!(c.id.bytes().all(|b| b.is_ascii_hexdigit()));

    // Seed an active execution for this card, add a comment to create a Question, then report.
    let profile = app.config().runtimes[0].clone();
    let run = canban_scheduler::AgentRunSpec::new(
        &p.id,
        &c.id,
        "develop",
        "stage:develop",
        profile.clone(),
        "Implement change",
    )
    .number(c.number as u32)
    .build();
    let cid = Conversation::key(&c.id, &profile.id);
    let queued = TerminalEntry {
        id: cid.clone(),
        conversation_id: Some(cid),
        number: 1,
        name: None,
        origin_card_id: Some(c.id.clone()),
        agent_engine: None,
        runtime: None,
        created_at: run.updated_at,
        agent: Some(run),
    };
    app.store
        .lock()
        .unwrap()
        .write(|db| db.save(&queued))
        .unwrap();
    let _running = admit(&app, &queued);
    app.call(
        "comment.add",
        json!({"view":"full","card_id":c.id,"body":format!("@{} quick question", profile.id)}),
    )
    .unwrap();
    app.call(
        "execution.report",
        json!({"project_id":&p.id[..4],"card":c.number,"state":"completed","message":"done","body":"Full report","request_key":"rep-short"}),
    )
    .unwrap();
    let snap = app.snapshot().unwrap();
    let rep = &snap.reports[0];
    assert_eq!(rep.id.len(), 8);
    assert_eq!(
        rep.path.as_deref(),
        Some(
            format!(
                "projects/{}/cards/{}/agents/{}/reports/{}.md",
                p.id, c.number, profile.id, rep.id
            )
            .as_str()
        )
    );

    // Prefix + name + legacy id_migrations lookup.
    // Under Option 1, comment.add no longer creates Question rows; seed a legacy row directly.
    let old_pid = format!("{}000000000000000000000000", p.id);
    let old_cid = format!("{}111111111111111111111111", c.id);
    let old_qid = "22223333444455556666777788889999";
    let real_qid = format!("legacy-q:{}", c.id);
    app.store.lock().unwrap().write(|db| {
        db.save(&Question {
            id: real_qid.clone(),
            project_id: p.id.clone(),
            card_id: c.id.clone(),
            profile_id: profile.id.clone(),
            comment_id: "legacy-comment".into(),
            body: "quick question".into(),
            terminal_id: None,
            state: "pending".into(),
            error: None,
            reply_path: None,
            created_at: app.now_ms(),
        })?;
        db.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS id_migrations(kind TEXT NOT NULL, old_id TEXT NOT NULL, new_id TEXT NOT NULL, PRIMARY KEY(kind, old_id));",
        )?;
        db.conn.execute("INSERT OR REPLACE INTO id_migrations VALUES('project',?1,?2)", rusqlite::params![old_pid, p.id])?;
        db.conn.execute("INSERT OR REPLACE INTO id_migrations VALUES('card',?1,?2)", rusqlite::params![old_cid, c.id])?;
        db.conn.execute("INSERT OR REPLACE INTO id_migrations VALUES('question',?1,?2)", rusqlite::params![old_qid, real_qid])?;
        Ok(())
    }).unwrap();

    // Legacy 32-char project_id + prefix + project name resolve on card.get / card.list.
    let by_legacy = app
        .call(
            "card.get",
            json!({"view":"full","project_id":old_pid,"card":c.number}),
        )
        .unwrap();
    assert_eq!(by_legacy["id"], c.id);
    let by_name = app
        .call(
            "card.get",
            json!({"view":"full","project_id":"Example","card":c.number}),
        )
        .unwrap();
    assert_eq!(by_name["id"], c.id);
    let by_old_card = app
        .call("card.get", json!({"view":"full","card_id":old_cid}))
        .unwrap();
    assert_eq!(by_old_card["id"], c.id);
    let by_prefix = app
        .call("card.get", json!({"view":"full","card_id":&c.id[..4]}))
        .unwrap();
    assert_eq!(by_prefix["id"], c.id);
    let preview_err = app
        .call(
            "review.preview",
            json!({"project_id":&p.id,"card":c.number}),
        )
        .unwrap_err();
    assert!(preview_err.to_string().contains("no prepared worktree"));
}

#[cfg(unix)]
#[test]
fn git_related_card_requires_a_unique_canonical_worktree_match() {
    let (dir, app, p, mut card) = setup();
    let repo = Path::new(&p.directory);
    std::fs::create_dir_all(repo).unwrap();
    let git = |args: &[&str]| {
        assert!(
            canban_exec::raw_command("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-b", "main"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "initial",
    ]);
    let worktree = dir.path().join("card-worktree");
    git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        worktree.to_str().unwrap(),
    ]);
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&worktree, &alias).unwrap();
    card.worktree = Some(alias.to_string_lossy().into_owned());
    // Even an identical branch name must not associate the main checkout.
    card.branch = Some("main".into());
    app.store
        .lock()
        .unwrap()
        .write(|db| db.save(&card))
        .unwrap();
    let main = app.call("git.refs", json!({"project_id":p.id})).unwrap();
    assert!(main["related_card_id"].is_null());
    let refs = app
        .call("git.refs", json!({"project_id":p.id,"cwd":worktree}))
        .unwrap();
    assert_eq!(refs["related_card_id"], card.id);
    let mut second: Card = serde_json::from_value(
        app.call(
            "card.create",
            json!({"view":"full","project_id":p.id,"title":"Same path"}),
        )
        .unwrap(),
    )
    .unwrap();
    second.worktree = Some(worktree.to_string_lossy().into_owned());
    app.store
        .lock()
        .unwrap()
        .write(|db| db.save(&second))
        .unwrap();
    let refs = app
        .call("git.refs", json!({"project_id":p.id,"cwd":worktree}))
        .unwrap();
    assert!(refs["related_card_id"].is_null());
    assert_eq!(
        refs["checkouts"].as_array().unwrap().len(),
        2,
        "symlink aliases must be deduplicated"
    );
}

mod memory;

mod representations;

mod clock_and_livelock;

#[test]
fn pr_card_worktree_tracks_pr_branch_and_review_drafts_roundtrip_with_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("origin.git");
    let source = dir.path().join("source");
    let peer = dir.path().join("peer");
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let out = canban_exec::raw_command("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&remote, &["init", "--bare", "-b", "main"]);
    git(&source, &["init", "-b", "main"]);
    for (k, v) in [
        ("user.name", "Tester"),
        ("user.email", "tester@example.invalid"),
        ("core.hooksPath", "/dev/null"),
        ("commit.gpgsign", "false"),
    ] {
        git(&source, &["config", k, v]);
    }
    std::fs::write(source.join("README.md"), "base\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "root"]);
    git(
        &source,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&source, &["push", "-u", "origin", "main"]);

    git(
        dir.path(),
        &["clone", remote.to_str().unwrap(), peer.to_str().unwrap()],
    );
    for (k, v) in [
        ("user.name", "Peer"),
        ("user.email", "peer@example.invalid"),
        ("core.hooksPath", "/dev/null"),
        ("commit.gpgsign", "false"),
    ] {
        git(&peer, &["config", k, v]);
    }
    git(&peer, &["switch", "-c", "feat/pr-work"]);
    std::fs::write(peer.join("pr.rs"), "pub fn pr_code() {}\n").unwrap();
    git(&peer, &["add", "."]);
    git(&peer, &["commit", "-m", "feat: pr work"]);
    git(&peer, &["push", "origin", "feat/pr-work"]);

    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("credentials")).unwrap();
    std::fs::write(
        home.join("credentials/github.json"),
        serde_json::to_vec(&json!({
            "client_id": canban_github::auth::CLIENT_ID,
            "login": "fixture",
            "access_token": "fixture-not-a-real-token",
            "refresh_token": null,
            "expires_at": null
        }))
        .unwrap(),
    )
    .unwrap();
    let app = AppServer::open(home, PathBuf::from("/bin/echo")).unwrap();
    let p: Project = serde_json::from_value(
        app.call(
            "project.create",
            json!({"name":"PRProj","directory":source}),
        )
        .unwrap(),
    )
    .unwrap();
    let c: Card = serde_json::from_value(
        app.call(
            "card.create",
            json!({"view":"full","project_id":p.id,"title":"Review PR #256"}),
        )
        .unwrap(),
    )
    .unwrap();
    app.store
        .lock()
        .unwrap()
        .write(|db| {
            let mut card: Card = db.get(&c.id)?;
            card.content = CardContent::GitHubPr {
                source: GitHubIssueRef {
                    repository: "example/repo".into(),
                    repository_id: 1,
                    issue_id: 2560,
                    number: 256,
                    url: "https://github.com/example/repo/pull/256".into(),
                },
            };
            db.save(&card)
        })
        .unwrap();

    // Seed PR cache so `prepare_pr_card_source` sees same-repo `feat/pr-work` -> `main`.
    app.github_state.auth.cached_client().unwrap().seed(
        "/repos/example/repo/pulls/256",
        json!({
            "id": 2560,
            "number": 256,
            "state": "open",
            "title": "Review PR #256",
            "head": {
                "ref": "feat/pr-work",
                "sha": "deadbeef",
                "repo": {"full_name": "example/repo"}
            },
            "base": {
                "ref": "main",
                "repo": {"full_name": "example/repo"}
            },
            "user": {"id": 1, "login": "alice"},
            "updated_at": "2026-11-18T00:00:00Z"
        }),
    );

    // Verify fallback to host default runtime when running Ask Reviewer with no explicit target.
    let expected_default = app.default_acp_agent();
    let started = app
        .call(
            "review.ask",
            json!({"card_id": c.id, "focus": "Check lock ordering"}),
        )
        .unwrap();
    assert_eq!(started["state"], "running");
    assert_eq!(
        started["reviewer_id"],
        format!("runtime:{expected_default}")
    );
    assert_eq!(started["card_id"], c.id);
    let _ = app.call("review.ask.cancel", json!({"card_id": c.id}));

    let snap = app.snapshot().unwrap();
    let card_after = snap.cards.iter().find(|x| x.id == c.id).unwrap();
    let wt_path = PathBuf::from(card_after.worktree.as_deref().unwrap());
    assert!(wt_path.join("pr.rs").exists());
    let ws_info: WorkspaceInfo = serde_json::from_value(
        app.call("card.workspace", json!({"card_id": c.id}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ws_info.upstream.as_deref(), Some("origin/feat/pr-work"));
    assert_eq!(ws_info.target_branch.as_deref(), Some("main"));

    // Stage local diff review draft and verify Snapshot projection + draft.list isolation.
    let draft_res = app
        .call(
            "review.draft.set",
            json!({
                "card_id": c.id,
                "runtime_id": "codex",
                "summary": "Check edge case in pr_code.",
                "verdict": "request_changes",
                "comments": [
                    {"path": "pr.rs", "line": 1, "side": "RIGHT", "body": "Add docstring."}
                ]
            }),
        )
        .unwrap();
    assert_eq!(draft_res["saved"], true);
    assert_eq!(draft_res["comment_count"], 1);
    assert_eq!(draft_res["draft"]["card_id"], c.id);
    assert_eq!(draft_res["draft"]["compare_sha"], "deadbeef");
    assert!(
        app.call("draft.list", json!({}))
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    let snap = app.snapshot().unwrap();
    assert_eq!(snap.review_drafts.len(), 1);
    assert_eq!(
        snap.review_drafts[0].comments[0].author.as_deref(),
        Some("Codex")
    );

    // Clearing draft on PR publish removes it from Snapshot.
    app.clear_review_draft_for_pr("example/repo", 256, None)
        .unwrap();
    assert!(app.snapshot().unwrap().review_drafts.is_empty());
}

#[test]
fn agent_catalog_and_diagnostics_detect_custom_prefix_pi_via_hc_env_path() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, app, _project, _card) = setup();
    let custom_dir = _dir.path().join("custom-npm-prefix/bin");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let pi_bin = custom_dir.join("pi");
    std::fs::write(&pi_bin, "#!/bin/sh\necho pi\n").unwrap();
    std::fs::set_permissions(&pi_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Persist custom npm prefix in `hc_env["PATH"]` (simulating a user shell PATH not in GUI PATH).
    let cfg_path = app.home.join("config/agents.json");
    let mut cfg_val: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    cfg_val["hc_env"]["PATH"] = json!(format!("{}:/usr/bin:/bin", custom_dir.display()));
    canban_context::atomic(&cfg_path, &serde_json::to_vec_pretty(&cfg_val).unwrap()).unwrap();
    app.call("config.reload", json!({})).unwrap();

    let catalog = app.call("agent.catalog", json!({})).unwrap();
    let pi_entry = catalog["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "pi")
        .unwrap();
    assert_eq!(pi_entry["installed"], true);
    assert_eq!(pi_entry["path"], pi_bin.display().to_string());

    // Enable `pi` and verify diagnostics also resolves it cleanly.
    app.call(
        "config.agents.save",
        json!({"op": "toggle_agent", "id": "pi", "enabled": true}),
    )
    .unwrap();
    let diag = app.call("diagnostics.status", json!({})).unwrap();
    let prof_check = diag["toolchain"]["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "pi")
        .unwrap();
    assert_eq!(prof_check["available"], true);
    assert_eq!(prof_check["resolved_path"], pi_bin.display().to_string());
}

#[test]
fn resolve_pr_remote_matches_upstream_and_falls_back_to_github_urls() {
    use canban_workspaces::compare::PrRemoteSource;

    struct IsolatedGitConfigRunner(canban_exec::SystemRunner);
    impl canban_exec::CommandRunner for IsolatedGitConfigRunner {
        fn run(&self, spec: &canban_exec::CommandSpec) -> Result<canban_exec::ExecOutput> {
            let mut isolated = spec.clone();
            isolated
                .env_set
                .insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
            isolated
                .env_set
                .insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
            self.0.run(&isolated)
        }
        fn find_executable(&self, name: &str) -> Option<PathBuf> {
            self.0.find_executable(name)
        }
        fn shell_env(&self) -> canban_exec::ShellEnvSnapshot {
            self.0.shell_env()
        }
        fn hostname(&self) -> String {
            self.0.hostname()
        }
        fn is_system(&self) -> bool {
            self.0.is_system()
        }
    }

    let (_dir, app, project, _card) = setup();
    let repo_dir = PathBuf::from(&project.directory);
    let ops = canban_workspaces::Ops::local_with_runner(Arc::new(IsolatedGitConfigRunner(
        canban_exec::SystemRunner,
    )));
    let run_git = |args: &[&str]| {
        let out = canban_exec::raw_command("git")
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&repo_dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // 1. Fork + upstream layout: `origin` is personal fork, `upstream` is target repo.
    run_git(&["init", "-b", "main"]);
    run_git(&["remote", "add", "origin", "git@github.com:jjyr/fiber.git"]);
    run_git(&[
        "remote",
        "add",
        "upstream",
        "git@github.com:nervosnetwork/fiber.git",
    ]);
    assert_eq!(
        app.resolve_pr_remote(&ops, &project, "nervosnetwork/fiber"),
        Some(PrRemoteSource::Named("upstream".into()))
    );
    // Preferred remote still wins when it matches the PR repository.
    assert_eq!(
        app.resolve_pr_remote(&ops, &project, "jjyr/fiber"),
        Some(PrRemoteSource::Named("origin".into()))
    );

    // 2. Fork without upstream: falls back to direct GitHub URLs (SSH first to match origin).
    run_git(&["remote", "remove", "upstream"]);
    assert_eq!(
        app.resolve_pr_remote(&ops, &project, "nervosnetwork/fiber"),
        Some(PrRemoteSource::Urls(vec![
            "git@github.com:nervosnetwork/fiber.git".into(),
            "https://github.com/nervosnetwork/fiber.git".into(),
        ]))
    );

    // 3. HTTPS fork without upstream: prefers HTTPS URL first.
    run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/jjyr/fiber.git",
    ]);
    assert_eq!(
        app.resolve_pr_remote(&ops, &project, "nervosnetwork/fiber"),
        Some(PrRemoteSource::Urls(vec![
            "https://github.com/nervosnetwork/fiber.git".into(),
            "git@github.com:nervosnetwork/fiber.git".into(),
        ]))
    );

    // 4. Non-GitHub local/custom remote: returns None so `seed_pr_for_card` uses configured remote.
    run_git(&["remote", "set-url", "origin", "/tmp/local-bare.git"]);
    assert_eq!(
        app.resolve_pr_remote(&ops, &project, "nervosnetwork/fiber"),
        None
    );
}
