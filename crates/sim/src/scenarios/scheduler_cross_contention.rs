//! Scenario #18 — Framed Local Transport (`AppServer::serve_local_stream` over `turmoil::net`),
//! Outbox Truncation Failpoint (`FP_OUTBOX_MID_WRITE_TRUNCATE`), Storage Faults (`SQLITE_BUSY` /
//! `SQLITE_IOERR`), Read-Your-Writes & At-Most-Once Oracles, and Natural Quiesce Recovery.
use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{PRIMARY_CLIENT, SimWorldConfig, StorageFaultKind, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::{FP_OUTBOX_MID_WRITE_TRUNCATE, FailpointAction};
use serde_json::json;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "scheduler_cross_contention");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.framed_local_transport = true;
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 16;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let dir_local = world.project_dir(&format!("s18-local-{seed}"))?;
        let proj_local = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": format!("S18 Local Framed {seed}"),
                "directory": dir_local,
            }),
            None,
        )?;
        let pid_local = proj_local["id"]
            .as_str()
            .context("local project id")?
            .to_owned();

        let dir_remote = world.project_dir(&format!("s18-remote-{seed}"))?;
        let proj_remote = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("S18 Remote {seed}"),
                "directory": dir_remote,
            }),
            None,
        )?;
        let pid_remote = proj_remote["id"]
            .as_str()
            .context("remote project id")?
            .to_owned();

        // 1. Outbox mid-write truncation failpoint (`FP_OUTBOX_MID_WRITE_TRUNCATE`) + bounce quarantine.
        world.crash_server("remote-a")?;
        world.wait_until(15_000, |w| {
            Ok(w.client_host_summaries()
                .iter()
                .find(|s| s.id == "remote-a")
                .is_some_and(|s| !s.is_connected()))
        })?;
        world.partition(PRIMARY_CLIENT, "remote-a");
        let fp_client = world.client_failpoints(PRIMARY_CLIENT);
        fp_client.arm(
            FP_OUTBOX_MID_WRITE_TRUNCATE,
            FailpointAction::FailOnce(FP_OUTBOX_MID_WRITE_TRUNCATE.into()),
        );
        let fp5_err = world
            .client_call(
                "card.create",
                json!({
                    "project_id": pid_remote,
                    "title": format!("FP5 Torn Outbox Card ({seed})"),
                    "request_key": format!("s18-fp5-outbox-{seed}"),
                }),
                Some(&pid_remote),
            )
            .expect_err("Offline remote write with armed FP #5 must return truncation error");
        ensure!(
            format!("{fp5_err:#}").contains(FP_OUTBOX_MID_WRITE_TRUNCATE),
            "Expected FP #5 error string, got: {fp5_err:#}"
        );
        ensure!(
            fp_client.stats_for(FP_OUTBOX_MID_WRITE_TRUNCATE).fired >= 1,
            "FP #5 must have fired"
        );

        world.bounce_client()?;
        ensure!(
            world.client_sync_items().is_empty(),
            "Quarantined torn outbox must not leave wedged sync items"
        );
        world.repair(PRIMARY_CLIENT, "remote-a");
        world.bounce_server("remote-a")?;

        // 2. Storage Faults (Busy on local + IoError on remote-a) + At-Most-Once + RYW.
        let busy_key = format!("s18-busy-card-{seed}");
        let busy_title = format!("Storage Busy Retry Card ({seed})");
        world
            .storage_faults("local")
            .unwrap()
            .inject_next(StorageFaultKind::Busy);
        let busy_err = world
            .client_call(
                "card.create",
                json!({
                    "project_id": pid_local,
                    "title": busy_title,
                    "request_key": busy_key,
                }),
                Some(&pid_local),
            )
            .expect_err("Injected SQLITE_BUSY must fail cleanly");
        ensure!(
            format!("{busy_err:#}").contains("SQLITE_BUSY"),
            "Expected SQLITE_BUSY, got: {busy_err:#}"
        );
        oracle.record_request_key_attempt_with_marker(
            "local",
            &busy_key,
            "card.create",
            false,
            busy_title.clone(),
        );
        let busy_ok = world.client_call(
            "card.create",
            json!({
                "project_id": pid_local,
                "title": busy_title,
                "request_key": busy_key,
            }),
            Some(&pid_local),
        )?;
        oracle.observe_write_receipt(PRIMARY_CLIENT, "local", &busy_ok)?;
        oracle.record_committed_card(
            "local-server",
            busy_ok["id"].as_str().unwrap(),
            &pid_local,
            busy_ok["revision"].as_u64().unwrap_or(1),
        );
        oracle.record_request_key_attempt_with_marker(
            "local",
            &busy_key,
            "card.create",
            true,
            busy_title,
        );

        // 3. Natural unassisted reconnect of `"remote-a"` after partition repair + bounce_client!
        world.quiesce_natural(25_000)?;
        world.hit("sched_contention.natural_quiesce");

        // 4. Inject SQLITE_IOERR on `"remote-a"` + idempotent retry + replay!
        let io_key = format!("s18-ioerr-card-{seed}");
        let io_id = format!("s18-ioerr-id-{seed}");
        let io_title = format!("Storage IOERR Retry Card ({seed})");
        let io_payload = json!({
            "id": io_id,
            "project_id": pid_remote,
            "title": io_title,
            "request_key": io_key,
        });
        world
            .storage_faults("remote-a")
            .unwrap()
            .inject_next(StorageFaultKind::IoError);
        let io_err = world
            .client_call("card.create", io_payload.clone(), Some(&pid_remote))
            .expect_err("Injected SQLITE_IOERR must fail cleanly");
        ensure!(
            format!("{io_err:#}").contains("SQLITE_IOERR"),
            "Expected SQLITE_IOERR, got: {io_err:#}"
        );
        oracle.record_request_key_attempt_with_marker(
            "remote-a",
            &io_key,
            "card.create",
            false,
            io_title.clone(),
        );
        let io_ok = world.client_call("card.create", io_payload, Some(&pid_remote))?;
        oracle.observe_write_receipt(PRIMARY_CLIENT, "remote-a", &io_ok)?;
        oracle.record_committed_card(
            "remote-a",
            io_ok["id"].as_str().unwrap(),
            &pid_remote,
            io_ok["revision"].as_u64().unwrap_or(1),
        );
        oracle.record_request_key_attempt_with_marker(
            "remote-a",
            &io_key,
            "card.create",
            true,
            io_title,
        );

        // 5. Framed local restart (`bounce_server("local")`) with an in-flight framed RPC!
        let inflight_local = world.client_spawn(
            "card.update",
            json!({
                "card_id": busy_ok["id"],
                "revision": busy_ok["revision"],
                "body": format!("Framed Local Mid-Bounce Update ({seed})"),
                "request_key": format!("s18-local-mid-bounce-{seed}"),
            }),
            Some(&pid_local),
        )?;
        world.bounce_server("local")?;
        let _ = world.await_call(inflight_local, 10_000);
        world.quiesce_natural(20_000)?;

        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
