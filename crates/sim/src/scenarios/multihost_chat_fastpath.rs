//! Named DST scenario: `multihost_chat_fastpath`.
//!
//! Verifies multi-host chat thread fast-path (non-blocking 1-RTT completion) and
//! deterministic host routing under high `SimNet` latency (700ms–1150ms RTT) and
//! mismatched `active_project_id`:
//! 1. `chat.thread.create`, `chat.thread.update` (rename/archive), `chat.thread.delete`,
//!    and `chat.mark_read` against remote `devpc` complete in 1 RTT without blocking on
//!    a synchronous `refresh_host_now_async()` snapshot pull.
//! 2. Immediate follow-up `chat.messages.list`, `chat.send`, `chat.mark_read`,
//!    `chat.thread.update(archived: true)`, and `chat.thread.delete` with mismatched
//!    `active_project_id` NEVER fail with `Chat thread not found`.
//! 3. `local` threads created/operated with `active_project_id` pointing at a `devpc`
//!    project stay pinned to `local` with zero remote RTT and zero misrouting.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::json;

use crate::{
    oracle::InvariantOracle,
    oracle_bots::check_bots_invariants,
    scenarios::finalize_digest,
    world::{PRIMARY_CLIENT, SimWorldConfig, run_with_world},
};

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "multihost_chat_fastpath");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Wait for local + devpc to connect and sync initial snapshots.
        world.heal_and_quiesce(15_000)?;

        let local_dir = world.project_dir("fastpath-local")?;
        let local_proj_res = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Local Fastpath Project",
                "directory": local_dir,
            }),
            None,
        )?;
        let local_proj = local_proj_res["id"]
            .as_str()
            .context("local project.create missing id")?
            .to_owned();

        let devpc_dir = world.project_dir("fastpath-devpc")?;
        let devpc_proj_res = world.client_call(
            "project.create",
            json!({
                "host_id": "devpc",
                "name": "DevPC Fastpath Project",
                "directory": devpc_dir,
            }),
            None,
        )?;
        let devpc_proj = devpc_proj_res["id"]
            .as_str()
            .context("devpc project.create missing id")?
            .to_owned();

        world.heal_and_quiesce(15_000)?;

        // Inject extreme WAN SimNet latency on ui-client <-> devpc:
        // one-way 1_500..=15_000ms => RTT 3_000..=30_000ms (pure virtual SimClock time).
        let one_way_ms = 1_500 + (seed % 10) * 1_500;
        let rtt_ms = one_way_ms * 2;
        // Strict 1-RTT upper bound (< 2 RTTs): if `refresh_host_now_async()` ran synchronously
        // before returning, elapsed time would be >= 2 * rtt_ms and this oracle MUST fail.
        let max_single_rtt_ms = rtt_ms + one_way_ms;
        let min_single_rtt_ms = rtt_ms.saturating_sub(50);

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(one_way_ms));

        // -----------------------------------------------------------------
        // 1. Remote `devpc` thread lifecycle under high RTT + mismatched `active_project_id = local_proj`
        // -----------------------------------------------------------------
        let t0 = world.now_ms();
        let created = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "High-Latency DevPC Thread",
            }),
            Some(&local_proj),
        )?;
        let create_elapsed = world.now_ms().saturating_sub(t0);
        ensure!(
            create_elapsed >= min_single_rtt_ms && create_elapsed < max_single_rtt_ms,
            "chat.thread.create on devpc took {create_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms for rtt={rtt_ms}ms)"
        );
        let remote_tid = created["thread"]["id"]
            .as_str()
            .context("chat.thread.create missing thread.id")?
            .to_owned();
        world.hit("multihost_chat_fastpath.high_latency_single_rtt_create");

        // Immediate follow-up `chat.messages.list` with mismatched active_project_id (no quiesce!).
        let t_list = world.now_ms();
        let list_res = world
            .client_call(
                "chat.messages.list",
                json!({ "thread_id": remote_tid, "limit": 20 }),
                Some(&local_proj),
            )
            .with_context(|| {
                format!(
                    "immediate chat.messages.list failed for remote thread '{remote_tid}' with active_project_id='{local_proj}'"
                )
            })?;
        let list_elapsed = world.now_ms().saturating_sub(t_list);
        ensure!(
            list_res["messages"].is_array(),
            "chat.messages.list missing messages array: {list_res}"
        );
        ensure!(
            list_elapsed >= min_single_rtt_ms && list_elapsed < max_single_rtt_ms,
            "chat.messages.list on devpc took {list_elapsed}ms (expected 1 RTT < {max_single_rtt_ms}ms)"
        );

        // Immediate follow-up `chat.send` with mismatched active_project_id.
        let send_res = world
            .client_call(
                "chat.send",
                json!({
                    "thread_id": remote_tid,
                    "text": "fastpath-probe-message",
                    "client_request_key": format!("fastpath-send-{seed}-1"),
                    "trigger_turn": false,
                }),
                Some(&local_proj),
            )
            .with_context(|| {
                format!(
                    "immediate chat.send failed for remote thread '{remote_tid}' with active_project_id='{local_proj}'"
                )
            })?;
        ensure!(
            send_res["message"]["id"].is_string(),
            "chat.send missing message.id: {send_res}"
        );

        // Immediate follow-up `chat.mark_read` must complete in 1 RTT.
        let t_read = world.now_ms();
        let read_res = world
            .client_call(
                "chat.mark_read",
                json!({
                    "thread_id": remote_tid,
                    "last_read_sequence": 1,
                }),
                Some(&local_proj),
            )
            .context("immediate chat.mark_read failed on devpc")?;
        let read_elapsed = world.now_ms().saturating_sub(t_read);
        let read_seq = read_res["read_cursor"]["last_read_sequence"]
            .as_u64()
            .or_else(|| read_res["last_read_sequence"].as_u64());
        ensure!(
            read_seq == Some(1),
            "chat.mark_read unexpected response: {read_res}"
        );
        ensure!(
            read_elapsed >= min_single_rtt_ms && read_elapsed < max_single_rtt_ms,
            "chat.mark_read on devpc took {read_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        // Immediate follow-up `chat.thread.update` (rename) must complete in 1 RTT.
        let t_rename = world.now_ms();
        let renamed = world
            .client_call(
                "chat.thread.update",
                json!({
                    "thread_id": remote_tid,
                    "title": "Renamed DevPC Thread",
                }),
                Some(&local_proj),
            )
            .context("immediate chat.thread.update (rename) failed on devpc")?;
        let rename_elapsed = world.now_ms().saturating_sub(t_rename);
        ensure!(
            renamed["thread"]["title"].as_str() == Some("Renamed DevPC Thread"),
            "chat.thread.update rename unexpected response: {renamed}"
        );
        ensure!(
            rename_elapsed >= min_single_rtt_ms && rename_elapsed < max_single_rtt_ms,
            "chat.thread.update (rename) on devpc took {rename_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        // Immediate follow-up `chat.thread.update` (archive) must complete in 1 RTT.
        let t_arch = world.now_ms();
        let archived = world
            .client_call(
                "chat.thread.update",
                json!({
                    "thread_id": remote_tid,
                    "archived": true,
                }),
                Some(&local_proj),
            )
            .context("immediate chat.thread.update (archive) failed on devpc")?;
        let arch_elapsed = world.now_ms().saturating_sub(t_arch);
        ensure!(
            archived["thread"]["archived"].as_bool() == Some(true),
            "chat.thread.update archive unexpected response: {archived}"
        );
        ensure!(
            arch_elapsed >= min_single_rtt_ms && arch_elapsed < max_single_rtt_ms,
            "chat.thread.update (archive) on devpc took {arch_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );
        world.hit("multihost_chat_fastpath.high_latency_single_rtt_update_and_read");

        // Verify message persisted on devpc via immediate `chat.messages.list`.
        let list_after = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": remote_tid, "limit": 20 }),
            Some(&local_proj),
        )?;
        let msgs = list_after["messages"]
            .as_array()
            .context("messages must be an array")?;
        ensure!(
            msgs.len() == 1,
            "expected 1 message on remote thread '{remote_tid}', got {}",
            msgs.len()
        );

        // Immediate follow-up `chat.thread.delete` must complete in 1 RTT.
        let t_del = world.now_ms();
        let deleted = world
            .client_call(
                "chat.thread.delete",
                json!({ "thread_id": remote_tid }),
                Some(&local_proj),
            )
            .context("immediate chat.thread.delete failed on devpc")?;
        let del_elapsed = world.now_ms().saturating_sub(t_del);
        ensure!(
            deleted["deleted"].as_bool() == Some(true),
            "chat.thread.delete unexpected response: {deleted}"
        );
        ensure!(
            del_elapsed >= min_single_rtt_ms && del_elapsed < max_single_rtt_ms,
            "chat.thread.delete on devpc took {del_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );
        world.hit("multihost_chat_fastpath.high_latency_single_rtt_delete");

        // -----------------------------------------------------------------
        // 2. Scope-routed remote thread creation (NO explicit `host_id`) with mismatched `active_project_id`
        // -----------------------------------------------------------------
        let t_scope = world.now_ms();
        let scoped_created = world.client_call(
            "chat.thread.create",
            json!({
                "scope_id": devpc_proj,
                "title": "Scope-Routed DevPC Thread",
            }),
            Some(&local_proj),
        )?;
        let scope_elapsed = world.now_ms().saturating_sub(t_scope);
        ensure!(
            scope_elapsed >= min_single_rtt_ms && scope_elapsed < max_single_rtt_ms,
            "scope-routed chat.thread.create took {scope_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );
        let scoped_tid = scoped_created["thread"]["id"]
            .as_str()
            .context("scope-routed chat.thread.create missing thread.id")?
            .to_owned();

        // Immediate follow-ups with mismatched active_project_id.
        let _ = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": scoped_tid, "limit": 10 }),
            Some(&local_proj),
        )?;
        let _ = world.client_call(
            "chat.thread.update",
            json!({ "thread_id": scoped_tid, "archived": true }),
            Some(&local_proj),
        )?;
        let _ = world.client_call(
            "chat.thread.delete",
            json!({ "thread_id": scoped_tid }),
            Some(&local_proj),
        )?;
        world.hit("multihost_chat_fastpath.mismatched_active_project_immediate_followup");

        // -----------------------------------------------------------------
        // 3. Local thread creation & follow-ups while `active_project_id = devpc_proj`
        // -----------------------------------------------------------------
        let t_local = world.now_ms();
        let local_created = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "local",
                "scope_id": local_proj,
                "title": "Local Thread Under Remote Active Project",
            }),
            Some(&devpc_proj),
        )?;
        let local_elapsed = world.now_ms().saturating_sub(t_local);
        ensure!(
            local_elapsed < one_way_ms,
            "local chat.thread.create took {local_elapsed}ms (must NOT incur remote RTT >= {rtt_ms}ms)"
        );
        let local_tid = local_created["thread"]["id"]
            .as_str()
            .context("local chat.thread.create missing thread.id")?
            .to_owned();

        let t_local_ops = world.now_ms();
        let _ = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": local_tid, "limit": 10 }),
            Some(&devpc_proj),
        )?;
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": local_tid,
                "text": "local-thread-under-remote-active",
                "client_request_key": format!("fastpath-local-send-{seed}-1"),
                "trigger_turn": false,
            }),
            Some(&devpc_proj),
        )?;
        let _ = world.client_call(
            "chat.mark_read",
            json!({ "thread_id": local_tid, "last_read_sequence": 1 }),
            Some(&devpc_proj),
        )?;
        let _ = world.client_call(
            "chat.thread.update",
            json!({ "thread_id": local_tid, "archived": true }),
            Some(&devpc_proj),
        )?;
        let _ = world.client_call(
            "chat.thread.delete",
            json!({ "thread_id": local_tid }),
            Some(&devpc_proj),
        )?;
        let local_ops_elapsed = world.now_ms().saturating_sub(t_local_ops);
        ensure!(
            local_ops_elapsed < one_way_ms,
            "5 local follow-up chat RPCs took {local_ops_elapsed}ms (must stay local, < {one_way_ms}ms)"
        );
        world.hit("multihost_chat_fastpath.local_routing_under_remote_active_project");

        // -----------------------------------------------------------------
        // 4. Extreme 30,000ms RTT spike probe (15,000ms one-way) — verifies
        //    1-RTT fast-path and routing still hold at 30s WAN latency without
        //    blocking on full snapshot sync or slowing down wall-clock DST.
        // -----------------------------------------------------------------
        let extreme_one_way_ms = 15_000u64;
        let extreme_rtt_ms = extreme_one_way_ms * 2;
        world.set_link_latency(
            PRIMARY_CLIENT,
            "devpc",
            Duration::from_millis(extreme_one_way_ms),
        );
        let t_extreme = world.now_ms();
        let extreme_created = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "Extreme 30s RTT Thread",
            }),
            Some(&local_proj),
        )?;
        let extreme_create_elapsed = world.now_ms().saturating_sub(t_extreme);
        ensure!(
            extreme_create_elapsed >= extreme_rtt_ms.saturating_sub(100)
                && extreme_create_elapsed < extreme_rtt_ms + extreme_one_way_ms,
            "30s-RTT chat.thread.create took {extreme_create_elapsed}ms (expected 1 RTT ~{extreme_rtt_ms}ms)"
        );
        let extreme_tid = extreme_created["thread"]["id"]
            .as_str()
            .context("extreme 30s RTT chat.thread.create missing thread.id")?
            .to_owned();
        let t_extreme_arch = world.now_ms();
        let _ = world.client_call(
            "chat.thread.update",
            json!({ "thread_id": extreme_tid, "archived": true }),
            Some(&local_proj),
        )?;
        let extreme_arch_elapsed = world.now_ms().saturating_sub(t_extreme_arch);
        ensure!(
            extreme_arch_elapsed >= extreme_rtt_ms.saturating_sub(100)
                && extreme_arch_elapsed < extreme_rtt_ms + extreme_one_way_ms,
            "30s-RTT chat.thread.update(archive) took {extreme_arch_elapsed}ms (expected 1 RTT ~{extreme_rtt_ms}ms)"
        );
        world.hit("multihost_chat_fastpath.extreme_30s_rtt_single_rtt");

        // Restore low latency and quiesce to verify full client-server convergence & invariants.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        check_bots_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
