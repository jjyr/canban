//! Scenario #7 — Manual Shell Immunity & Legacy PTY-Agent Rejection:
//! Verifies that built-in manual `>_ Shell` terminals survive idle time and server bounces
//! without unsolicited input or idle reclamation, while removed legacy PTY-agent RPCs
//! (`terminal.create` with `agent: true`, `card.adopt`) are rejected cleanly.
use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Result, ensure};
use serde_json::json;
use std::time::Duration;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "reclaim");
    cfg.remote_hosts = vec!["remote-a".into()];

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let dir = world.project_dir("reclaim-proj")?;
        let proj = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Reclaim Proj", "directory": dir }),
            None,
        )?;
        let pid = proj["id"].as_str().unwrap().to_owned();

        let _ = world.client_call(
            "scheduler.configure",
            json!({ "idle_minutes": 1 }),
            Some(&pid),
        )?;

        let card = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": "Shell Immunity Card" }),
            Some(&pid),
        )?;
        let cid = card["id"].as_str().unwrap().to_owned();

        // Phase A: Legacy PTY-agent creation & card.adopt are cleanly rejected.
        ensure!(
            world
                .client_call(
                    "terminal.create",
                    json!({
                        "project_id": pid,
                        "agent": true,
                        "profile_id": "codex",
                        "name": "Legacy Agent PTY",
                    }),
                    Some(&pid),
                )
                .is_err(),
            "terminal.create(agent: true) must be rejected after PTY-agent removal"
        );
        ensure!(
            world
                .client_call(
                    "card.adopt",
                    json!({ "card_id": cid, "stage": "develop" }),
                    Some(&pid),
                )
                .is_err(),
            "card.adopt must be rejected after PTY-agent removal"
        );
        world.hit("reclaim.legacy_pty_agent_rejected");

        // Phase B: Manual Shell terminal is completely immune to idle reclamation and
        // survives a server bounce intact.
        let shell = world.client_call(
            "terminal.create",
            json!({ "project_id": pid, "name": "Manual Shell" }),
            Some(&pid),
        )?;
        let shell_tid = shell["id"].as_str().unwrap().to_owned();
        let raw_shell_tid = canban_types::split_qualified_host_id(&shell_tid)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| shell_tid.clone());
        world.advance(Duration::from_secs(2))?;
        let herdr = world.herdr("remote-a").unwrap();
        let shell_addr = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .terminals
            .into_iter()
            .find(|t| t.id == raw_shell_tid)
            .and_then(|t| t.runtime.and_then(|r| r.terminal))
            .expect("Manual shell missing runtime terminal binding");

        world.bounce_server("remote-a")?;
        world.advance(Duration::from_millis(500))?;

        // Advance well past `idle_minutes` to verify manual Shell stays completely immune!
        for _ in 0..5 {
            world.advance(Duration::from_secs(60))?;
            oracle.check_step_invariants(world)?;
        }
        ensure!(
            !herdr.sent_inputs().iter().any(|s| s.terminal == shell_addr),
            "Manual Shell received unsolicited input!"
        );
        ensure!(
            !herdr.killed_terminals().contains(&shell_addr),
            "Manual Shell was killed by idle reclaimer!"
        );
        ensure!(herdr.terminal_addresses().contains(&shell_addr));
        world.hit("reclaim.manual_shell_immune");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
