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
use canban_types::{GLOBAL_PROJECT_ID, HostConnectionState, split_qualified_host_id};
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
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

        // Immediate follow-up `chat.send` (trigger_turn: false) with mismatched active_project_id
        // MUST complete in 1 RTT without blocking on a full snapshot refresh.
        let t_send = world.now_ms();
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
        let send_elapsed = world.now_ms().saturating_sub(t_send);
        ensure!(
            send_res["message"]["id"].is_string(),
            "chat.send missing message.id: {send_res}"
        );
        ensure!(
            send_elapsed >= min_single_rtt_ms && send_elapsed < max_single_rtt_ms,
            "chat.send (trigger_turn=false) on devpc took {send_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        // Immediate follow-up `chat.mark_read` must complete in 1 RTT.
        let t_read = world.now_ms();
        let read_res = world
            .client_call(
                "chat.mark_read",
                json!({
                    "thread_id": remote_tid,
                    "sequence": 1,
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
        // 1b. Strict 1-RTT fast-path for `chat.send (trigger_turn: true)`,
        //     `chat.steer`, and `chat.cancel` against remote `devpc` under high RTT.
        // -----------------------------------------------------------------
        let turn_created = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "High-Latency Turn Fastpath Thread",
            }),
            Some(&local_proj),
        )?;
        let turn_tid = turn_created["thread"]["id"]
            .as_str()
            .context("turn fastpath chat.thread.create missing thread.id")?
            .to_owned();

        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Fastpath streaming chunk 1" }
                })],
                cancel_race_yields: 32,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Fastpath steered chunk 2" }
                })],
                cancel_race_yields: 32,
                ..SimAcpScriptedTurn::default()
            });
        }

        let t_send_turn = world.now_ms();
        let send_turn_key = format!("fastpath-send-turn-{seed}");
        let send_turn_res = world
            .client_call(
                "chat.send",
                json!({
                    "thread_id": turn_tid,
                    "text": "fastpath-trigger-turn-prompt",
                    "client_request_key": send_turn_key,
                    "trigger_turn": true,
                }),
                Some(&local_proj),
            )
            .context("chat.send (trigger_turn=true) failed on devpc")?;
        let send_turn_elapsed = world.now_ms().saturating_sub(t_send_turn);
        ensure!(
            send_turn_res["message"]["id"].is_string(),
            "chat.send (trigger_turn=true) missing message.id: {send_turn_res}"
        );
        ensure!(
            send_turn_elapsed >= min_single_rtt_ms && send_turn_elapsed < max_single_rtt_ms,
            "chat.send (trigger_turn=true) on devpc took {send_turn_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );
        // Item #8 strict virtual-clock bound: agent MUST receive `session/prompt` within
        // `one_way_ms + 50ms` of `t_send_turn` (no extra RTT or blocking git subprocess before ACP!).
        if let Some(acp) = world.acp("devpc") {
            let prompt_tel = acp
                .prompt_telemetry()
                .into_iter()
                .find(|t| t.client_request_key.as_deref() == Some(send_turn_key.as_str()));
            if let Some(tel) = prompt_tel {
                let agent_recv_delay = tel.prompt_received_at_ms.saturating_sub(t_send_turn);
                ensure!(
                    agent_recv_delay <= one_way_ms + 50,
                    "Item #8 ZERO-EXTRA-DELAY VIOLATION (multihost_chat_fastpath): t_agent_received - t_user_send = {agent_recv_delay}ms > one_way_ms({one_way_ms}) + 50ms"
                );
                world.hit("multihost_chat_fastpath.agent_received_zero_extra_delay");
            }
        }

        let t_steer = world.now_ms();
        let steer_res = world
            .client_call(
                "chat.steer",
                json!({
                    "thread_id": turn_tid,
                    "text": "fastpath-steer-prompt",
                    "client_request_key": format!("fastpath-steer-{seed}"),
                }),
                Some(&local_proj),
            )
            .context("chat.steer failed on devpc")?;
        let steer_elapsed = world.now_ms().saturating_sub(t_steer);
        ensure!(
            steer_res["message"]["id"].is_string(),
            "chat.steer missing message.id: {steer_res}"
        );
        ensure!(
            steer_elapsed >= min_single_rtt_ms && steer_elapsed < max_single_rtt_ms,
            "chat.steer on devpc took {steer_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        let t_cancel = world.now_ms();
        let cancel_res = world
            .client_call(
                "chat.cancel",
                json!({ "thread_id": turn_tid }),
                Some(&local_proj),
            )
            .context("chat.cancel failed on devpc")?;
        let cancel_elapsed = world.now_ms().saturating_sub(t_cancel);
        ensure!(
            cancel_res.is_object(),
            "chat.cancel unexpected response: {cancel_res}"
        );
        ensure!(
            cancel_elapsed >= min_single_rtt_ms && cancel_elapsed < max_single_rtt_ms,
            "chat.cancel on devpc took {cancel_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );
        world.hit("multihost_chat_fastpath.high_latency_single_rtt_send_steer_cancel");

        let _ = world.client_call(
            "chat.thread.delete",
            json!({ "thread_id": turn_tid }),
            Some(&local_proj),
        )?;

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
        // 3b. Real end-to-end per-machine General routing & merge_remote_snapshot:
        //     (a) Local General (`project_id: "__global"`, `host_id: "local"`) under remote `active_project_id`
        //     (b) Remote General (`project_id: "__global"`, `host_id: "devpc"`) under local `active_project_id`
        // -----------------------------------------------------------------
        let t_local_gen = world.now_ms();
        let local_gen_created = world.client_call(
            "chat.thread.create",
            json!({
                "project_id": GLOBAL_PROJECT_ID,
                "host_id": "local",
                "title": "Real Local General Under Remote Active",
            }),
            Some(&devpc_proj),
        )?;
        let local_gen_elapsed = world.now_ms().saturating_sub(t_local_gen);
        ensure!(
            local_gen_elapsed < one_way_ms,
            "local General chat.thread.create took {local_gen_elapsed}ms (must stay local < {one_way_ms}ms even when active_project_id is remote)"
        );
        let local_gen_tid = local_gen_created["thread"]["id"]
            .as_str()
            .context("local General chat.thread.create missing thread.id")?
            .to_owned();

        // Immediate follow-up on the new local General thread while active_project_id is still remote.
        let t_local_gen_ops = world.now_ms();
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": local_gen_tid,
                "text": "local-general-under-remote-active",
                "client_request_key": format!("fastpath-local-gen-send-{seed}-1"),
                "trigger_turn": false,
            }),
            Some(&devpc_proj),
        )?;
        let local_gen_msgs = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": local_gen_tid, "limit": 10 }),
            Some(&devpc_proj),
        )?;
        let local_gen_ops_elapsed = world.now_ms().saturating_sub(t_local_gen_ops);
        ensure!(
            local_gen_ops_elapsed < one_way_ms,
            "local General follow-ups took {local_gen_ops_elapsed}ms (must stay local < {one_way_ms}ms)"
        );
        ensure!(
            local_gen_msgs["messages"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()),
            "local General chat.messages.list returned empty messages: {local_gen_msgs}"
        );

        // Remote General creation while active_project_id points to local_proj.
        let t_remote_gen = world.now_ms();
        let remote_gen_created = world.client_call(
            "chat.thread.create",
            json!({
                "project_id": GLOBAL_PROJECT_ID,
                "host_id": "devpc",
                "title": "Real Remote General Under Local Active",
            }),
            Some(&local_proj),
        )?;
        let remote_gen_elapsed = world.now_ms().saturating_sub(t_remote_gen);
        ensure!(
            remote_gen_elapsed >= min_single_rtt_ms && remote_gen_elapsed <= max_single_rtt_ms,
            "remote General chat.thread.create took {remote_gen_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );
        let remote_gen_tid = remote_gen_created["thread"]["id"]
            .as_str()
            .context("remote General chat.thread.create missing thread.id")?
            .to_owned();

        // [B-ORACLE] Confirm authoritative server placement on real AppServers (zero cross-host misrouting).
        let local_srv_state = world.server_call("local-server", "app.state", json!({}))?;
        // [B-ORACLE] Confirm authoritative server placement on devpc AppServer.
        let devpc_srv_state = world.server_call("devpc", "app.state", json!({}))?;
        let srv_has_thread = |state: &Value, tid: &str| {
            state["snapshot"]["chat_threads"]
                .as_array()
                .or_else(|| state["chat_threads"].as_array())
                .is_some_and(|arr| arr.iter().any(|t| t["id"].as_str() == Some(tid)))
        };
        ensure!(
            srv_has_thread(&local_srv_state, &local_gen_tid)
                && !srv_has_thread(&devpc_srv_state, &local_gen_tid),
            "local General thread {local_gen_tid} must persist ONLY on local-server, not devpc"
        );
        ensure!(
            srv_has_thread(&devpc_srv_state, &remote_gen_tid)
                && !srv_has_thread(&local_srv_state, &remote_gen_tid),
            "remote General thread {remote_gen_tid} must persist ONLY on devpc, not local-server"
        );

        // Restore normal WAN latency briefly so `heal_and_quiesce` runs real `merge_remote_snapshot`
        // within `client_run_on`'s 15s virtual-time budget, then verify unqualified remote General
        // thread preserves host ownership via `entity_hosts` and groups strictly under `devpc`.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(20));
        world.heal_and_quiesce(15_000)?;
        let merged = world.client_merged_snapshot()?;
        ensure!(
            split_qualified_host_id(&remote_gen_tid).is_none(),
            "non-colliding remote General thread ID should stay unqualified after real AppServer create, got {remote_gen_tid:?}"
        );
        ensure!(
            merged.host_of(&local_gen_tid) == "local" && merged.host_of(&remote_gen_tid) == "devpc",
            "real merge_remote_snapshot must preserve host_of: local={} remote={}",
            merged.host_of(&local_gen_tid),
            merged.host_of(&remote_gen_tid),
        );
        let merged_hosts: Vec<_> = merged.client.host_summaries.values().cloned().collect();
        let mut gen_by_host: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for t in &merged.chat_threads {
            if !t.archived
                && t.owner.is_conversation()
                && canban_ui::chats::state::conversation_project_id(t)
                    .is_some_and(|pid| canban_ui::chats::state::is_global_project(&pid))
            {
                gen_by_host
                    .entry(merged.host_of(&t.id).to_owned())
                    .or_default()
                    .push(t.id.clone());
            }
        }
        let extra_hosts: Vec<String> = gen_by_host.keys().cloned().collect();
        let grouped = canban_ui::chats::group_chat_machines(
            &merged,
            &merged_hosts,
            extra_hosts,
            |hid, _| Some(gen_by_host.remove(hid).unwrap_or_default()),
            |p, _| Some(p.id.clone()),
        );
        let local_group = grouped
            .iter()
            .find(|m| m.host_id == "local")
            .context("grouped real merged snapshot missing local machine")?;
        let devpc_group = grouped
            .iter()
            .find(|m| m.host_id == "devpc")
            .context("grouped real merged snapshot missing devpc machine")?;
        ensure!(
            local_group
                .general
                .as_ref()
                .is_some_and(|ids| ids.contains(&local_gen_tid) && !ids.contains(&remote_gen_tid)),
            "local General group must contain only local_gen_tid, got {:?}",
            local_group.general
        );
        ensure!(
            devpc_group
                .general
                .as_ref()
                .is_some_and(|ids| ids.contains(&remote_gen_tid) && !ids.contains(&local_gen_tid)),
            "devpc General group must contain only remote_gen_tid, got {:?}",
            devpc_group.general
        );
        ensure!(
            canban_ui::chats::general_display_name(&merged, merged.host_of(&local_gen_tid))
                == "General"
                && canban_ui::chats::general_display_name(&merged, merged.host_of(&remote_gen_tid))
                    == format!("General · {}", merged.host_display_name("devpc")),
            "general_display_name on real merged snapshot failed"
        );
        world.hit("multihost_chat_fastpath.per_machine_general_e2e_routing");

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

        // -----------------------------------------------------------------
        // 5. Extreme WAN Handshake + Subscribe + Reconnect under 18s RTT
        //    (one_way_ms = 9_000 => 18_000ms RTT, strictly > old 10s Noise handshake
        //    and > old 15s subscribe handshake timeouts so reverting either fails).
        // -----------------------------------------------------------------
        let wan_reconn_one_way_ms = 9_000u64;
        let wan_reconn_rtt_ms = wan_reconn_one_way_ms * 2;
        world.set_link_latency(
            PRIMARY_CLIENT,
            "devpc",
            Duration::from_millis(wan_reconn_one_way_ms),
        );
        world.bounce_server("devpc")?;
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(180_000, |w| {
            Ok(w.client_host_summaries().into_iter().any(|s| {
                s.id == "devpc" && matches!(s.connection, HostConnectionState::Connected { .. })
            }))
        })?;
        // Verify follow-up RPC succeeds cleanly under 12s RTT without a disconnect loop.
        let t_wan_post = world.now_ms();
        let wan_thread = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "Post-WAN-Bounce Thread",
            }),
            Some(&local_proj),
        )?;
        let wan_post_elapsed = world.now_ms().saturating_sub(t_wan_post);
        ensure!(
            wan_post_elapsed >= wan_reconn_rtt_ms.saturating_sub(100)
                && wan_post_elapsed < wan_reconn_rtt_ms + wan_reconn_one_way_ms,
            "post-WAN-bounce chat.thread.create took {wan_post_elapsed}ms (expected 1 RTT ~{wan_reconn_rtt_ms}ms)"
        );
        let wan_tid = wan_thread["thread"]["id"]
            .as_str()
            .context("post-WAN-bounce chat.thread.create missing thread.id")?
            .to_owned();
        let _ = world.client_call(
            "chat.thread.delete",
            json!({ "thread_id": wan_tid }),
            Some(&local_proj),
        )?;
        let devpc_after_wan = world
            .client_host_summaries()
            .into_iter()
            .find(|s| s.id == "devpc")
            .context("missing devpc summary after WAN reconnect")?;
        ensure!(
            matches!(
                devpc_after_wan.connection,
                HostConnectionState::Connected { .. }
            ),
            "devpc entered disconnect loop after 12s-RTT reconnect: {:?}",
            devpc_after_wan.connection
        );
        world.hit("multihost_chat_fastpath.wan_handshake_subscribe_under_high_rtt");

        // -----------------------------------------------------------------
        // 6. `HostSummary.next_retry_at` lifecycle:
        //    partition devpc -> reconnect fails -> next_retry_at is Some(> now_ms)
        //    -> on_foreground() clears next_retry_at to None -> repair & reconnect.
        // -----------------------------------------------------------------
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.partition(PRIMARY_CLIENT, "devpc");
        world.bounce_server("devpc")?;
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(60_000, |w| {
            let now = w.now_ms();
            Ok(w.client_host_summaries().into_iter().any(|s| {
                s.id == "devpc" && s.next_retry_at.is_some_and(|deadline| deadline > now + 400)
            }))
        })?;
        let retry_summary = world
            .client_host_summaries()
            .into_iter()
            .find(|s| s.id == "devpc")
            .context("missing devpc summary while partitioned")?;
        let retry_deadline = retry_summary
            .next_retry_at
            .context("expected devpc next_retry_at to be Some while in retry backoff")?;
        ensure!(
            retry_deadline > world.now_ms(),
            "expected devpc next_retry_at ({retry_deadline}) > now_ms ({})",
            world.now_ms()
        );
        // Subscribe to client events while devpc is parked in backoff (`deadline > now + 400`),
        // then trigger `on_foreground()` and verify BOTH that `next_retry_at` clears immediately
        // to `None` AND that `AppEvent::Changed { topic: "host" }` is emitted for `"devpc"`.
        world.repair(PRIMARY_CLIENT, "devpc");
        let foreground_check = world.client_exec(30_000, |c| async move {
            let mut rx = c.subscribe();
            c.on_foreground();
            let cleared = c
                .host_summaries()
                .into_iter()
                .find(|s| s.id == "devpc")
                .is_some_and(|s| s.next_retry_at.is_none());
            let mut emitted_host_event = false;
            tokio::task::yield_now().await;
            while let Ok(ev) = rx.try_recv() {
                if let canban_client::ClientEvent::Host { host_id, event } = ev
                    && host_id == "devpc"
                    && matches!(event, canban_types::AppEvent::Changed { topic: "host", .. })
                {
                    emitted_host_event = true;
                }
            }
            Ok(json!({
                "cleared": cleared,
                "emitted_host_event": emitted_host_event,
            }))
        })?;
        ensure!(
            foreground_check["cleared"] == Value::Bool(true),
            "expected on_foreground() to immediately clear devpc next_retry_at to None"
        );
        ensure!(
            foreground_check["emitted_host_event"] == Value::Bool(true),
            "expected on_foreground() to emit AppEvent::Changed {{ topic: \"host\" }} for devpc"
        );
        let cleared_summary = world
            .client_host_summaries()
            .into_iter()
            .find(|s| s.id == "devpc")
            .context("missing devpc summary after on_foreground")?;
        ensure!(
            cleared_summary.next_retry_at.is_none(),
            "expected devpc next_retry_at to remain None after on_foreground + repair, got {:?}",
            cleared_summary.next_retry_at
        );
        world.heal_and_quiesce(15_000)?;
        world.hit("multihost_chat_fastpath.next_retry_at_lifecycle");

        // -----------------------------------------------------------------
        // 7. Multi-host `channel.*` RPC routing (`channel.account.list`,
        //    `channel.account.create`, `channel.binding.upsert`, `channel.binding.delete`)
        //    targeting `devpc` while `active_project_id` points at `local`.
        // -----------------------------------------------------------------
        let ch_list = world.client_call(
            "channel.account.list",
            json!({ "host_id": "devpc" }),
            Some(&local_proj),
        )?;
        ensure!(
            ch_list["accounts"].is_array(),
            "channel.account.list on devpc missing accounts array: {ch_list}"
        );
        let ch_acc_res = world.client_call(
            "channel.account.create",
            json!({
                "host_id": "devpc",
                "platform": "telegram",
                "name": "DevPC Route Telegram",
                "token": format!("7555555:AAH-devpc-route-token-{seed}"),
                "default_bot_id": "main",
                "policy": {
                    "dm_policy": "pairing",
                    "dm_scope": "unified_main",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "mention_only",
                    "owner_user_ids": ["route-owner"],
                    "allowlisted_user_ids": [],
                    "ambient_buffer_limit": 20,
                    "max_bot_hops": 2,
                },
            }),
            Some(&local_proj),
        )?;
        let remote_acc_id = ch_acc_res["account"]["id"]
            .as_str()
            .context("channel.account.create on devpc missing account.id")?
            .to_owned();
        let devpc_snap_after_acc = world
            .server("devpc")
            .context("missing devpc server")?
            .snapshot()?;
        ensure!(
            devpc_snap_after_acc
                .channel_accounts
                .iter()
                .any(|a| a.id == remote_acc_id),
            "channel.account.create did not persist account '{remote_acc_id}' on devpc"
        );
        let local_snap_after_acc = world
            .server("local-server")
            .context("missing local-server")?
            .snapshot()?;
        ensure!(
            !local_snap_after_acc
                .channel_accounts
                .iter()
                .any(|a| a.id == remote_acc_id),
            "channel.account.create misrouted account '{remote_acc_id}' to local-server"
        );

        let ch_bind_res = world.client_call(
            "channel.binding.upsert",
            json!({
                "account_id": remote_acc_id,
                "bot_id": "main",
                "kind": "direct",
                "chat_id": format!("route-dm-{seed}"),
            }),
            Some(&local_proj),
        )?;
        let remote_bind_id = ch_bind_res["binding"]["id"]
            .as_str()
            .context("channel.binding.upsert on devpc missing binding.id")?
            .to_owned();
        let devpc_snap_after_bind = world
            .server("devpc")
            .context("missing devpc server")?
            .snapshot()?;
        ensure!(
            devpc_snap_after_bind
                .channel_bindings
                .iter()
                .any(|b| b.id == remote_bind_id),
            "channel.binding.upsert did not persist binding '{remote_bind_id}' on devpc"
        );

        // Wait for merged snapshot to learn `remote_bind_id -> devpc`, then call
        // `channel.binding.delete` with ONLY `binding_id` (NO `host_id`) and
        // `active_project_id = local_proj` — asserts `entity_id_candidates` routes
        // by `binding_id` to `devpc` instead of `"local"`.
        world.heal_and_quiesce(10_000)?;
        let ch_del_res = world
            .client_call(
                "channel.binding.delete",
                json!({ "binding_id": remote_bind_id }),
                Some(&local_proj),
            )
            .with_context(|| {
                format!(
                    "channel.binding.delete by binding_id='{remote_bind_id}' with active_project_id='{local_proj}' failed to route to devpc"
                )
            })?;
        ensure!(
            ch_del_res["deleted"].as_bool() == Some(true),
            "channel.binding.delete on devpc unexpected response: {ch_del_res}"
        );
        let devpc_snap_after_del = world
            .server("devpc")
            .context("missing devpc server")?
            .snapshot()?;
        ensure!(
            !devpc_snap_after_del
                .channel_bindings
                .iter()
                .any(|b| b.id == remote_bind_id),
            "channel.binding.delete did not remove binding '{remote_bind_id}' from devpc"
        );
        // Clean up the remote channel account by `account_id` (also without `host_id`).
        let ch_acc_del = world.client_call(
            "channel.account.delete",
            json!({ "account_id": remote_acc_id }),
            Some(&local_proj),
        )?;
        ensure!(
            ch_acc_del["deleted"].as_bool() == Some(true),
            "channel.account.delete on devpc unexpected response: {ch_acc_del}"
        );
        world.hit("multihost_chat_fastpath.remote_channel_rpc_routing");

        // -----------------------------------------------------------------
        // 8. Cellular Bandwidth Cap (32–128 KB/s) + Transient `path_clog`
        //    Backpressure on Multi-Host Streaming Chat Burst & Large `app.state`
        //    (real Noise + yamux/1 + Turmoil + `FaultyStream`, zero bypass).
        // -----------------------------------------------------------------
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(15_000)?;

        // Seed 18 cards on `devpc_proj` so `app.state` is a realistic multi-KB payload.
        let mut seeded_card_ids = Vec::with_capacity(18);
        for i in 0..18 {
            let body = format!(
                "Bandwidth/clog payload card #{i:02} (seed={seed}): {}",
                "telemetry-block-0123456789abcdef-".repeat(12)
            );
            let created_card = world.client_call(
                "card.create",
                json!({
                    "host_id": "devpc",
                    "project_id": devpc_proj,
                    "title": format!("Cellular Card {i:02} ({seed})"),
                    "body": body,
                }),
                Some(&local_proj),
            )?;
            let cid = created_card["id"]
                .as_str()
                .context("seeded cellular card.create missing id")?
                .to_owned();
            seeded_card_ids.push(cid);
        }

        let bw_thread = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "Cellular Bandwidth + Path-Clog Stream Thread",
            }),
            Some(&local_proj),
        )?;
        let bw_tid = bw_thread["thread"]["id"]
            .as_str()
            .context("bw chat.thread.create missing thread.id")?
            .to_owned();

        let bw_chunks: Vec<Value> = (0..24)
            .map(|i| {
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Chunk {i:02}: multi-host cellular streaming payload under token-bucket cap & path_clog (seed={seed}) {}\n",
                            "payload-segment-".repeat(18)
                        ),
                    }
                })
            })
            .collect();
        world
            .acp("devpc")
            .context("missing devpc acp")?
            .enqueue_turn(SimAcpScriptedTurn {
                updates: bw_chunks,
                inter_chunk_delay_ms: 15,
                ..SimAcpScriptedTurn::default()
            });

        // Deterministic cellular bandwidth cap in [32, 128] KB/s + 1_200ms transient path_clog.
        let bw_kbps = 32 + (seed % 4) * 32;
        let bw_bps = bw_kbps * 1024;
        let clog_ms = 1_200u64;
        let bw_events_before = world.stream_fault_policy().bandwidth_throttle_events();
        let clog_events_before = world.stream_fault_policy().path_clog_events();

        world
            .stream_fault_policy()
            .arm_bandwidth_cap("devpc", bw_bps, Some(2048), Some(clog_ms));

        let t_bw_start = world.now_ms();
        let bw_send_res = world.client_call(
            "chat.send",
            json!({
                "thread_id": bw_tid,
                "text": "Stream 24 chunks under cellular bandwidth cap and transient path_clog.",
                "client_request_key": format!("multihost-bw-clog-{seed}"),
                "trigger_turn": true,
            }),
            Some(&local_proj),
        )?;
        let bw_asst_id = bw_send_res["assistant_message_id"]
            .as_str()
            .context("bw chat.send missing assistant_message_id")?
            .to_owned();

        // Pull large `app.state` over the constrained + clogged `FaultyStream`.
        let large_state = world.client_call(
            "app.state",
            json!({ "host_id": "devpc" }),
            Some(&local_proj),
        )?;
        let large_state_bytes = serde_json::to_vec(&large_state)?.len();
        ensure!(
            large_state_bytes >= 8_192,
            "expected large devpc app.state >= 8 KiB under bandwidth cap, got {large_state_bytes} B"
        );
        let state_cards = large_state["snapshot"]["cards"]
            .as_array()
            .or_else(|| large_state["cards"].as_array())
            .context("devpc app.state missing cards array")?;
        for cid in &seeded_card_ids {
            ensure!(
                state_cards
                    .iter()
                    .any(|c| c["id"].as_str() == Some(cid.as_str())),
                "large devpc app.state missing seeded card '{cid}'"
            );
        }

        // Wait for the 24-chunk streaming turn to complete cleanly over the throttled link.
        let bw_deadline = world.now_ms() + 25_000;
        loop {
            let list = world.client_call(
                "chat.messages.list",
                json!({ "thread_id": bw_tid, "limit": 50 }),
                Some(&local_proj),
            )?;
            let done = list["messages"].as_array().is_some_and(|msgs| {
                msgs.iter().any(|m| {
                    m["id"].as_str() == Some(bw_asst_id.as_str())
                        && m["status"].as_str() == Some("completed")
                })
            });
            if done {
                break;
            }
            ensure!(
                world.now_ms() < bw_deadline,
                "timed out waiting for devpc 24-chunk streaming turn under cellular bandwidth cap + path_clog"
            );
            world.advance(Duration::from_millis(100))?;
        }
        let bw_elapsed_ms = world.now_ms().saturating_sub(t_bw_start);

        let bw_events_after = world.stream_fault_policy().bandwidth_throttle_events();
        let clog_events_after = world.stream_fault_policy().path_clog_events();
        ensure!(
            bw_elapsed_ms >= clog_ms && bw_elapsed_ms < 25_000,
            "expected cellular bandwidth+clog burst elapsed_ms in {clog_ms}..25000ms, got {bw_elapsed_ms}ms"
        );
        ensure!(
            bw_events_after > bw_events_before
                && crate::trace::coverage_hit_count("net.fault.bandwidth_cap") > 0,
            "expected FaultyStream token-bucket bandwidth throttling to fire (before={bw_events_before}, after={bw_events_after})"
        );
        ensure!(
            clog_events_after > clog_events_before
                && crate::trace::coverage_hit_count("net.fault.path_clog") > 0,
            "expected FaultyStream path_clog backpressure to fire (before={clog_events_before}, after={clog_events_after})"
        );

        // Verify complete message parity between client RPC view and authoritative `devpc` DB.
        let client_bw_msgs = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": bw_tid, "limit": 50 }),
            Some(&local_proj),
        )?;
        let server_bw_msgs = world.server_call(
            "devpc",
            "chat.messages.list",
            json!({ "thread_id": bw_tid, "limit": 50 }),
        )?;
        ensure!(
            client_bw_msgs["messages"] == server_bw_msgs["messages"],
            "client vs server message parity diverged after bandwidth cap + path_clog"
        );
        let asst_text: String = client_bw_msgs["messages"]
            .as_array()
            .context("bw messages array")?
            .iter()
            .find(|m| m["id"].as_str() == Some(bw_asst_id.as_str()))
            .context("completed assistant message missing")?["parts"]
            .as_array()
            .context("assistant parts array")?
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect();
        ensure!(
            asst_text.contains("Chunk 00:") && asst_text.contains("Chunk 23:"),
            "streamed assistant message missing head/tail chunks after bandwidth cap + path_clog"
        );

        // Heal bandwidth cap + clog and verify immediate clean recovery + zero parked wakers.
        world.stream_fault_policy().heal_host("devpc");
        ensure!(
            world.stream_fault_policy().parked_waker_count() == 0,
            "expected 0 parked stream wakers after healing devpc, got {}",
            world.stream_fault_policy().parked_waker_count()
        );
        let t_post_heal = world.now_ms();
        let post_heal_res = world.client_call(
            "chat.send",
            json!({
                "thread_id": bw_tid,
                "text": "post-heal recovery probe",
                "client_request_key": format!("multihost-bw-post-heal-{seed}"),
                "trigger_turn": false,
            }),
            Some(&local_proj),
        )?;
        let post_heal_elapsed = world.now_ms().saturating_sub(t_post_heal);
        ensure!(
            post_heal_res["message"]["id"].is_string() && post_heal_elapsed < 500,
            "post-heal recovery RPC failed or remained throttled: elapsed={post_heal_elapsed}ms resp={post_heal_res}"
        );

        world.wire_dedup_audit().assert_all_clean().map_err(|msg| {
            anyhow::anyhow!("multihost_chat_fastpath WireDedupAudit violation: {msg}")
        })?;
        world.hit("multihost_chat_fastpath.bandwidth_cap_and_path_clog_verified");

        // -----------------------------------------------------------------
        // 9. `FaultyStream` `corrupt_byte` (Noise AEAD rejection + safe reconnect)
        //    & `duplicate_frame` (Noise nonce replay rejection + idempotent retry +
        //    `WireDedupAudit::assert_all_clean()`).
        // -----------------------------------------------------------------
        // 9a. One-shot `corrupt_byte` inside an encrypted Noise transport frame payload
        // (offset 8 skips the 2-byte length header and flips ciphertext/tag bytes).
        let corrupt_before = world.stream_fault_policy().corrupt_byte_events();
        world.stream_fault_policy().arm_corrupt_byte("devpc", 8);
        let corrupt_probe = world.client_call(
            "card.list",
            json!({ "project_id": devpc_proj, "limit": 5 }),
            Some(&local_proj),
        );
        // Either the RPC fails with a transport/AEAD disconnect or triggers an automatic
        // reconnect; either way `corrupt_byte` must have fired on the live wire stream.
        if world.stream_fault_policy().corrupt_byte_events() == corrupt_before {
            let _ = world.client_call(
                "card.list",
                json!({ "project_id": devpc_proj, "limit": 5 }),
                Some(&local_proj),
            );
        }
        let corrupt_after = world.stream_fault_policy().corrupt_byte_events();
        ensure!(
            corrupt_after > corrupt_before
                && crate::trace::coverage_hit_count("net.fault.corrupt_byte") > 0,
            "expected FaultyStream corrupt_byte to fire (before={corrupt_before}, after={corrupt_after}, probe={corrupt_probe:?})"
        );
        world.stream_fault_policy().heal_host("devpc");
        world.wait_until(20_000, |w| {
            Ok(w.client_host_summaries().into_iter().any(|s| {
                s.id == "devpc" && matches!(s.connection, HostConnectionState::Connected { .. })
            }))
        })?;
        // Verify safe reconnect and clean follow-up RPC after Noise AEAD rejection.
        let post_corrupt_send = world.client_call(
            "chat.send",
            json!({
                "thread_id": bw_tid,
                "text": "post-corrupt-byte recovery message",
                "client_request_key": format!("multihost-post-corrupt-{seed}"),
                "trigger_turn": false,
            }),
            Some(&local_proj),
        )?;
        ensure!(
            post_corrupt_send["message"]["id"].is_string(),
            "post-corrupt_byte chat.send failed after reconnect: {post_corrupt_send}"
        );

        // 9b. One-shot `duplicate_frame` replaying a captured encrypted Noise wire frame.
        let dup_before = world.stream_fault_policy().duplicate_frame_events();
        let dup_req_key = format!("multihost-dup-frame-{seed}");
        world.stream_fault_policy().arm_duplicate_frame("devpc");
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": bw_tid,
                "text": "duplicate-frame idempotency probe",
                "client_request_key": dup_req_key,
                "trigger_turn": false,
            }),
            Some(&local_proj),
        );
        if world.stream_fault_policy().duplicate_frame_events() == dup_before {
            let _ = world.client_call(
                "card.list",
                json!({ "project_id": devpc_proj, "limit": 5 }),
                Some(&local_proj),
            );
        }
        let dup_after = world.stream_fault_policy().duplicate_frame_events();
        ensure!(
            dup_after > dup_before
                && crate::trace::coverage_hit_count("net.fault.duplicate_frame") > 0,
            "expected FaultyStream duplicate_frame to fire (before={dup_before}, after={dup_after})"
        );
        // Advance briefly so the replayed frame is consumed and Noise rejects + reconnects.
        world.advance(Duration::from_millis(200))?;
        world.stream_fault_policy().heal_host("devpc");
        world.wait_until(20_000, |w| {
            Ok(w.client_host_summaries().into_iter().any(|s| {
                s.id == "devpc" && matches!(s.connection, HostConnectionState::Connected { .. })
            }))
        })?;
        // Replay the same idempotent `client_request_key` after reconnect and assert zero duplicate
        // persisted messages on `devpc`.
        let idemp_retry = world.client_call(
            "chat.send",
            json!({
                "thread_id": bw_tid,
                "text": "duplicate-frame idempotency probe",
                "client_request_key": dup_req_key,
                "trigger_turn": false,
            }),
            Some(&local_proj),
        )?;
        ensure!(
            idemp_retry["message"]["id"].is_string(),
            "post-duplicate_frame idempotent retry failed: {idemp_retry}"
        );
        let server_after_dup = world.server_call(
            "devpc",
            "chat.messages.list",
            json!({ "thread_id": bw_tid, "limit": 100 }),
        )?;
        let dup_key_matches = server_after_dup["messages"]
            .as_array()
            .context("devpc messages array after duplicate_frame")?
            .iter()
            .filter(|m| m["client_request_key"].as_str() == Some(dup_req_key.as_str()))
            .count();
        ensure!(
            dup_key_matches == 1,
            "expected exactly 1 persisted message for client_request_key '{dup_req_key}' after duplicate_frame + retry, got {dup_key_matches}"
        );
        world.wire_dedup_audit().assert_all_clean().map_err(|msg| {
            anyhow::anyhow!(
                "multihost_chat_fastpath WireDedupAudit violation after duplicate_frame: {msg}"
            )
        })?;
        world.hit("multihost_chat_fastpath.corrupt_byte_and_duplicate_frame_verified");

        // Restore low latency and quiesce to verify full client-server convergence & invariants.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        check_bots_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
