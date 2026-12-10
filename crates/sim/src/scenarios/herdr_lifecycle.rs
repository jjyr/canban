//! Scenario #6 — Interactive `canban-pty` / Herdr shell terminal lifecycle & standalone Git workbench:
//! - Interactive shell `terminal.create` / `terminal.read` / `terminal.send` / `terminal.close`
//!   routed across `local-server` and `remote-a` via `MultiHostClient`.
//! - `herdr.set_offline(true)` outage & recovery without losing live shell records.
//! - `AppServer` `bounce_server` live-shell reattach.
//! - Herdr Core restart (`core.id` change) reconciliation.
//! - Standalone Git workbench verification (`super::standalone_git::verify`).
use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::unqualified_entity_id;
use serde_json::json;
use std::time::Duration;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "herdr_lifecycle");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 18;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // 1. Create a project on `remote-a` and launch an interactive shell terminal.
        let dir = world.project_dir(&format!("herdr-shell-{seed}"))?;
        let proj = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Herdr Shell Project {seed}"),
                "directory": dir,
            }),
            None,
        )?;
        let pid = proj["id"].as_str().context("project id")?.to_owned();

        let created = world.client_call(
            "terminal.create",
            json!({
                "project_id": pid,
                "name": "Interactive Shell",
                "cwd": dir,
            }),
            Some(&pid),
        )?;
        let tid = created["id"]
            .as_str()
            .or_else(|| created["terminal"]["id"].as_str())
            .context("terminal.create missing id")?
            .to_owned();
        let raw_tid = unqualified_entity_id(&tid).to_owned();

        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.terminals.iter().any(|t| {
                t.id == raw_tid
                    && t.agent.is_none()
                    && t.runtime
                        .as_ref()
                        .is_some_and(|r| r.state == "running" && r.terminal.is_some())
            }))
        })?;
        let herdr_addr = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .terminals
            .into_iter()
            .find(|t| t.id == raw_tid)
            .and_then(|t| t.runtime.and_then(|r| r.terminal))
            .context("shell terminal missing herdr address")?;

        // 2. Output capture via `terminal.read` + input via `terminal.send`.
        let marker = format!("SIM_SHELL_LINE_{seed}");
        world
            .herdr("remote-a")
            .unwrap()
            .append_output(&herdr_addr, [marker.as_str()]);
        let read_res = world.client_call(
            "execution.output",
            json!({ "terminal_id": tid, "lines": 200 }),
            Some(&pid),
        )?;
        ensure!(
            read_res.to_string().contains(&marker),
            "execution.output did not return SimHerdr output marker '{marker}': {read_res}"
        );
        let _ = world.client_call(
            "terminal.send",
            json!({ "terminal_id": tid, "text": "echo hi\n" }),
            Some(&pid),
        )?;
        world.hit("herdr.output_capture");
        oracle.check_step_invariants(world)?;

        // 3. `herdr.set_offline(true)` outage & clean recovery.
        let herdr_a = world.herdr("remote-a").unwrap();
        herdr_a.set_offline(true);
        world.advance(Duration::from_millis(600))?;
        herdr_a.set_offline(false);
        world.advance(Duration::from_millis(600))?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .terminals
                .iter()
                .any(|t| t.id == raw_tid),
            "Interactive shell disappeared across transient Herdr outage"
        );
        world.hit("herdr.offline_recovery");

        // 4. `AppServer` `bounce_server` live-shell reattach.
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(15_000)?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .terminals
                .iter()
                .any(|t| t.id == raw_tid),
            "Interactive shell did not survive AppServer bounce"
        );
        world.hit("herdr.appserver_bounce_reattach");

        // 5. Close interactive shell cleanly, plus verify Herdr core restart (`core.id` change).
        let _ = world.client_call("terminal.close", json!({ "terminal_id": tid }), Some(&pid))?;
        world
            .herdr("remote-a")
            .unwrap()
            .restart_core(format!("core-restarted-{seed}"));
        world.advance(Duration::from_millis(500))?;
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        // 6. Standalone Git workbench verification (`herdr.standalone_git_workbench`).
        super::standalone_git::verify(world)?;

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
