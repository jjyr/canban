//! Scenario #16 — Full Durability (`FsDurability::Full` + `PRAGMA synchronous = FULL`),
//! `agent.open` Bot Routing, SQLite Fault Injection (`SQLITE_BUSY` / `SQLITE_IOERR`),
//! and Corrupt `.outbox.json` / `hosts.json` Client Recovery:
//!
//! - **Full Durability Mode**: runs with `FsDurability::Full` and `sqlite_synchronous_off = false`
//!   (`PRAGMA synchronous = FULL`) verified across all hosts (`storage.full_sync_verified`).
//! - **Storage Fault Injection & Corrupt Client Store Reload**:
//!   injects `StorageFaultKind::Busy` before a live `card.create` RPC -> clean error + zero DB
//!   corruption + retry succeeds (`storage.fault_busy_rollback`);
//!   injects `StorageFaultKind::IoError` before a live `comment.add` RPC with explicit
//!   `request_key` -> clean rollback of both event and `operations` receipt + idempotent retry
//!   succeeds without duplicate side effects (`storage.fault_ioerror_rollback`);
//!   queues an offline mutation on secondary client `"ui-client-2"`, crashes it, truncates/corrupts
//!   its `.outbox.json`, snapshot cache, and `hosts.json`, bounces `"ui-client-2"`, and verifies
//!   graceful recovery and full convergence without panic or stuck state
//!   (`storage.corrupt_outbox_recovery`).
use crate::{
    oracle::{InvariantOracle, SyncDurabilityOracle},
    scenarios::finalize_digest,
    world::{FsDurability, SimWorldConfig, StorageFaultKind, WalTruncateMode, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::unqualified_entity_id;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{sync::Arc, time::Duration};

fn count_operation_rows(db_path: &std::path::Path, request_key: &str) -> Result<i64> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {} read-only", db_path.display()))?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM operations WHERE id=?1",
        [request_key],
        |r| r.get(0),
    )?;
    Ok(count)
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "sessions_and_adoption");
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    cfg.extra_clients = vec!["ui-client-2".into()];
    cfg.fs_durability = FsDurability::Full;
    cfg.sqlite_synchronous_off = false;
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 16;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Verify Full Durability mode (`FsDurability::Full` + `synchronous = FULL`)
        // and per-host `StorageFaultInjector` wiring on all 3 hosts.
        ensure!(
            world.config.fs_durability == FsDurability::Full
                && !world.config.sqlite_synchronous_off,
            "sessions_and_adoption must run with FsDurability::Full + sqlite_synchronous_off=false"
        );
        for host in ["local-server", "remote-a", "remote-b"] {
            ensure!(
                world.storage_faults(host).is_some(),
                "Expected per-host StorageFaultInjector wired for '{host}'"
            );
        }
        InvariantOracle::check_sqlite_integrity(world)?;
        world.hit("storage.full_sync_verified");

        let dir = world.project_dir(&format!("sessions-storage-{seed}"))?;
        let proj = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Sessions Storage {seed}"),
                "directory": dir,
            }),
            None,
        )?;
        let pid = proj["id"].as_str().context("project id")?.to_owned();
        let raw_pid = unqualified_entity_id(&pid).to_owned();

        // Verify `agent.open` routes cleanly to the Project Bot with zero PTY-Agent terminals.
        let open_res = world.client_call(
            "agent.open",
            json!({
                "project_id": pid,
                "prompt": format!("Verify Bot routing seed={seed}"),
            }),
            Some(&pid),
        )?;
        ensure!(
            open_res["ok"] == true && open_res["routed_to_bot"] == true,
            "agent.open must route to Bot, got: {open_res}"
        );
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .terminals
                .iter()
                .all(|t| t.agent.is_none()),
            "agent.open must create zero PTY-Agent terminals"
        );

        // ---------------------------------------------------------------------
        // Storage Fault Injection (`SQLITE_BUSY` & `SQLITE_IOERR`) +
        // Corrupt `.outbox.json` / `hosts.json` Reload
        // ---------------------------------------------------------------------
        world.heal_and_quiesce(15_000)?;
        let remote_a_db = world.servers["remote-a"].home.join("canban.sqlite");
        let faults = Arc::clone(world.storage_faults("remote-a").unwrap());

        // D1: Inject `StorageFaultKind::Busy` before a live `card.create` RPC ->
        //     clean error + zero partial state + zero DB corruption + retry succeeds!
        let busy_key = format!("busy-create-{seed}");
        let busy_title = format!("Busy Rollback Card {seed}");
        let busy_params = json!({
            "project_id": pid,
            "title": busy_title,
            "body": format!("Recovered after SQLITE_BUSY seed={seed}"),
            "request_key": busy_key,
        });
        let triggers_before_busy = faults.triggered_count();
        let cards_before_busy = world.server("remote-a").unwrap().snapshot()?.cards.len();
        faults.inject_next(StorageFaultKind::Busy);
        let busy_err = world
            .client_call("card.create", busy_params.clone(), Some(&pid))
            .expect_err("Expected SQLITE_BUSY error on live card.create");
        ensure!(
            format!("{busy_err:#}").contains("SQLITE_BUSY from competing write transaction"),
            "Expected SQLITE_BUSY error, got: {busy_err:#}"
        );
        ensure!(
            faults.triggered_count() == triggers_before_busy + 1,
            "Expected StorageFaultInjector::triggered_count to increment on SQLITE_BUSY"
        );
        ensure!(
            world.server("remote-a").unwrap().snapshot()?.cards.len() == cards_before_busy
                && count_operation_rows(&remote_a_db, &busy_key)? == 0,
            "SQLITE_BUSY left partial card or operation receipt behind"
        );
        InvariantOracle::check_sqlite_integrity(world)?;

        let created_after_busy = world.client_call("card.create", busy_params, Some(&pid))?;
        let cid_d = created_after_busy["id"].as_str().unwrap().to_owned();
        let raw_cid_d = unqualified_entity_id(&cid_d).to_owned();
        oracle.record_committed_card(
            "remote-a",
            &raw_cid_d,
            &raw_pid,
            created_after_busy["revision"].as_u64().unwrap_or(1),
        );
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .iter()
                .any(|c| c.id == raw_cid_d && c.title == busy_title),
            "Retry after SQLITE_BUSY did not commit Card D"
        );
        world.hit("storage.fault_busy_rollback");

        // D2: Inject `StorageFaultKind::IoError` before a live `comment.add` RPC with explicit
        //     `request_key` -> full transaction rollback (no event & no operations row!) +
        //     retry with the exact same `request_key` succeeds without duplicate side effects!
        let io_key = format!("ioerr-comment-{seed}");
        let io_event_id = format!("ioev-{seed}");
        let io_body = format!("Durable comment after SQLITE_IOERR rollback seed={seed}");
        let io_params = json!({
            "card_id": cid_d,
            "id": io_event_id,
            "body": io_body,
            "request_key": io_key,
        });
        let triggers_before_io = faults.triggered_count();
        faults.inject_next(StorageFaultKind::IoError);
        let io_err = world
            .client_call("comment.add", io_params.clone(), Some(&pid))
            .expect_err("Expected SQLITE_IOERR error on live comment.add");
        ensure!(
            format!("{io_err:#}").contains("SQLITE_IOERR_WRITE from SQLite WAL commit"),
            "Expected SQLITE_IOERR error, got: {io_err:#}"
        );
        ensure!(
            faults.triggered_count() == triggers_before_io + 1,
            "Expected StorageFaultInjector::triggered_count to increment on SQLITE_IOERR"
        );
        ensure!(
            count_operation_rows(&remote_a_db, &io_key)? == 0
                && !world
                    .server("remote-a")
                    .unwrap()
                    .events()?
                    .iter()
                    .any(|e| e.id == io_event_id
                        || e.data["body"].as_str() == Some(io_body.as_str())),
            "SQLITE_IOERR failed to roll back uncommitted comment or operation receipt!"
        );
        InvariantOracle::check_sqlite_integrity(world)?;

        let io_retry_1 = world.client_call("comment.add", io_params.clone(), Some(&pid))?;
        let io_retry_2 = world.client_call("comment.add", io_params, Some(&pid))?;
        ensure!(
            io_retry_1["id"] == io_retry_2["id"],
            "Idempotent replay after SQLITE_IOERR recovery returned different receipt: {io_retry_1} vs {io_retry_2}"
        );
        let matching_comments = world
            .server("remote-a")
            .unwrap()
            .events()?
            .into_iter()
            .filter(|e| {
                e.card_id == raw_cid_d && e.kind == "comment.created" && e.id == io_event_id
            })
            .count();
        ensure!(
            matching_comments == 1 && count_operation_rows(&remote_a_db, &io_key)? == 1,
            "Expected exactly 1 committed comment & 1 operations receipt after retry+replay, got comments={matching_comments}"
        );
        oracle.record_committed_comment("remote-a", &raw_cid_d, io_body);
        world.hit("storage.fault_ioerror_rollback");
        oracle.check_step_invariants(world)?;

        // D2a: Inject `StorageFaultKind::FsyncError` (`SQLITE_IOERR_FSYNC` from WAL `xSync`)
        //      during a live `comment.add` RPC -> clean error surfacing, zero partial commit or
        //      silent data loss of previously acknowledged writes, SQLite integrity passes, and
        //      idempotent retry succeeds cleanly after the fault clears.
        let pre_fsync_digest = SyncDurabilityOracle::storage_canonical_digest(&remote_a_db)?;
        let fsync_key = format!("fsync-comment-{seed}");
        let fsync_event_id = format!("fsyncev-{seed}");
        let fsync_body = format!("Durable comment after SQLITE_IOERR_FSYNC rollback seed={seed}");
        let fsync_params = json!({
            "card_id": cid_d,
            "id": fsync_event_id,
            "body": fsync_body,
            "request_key": fsync_key,
        });
        let fsync_armed_before = faults.fsync_armed_count();
        let fsync_fired_before = faults.fsync_fired_count();
        let triggers_before_fsync = faults.triggered_count();
        let fsync_mark = canban_types::check_mark("storage.vfs_fsync_error");
        world.inject_storage_fsync_error("remote-a")?;
        let fsync_err = world
            .client_call("comment.add", fsync_params.clone(), Some(&pid))
            .expect_err("Expected SQLITE_IOERR_FSYNC error on live comment.add");
        ensure!(
            format!("{fsync_err:#}").contains("SQLITE_IOERR_FSYNC from SQLite WAL commit"),
            "Expected SQLITE_IOERR_FSYNC error, got: {fsync_err:#}"
        );
        fsync_mark.expect_hit().map_err(anyhow::Error::msg)?;
        ensure!(
            faults.fsync_armed_count() == fsync_armed_before + 1
                && faults.fsync_fired_count() == fsync_fired_before + 1
                && faults.triggered_count() == triggers_before_fsync + 1,
            "Expected non-vacuous FsyncError telemetry counters to increment"
        );
        ensure!(
            count_operation_rows(&remote_a_db, &fsync_key)? == 0
                && !world
                    .server("remote-a")
                    .unwrap()
                    .events()?
                    .iter()
                    .any(|e| e.id == fsync_event_id
                        || e.data["body"].as_str() == Some(fsync_body.as_str())),
            "SQLITE_IOERR_FSYNC failed to roll back uncommitted comment or operation receipt!"
        );
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_fsync_digest,
            "post-fsync-error-rollback",
        )?;
        InvariantOracle::check_sqlite_integrity(world)?;

        let fsync_retry_1 = world.client_call("comment.add", fsync_params.clone(), Some(&pid))?;
        let fsync_retry_2 = world.client_call("comment.add", fsync_params, Some(&pid))?;
        ensure!(
            fsync_retry_1["id"] == fsync_retry_2["id"],
            "Idempotent replay after SQLITE_IOERR_FSYNC recovery returned different receipt: {fsync_retry_1} vs {fsync_retry_2}"
        );
        let matching_fsync_comments = world
            .server("remote-a")
            .unwrap()
            .events()?
            .into_iter()
            .filter(|e| {
                e.card_id == raw_cid_d && e.kind == "comment.created" && e.id == fsync_event_id
            })
            .count();
        ensure!(
            matching_fsync_comments == 1 && count_operation_rows(&remote_a_db, &fsync_key)? == 1,
            "Expected exactly 1 committed comment & 1 operations receipt after FsyncError retry+replay, got comments={matching_fsync_comments}"
        );
        oracle.record_committed_comment("remote-a", &raw_cid_d, fsync_body);
        world.hit("storage.fault_fsync_error_rollback");
        oracle.check_step_invariants(world)?;

        // D2b-read: Inject `StorageFaultKind::ReadError` (`SQLITE_IOERR_READ` from VFS `xRead`)
        //           during a live `project.list` read RPC -> clean error surfacing (never silently
        //           ignored), zero silent data loss of previously acknowledged writes, SQLite
        //           integrity passes, and subsequent reads + writes succeed after the fault clears.
        let pre_read_digest = SyncDurabilityOracle::storage_canonical_digest(&remote_a_db)?;
        let read_armed_before = faults.read_armed_count();
        let read_fired_before = faults.read_fired_count();
        let triggers_before_read = faults.triggered_count();
        let read_mark = canban_types::check_mark("storage.vfs_read_error");
        world.inject_storage_read_error("remote-a")?;
        let read_err = match world.client_call("project.list", json!({}), Some(&pid)) {
            Ok(val) => anyhow::bail!(
                "Expected SQLITE_IOERR_READ error on live project.list, got Ok({val}); read_armed={} read_fired={} pending_delta={}",
                faults.read_armed_count(),
                faults.read_fired_count(),
                faults.read_fired_count() - read_fired_before
            ),
            Err(err) => err,
        };
        let read_err_text = format!("{read_err:#}");
        ensure!(
            read_err_text
                .to_ascii_lowercase()
                .contains("disk i/o error")
                || read_err_text.contains("SQLITE_IOERR_READ")
                || read_err_text.contains("DiskIoError"),
            "Expected SQLite disk I/O read error, got: {read_err_text}"
        );
        read_mark.expect_hit().map_err(anyhow::Error::msg)?;
        ensure!(
            faults.read_armed_count() == read_armed_before + 1
                && faults.read_fired_count() == read_fired_before + 1
                && faults.triggered_count() == triggers_before_read + 1,
            "Expected non-vacuous ReadError telemetry counters to increment"
        );
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_read_digest,
            "post-read-error",
        )?;
        InvariantOracle::check_sqlite_integrity(world)?;

        let recovered_projects = world.client_call("project.list", json!({}), Some(&pid))?;
        ensure!(
            recovered_projects
                .as_array()
                .is_some_and(|arr| arr.iter().any(|p| p["id"]
                    .as_str()
                    .is_some_and(|id| unqualified_entity_id(id) == raw_pid))),
            "Post-ReadError project.list did not return intact committed project: {recovered_projects}"
        );

        // Arm a 1-shot `ReadError` specifically targeting `resolve_card` via `card.get` by exact
        // ID: `resolve_card` MUST propagate `SQLITE_IOERR_READ` immediately instead of swallowing
        // the read error and falling back to `db.list::<Card>()`.
        let card_read_armed_before = faults.read_armed_count();
        let card_read_fired_before = faults.read_fired_count();
        let card_triggers_before = faults.triggered_count();
        let card_read_mark = canban_types::check_mark("storage.vfs_read_error");
        world.inject_storage_read_error("remote-a")?;
        let card_read_err = match world.client_call(
            "card.get",
            json!({ "card_id": cid_d }),
            Some(&pid),
        ) {
            Ok(val) => anyhow::bail!(
                "resolve_card swallowed SQLITE_IOERR_READ (fell back to db.list) on live card.get, got Ok({val}); read_armed={} read_fired={} fired_delta={}",
                faults.read_armed_count(),
                faults.read_fired_count(),
                faults.read_fired_count() - card_read_fired_before
            ),
            Err(err) => err,
        };
        let card_read_err_text = format!("{card_read_err:#}");
        ensure!(
            card_read_err_text.contains("SQLITE_IOERR_READ"),
            "Expected SQLITE_IOERR_READ from resolve_card on live card.get, got: {card_read_err_text}"
        );
        card_read_mark.expect_hit().map_err(anyhow::Error::msg)?;
        ensure!(
            faults.read_armed_count() == card_read_armed_before + 1
                && faults.read_fired_count() == card_read_fired_before + 1
                && faults.triggered_count() == card_triggers_before + 1,
            "Expected non-vacuous ReadError telemetry counters to increment on resolve_card"
        );
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_read_digest,
            "post-resolve-card-read-error",
        )?;
        InvariantOracle::check_sqlite_integrity(world)?;

        let recovered_card =
            world.client_call("card.get", json!({ "card_id": cid_d }), Some(&pid))?;
        ensure!(
            recovered_card["id"]
                .as_str()
                .is_some_and(|id| unqualified_entity_id(id) == raw_cid_d)
                && recovered_card["title"].as_str() == Some(busy_title.as_str()),
            "Post-ReadError card.get did not return intact committed card: {recovered_card}"
        );
        let post_read_comment_body = format!("Post-ReadError recovery write seed={seed}");
        let _ = world.client_call(
            "comment.add",
            json!({
                "card_id": cid_d,
                "body": post_read_comment_body,
                "request_key": format!("post-read-err-write-{seed}"),
            }),
            Some(&pid),
        )?;
        oracle.record_committed_comment("remote-a", &raw_cid_d, post_read_comment_body);
        InvariantOracle::check_sqlite_integrity(world)?;
        world.hit("storage.fault_read_error_recovery");
        oracle.check_step_invariants(world)?;

        // D2b: Inject `StorageFaultKind::SlowIo` before a live `note.save` RPC ->
        //      verifies deterministic virtual-clock delay observer fires (zero wall-clock sleep)
        //      and populates `notes` + `global_env` for canonical digest verification.
        let slow_delay_ms = 350;
        let triggers_before_slow = faults.triggered_count();
        let slow_ms_before = faults.total_slow_io_delay_ms();
        let skew_before = world.servers["remote-a"].clock.effective_skew_ms();
        world.inject_storage_slow_io("remote-a", slow_delay_ms)?;
        let saved_note = world.client_call(
            "note.save",
            json!({
                "project_id": pid,
                "title": format!("SlowIo Durable Note {seed}"),
                "body": format!("Persisted under deterministic SlowIo seed={seed}"),
            }),
            Some(&pid),
        )?;
        let raw_note_id =
            unqualified_entity_id(saved_note["id"].as_str().context("saved note id missing")?)
                .to_owned();
        oracle.record_committed_note(
            "remote-a",
            &raw_note_id,
            &raw_pid,
            saved_note["revision"].as_u64().unwrap_or(1),
        );
        ensure!(
            faults.triggered_count() == triggers_before_slow + 1
                && faults.total_slow_io_delay_ms() == slow_ms_before + slow_delay_ms
                && world.servers["remote-a"].clock.effective_skew_ms()
                    >= skew_before + i64::try_from(slow_delay_ms).unwrap_or(i64::MAX),
            "Expected SlowIo fault to fire deterministically via virtual clock observer"
        );
        let env_key = format!("CANBAN_STORAGE_CHECK_{seed}");
        let _ = world.client_call(
            "env.save",
            json!({
                "scope": "global",
                "target_id": "",
                "entries": {
                    env_key: {
                        "kind": "plain",
                        "value": format!("durable-val-{seed}"),
                    }
                },
            }),
            None,
        )?;
        world.client_sync_global_env_now()?;
        world.hit("storage.fault_slow_io_verified");

        // D2c: Crash-consistency WAL truncation/corruption + `StorageChecker` canonical digest
        //      preservation across bounce with zero intervening writes.
        world.heal_and_quiesce(15_000)?;
        let pre_bounce_digest = SyncDurabilityOracle::storage_canonical_digest(&remote_a_db)?;

        world.crash_server_with_wal_truncate("remote-a", WalTruncateMode::AppendTornTail)?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_sqlite_integrity(world)?;
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_bounce_digest,
            "post-wal-append-torn-tail-bounce",
        )?;

        world
            .crash_server_with_wal_truncate("remote-a", WalTruncateMode::CorruptUncommittedFrame)?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_sqlite_integrity(world)?;
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_bounce_digest,
            "post-wal-corrupt-uncommitted-frame-bounce",
        )?;
        world.hit("storage.wal_truncate_recovery");
        oracle.check_step_invariants(world)?;

        // D2d: VFS `StorageFaultKind::TornWalTail` (power-loss partial uncommitted WAL tail
        //      written on COMMIT + crash/reopen): commit Card A -> arm `TornWalTail` -> attempt
        //      Card B write -> crash/bounce `"remote-a"` -> verify Card A intact, Card B cleanly
        //      rolled back, `PRAGMA quick_check` + `foreign_key_check` = `ok`, canonical digest
        //      preserved, and idempotent retry of Card B succeeds.
        let card_a_title = format!("TornWalTail Committed Card A {seed}");
        let card_a = world.client_call(
            "card.create",
            json!({
                "project_id": pid,
                "title": card_a_title,
                "body": format!("Must survive torn WAL tail recovery seed={seed}"),
                "request_key": format!("torn-wal-card-a-{seed}"),
            }),
            Some(&pid),
        )?;
        let cid_a = card_a["id"].as_str().context("card A id")?.to_owned();
        let raw_cid_a = unqualified_entity_id(&cid_a).to_owned();
        oracle.record_committed_card(
            "remote-a",
            &raw_cid_a,
            &raw_pid,
            card_a["revision"].as_u64().unwrap_or(1),
        );
        world.heal_and_quiesce(15_000)?;
        let pre_torn_digest = SyncDurabilityOracle::storage_canonical_digest(&remote_a_db)?;

        let torn_key = format!("torn-wal-card-b-{seed}");
        let torn_title = format!("TornWalTail Uncommitted Card B {seed}");
        let torn_params = json!({
            "project_id": pid,
            "title": torn_title,
            "body": format!("Torn WAL tail uncommitted write seed={seed}"),
            "request_key": torn_key,
        });
        let torn_armed_before = faults.torn_wal_tail_armed_count();
        let torn_fired_before = faults.torn_wal_tail_fired_count();
        let triggers_before_torn = faults.triggered_count();
        let torn_mark = canban_types::check_mark("storage.vfs_torn_wal_tail");
        world.inject_storage_torn_wal_tail("remote-a")?;
        let torn_err = world
            .client_call("card.create", torn_params.clone(), Some(&pid))
            .expect_err("Expected SQLITE_IOERR_WRITE error on TornWalTail card.create");
        let torn_err_text = format!("{torn_err:#}");
        ensure!(
            torn_err_text.contains("SQLITE_IOERR_WRITE from torn SQLite WAL tail"),
            "Expected torn WAL tail write error, got: {torn_err_text}"
        );
        torn_mark.expect_hit().map_err(anyhow::Error::msg)?;
        ensure!(
            faults.torn_wal_tail_armed_count() == torn_armed_before + 1
                && faults.torn_wal_tail_fired_count() == torn_fired_before + 1
                && faults.triggered_count() == triggers_before_torn + 1,
            "Expected non-vacuous TornWalTail telemetry counters to increment"
        );

        // Crash and reopen `"remote-a"` directly on top of the torn `-wal` tail bytes.
        world.crash_server("remote-a")?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_sqlite_integrity(world)?;
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_torn_digest,
            "post-vfs-torn-wal-tail-crash-recovery",
        )?;
        ensure!(
            count_operation_rows(&remote_a_db, &torn_key)? == 0
                && !world
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .cards
                    .iter()
                    .any(|c| c.title == torn_title),
            "TornWalTail recovery left uncommitted Card B or operation receipt behind"
        );
        let card_a_post_torn =
            world.client_call("card.get", json!({ "card_id": cid_a }), Some(&pid))?;
        ensure!(
            card_a_post_torn["id"]
                .as_str()
                .is_some_and(|id| unqualified_entity_id(id) == raw_cid_a)
                && card_a_post_torn["title"].as_str() == Some(card_a_title.as_str()),
            "Committed Card A missing or altered after TornWalTail crash recovery: {card_a_post_torn}"
        );
        let card_b_retry = world.client_call("card.create", torn_params, Some(&pid))?;
        let raw_cid_b = unqualified_entity_id(
            card_b_retry["id"]
                .as_str()
                .context("retried card B id missing")?,
        )
        .to_owned();
        oracle.record_committed_card(
            "remote-a",
            &raw_cid_b,
            &raw_pid,
            card_b_retry["revision"].as_u64().unwrap_or(1),
        );
        InvariantOracle::check_sqlite_integrity(world)?;
        world.hit("storage.fault_torn_wal_tail_recovery");
        oracle.check_step_invariants(world)?;

        // D2e: VFS `StorageFaultKind::SilentPageBitFlip` (silent disk corruption on B-tree page
        //      read -> immediate `SQLITE_CORRUPT` surfacing without returning corrupted state,
        //      followed by clean recovery after fault clear and page-cache flush).
        world.heal_and_quiesce(15_000)?;
        let pre_bitflip_digest = SyncDurabilityOracle::storage_canonical_digest(&remote_a_db)?;
        let bitflip_armed_before = faults.bitflip_armed_count();
        let bitflip_fired_before = faults.bitflip_fired_count();
        let triggers_before_bitflip = faults.triggered_count();
        let bitflip_mark = canban_types::check_mark("storage.vfs_silent_page_bitflip");
        world.inject_storage_silent_page_bitflip("remote-a")?;
        let bitflip_err = match world.client_call(
            "card.get",
            json!({ "card_id": cid_a }),
            Some(&pid),
        ) {
            Ok(val) => anyhow::bail!(
                "SilentPageBitFlip was swallowed or returned corrupted state on card.get, got Ok({val}); armed={} fired={}",
                faults.bitflip_armed_count(),
                faults.bitflip_fired_count()
            ),
            Err(err) => err,
        };
        let bitflip_err_text = format!("{bitflip_err:#}");
        let bitflip_err_lower = bitflip_err_text.to_ascii_lowercase();
        ensure!(
            bitflip_err_lower.contains("malformed")
                || bitflip_err_lower.contains("corrupt")
                || bitflip_err_text.contains("DatabaseCorrupt")
                || bitflip_err_text.contains("SQLITE_CORRUPT"),
            "Expected SQLITE_CORRUPT error on SilentPageBitFlip, got: {bitflip_err_text}"
        );
        bitflip_mark.expect_hit().map_err(anyhow::Error::msg)?;
        ensure!(
            faults.bitflip_armed_count() == bitflip_armed_before + 1
                && faults.bitflip_fired_count() == bitflip_fired_before + 1
                && faults.triggered_count() == triggers_before_bitflip + 1,
            "Expected non-vacuous SilentPageBitFlip telemetry counters to increment"
        );
        world.clear_storage_faults();
        InvariantOracle::check_sqlite_integrity(world)?;
        oracle.sync.verify_storage_canonical_digest_preserved(
            world,
            "remote-a",
            pre_bitflip_digest,
            "post-silent-page-bitflip-recovery",
        )?;

        let recovered_card_a =
            world.client_call("card.get", json!({ "card_id": cid_a }), Some(&pid))?;
        ensure!(
            recovered_card_a["id"]
                .as_str()
                .is_some_and(|id| unqualified_entity_id(id) == raw_cid_a)
                && recovered_card_a["title"].as_str() == Some(card_a_title.as_str()),
            "Post-SilentPageBitFlip card.get did not recover cleanly: {recovered_card_a}"
        );
        let post_bitflip_comment = format!("Post-SilentPageBitFlip recovery write seed={seed}");
        let _ = world.client_call(
            "comment.add",
            json!({
                "card_id": cid_a,
                "body": post_bitflip_comment,
                "request_key": format!("post-bitflip-write-{seed}"),
            }),
            Some(&pid),
        )?;
        oracle.record_committed_comment("remote-a", &raw_cid_a, post_bitflip_comment);
        InvariantOracle::check_sqlite_integrity(world)?;
        world.hit("storage.fault_silent_page_bitflip_recovery");
        oracle.check_step_invariants(world)?;

        // D3: Corrupt `.outbox.json`, snapshot cache, and `hosts.json` crash reload on
        //     secondary client `"ui-client-2"` -> clean recovery without panic or stuck client!
        world.heal_and_quiesce(15_000)?;
        let c2_dir = world
            .client_data_dir_named("ui-client-2")
            .context("ui-client-2 data_dir missing")?
            .to_path_buf();
        let c2_outbox_path = canban_client::store::outbox_path(&c2_dir, "remote-a");
        let c2_cache_path = canban_client::store::cache_path(&c2_dir, "remote-a");
        let c2_hosts_path = c2_dir.join("hosts.json");

        world.partition("ui-client-2", "remote-a");
        world.wait_until(45_000, |w| {
            Ok(w.client_host_summaries_on("ui-client-2")
                .iter()
                .find(|s| s.id == "remote-a")
                .is_some_and(|s| !s.is_connected()))
        })?;
        let c2_pid = world
            .client_merged_snapshot_on("ui-client-2")?
            .projects
            .into_iter()
            .find(|p| unqualified_entity_id(&p.id) == raw_pid)
            .context("ui-client-2 missing project before offline queue")?
            .id;
        let c2_cid_d = world
            .client_merged_snapshot_on("ui-client-2")?
            .cards
            .into_iter()
            .find(|c| unqualified_entity_id(&c.id) == raw_cid_d)
            .context("ui-client-2 missing Card D before offline queue")?
            .id;
        let _ = world.client_call_on(
            "ui-client-2",
            "comment.add",
            json!({
                "card_id": c2_cid_d,
                "body": format!("doomed-before-power-loss-truncation-{seed}"),
                "request_key": format!("trunc-outbox-{seed}"),
            }),
            Some(&c2_pid),
        )?;
        ensure!(
            c2_outbox_path.exists() && c2_hosts_path.exists(),
            "Expected ui-client-2 outbox & hosts.json on disk before crash"
        );

        // Crash #1: truncate `.outbox.json` and snapshot cache while keeping `hosts.json` intact.
        world.crash_client_named("ui-client-2")?;
        std::fs::write(
            &c2_outbox_path,
            br#"{"ops":[{"id":"truncated-mid-write","host_id":"remote-a""#,
        )?;
        std::fs::write(&c2_cache_path, br#"{"saved_at":1,"snapshot":{"cards":["#)?;
        world.repair("ui-client-2", "remote-a");
        world.bounce_client_named("ui-client-2")?;
        world.heal_and_quiesce(20_000)?;
        ensure!(
            world.client_sync_items_on("ui-client-2").is_empty(),
            "Corrupt .outbox.json must recover to empty queue without stuck items"
        );

        // Crash #2: truncate `hosts.json` AND `.outbox.json` together, bounce `"ui-client-2"`,
        // and verify clean reload + fresh live mutation from `"ui-client-2"` succeeds!
        world.crash_client_named("ui-client-2")?;
        std::fs::write(
            &c2_hosts_path,
            br#"{"hosts":[{"id":"remote-a","name":"Truncated"#,
        )?;
        std::fs::write(&c2_outbox_path, b"\x00\xff\xfecorrupt-outbox")?;
        world.bounce_client_named("ui-client-2")?;
        world.heal_and_quiesce(20_000)?;

        let recovered_body = format!("post-corrupt-reload-comment-{seed}");
        let c2_pid_post = world
            .client_merged_snapshot_on("ui-client-2")?
            .projects
            .into_iter()
            .find(|p| unqualified_entity_id(&p.id) == raw_pid)
            .context("ui-client-2 missing project after corrupt hosts.json recovery")?
            .id;
        let c2_cid_post = world
            .client_merged_snapshot_on("ui-client-2")?
            .cards
            .into_iter()
            .find(|c| unqualified_entity_id(&c.id) == raw_cid_d)
            .context("ui-client-2 missing Card D after corrupt hosts.json recovery")?
            .id;
        let _ = world.client_call_on(
            "ui-client-2",
            "comment.add",
            json!({
                "card_id": c2_cid_post,
                "body": recovered_body,
                "request_key": format!("post-corrupt-ok-{seed}"),
            }),
            Some(&c2_pid_post),
        )?;
        oracle.record_committed_comment("remote-a", &raw_cid_d, recovered_body);
        let hosts_text = std::fs::read_to_string(&c2_hosts_path)?;
        let _: serde_json::Value =
            serde_json::from_str(&hosts_text).context("Recovered hosts.json is not valid JSON")?;
        world.hit("storage.corrupt_outbox_recovery");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
