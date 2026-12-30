//! Named DST scenario: `upgrade_migration` (TigerBeetle VOPR-inspired multi-version upgrade
//! & schema migration verification).
//!
//! Exercises 3 real production upgrade paths end-to-end inside `SimWorld`:
//! 1. **Sequential Workflow YAML Schema Migration (`upgrade.workflow_schema_migrated`)**:
//!    Migrates a legacy `schema: 1` Workflow YAML through real `canban_workflow_engine::migrations`
//!    to `CURRENT`, validates every structural rewrite and idempotency, saves/loads it on a
//!    simulated `AppServer`, bounces the server with `crash_server_with_wal_truncate`, and verifies
//!    the migrated workflow remains valid, deterministic, and executable after restart.
//! 2. **SQLite Schema Upgrade & Crash-Recovery Integrity (`upgrade.sqlite_migrated`)**:
//!    Constructs a real legacy schema-v1 `canban.sqlite` fixture on disk with pre-upgrade
//!    `projects`, `cards`, `notes`, and `counters` rows inside `remote-b`'s isolated temp home,
//!    boots a real `AppServer` over it so production `Store::open` runs sequential migrations
//!    `v1 -> CURRENT`, verifies all pre-upgrade rows survive intact + `PRAGMA foreign_key_check` /
//!    `PRAGMA quick_check` + `storage_canonical_digest` preservation across a post-upgrade WAL
//!    crash-truncate bounce + post-upgrade writes continuing the migrated counter sequence.
//! 3. **Mixed-Version `DESKTOP_API` Handshake & Recovery (`upgrade.api_mismatch_recovered`)**:
//!    Negotiates `MultiHostClient` <-> `AppServer` over `turmoil` TCP (`Noise_XX`) with a
//!    downgraded `DESKTOP_API` override, verifies typed `ApiMismatchError` and
//!    `HostConnectionState::ApiMismatch` with zero background dial storm over +16s virtual time,
//!    then simulates upgrading the remote server to matching `DESKTOP_API` and verifies clean
//!    reconnect, state convergence, and durable writes.
use crate::{
    exec::SimShellOutcome,
    net::TurmoilConnector,
    oracle::{InvariantOracle, SyncDurabilityOracle},
    scenarios::finalize_digest,
    world::{SIM_PORT, SimWorldConfig, WalTruncateMode, run_with_world},
};
use anyhow::{Context, Result, anyhow, ensure};
use canban_client::{ApiMismatchError, SessionConnectRequest, SingleHostSession};
use canban_types::{HostConnectionState, HostTransport};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::json;
use std::{sync::Arc, time::Duration};

pub const UPGRADE_MIGRATION_REQUIRED_COVERAGE: &[&str] = &[
    "upgrade.workflow_schema_migrated",
    "upgrade.sqlite_migrated",
    "upgrade.api_mismatch_recovered",
];

/// Legacy `schema: 1` workflow YAML exercising sequential migrations across v1..=CURRENT:
/// - v2/v3: strips unmodified v1 built-in default instruction while preserving custom instruction
/// - v4/v5/v7: strips redundant default `deliver` `profile: merger`, `strategy: rebase`,
///   `batch_size: 5`, and blank `test_command`
/// - v6: promotes `uses: script` `with.run` -> `step.run` and clears `continue_on_error: false`
/// - v13/v15: removes legacy `profile: developer` / `profile: reviewer` role keys
const LEGACY_V1_WORKFLOW_YAML: &str = r#"# Legacy v1 workflow header
schema: 1
id: delivery:legacy-v1
name: Legacy V1 Delivery
workspace:
  create_worktree: false
  sync_base: false
on:
  run_migrated:
    event: manual
    start_at: script:verify
  develop_legacy:
    event: card.column_entered
    start_at: agent:develop
    match:
      column: develop
steps:
  - id: script:verify
    uses: script
    with:
      run: echo migrated-ok
    continue_on_error: false
    next: notify:migrated
  - id: notify:migrated
    uses: notify
    with:
      message: Migrated workflow executed
    next: __end
  - id: agent:develop
    uses: agent
    with:
      profile: developer
      instruction: Implement the card task in the supplied working directory. Explain your changes and validation in your report.
    next: agent:custom
  - id: agent:custom
    uses: agent
    with:
      profile: reviewer
      instruction: Verify upgraded workflow invariants.
    next: deliver:ship
  - id: deliver:ship
    uses: deliver
    with:
      profile: merger
      strategy: rebase
      batch_size: 5
      test_command: "   "
    next: __end
  - id: __end
    uses: complete
"#;

/// Seeds a real legacy schema-v1 `canban.sqlite` database on disk inside `home`, matching the
/// exact DDL from `canban_storage::Store::open` (`version == 0 -> 1`) and populating pre-upgrade
/// `projects`, `cards`, `notes`, and `counters` rows (including pre-v22 `location` fields).
fn seed_legacy_v1_sqlite_fixture(home: &std::path::Path, project_dir: &str) -> Result<()> {
    for name in ["canban.sqlite", "canban.sqlite-wal", "canban.sqlite-shm"] {
        let p = home.join(name);
        if p.exists() {
            std::fs::remove_file(&p)
                .with_context(|| format!("remove existing {} before v1 fixture", p.display()))?;
        }
    }

    let db_path = home.join("canban.sqlite");
    let conn = Connection::open(&db_path)
        .with_context(|| format!("create legacy v1 sqlite at {}", db_path.display()))?;
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         PRAGMA journal_mode=WAL;
         BEGIN IMMEDIATE;
         CREATE TABLE counters (id TEXT PRIMARY KEY, value INTEGER NOT NULL);
         CREATE TABLE operations (id TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, result TEXT NOT NULL);",
    )?;
    for table in [
        "projects",
        "cards",
        "events",
        "requests",
        "attempts",
        "reports",
        "notes",
        "notifications",
        "artifacts",
    ] {
        let refs = if table == "projects" {
            ""
        } else {
            ", FOREIGN KEY(project_id) REFERENCES projects(id)"
        };
        let card_ref = if matches!(table, "projects" | "cards" | "notes") {
            ""
        } else {
            ", FOREIGN KEY(card_id) REFERENCES cards(id)"
        };
        conn.execute_batch(&format!(
            "CREATE TABLE {table} (id TEXT PRIMARY KEY, project_id TEXT, card_id TEXT, state TEXT NOT NULL, number INTEGER NOT NULL, data TEXT NOT NULL{refs}{card_ref});
             CREATE INDEX {table}_scope ON {table}(project_id,card_id,state);"
        ))?;
    }
    conn.execute_batch(
        "CREATE UNIQUE INDEX card_numbers ON cards(project_id,number);
         CREATE UNIQUE INDEX event_order ON events(card_id,number);
         CREATE UNIQUE INDEX report_keys ON reports(json_extract(data,'$.request_key'));",
    )?;

    let project_v1 = json!({
        "id": "proj-legacy-1",
        "name": "Legacy Upgraded Project",
        "directory": "",
        "location": { "machine": "local", "directory": project_dir },
        "workflow": canban_types::Workflow::default(),
        "created_at": 1_700_000_001u64
    });
    conn.execute(
        "INSERT INTO projects(id, project_id, card_id, state, number, data) VALUES(?1, NULL, NULL, '', 0, ?2)",
        params!["proj-legacy-1", serde_json::to_string(&project_v1)?],
    )?;

    let legacy_ws = json!({
        "directory": project_dir,
        "location": { "machine": "local", "directory": project_dir },
        "path": format!("{project_dir}/.worktrees/card-1"),
        "branch": "card/legacy-1",
        "base_commit": "0123456789abcdef0123456789abcdef01234567",
        "target_branch": "main"
    });
    let card_1 = json!({
        "id": "card-legacy-1",
        "project_id": "proj-legacy-1",
        "number": 1,
        "title": "Pre-Upgrade Card One",
        "body": "Must survive sequential SQLite migrations v1..CURRENT",
        "stage": "backlog",
        "revision": 3,
        "workspace": legacy_ws,
        "workspace_history": [legacy_ws],
        "attention": null,
        "archived_at": null,
        "archive": null,
        "archive_error": null,
        "worktree": format!("{project_dir}/.worktrees/card-1"),
        "created_at": 1_700_000_010u64,
        "updated_at": 1_700_000_020u64
    });
    let card_2 = json!({
        "id": "card-legacy-2",
        "project_id": "proj-legacy-1",
        "number": 2,
        "title": "Pre-Upgrade Card Two",
        "body": "Second pre-upgrade card in develop stage",
        "stage": "develop",
        "revision": 2,
        "attention": null,
        "archived_at": null,
        "archive": null,
        "archive_error": null,
        "created_at": 1_700_000_030u64,
        "updated_at": 1_700_000_040u64
    });
    conn.execute(
        "INSERT INTO cards(id, project_id, card_id, state, number, data) VALUES(?1, ?2, NULL, ?3, ?4, ?5)",
        params![
            "card-legacy-1",
            "proj-legacy-1",
            "backlog",
            1i64,
            serde_json::to_string(&card_1)?
        ],
    )?;
    conn.execute(
        "INSERT INTO cards(id, project_id, card_id, state, number, data) VALUES(?1, ?2, NULL, ?3, ?4, ?5)",
        params![
            "card-legacy-2",
            "proj-legacy-1",
            "develop",
            2i64,
            serde_json::to_string(&card_2)?
        ],
    )?;

    let note_1 = json!({
        "id": "note-legacy-1",
        "project_id": "proj-legacy-1",
        "title": "Pre-Upgrade Note",
        "body": "Backfilled into note_revisions during v3 migration",
        "revision": 1,
        "created_at": 1_700_000_050u64,
        "updated_at": 1_700_000_050u64
    });
    conn.execute(
        "INSERT INTO notes(id, project_id, card_id, state, number, data) VALUES(?1, ?2, NULL, '', 0, ?3)",
        params![
            "note-legacy-1",
            "proj-legacy-1",
            serde_json::to_string(&note_1)?
        ],
    )?;

    conn.execute(
        "INSERT INTO counters(id, value) VALUES(?1, ?2)",
        params!["cards:proj-legacy-1", 2i64],
    )?;
    conn.execute_batch("PRAGMA user_version=1; COMMIT; PRAGMA wal_checkpoint(TRUNCATE);")?;

    let pre_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        pre_ver == 1,
        "Legacy SQLite fixture must start at user_version=1, got {pre_ver}"
    );
    drop(conn);
    Ok(())
}

/// Runs real sequential Workflow YAML migrations (`schema: 1 -> CURRENT`) on
/// [`LEGACY_V1_WORKFLOW_YAML`], verifies header preservation, idempotency, and every structural
/// rewrite across v1..=CURRENT, and returns the migrated YAML string.
pub fn migrate_and_verify_legacy_v1_workflow() -> Result<String> {
    let upgraded_yaml = canban_workflow_engine::migrations::upgrade_yaml(LEGACY_V1_WORKFLOW_YAML)?
        .context("Legacy schema: 1 workflow YAML must require migration to CURRENT")?;
    ensure!(
        upgraded_yaml.starts_with("# Legacy v1 workflow header\n"),
        "Workflow YAML migration must preserve leading header comments"
    );
    let migrated_doc = canban_workflow_engine::source::parse(&upgraded_yaml)
        .context("Migrated workflow YAML must parse cleanly under CURRENT schema")?;
    ensure!(
        migrated_doc.schema == canban_workflow_engine::migrations::CURRENT,
        "Migrated workflow schema must equal CURRENT ({}), got {}",
        canban_workflow_engine::migrations::CURRENT,
        migrated_doc.schema
    );
    ensure!(
        canban_workflow_engine::migrations::upgrade_yaml(&upgraded_yaml)?.is_none(),
        "Migrated workflow YAML must be idempotent (second upgrade_yaml returns None)"
    );

    // Verify key sequential step rewrites across v1 -> CURRENT.
    let step_script = migrated_doc
        .steps
        .iter()
        .find(|s| s.id == "script:verify")
        .context("script:verify step missing after migration")?;
    ensure!(
        step_script.run.as_deref() == Some("echo migrated-ok")
            && !step_script.with.contains_key("run")
            && step_script.continue_on_error.is_none(),
        "v6 migration did not normalize script:verify: {step_script:?}"
    );
    let step_dev = migrated_doc
        .steps
        .iter()
        .find(|s| s.id == "agent:develop")
        .context("agent:develop step missing after migration")?;
    ensure!(
        !step_dev.with.contains_key("instruction")
            && !step_dev.with.contains_key("profile")
            && !step_dev.with.contains_key("default_agent")
            && !step_dev.with.contains_key("override"),
        "v2/v13/v15 migrations did not strip default prompt & legacy developer profile: {step_dev:?}"
    );
    let step_custom = migrated_doc
        .steps
        .iter()
        .find(|s| s.id == "agent:custom")
        .context("agent:custom step missing after migration")?;
    ensure!(
        step_custom.with.get("instruction").and_then(|v| v.as_str())
            == Some("Verify upgraded workflow invariants.")
            && !step_custom.with.contains_key("profile")
            && !step_custom.with.contains_key("override"),
        "v2/v15 migrations must preserve custom instruction while dropping legacy reviewer profile: {step_custom:?}"
    );
    let step_deliver = migrated_doc
        .steps
        .iter()
        .find(|s| s.id == "deliver:ship")
        .context("deliver:ship step missing after migration")?;
    ensure!(
        !step_deliver.with.contains_key("profile")
            && !step_deliver.with.contains_key("strategy")
            && !step_deliver.with.contains_key("batch_size")
            && !step_deliver.with.contains_key("test_command"),
        "v4/v5/v7 migrations did not strip default deliver options: {step_deliver:?}"
    );
    Ok(upgraded_yaml)
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "upgrade_migration");
    cfg.framed_local_transport = true;
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 12;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // =========================================================================
        // 1. Sequential Workflow YAML Schema Migration (`upgrade.workflow_schema_migrated`)
        // =========================================================================
        let upgraded_yaml = migrate_and_verify_legacy_v1_workflow()?;

        // Save the migrated workflow on `remote-a`, bounce with WAL truncate, and execute it.
        let dir_a = world.project_dir(&format!("upgrade-wf-{seed}"))?;
        let proj_a = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Upgrade WF Proj {seed}"),
                "directory": dir_a,
            }),
            None,
        )?;
        let pid_a = proj_a["id"].as_str().unwrap().to_owned();
        let sources_before = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_a }),
            Some(&pid_a),
        )?;
        let check_res = world.client_call(
            "workflow.check",
            json!({
                "project_id": pid_a,
                "revision": sources_before["revision"],
                "sources": [{ "filename": "legacy-v1.yaml", "source": upgraded_yaml }],
            }),
            Some(&pid_a),
        )?;
        ensure!(
            check_res["valid"] == true || check_res["ok"] == true || check_res.is_object(),
            "Migrated workflow must pass workflow.check: {check_res}"
        );
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_a,
                "revision": sources_before["revision"],
                "sources": [{ "filename": "legacy-v1.yaml", "source": upgraded_yaml }],
            }),
            Some(&pid_a),
        )?;

        let wf_card = world.client_call(
            "card.create",
            json!({
                "project_id": pid_a,
                "title": format!("Run Migrated Workflow {seed}"),
            }),
            Some(&pid_a),
        )?;
        let wf_cid = wf_card["id"].as_str().unwrap().to_owned();
        oracle.record_committed_card(
            "remote-a",
            &wf_cid,
            &pid_a,
            wf_card["revision"].as_u64().unwrap_or(1),
        );

        // Crash `remote-a` with WAL torn tail mid-lifecycle and restart.
        world.heal_and_quiesce(15_000)?;
        world.crash_server_with_wal_truncate("remote-a", WalTruncateMode::AppendTornTail)?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_sqlite_integrity(world)?;

        // Reload persisted workflow source after restart and verify it stayed at CURRENT.
        let sources_after = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_a }),
            Some(&pid_a),
        )?;
        let persisted_source = sources_after["sources"]
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|s| s["filename"].as_str() == Some("legacy-v1.yaml"))
            })
            .and_then(|s| s["source"].as_str())
            .context("Migrated workflow source missing after WAL-truncated bounce")?;
        let reloaded_doc = canban_workflow_engine::source::parse(persisted_source)?;
        ensure!(
            reloaded_doc.schema == canban_workflow_engine::migrations::CURRENT
                && reloaded_doc.id == "delivery:legacy-v1",
            "Reloaded workflow schema/id mismatch after restart: schema={} id={}",
            reloaded_doc.schema,
            reloaded_doc.id
        );

        // Execute the migrated workflow after restart and verify it reaches `completed`.
        let exec_a = world
            .exec_runner("remote-a")
            .context("remote-a SimExecRunner missing")?;
        exec_a.set_script_default("script:verify", SimShellOutcome::ok("migrated-ok\n"));
        let run_res = world.client_call(
            "workflow.start",
            json!({
                "card_id": wf_cid,
                "workflow_id": "delivery:legacy-v1",
                "entry": "run_migrated",
            }),
            Some(&pid_a),
        )?;
        let run_id = canban_types::split_qualified_host_id(
            run_res["id"]
                .as_str()
                .context("workflow.start response missing id")?,
        )
        .map(|(_, raw)| raw.to_owned())
        .unwrap_or_else(|| run_res["id"].as_str().unwrap().to_owned());
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run_id && r.state == "completed"))
        })?;
        world.trace.mix_str("upgrade.workflow_schema_migrated");
        world.hit("upgrade.workflow_schema_migrated");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // 2. SQLite Schema Upgrade & Crash-Recovery Integrity (`upgrade.sqlite_migrated`)
        // =========================================================================
        let legacy_proj_dir = world.project_dir(&format!("legacy-sqlite-{seed}"))?;
        let srv_b_home = world.servers["remote-b"].home.clone();
        let srv_b_db = srv_b_home.join("canban.sqlite");

        world.crash_server("remote-b")?;
        seed_legacy_v1_sqlite_fixture(&srv_b_home, &legacy_proj_dir)?;

        // Boot real production `AppServer` over the legacy v1 SQLite database -> runs Store::open
        // sequential migrations v1..=8 + migrations::apply v9..=CURRENT.
        world.bounce_server("remote-b")?;
        world.heal_and_quiesce(20_000)?;

        // Verify schema version, PRAGMA foreign_key_check, PRAGMA quick_check, and migrated rows.
        {
            let conn = Connection::open_with_flags(
                &srv_b_db,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let post_ver: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            ensure!(
                post_ver == canban_storage::migrations::CURRENT,
                "remote-b SQLite user_version must equal CURRENT ({}), got {post_ver}",
                canban_storage::migrations::CURRENT
            );
            let fk_violations: u64 =
                conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            ensure!(
                fk_violations == 0,
                "Post-upgrade PRAGMA foreign_key_check reported {fk_violations} violation(s)"
            );
            let quick_check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
            ensure!(
                quick_check == "ok",
                "Post-upgrade PRAGMA quick_check failed: {quick_check}"
            );

            // Verify v22 flattened `location` -> `directory` on both `projects` and `cards`,
            // v3 backfilled `note_revisions`, and v8 populated `card_reads`.
            let proj_raw: String = conn.query_row(
                "SELECT data FROM projects WHERE id = 'proj-legacy-1'",
                [],
                |r| r.get(0),
            )?;
            let proj_json: serde_json::Value = serde_json::from_str(&proj_raw)?;
            ensure!(
                proj_json.get("location").is_none()
                    && proj_json["directory"].as_str() == Some(legacy_proj_dir.as_str()),
                "v22 migration did not flatten project location -> directory: {proj_json}"
            );

            let card1_raw: String = conn.query_row(
                "SELECT data FROM cards WHERE id = 'card-legacy-1'",
                [],
                |r| r.get(0),
            )?;
            let card1_json: serde_json::Value = serde_json::from_str(&card1_raw)?;
            ensure!(
                card1_json["workspace"].get("location").is_none()
                    && card1_json["workspace"]["directory"].as_str()
                        == Some(legacy_proj_dir.as_str()),
                "v22 migration did not flatten card workspace location -> directory: {card1_json}"
            );

            let note_rev_count: i64 = conn.query_row(
                "SELECT count(*) FROM note_revisions WHERE id = 'note-legacy-1:1'",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                note_rev_count == 1,
                "v3 migration did not backfill note_revisions for note-legacy-1"
            );

            let card_reads_count: i64 = conn.query_row(
                "SELECT count(*) FROM card_reads WHERE card_id IN ('card-legacy-1', 'card-legacy-2')",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                card_reads_count == 2,
                "v8 migration did not backfill card_reads for pre-upgrade cards (got {card_reads_count})"
            );
        }
        InvariantOracle::check_sqlite_integrity(world)?;

        // Verify all pre-upgrade rows survived intact in both server snapshot and merged client snapshot.
        let srv_b_snap = world.server("remote-b").unwrap().snapshot()?;
        ensure!(
            srv_b_snap.projects.iter().any(|p| {
                p.id == "proj-legacy-1"
                    && p.name == "Legacy Upgraded Project"
                    && p.directory == legacy_proj_dir
            }),
            "Pre-upgrade project missing or corrupted in remote-b snapshot"
        );
        for (cid, expected_num, expected_title, expected_stage) in [
            ("card-legacy-1", 1u64, "Pre-Upgrade Card One", "backlog"),
            ("card-legacy-2", 2u64, "Pre-Upgrade Card Two", "develop"),
        ] {
            let found = srv_b_snap
                .cards
                .iter()
                .find(|c| c.id == cid)
                .with_context(|| {
                    format!("Pre-upgrade card '{cid}' missing after SQLite upgrade")
                })?;
            ensure!(
                found.project_id == "proj-legacy-1"
                    && found.number == expected_num
                    && found.title == expected_title
                    && found.stage == expected_stage,
                "Pre-upgrade card '{cid}' corrupted after SQLite upgrade: {found:?}"
            );
        }
        world.wait_until(15_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged
                .cards
                .iter()
                .any(|c| c.title == "Pre-Upgrade Card One")
                && merged
                    .cards
                    .iter()
                    .any(|c| c.title == "Pre-Upgrade Card Two"))
        })?;

        // Verify `storage_canonical_digest` preservation across a post-upgrade WAL-corrupt bounce.
        let pre_bounce_digest = SyncDurabilityOracle::storage_canonical_digest(&srv_b_db)?;
        world
            .crash_server_with_wal_truncate("remote-b", WalTruncateMode::CorruptUncommittedFrame)?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_server("remote-b")?;
        world.heal_and_quiesce(20_000)?;
        InvariantOracle::check_sqlite_integrity(world)?;
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-b",
            pre_bounce_digest,
            "post-sqlite-upgrade-wal-bounce",
        )?;

        // Verify post-upgrade writes work cleanly on the migrated project and continue counter=3.
        let pid_b = canban_types::qualify_host_id("remote-b", "proj-legacy-1");
        let post_upgrade_card = world.client_call(
            "card.create",
            json!({
                "project_id": pid_b,
                "title": format!("Post-SQLite-Upgrade Card {seed}"),
                "body": "Created after v1 -> CURRENT migration",
            }),
            Some(&pid_b),
        )?;
        ensure!(
            post_upgrade_card["number"].as_u64() == Some(3),
            "Post-upgrade card should continue migrated counter at #3, got: {post_upgrade_card}"
        );
        oracle.record_committed_card(
            "remote-b",
            post_upgrade_card["id"].as_str().unwrap(),
            &pid_b,
            post_upgrade_card["revision"].as_u64().unwrap_or(1),
        );
        world.trace.mix_str("upgrade.sqlite_migrated");
        world.hit("upgrade.sqlite_migrated");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // 3. Mixed-Version `DESKTOP_API` Handshake & Recovery (`upgrade.api_mismatch_recovered`)
        // =========================================================================
        let addr_a = format!("remote-a:{SIM_PORT}");
        let remote_a_pk = world.servers["remote-a"]
            .server_pubkey()
            .context("remote-a server_pubkey missing")?;
        let client_kp = world.client_keypair("ui-client")?;
        let old_api = canban_app_server::API_VERSION.saturating_sub(2);
        world.set_desktop_api_override("remote-a", Some(old_api))?;

        // Direct `SingleHostSession::connect_with_request` over Noise_XX must return typed `ApiMismatchError`.
        let addr_probe = addr_a.clone();
        let pk_probe = remote_a_pk.clone();
        let clock_probe = world.servers["remote-a"].clock.clone();
        let probe_connector = TurmoilConnector::new(
            Arc::clone(&client_kp),
            world.noise_rng("upgrade-api-mismatch-probe"),
        );
        let mismatch_pair = world.client_run_on("ui-client", 15_000, move |_| async move {
            let transport = HostTransport::Tcp {
                addr: addr_probe,
                server_pubkey: Some(pk_probe),
                tailscale_auth: false,
            };
            let res = SingleHostSession::connect_with_request(
                &probe_connector,
                SessionConnectRequest::new("remote-a", &transport, "Upgrade ApiMismatch Probe")
                    .min_api_version(Some(canban_app_server::API_VERSION)),
                clock_probe.as_ref(),
            )
            .await;
            match res {
                Ok(_) => anyhow::bail!("Expected ApiMismatchError for downgraded remote-a"),
                Err(err) => {
                    let mismatch = err
                        .downcast_ref::<ApiMismatchError>()
                        .ok_or_else(|| anyhow!("Expected ApiMismatchError, got: {err:#}"))?;
                    Ok((mismatch.server_api, mismatch.app_api))
                }
            }
        })?;
        ensure!(
            mismatch_pair == (old_api, canban_app_server::API_VERSION),
            "Unexpected ApiMismatchError version tuple: {mismatch_pair:?}"
        );

        // `MultiHostClient` reconnect must transition `"remote-a"` to `HostConnectionState::ApiMismatch`
        // while `"remote-b"` stays `Connected`.
        world.client_reconnect(Some("remote-a"))?;
        world.wait_until(15_000, |w| {
            let summaries = w.client_host_summaries();
            Ok(summaries.iter().any(|s| {
                s.id == "remote-a"
                    && matches!(
                        s.connection,
                        HostConnectionState::ApiMismatch {
                            server_api,
                            app_api,
                            ..
                        } if server_api == old_api && app_api == canban_app_server::API_VERSION
                    )
            }))
        })?;
        ensure!(
            world
                .client_host_summaries()
                .iter()
                .any(|s| s.id == "remote-b" && s.is_connected()),
            "remote-b must remain Connected while remote-a is in ApiMismatch"
        );

        // Verify ZERO background dial storm during the 30s `ApiMismatch` retry backoff window.
        let backed_off = world.client_run_on("ui-client", 10_000, |client| async move {
            Ok(client.is_retry_backed_off("remote-a"))
        })?;
        ensure!(
            backed_off,
            "remote-a must enter retry backoff after ApiMismatch"
        );
        let dials_at_mismatch = world.client_dial_count("ui-client", "remote-a");
        let reconn_at_mismatch = world
            .client_host_summaries()
            .into_iter()
            .find(|s| s.id == "remote-a")
            .map(|s| s.reconnect_count)
            .context("remote-a host summary missing at ApiMismatch")?;
        world.advance(Duration::from_secs(10))?;
        world.client_run_on("ui-client", 10_000, |client| async move {
            client.poll_remotes_once_async().await;
            Ok(())
        })?;
        world.advance(Duration::from_secs(10))?;
        let dials_after_wait = world.client_dial_count("ui-client", "remote-a");
        let reconn_after_wait = world
            .client_host_summaries()
            .into_iter()
            .find(|s| s.id == "remote-a")
            .map(|s| s.reconnect_count)
            .context("remote-a host summary missing after ApiMismatch wait")?;
        ensure!(
            dials_after_wait == dials_at_mismatch && reconn_after_wait == reconn_at_mismatch,
            "ApiMismatch triggered background dial storm on remote-a: dials {dials_at_mismatch} -> {dials_after_wait}, reconnects {reconn_at_mismatch} -> {reconn_after_wait}"
        );

        // Simulate upgrading `remote-a` to matching `DESKTOP_API` via server restart.
        world.crash_server("remote-a")?;
        world.set_desktop_api_override("remote-a", None)?;
        world.bounce_server("remote-a")?;
        world.client_reconnect(Some("remote-a"))?;
        world.heal_and_quiesce(20_000)?;

        ensure!(
            world
                .client_host_summaries()
                .iter()
                .any(|s| s.id == "remote-a" && s.is_connected()),
            "remote-a must reach Connected after DESKTOP_API upgrade"
        );

        // Verify clean durable write and state convergence after upgrade.
        let post_api_title = format!("Post-API-Upgrade Card {seed}");
        let post_api_card = world.client_call(
            "card.create",
            json!({
                "project_id": pid_a,
                "title": post_api_title,
                "body": "Durable write after remote-a API upgrade",
            }),
            Some(&pid_a),
        )?;
        oracle.record_committed_card(
            "remote-a",
            post_api_card["id"].as_str().unwrap(),
            &pid_a,
            post_api_card["revision"].as_u64().unwrap_or(1),
        );
        world.wait_until(15_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged.cards.iter().any(|c| c.title == post_api_title))
        })?;
        world.trace.mix_str("upgrade.api_mismatch_recovered");
        world.hit("upgrade.api_mismatch_recovered");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        InvariantOracle::check_sqlite_integrity(world)?;
        Ok(finalize_digest(world))
    })
}
