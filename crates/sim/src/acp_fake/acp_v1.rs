//! ACP v1 stdio JSON-RPC 2.0 server loop (`SimAcpTransport::run_acp_agent`) and ACP frame
//! synthesis, tool-call extraction, and subagent correlation helpers.

use super::{
    AbortTaskGuard, ActiveProcessGuard, ActivePromptGuard, FP_ACP_CANCEL_RACE,
    FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR, FP_ACP_EOF_ON_INITIALIZE, FP_ACP_EOF_ON_SESSION_LOAD,
    FP_ACP_EOF_ON_SET_MODEL, FP_ACP_EOF_WAITING_PERMISSION, FP_ACP_INFLIGHT_PRE_STEER_CHUNK,
    FP_ACP_INTERLEAVE_PERMISSION, FP_ACP_LOAD_UNSUPPORTED, FP_ACP_MALFORMED_JSON,
    FP_ACP_MID_STREAM_EOF, FP_ACP_NATIVE_STEER_REJECT, FP_ACP_POST_CANCEL_TRAILING_UPDATE,
    FP_ACP_SET_MODE_UNSUPPORTED, FP_ACP_SET_MODEL_UNSUPPORTED,
    FP_ACP_SUBAGENT_DUPLICATE_AND_OUT_OF_ORDER, FP_ACP_SUBAGENT_ORPHAN_CHILD_FIRST,
    FP_ACP_SUBAGENT_PERMISSION_MID_CHILD, SimAcpEmittedPartKind, SimAcpEmittedReply,
    SimAcpPermissionSpec, SimAcpPostCancelTrailing, SimAcpPromptTelemetry, SimAcpScriptedTurn,
    SimAcpSessionRecord, SimAcpState, SimAcpSteerTelemetry, SimAcpTransport,
    SimAcpUnsolicitedAction, active_chunk_bytes, claude_mid_child_permission_spec,
    extract_canban_meta, write_json_line, write_wire_bytes,
};
use canban_acp::{
    ACP_PROTOCOL_VERSION, AcpBackendKind, AcpJsonRpcId, AcpMcpServerConfig, AcpPermissionOutcome,
    AcpPermissionResponse, JSONRPC_VERSION,
};
use canban_types::Failpoints;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader, DuplexStream},
    sync::mpsc,
};

impl SimAcpTransport {
    pub(super) async fn run_acp_agent(
        self,
        agent_rx: DuplexStream,
        mut agent_tx: DuplexStream,
        backend_kind: AcpBackendKind,
    ) {
        let proc_guard = ActiveProcessGuard::enter(Arc::clone(&self.state));
        let connection_id = proc_guard.connection_id;
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<Value>();
        let reader_task = AbortTaskGuard(tokio::spawn(async move {
            let mut reader = BufReader::new(agent_rx);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                            && inbound_tx.send(val).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }));

        let (unsolicited_tx, mut unsolicited_rx) =
            mpsc::unbounded_channel::<SimAcpUnsolicitedAction>();
        let mut current_session_id: Option<String> = None;
        let mut pending_idle_permissions: BTreeMap<AcpJsonRpcId, Vec<Value>> = BTreeMap::new();

        loop {
            let msg = tokio::select! {
                biased;
                maybe_msg = inbound_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        break;
                    };
                    msg
                }
                Some(action) = unsolicited_rx.recv() => {
                    let Some(sid) = current_session_id.clone() else {
                        continue;
                    };
                    let chunk = active_chunk_bytes(&self.failpoints, None);
                    match action {
                        SimAcpUnsolicitedAction::SessionUpdate(update) => {
                            let note = build_session_update_note(&sid, &update);
                            if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                let mut st = self.state.lock().unwrap();
                                st.tainted_connections.insert(connection_id);
                                st.taint_unsolicited_for_session(&sid);
                                break;
                            }
                            if let Some((kind, text, tool_call_id)) =
                                extract_parent_emitted_part(backend_kind, &sid, &update)
                            {
                                let expected_tool_status =
                                    (kind == SimAcpEmittedPartKind::ToolCall)
                                        .then(|| extract_tool_status(&update))
                                        .flatten();
                                let expected_tool_output_markers =
                                    if kind == SimAcpEmittedPartKind::ToolCall {
                                        extract_tool_output_markers(&update)
                                    } else {
                                        Vec::new()
                                    };
                                let mut st = self.state.lock().unwrap();
                                let tainted = st.tainted_connections.contains(&connection_id);
                                let prompt_seq = st.session_prompt_seq.get(&sid).copied().unwrap_or(0);
                                st.emitted_parent_replies.push(SimAcpEmittedReply {
                                    session_id: sid,
                                    thread_id: None,
                                    trigger_message_id: None,
                                    client_request_key: None,
                                    prompt_seq,
                                    is_steer_reply: false,
                                    emitted_at_ms: self.clock.now_ms(),
                                    kind,
                                    text,
                                    tool_call_id,
                                    expected_tool_status,
                                    expected_tool_output_markers,
                                    pre_steer_inflight: false,
                                    steer_trigger_message_id: None,
                                    steer_client_request_key: None,
                                    unsolicited: true,
                                    tainted,
                                    conn_crashed: tainted,
                                });
                            }
                        }
                        SimAcpUnsolicitedAction::PermissionRequest {
                            spec,
                            after_response_updates,
                        } => {
                            let perm_id = AcpJsonRpcId::String(format!(
                                "sim-idle-perm-{}",
                                self.id_gen.next_id()
                            ));
                            let mut perm_params = json!({
                                "sessionId": sid,
                                "toolCall": spec.tool_call,
                                "options": spec.options,
                            });
                            if let Some(meta) = spec.tool_call.get("_meta").cloned() {
                                perm_params["_meta"] = meta;
                            }
                            let perm_req = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": perm_id,
                                "method": "session/request_permission",
                                "params": perm_params,
                            });
                            if write_json_line(&mut agent_tx, &perm_req, chunk).await.is_err() {
                                break;
                            }
                            pending_idle_permissions.insert(perm_id, after_response_updates);
                        }
                        SimAcpUnsolicitedAction::MalformedLine(line) => {
                            let mut bytes = line.into_bytes();
                            if !bytes.ends_with(b"\n") {
                                bytes.push(b'\n');
                            }
                            if write_wire_bytes(&mut agent_tx, &bytes, chunk).await.is_err() {
                                break;
                            }
                        }
                        SimAcpUnsolicitedAction::CloseStream => {
                            let mut st = self.state.lock().unwrap();
                            st.tainted_connections.insert(connection_id);
                            st.taint_unsolicited_for_session(&sid);
                            break;
                        }
                    }
                    continue;
                }
            };

            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                // Standalone response outside an active prompt turn: record if permission reply,
                // and emit any scripted post-approval updates for an idle permission request.
                if let Some((resp_id, outcome)) =
                    record_inbound_permission_response(&msg, &self.state)
                    && let Some(follow_ups) = pending_idle_permissions.remove(&resp_id)
                    && !matches!(outcome.outcome, AcpPermissionOutcome::Cancelled)
                    && let Some(sid) = current_session_id.as_deref()
                {
                    let chunk = active_chunk_bytes(&self.failpoints, None);
                    for update in follow_ups {
                        let note = build_session_update_note(sid, &update);
                        if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                            reader_task.abort();
                            if let Some(ref cur_sid) = current_session_id {
                                self.state
                                    .lock()
                                    .unwrap()
                                    .unsolicited_senders
                                    .remove(cur_sid);
                            }
                            return;
                        }
                    }
                }
                continue;
            };
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            self.state
                .lock()
                .unwrap()
                .received_requests
                .push((method.to_owned(), params.clone()));

            match method {
                "initialize" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_INITIALIZE).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let hs_delay = self.state.lock().unwrap().handshake_delay_ms;
                        if hs_delay > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(hs_delay)).await;
                        }
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "protocolVersion": ACP_PROTOCOL_VERSION,
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "promptCapabilities": { "image": true },
                                },
                                "agentInfo": {
                                    "name": self.backend_name,
                                    "version": "sim-1.0",
                                },
                                "authMethods": [],
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "session/new" => {
                    if let Some(req_id) = id {
                        let hs_delay = self.state.lock().unwrap().handshake_delay_ms;
                        if hs_delay > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(hs_delay)).await;
                        }
                        let session_id = format!("sim-acp-{}", self.id_gen.next_id());
                        let cwd = params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let mcp_servers: Vec<AcpMcpServerConfig> = params
                            .get("mcpServers")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        let meta = params.get("_meta").cloned();
                        let now_ms = self.clock.now_ms();
                        {
                            let mut st = self.state.lock().unwrap();
                            st.sessions.insert(
                                session_id.clone(),
                                SimAcpSessionRecord {
                                    session_id: session_id.clone(),
                                    cwd,
                                    mcp_servers,
                                    meta,
                                    prompt_history: Vec::new(),
                                    image_blocks: Vec::new(),
                                    replay_history: Vec::new(),
                                    load_count: 0,
                                    cancelled: false,
                                    current_model: Some("sim-default".to_owned()),
                                    current_mode: Some("default".to_owned()),
                                    created_at_ms: now_ms,
                                    last_active_ms: now_ms,
                                },
                            );
                            st.unsolicited_senders
                                .insert(session_id.clone(), unsolicited_tx.clone());
                            st.active_session_by_conn
                                .insert(connection_id, session_id.clone());
                            st.last_live_session_id = Some(session_id.clone());
                        }
                        current_session_id = Some(session_id.clone());
                        let available_models = self
                            .state
                            .lock()
                            .unwrap()
                            .available_models
                            .clone()
                            .unwrap_or_else(|| {
                                vec![
                                    json!({ "modelId": "sim-default", "name": "Sim Default" }),
                                    json!({ "modelId": "sim-fast", "name": "Sim Fast" }),
                                ]
                            });
                        let current_model_id = available_models
                            .first()
                            .and_then(|m| {
                                m.get("modelId")
                                    .or_else(|| m.get("id"))
                                    .and_then(Value::as_str)
                            })
                            .unwrap_or("sim-default")
                            .to_owned();
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "sessionId": session_id,
                                "models": {
                                    "currentModelId": current_model_id,
                                    "availableModels": available_models
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "accept-edits", "name": "Accept edits" },
                                        { "id": "auto", "name": "Auto" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                }
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                        let commands_note = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "available_commands_update",
                                    "availableCommands": [
                                        {
                                            "name": "plan",
                                            "description": "Create a step-by-step plan before execution",
                                            "input": { "hint": "optional goal" },
                                            "kind": "command"
                                        },
                                        {
                                            "name": "compact",
                                            "description": "Compact conversation context",
                                            "kind": "command"
                                        },
                                        {
                                            "name": "goal",
                                            "description": "Run autonomously until the goal is achieved",
                                            "input": { "hint": "goal description" },
                                            "kind": "command"
                                        },
                                        {
                                            "name": "dst",
                                            "description": "Orchestrate Deterministic Simulation Testing",
                                            "kind": "skill"
                                        },
                                        {
                                            "name": "canban",
                                            "description": "Operate Canban cards, workflows, and reviews",
                                            "kind": "skill"
                                        }
                                    ]
                                }
                            }
                        });
                        if write_json_line(&mut agent_tx, &commands_note, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                "session/load" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_SESSION_LOAD).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_LOAD_UNSUPPORTED).is_err()
                            || self.state.lock().unwrap().reject_load_unsupported
                        {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "session/load not supported by simulated backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let session_id = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let now_ms = self.clock.now_ms();
                        let replay_updates = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(&session_id) {
                                rec.load_count += 1;
                                rec.cancelled = false;
                                rec.last_active_ms = now_ms;
                                Some(rec.replay_history.clone())
                            } else {
                                None
                            }
                        };
                        if let Some(history) = replay_updates {
                            {
                                let mut st = self.state.lock().unwrap();
                                st.unsolicited_senders
                                    .insert(session_id.clone(), unsolicited_tx.clone());
                                st.active_session_by_conn
                                    .insert(connection_id, session_id.clone());
                                st.last_live_session_id = Some(session_id.clone());
                            }
                            current_session_id = Some(session_id.clone());
                            for replay_update in history {
                                let replay_note = json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": replay_update,
                                    }
                                });
                                if write_json_line(&mut agent_tx, &replay_note, chunk)
                                    .await
                                    .is_err()
                                {
                                    reader_task.abort();
                                    return;
                                }
                            }
                            let note = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "session_loaded",
                                        "timestampMs": now_ms,
                                    }
                                }
                            });
                            if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                break;
                            }
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "sessionId": session_id }
                            });
                            if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                                break;
                            }
                        } else {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32002,
                                    "message": format!("unknown sessionId '{session_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "session/set_model" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_SET_MODEL).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_SET_MODEL_UNSUPPORTED).is_err() {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "session/set_model not supported by simulated backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let model_id = params
                            .get("modelId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(sid) {
                                rec.current_model = (!model_id.is_empty()).then_some(model_id);
                                rec.last_active_ms = self.clock.now_ms();
                            }
                        }
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {}
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "session/set_mode" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_SET_MODE_UNSUPPORTED).is_err() {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "session/set_mode not supported by simulated backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let mode_id = params
                            .get("modeId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(sid) {
                                rec.current_mode = (!mode_id.is_empty()).then_some(mode_id);
                                rec.last_active_ms = self.clock.now_ms();
                            }
                        }
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {}
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "session/cancel" => {
                    if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                        let mut st = self.state.lock().unwrap();
                        st.received_cancels.push(sid.to_owned());
                        if let Some(rec) = st.sessions.get_mut(sid) {
                            rec.cancelled = true;
                            rec.last_active_ms = self.clock.now_ms();
                        }
                    }
                }
                "session/prompt" => {
                    let Some(initial_req_id) = id else {
                        continue;
                    };
                    let initial_session_id = params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let (initial_thread_id, _, _) = extract_canban_meta(&params);
                    let concurrency_key =
                        initial_thread_id.unwrap_or_else(|| initial_session_id.clone());
                    let _active_prompt_guard =
                        ActivePromptGuard::enter(Arc::clone(&self.state), concurrency_key);

                    let mut current_req_id = initial_req_id;
                    let mut current_params = params;
                    let mut is_steered_prompt = false;
                    let mut abort_connection = false;
                    let mut baton_session_id;
                    let mut baton_prompt_seqs: Vec<u64> = Vec::new();

                    loop {
                        let req_id = current_req_id;
                        let params = current_params;
                        let session_id = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        baton_session_id = session_id.clone();
                        let (meta_thread_id, meta_trigger_msg_id, meta_client_req_key) =
                            extract_canban_meta(&params);
                        let prompt_received_at_ms = self.clock.now_ms();
                        let prompt_blocks = extract_prompt_blocks(&params);
                        let prompt_text = prompt_blocks.join("\n");
                        let prompt_images = extract_prompt_images(&params);
                        let (prompt_seq, telemetry_idx, turn) = {
                            let mut st = self.state.lock().unwrap();
                            let prompt_seq = st.next_prompt_seq(&session_id);
                            if !prompt_images.is_empty() {
                                st.received_image_blocks
                                    .extend(prompt_images.iter().cloned());
                            }
                            let (turn_index, system_prompt_text) =
                                if let Some(rec) = st.sessions.get(&session_id) {
                                    (
                                        rec.prompt_history.len(),
                                        extract_system_prompt_text(rec.meta.as_ref()),
                                    )
                                } else {
                                    (
                                        st.prompt_telemetry
                                            .iter()
                                            .filter(|t| t.session_id == session_id)
                                            .count(),
                                        None,
                                    )
                                };
                            let prompt_bytes: usize = prompt_blocks.iter().map(String::len).sum();
                            let system_prompt_bytes =
                                system_prompt_text.as_deref().map_or(0, str::len);
                            let telemetry_idx = st.prompt_telemetry.len();
                            st.prompt_telemetry.push(SimAcpPromptTelemetry {
                                session_id: session_id.clone(),
                                acp_session_id: session_id.clone(),
                                thread_id: meta_thread_id.clone(),
                                trigger_message_id: meta_trigger_msg_id.clone(),
                                client_request_key: meta_client_req_key.clone(),
                                prompt_seq,
                                prompt_received_at_ms,
                                completed_at_ms: None,
                                chunk_emitted_at_ms: Vec::new(),
                                turn_index,
                                system_prompt_text,
                                prompt_blocks,
                                prompt_bytes,
                                system_prompt_bytes,
                            });
                            if let Some(rec) = st.sessions.get_mut(&session_id) {
                                if !prompt_text.is_empty() {
                                    rec.replay_history.push(json!({
                                        "sessionUpdate": "user_message_chunk",
                                        "content": { "type": "text", "text": prompt_text },
                                    }));
                                }
                                rec.prompt_history.push(prompt_text.clone());
                                rec.image_blocks.extend(prompt_images);
                                rec.cancelled = false;
                                rec.last_active_ms = self.clock.now_ms();
                            }
                            let is_merge_queue = st
                                .sessions
                                .get(&session_id)
                                .is_some_and(|r| r.cwd.ends_with("_merge_queue"));
                            let turn = if st.hold_merge_queue_turns && is_merge_queue {
                                SimAcpScriptedTurn {
                                    permission_request: Some(SimAcpPermissionSpec::default()),
                                    ..SimAcpScriptedTurn::default()
                                }
                            } else if let Some(scripted) = st.scripted_turns.pop_front() {
                                scripted
                            } else if is_steered_prompt {
                                SimAcpScriptedTurn {
                                    updates: vec![json!({
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": {
                                            "type": "text",
                                            "text": format!(" [steered: {prompt_text}]")
                                        }
                                    })],
                                    ..SimAcpScriptedTurn::default()
                                }
                            } else {
                                SimAcpScriptedTurn::default()
                            };
                            (prompt_seq, telemetry_idx, turn)
                        };
                        baton_prompt_seqs.push(prompt_seq);

                        let mut updates = turn.updates;

                        // Scoped subagent failpoints (checked only on turns containing matching frames so
                        // armed-vs-fired coverage remains honest with zero vacuous fires).
                        if let Some((parent_idx, child_idx)) =
                            find_first_parent_child_pair(&updates)
                            && self
                                .failpoints
                                .check(FP_ACP_SUBAGENT_ORPHAN_CHILD_FIRST)
                                .is_err()
                        {
                            let child_frame = updates.remove(child_idx);
                            updates.insert(parent_idx, child_frame);
                        }

                        if has_subagent_tool_frames(&updates)
                            && self
                                .failpoints
                                .check(FP_ACP_SUBAGENT_DUPLICATE_AND_OUT_OF_ORDER)
                                .is_err()
                        {
                            inject_duplicate_and_out_of_order_frames(&mut updates);
                        }

                        let chunk = active_chunk_bytes(&self.failpoints, turn.partial_chunk_bytes);
                        let inject_malformed = turn.inject_malformed_line
                            || self.failpoints.check(FP_ACP_MALFORMED_JSON).is_err();
                        let inject_eof = turn.inject_mid_stream_eof
                            || self.failpoints.check(FP_ACP_MID_STREAM_EOF).is_err();
                        let inject_cancel_race = turn.cancel_race_yields > 0
                            || self.failpoints.check(FP_ACP_CANCEL_RACE).is_err();
                        let mut perm_spec = turn.permission_request;
                        if perm_spec.is_none()
                            && let Some(parent_id) = first_subagent_tool_call_id(&updates)
                            && self
                                .failpoints
                                .check(FP_ACP_SUBAGENT_PERMISSION_MID_CHILD)
                                .is_err()
                        {
                            perm_spec = Some(claude_mid_child_permission_spec(&parent_id));
                        }
                        if perm_spec.is_none()
                            && self.failpoints.check(FP_ACP_INTERLEAVE_PERMISSION).is_err()
                        {
                            perm_spec = Some(SimAcpPermissionSpec::default());
                        }

                        let mut cancelled = false;
                        let mut steered_next: Option<(Value, Value)> = None;
                        let mut turn_parent_parts: Vec<TurnEmittedPart> = Vec::new();
                        let mut inflight_pre_steer_chunk = turn.inflight_pre_steer_chunk;

                        if turn.pre_first_chunk_delay_ms > 0 {
                            let sleep = tokio::time::sleep(std::time::Duration::from_millis(
                                turn.pre_first_chunk_delay_ms,
                            ));
                            tokio::pin!(sleep);
                            loop {
                                tokio::select! {
                                    biased;
                                    maybe_msg = inbound_rx.recv() => {
                                        let Some(next_msg) = maybe_msg else {
                                            self.state
                                                .lock()
                                                .unwrap()
                                                .taint_turns(&session_id, &baton_prompt_seqs);
                                            reader_task.abort();
                                            return;
                                        };
                                        if is_cancel_for(&next_msg, &session_id) {
                                            cancelled = true;
                                            record_cancel(&self.state, &session_id, self.clock.now_ms());
                                            break;
                                        }
                                        if backend_kind == AcpBackendKind::Agy
                                            && let Some((steer_req_id, steer_params)) =
                                                extract_concurrent_prompt_for(&next_msg, &session_id)
                                        {
                                            // Record the concurrent prompt arrival even before chunk 0
                                            // (so startup-barrier tests can assert `prompt_received_at_ms
                                            // >= chunk_emitted_at_ms[0]`).
                                            self.state
                                                .lock()
                                                .unwrap()
                                                .received_requests
                                                .push(("session/prompt".to_owned(), steer_params.clone()));
                                            if let Some(inflight_text) = take_inflight_pre_steer_text(
                                                &mut inflight_pre_steer_chunk,
                                                &self.failpoints,
                                                &session_id,
                                                prompt_seq,
                                            ) {
                                                let inflight_update = json!({
                                                    "sessionUpdate": "agent_message_chunk",
                                                    "content": { "type": "text", "text": inflight_text }
                                                });
                                                let (_, steer_trig_id, steer_req_key) =
                                                    extract_canban_meta(&steer_params);
                                                let emitted_at = self.clock.now_ms();
                                                {
                                                    let mut st = self.state.lock().unwrap();
                                                    if let Some(rec) = st.sessions.get_mut(&session_id) {
                                                        rec.replay_history.push(inflight_update.clone());
                                                    }
                                                    if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                                        tel.chunk_emitted_at_ms.push(emitted_at);
                                                    }
                                                }
                                                let note = build_session_update_note(&session_id, &inflight_update);
                                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                                    abort_connection = true;
                                                    break;
                                                }
                                                turn_parent_parts.push(TurnEmittedPart {
                                                    kind: SimAcpEmittedPartKind::Text,
                                                    text: inflight_text,
                                                    tool_call_id: None,
                                                    expected_tool_status: None,
                                                    expected_tool_output_markers: Vec::new(),
                                                    emitted_at_ms: emitted_at,
                                                    pre_steer_inflight: true,
                                                    steer_trigger_message_id: steer_trig_id,
                                                    steer_client_request_key: steer_req_key,
                                                });
                                            }
                                            if self.failpoints.check(FP_ACP_NATIVE_STEER_REJECT).is_err() {
                                                let err = json!({
                                                    "jsonrpc": JSONRPC_VERSION,
                                                    "id": steer_req_id,
                                                    "error": {
                                                        "code": -32603,
                                                        "message": "Simulated Agy prompt steer rejected",
                                                    }
                                                });
                                                if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                    abort_connection = true;
                                                    break;
                                                }
                                            } else {
                                                steered_next = Some((steer_req_id, steer_params));
                                                break;
                                            }
                                            continue;
                                        }
                                        if backend_kind != AcpBackendKind::Agy
                                            && let Some((concurrent_req_id, concurrent_params)) =
                                                extract_concurrent_prompt_for(&next_msg, &session_id)
                                        {
                                            self.state.lock().unwrap().received_requests.push((
                                                "session/prompt".to_owned(),
                                                concurrent_params,
                                            ));
                                            let err = concurrent_prompt_reject_error(
                                                backend_kind,
                                                concurrent_req_id,
                                            );
                                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                abort_connection = true;
                                                break;
                                            }
                                            continue;
                                        }
                                        record_inbound_permission_response(&next_msg, &self.state);
                                    }
                                    () = &mut sleep => {
                                        break;
                                    }
                                }
                            }
                            if abort_connection {
                                break;
                            }
                        }

                        // Determine how many initial updates to emit before a permission prompt or EOF:
                        // if `perm_spec` correlates to a specific parent subagent `toolCallId`, emit up
                        // through that parent spawn (at least 1 update) so correlation sees the live run.
                        let pre_perm_count = if updates.is_empty() {
                            0
                        } else if let Some(ref perm) = perm_spec
                            && let Some(corr) = extract_frame_parent_correlation(&perm.tool_call)
                            && let Some(pos) = updates.iter().position(|u| {
                                frame_tool_call_id(u).as_deref() == Some(corr.as_str())
                            })
                        {
                            pos + 1
                        } else {
                            1
                        };

                        if !cancelled && steered_next.is_none() {
                            for pre_update in updates.iter().take(pre_perm_count) {
                                {
                                    let mut st = self.state.lock().unwrap();
                                    if let Some(rec) = st.sessions.get_mut(&session_id) {
                                        rec.replay_history.push(pre_update.clone());
                                    }
                                    if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                        tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                                    }
                                }
                                let note = build_session_update_note(&session_id, pre_update);
                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                    reader_task.abort();
                                    return;
                                }
                                record_turn_update_part(
                                    backend_kind,
                                    &session_id,
                                    pre_update,
                                    self.clock.now_ms(),
                                    &mut turn_parent_parts,
                                );
                            }
                        }

                        if inject_eof {
                            // Abruptly drop duplex writer mid-stream to simulate process crash / EOF.
                            self.state
                                .lock()
                                .unwrap()
                                .taint_turns(&session_id, &baton_prompt_seqs);
                            abort_connection = true;
                            break;
                        }

                        if inject_malformed
                            && write_wire_bytes(&mut agent_tx, b"{malformed-acp-json-line\n", chunk)
                                .await
                                .is_err()
                        {
                            abort_connection = true;
                            break;
                        }

                        if !cancelled && steered_next.is_none() && inject_cancel_race {
                            let yields = turn.cancel_race_yields.max(4);
                            for _ in 0..yields {
                                tokio::task::yield_now().await;
                                while let Ok(next_msg) = inbound_rx.try_recv() {
                                    if is_cancel_for(&next_msg, &session_id) {
                                        cancelled = true;
                                        record_cancel(
                                            &self.state,
                                            &session_id,
                                            self.clock.now_ms(),
                                        );
                                    } else if backend_kind == AcpBackendKind::Agy
                                        && steered_next.is_none()
                                        && let Some((steer_req_id, steer_params)) =
                                            extract_concurrent_prompt_for(&next_msg, &session_id)
                                    {
                                        self.state.lock().unwrap().received_requests.push((
                                            "session/prompt".to_owned(),
                                            steer_params.clone(),
                                        ));
                                        if let Some(inflight_text) = take_inflight_pre_steer_text(
                                            &mut inflight_pre_steer_chunk,
                                            &self.failpoints,
                                            &session_id,
                                            prompt_seq,
                                        ) {
                                            let inflight_update = json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": { "type": "text", "text": inflight_text }
                                            });
                                            let (_, steer_trig_id, steer_req_key) =
                                                extract_canban_meta(&steer_params);
                                            let emitted_at = self.clock.now_ms();
                                            {
                                                let mut st = self.state.lock().unwrap();
                                                if let Some(rec) = st.sessions.get_mut(&session_id)
                                                {
                                                    rec.replay_history
                                                        .push(inflight_update.clone());
                                                }
                                                if let Some(tel) =
                                                    st.prompt_telemetry.get_mut(telemetry_idx)
                                                {
                                                    tel.chunk_emitted_at_ms.push(emitted_at);
                                                }
                                            }
                                            let note = build_session_update_note(
                                                &session_id,
                                                &inflight_update,
                                            );
                                            if write_json_line(&mut agent_tx, &note, chunk)
                                                .await
                                                .is_err()
                                            {
                                                abort_connection = true;
                                                break;
                                            }
                                            turn_parent_parts.push(TurnEmittedPart {
                                                kind: SimAcpEmittedPartKind::Text,
                                                text: inflight_text,
                                                tool_call_id: None,
                                                expected_tool_status: None,
                                                expected_tool_output_markers: Vec::new(),
                                                emitted_at_ms: emitted_at,
                                                pre_steer_inflight: true,
                                                steer_trigger_message_id: steer_trig_id,
                                                steer_client_request_key: steer_req_key,
                                            });
                                        }
                                        if self
                                            .failpoints
                                            .check(FP_ACP_NATIVE_STEER_REJECT)
                                            .is_err()
                                        {
                                            let err = json!({
                                                "jsonrpc": JSONRPC_VERSION,
                                                "id": steer_req_id,
                                                "error": {
                                                    "code": -32603,
                                                    "message": "Simulated Agy prompt steer rejected",
                                                }
                                            });
                                            if write_json_line(&mut agent_tx, &err, chunk)
                                                .await
                                                .is_err()
                                            {
                                                abort_connection = true;
                                                break;
                                            }
                                        } else {
                                            steered_next = Some((steer_req_id, steer_params));
                                        }
                                    } else if backend_kind != AcpBackendKind::Agy
                                        && let Some((concurrent_req_id, concurrent_params)) =
                                            extract_concurrent_prompt_for(&next_msg, &session_id)
                                    {
                                        self.state
                                            .lock()
                                            .unwrap()
                                            .received_requests
                                            .push(("session/prompt".to_owned(), concurrent_params));
                                        let err = concurrent_prompt_reject_error(
                                            backend_kind,
                                            concurrent_req_id,
                                        );
                                        if write_json_line(&mut agent_tx, &err, chunk)
                                            .await
                                            .is_err()
                                        {
                                            abort_connection = true;
                                            break;
                                        }
                                    } else {
                                        record_inbound_permission_response(&next_msg, &self.state);
                                    }
                                }
                                if cancelled || steered_next.is_some() || abort_connection {
                                    break;
                                }
                            }
                            if abort_connection {
                                break;
                            }
                        }

                        if !cancelled
                            && steered_next.is_none()
                            && let Some(perm) = perm_spec
                        {
                            let perm_id =
                                AcpJsonRpcId::String(format!("sim-perm-{}", self.id_gen.next_id()));
                            let mut perm_params = json!({
                                "sessionId": session_id,
                                "toolCall": perm.tool_call,
                                "options": perm.options,
                            });
                            if let Some(meta) = perm.tool_call.get("_meta").cloned() {
                                perm_params["_meta"] = meta;
                            }
                            let perm_req = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": perm_id,
                                "method": "session/request_permission",
                                "params": perm_params,
                            });
                            if write_json_line(&mut agent_tx, &perm_req, chunk)
                                .await
                                .is_err()
                            {
                                abort_connection = true;
                                break;
                            }

                            // Interleave a status update while awaiting the client's permission response.
                            let interleaved = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "status": "waiting_permission",
                                    }
                                }
                            });
                            if write_json_line(&mut agent_tx, &interleaved, chunk)
                                .await
                                .is_err()
                            {
                                abort_connection = true;
                                break;
                            }

                            if self
                                .failpoints
                                .check(FP_ACP_EOF_WAITING_PERMISSION)
                                .is_err()
                            {
                                // Let the client receive the permission request before simulating EOF crash.
                                tokio::task::yield_now().await;
                                tokio::task::yield_now().await;
                                abort_connection = true;
                                break;
                            }

                            // Await either the matching permission response or a racing `session/cancel`.
                            // On `Agy`, reject any illegal concurrent `session/prompt` arriving during
                            // an unanswered permission request with JSON-RPC `-32603` (mirroring real
                            // `agy acp`).
                            loop {
                                let Some(next_msg) = inbound_rx.recv().await else {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                    reader_task.abort();
                                    return;
                                };
                                if is_cancel_for(&next_msg, &session_id) {
                                    cancelled = true;
                                    record_cancel(&self.state, &session_id, self.clock.now_ms());
                                    break;
                                }
                                if let Some((steer_req_id, steer_params)) =
                                    extract_concurrent_prompt_for(&next_msg, &session_id)
                                {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .received_requests
                                        .push(("session/prompt".to_owned(), steer_params));
                                    let err = if backend_kind == AcpBackendKind::Agy {
                                        json!({
                                            "jsonrpc": JSONRPC_VERSION,
                                            "id": steer_req_id,
                                            "error": {
                                                "code": -32603,
                                                "message": "Cannot steer while permission request is pending",
                                            }
                                        })
                                    } else {
                                        concurrent_prompt_reject_error(backend_kind, steer_req_id)
                                    };
                                    if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                        abort_connection = true;
                                        break;
                                    }
                                    continue;
                                }
                                if let Some((resp_id, outcome)) =
                                    record_inbound_permission_response(&next_msg, &self.state)
                                    && resp_id == perm_id
                                {
                                    if matches!(outcome.outcome, AcpPermissionOutcome::Cancelled) {
                                        cancelled = true;
                                    }
                                    break;
                                }
                            }
                            if abort_connection {
                                break;
                            }
                        }

                        if !cancelled && steered_next.is_none() {
                            for update in updates.iter().skip(pre_perm_count) {
                                if turn.inter_chunk_delay_ms > 0 {
                                    let sleep = tokio::time::sleep(
                                        std::time::Duration::from_millis(turn.inter_chunk_delay_ms),
                                    );
                                    tokio::pin!(sleep);
                                    loop {
                                        tokio::select! {
                                            biased;
                                            maybe_msg = inbound_rx.recv() => {
                                                let Some(next_msg) = maybe_msg else {
                                                    self.state
                                                        .lock()
                                                        .unwrap()
                                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                                    reader_task.abort();
                                                    return;
                                                };
                                                if is_cancel_for(&next_msg, &session_id) {
                                                    cancelled = true;
                                                    record_cancel(&self.state, &session_id, self.clock.now_ms());
                                                    break;
                                                }
                                                if backend_kind == AcpBackendKind::Agy
                                                    && let Some((steer_req_id, steer_params)) =
                                                        extract_concurrent_prompt_for(&next_msg, &session_id)
                                                {
                                                    self.state.lock().unwrap().received_requests.push((
                                                        "session/prompt".to_owned(),
                                                        steer_params.clone(),
                                                    ));
                                                    if let Some(inflight_text) = take_inflight_pre_steer_text(
                                                        &mut inflight_pre_steer_chunk,
                                                        &self.failpoints,
                                                        &session_id,
                                                        prompt_seq,
                                                    ) {
                                                        let inflight_update = json!({
                                                            "sessionUpdate": "agent_message_chunk",
                                                            "content": { "type": "text", "text": inflight_text }
                                                        });
                                                        let (_, steer_trig_id, steer_req_key) =
                                                            extract_canban_meta(&steer_params);
                                                        let emitted_at = self.clock.now_ms();
                                                        {
                                                            let mut st = self.state.lock().unwrap();
                                                            if let Some(rec) = st.sessions.get_mut(&session_id) {
                                                                rec.replay_history.push(inflight_update.clone());
                                                            }
                                                            if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                                                tel.chunk_emitted_at_ms.push(emitted_at);
                                                            }
                                                        }
                                                        let note = build_session_update_note(&session_id, &inflight_update);
                                                        if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                                            abort_connection = true;
                                                            break;
                                                        }
                                                        turn_parent_parts.push(TurnEmittedPart {
                                                            kind: SimAcpEmittedPartKind::Text,
                                                            text: inflight_text,
                                                            tool_call_id: None,
                                                            expected_tool_status: None,
                                                            expected_tool_output_markers: Vec::new(),
                                                            emitted_at_ms: emitted_at,
                                                            pre_steer_inflight: true,
                                                            steer_trigger_message_id: steer_trig_id,
                                                            steer_client_request_key: steer_req_key,
                                                        });
                                                    }
                                                    if self.failpoints.check(FP_ACP_NATIVE_STEER_REJECT).is_err() {
                                                        let err = json!({
                                                            "jsonrpc": JSONRPC_VERSION,
                                                            "id": steer_req_id,
                                                            "error": {
                                                                "code": -32603,
                                                                "message": "Simulated Agy prompt steer rejected",
                                                            }
                                                        });
                                                        if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                            abort_connection = true;
                                                            break;
                                                        }
                                                        continue;
                                                    }
                                                    steered_next = Some((steer_req_id, steer_params));
                                                    break;
                                                }
                                                if backend_kind != AcpBackendKind::Agy
                                                    && let Some((concurrent_req_id, concurrent_params)) =
                                                        extract_concurrent_prompt_for(&next_msg, &session_id)
                                                {
                                                    self.state.lock().unwrap().received_requests.push((
                                                        "session/prompt".to_owned(),
                                                        concurrent_params,
                                                    ));
                                                    let err = concurrent_prompt_reject_error(
                                                        backend_kind,
                                                        concurrent_req_id,
                                                    );
                                                    if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                        abort_connection = true;
                                                        break;
                                                    }
                                                    continue;
                                                }
                                                record_inbound_permission_response(&next_msg, &self.state);
                                            }
                                            () = &mut sleep => {
                                                break;
                                            }
                                        }
                                    }
                                    if cancelled || steered_next.is_some() || abort_connection {
                                        break;
                                    }
                                }
                                {
                                    let mut st = self.state.lock().unwrap();
                                    if let Some(rec) = st.sessions.get_mut(&session_id) {
                                        rec.replay_history.push(update.clone());
                                    }
                                    if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                        tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                                    }
                                }
                                let note = build_session_update_note(&session_id, update);
                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                    reader_task.abort();
                                    return;
                                }
                                record_turn_update_part(
                                    backend_kind,
                                    &session_id,
                                    update,
                                    self.clock.now_ms(),
                                    &mut turn_parent_parts,
                                );
                            }
                            if abort_connection {
                                self.state
                                    .lock()
                                    .unwrap()
                                    .taint_turns(&session_id, &baton_prompt_seqs);
                                break;
                            }
                        }

                        if let Some((next_req_id, next_params)) = steered_next {
                            // Real `agy acp` concurrent `session/prompt` baton-handoff:
                            // resolve P1 cleanly with `end_turn` (ZERO cancel, ZERO swarm kill) and
                            // continue streaming under P2 in the next iteration!
                            let steer_text = extract_prompt_blocks(&next_params).join("\n");
                            let (_, _, meta_req_key) = extract_canban_meta(&next_params);
                            let handoff_usage = turn.usage.clone().unwrap_or_else(
                                || json!({ "inputTokens": 42, "outputTokens": 18 }),
                            );
                            let handoff_resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "stopReason": "end_turn",
                                    "usage": handoff_usage,
                                }
                            });
                            if write_json_line(&mut agent_tx, &handoff_resp, chunk)
                                .await
                                .is_err()
                            {
                                abort_connection = true;
                                break;
                            }
                            {
                                let mut st = self.state.lock().unwrap();
                                st.native_steer_count += 1;
                                st.prompt_steer_count += 1;
                                st.steer_telemetry.push(SimAcpSteerTelemetry {
                                    child_session_id: session_id.clone(),
                                    expected_turn_id: format!("prompt-baton-{telemetry_idx}"),
                                    client_request_key: meta_req_key,
                                    text: steer_text,
                                    received_at_ms: self.clock.now_ms(),
                                });
                                let tainted = st.tainted_connections.contains(&connection_id);
                                for part in turn_parent_parts {
                                    st.emitted_parent_replies.push(SimAcpEmittedReply {
                                        session_id: session_id.clone(),
                                        thread_id: meta_thread_id.clone(),
                                        trigger_message_id: meta_trigger_msg_id.clone(),
                                        client_request_key: meta_client_req_key.clone(),
                                        prompt_seq,
                                        is_steer_reply: is_steered_prompt,
                                        emitted_at_ms: part.emitted_at_ms,
                                        kind: part.kind,
                                        text: part.text,
                                        tool_call_id: part.tool_call_id,
                                        expected_tool_status: part.expected_tool_status,
                                        expected_tool_output_markers: part
                                            .expected_tool_output_markers,
                                        pre_steer_inflight: part.pre_steer_inflight,
                                        steer_trigger_message_id: part.steer_trigger_message_id,
                                        steer_client_request_key: part.steer_client_request_key,
                                        unsolicited: false,
                                        tainted,
                                        conn_crashed: tainted,
                                    });
                                }
                                if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                    tel.completed_at_ms = Some(self.clock.now_ms());
                                }
                            }
                            current_req_id = next_req_id;
                            current_params = next_params;
                            is_steered_prompt = true;
                            continue;
                        }

                        if cancelled && turn.cancel_settle_delay_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                turn.cancel_settle_delay_ms,
                            ))
                            .await;
                        }

                        let is_cancelled_turn =
                            cancelled || turn.stop_reason.eq_ignore_ascii_case("cancelled");
                        if is_cancelled_turn {
                            self.state
                                .lock()
                                .unwrap()
                                .taint_turns(&session_id, &baton_prompt_seqs);
                        }

                        if let Some(tel) = self
                            .state
                            .lock()
                            .unwrap()
                            .prompt_telemetry
                            .get_mut(telemetry_idx)
                        {
                            tel.completed_at_ms = Some(self.clock.now_ms());
                        }
                        let resp = if cancelled
                            && self
                                .failpoints
                                .check(FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR)
                                .is_err()
                        {
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32800,
                                    "message": "Request cancelled",
                                }
                            })
                        } else {
                            let stop_reason = if cancelled {
                                "cancelled".to_owned()
                            } else {
                                turn.stop_reason
                            };
                            let result_usage = turn.usage.unwrap_or_else(
                                || json!({ "inputTokens": 42, "outputTokens": 18 }),
                            );
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "stopReason": stop_reason,
                                    "usage": result_usage,
                                }
                            })
                        };
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            abort_connection = true;
                        } else {
                            let started_tool_ids: std::collections::BTreeSet<String> =
                                turn_parent_parts
                                    .iter()
                                    .filter(|p| p.kind == SimAcpEmittedPartKind::ToolCall)
                                    .filter_map(|p| p.tool_call_id.clone())
                                    .collect();
                            if !turn_parent_parts.is_empty() {
                                let mut st = self.state.lock().unwrap();
                                let conn_tainted = st.tainted_connections.contains(&connection_id);
                                for part in turn_parent_parts {
                                    if is_cancelled_turn && !part.pre_steer_inflight {
                                        continue;
                                    }
                                    st.emitted_parent_replies.push(SimAcpEmittedReply {
                                        session_id: session_id.clone(),
                                        thread_id: meta_thread_id.clone(),
                                        trigger_message_id: meta_trigger_msg_id.clone(),
                                        client_request_key: meta_client_req_key.clone(),
                                        prompt_seq,
                                        is_steer_reply: is_steered_prompt,
                                        emitted_at_ms: part.emitted_at_ms,
                                        kind: part.kind,
                                        text: part.text,
                                        tool_call_id: part.tool_call_id,
                                        expected_tool_status: part.expected_tool_status,
                                        expected_tool_output_markers: part
                                            .expected_tool_output_markers,
                                        pre_steer_inflight: part.pre_steer_inflight,
                                        steer_trigger_message_id: part.steer_trigger_message_id,
                                        steer_client_request_key: part.steer_client_request_key,
                                        unsolicited: false,
                                        tainted: conn_tainted || is_cancelled_turn,
                                        conn_crashed: conn_tainted,
                                    });
                                }
                            }
                            if cancelled {
                                let mut trailing = turn.post_cancel_trailing_updates;
                                if trailing.is_empty()
                                    && self
                                        .failpoints
                                        .check(FP_ACP_POST_CANCEL_TRAILING_UPDATE)
                                        .is_err()
                                {
                                    trailing.push(json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {
                                        "type": "text",
                                        "text": format!(" [post-cancel-trailing-flush-{prompt_seq}]")
                                    }
                                }));
                                }
                                for trail_update in trailing {
                                    // Yield briefly so the client settles `session/prompt` first,
                                    // reproducing the real `pi-acp` post-settle trailing flush race.
                                    tokio::task::yield_now().await;
                                    let note =
                                        build_session_update_note(&session_id, &trail_update);
                                    if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                        abort_connection = true;
                                        break;
                                    }
                                    if let Some((kind, text, tool_call_id)) =
                                        extract_post_cancel_trailing_part(
                                            backend_kind,
                                            &session_id,
                                            &trail_update,
                                        )
                                    {
                                        let was_started_before_cancel = tool_call_id
                                            .as_deref()
                                            .is_some_and(|cid| started_tool_ids.contains(cid));
                                        self.state
                                            .lock()
                                            .unwrap()
                                            .post_cancel_trailing_emissions
                                            .push(SimAcpPostCancelTrailing {
                                                session_id: session_id.clone(),
                                                thread_id: meta_thread_id.clone(),
                                                prompt_seq,
                                                emitted_at_ms: self.clock.now_ms(),
                                                kind,
                                                text,
                                                tool_call_id,
                                                was_started_before_cancel,
                                            });
                                    }
                                }
                            }
                        }
                        break;
                    }
                    if abort_connection {
                        self.state
                            .lock()
                            .unwrap()
                            .taint_turns(&baton_session_id, &baton_prompt_seqs);
                        break;
                    }
                }
                other => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let err = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": format!("method '{other}' not found in SimAcpTransport")
                            }
                        });
                        if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }

        if let Some(ref cur_sid) = current_session_id {
            let mut st = self.state.lock().unwrap();
            st.unsolicited_senders.remove(cur_sid);
        }
        reader_task.abort();
    }
}

pub(super) fn extract_system_prompt_text(meta: Option<&Value>) -> Option<String> {
    let meta = meta?;
    meta.pointer("/antigravity/systemPrompt/append")
        .and_then(Value::as_str)
        .or_else(|| {
            meta.pointer("/antigravity/systemPrompt")
                .and_then(Value::as_str)
        })
        .or_else(|| meta.pointer("/systemPrompt/append").and_then(Value::as_str))
        .or_else(|| meta.pointer("/systemPrompt").and_then(Value::as_str))
        .map(str::to_owned)
}

fn extract_prompt_blocks(params: &Value) -> Vec<String> {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_prompt_images(params: &Value) -> Vec<(String, String)> {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(|b| {
                    let mime = b.get("mimeType").and_then(Value::as_str)?.to_owned();
                    let data = b.get("data").and_then(Value::as_str)?.to_owned();
                    Some((mime, data))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_cancel_for(msg: &Value, session_id: &str) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("session/cancel")
        && msg
            .get("params")
            .and_then(|p| p.get("sessionId"))
            .and_then(Value::as_str)
            == Some(session_id)
}

fn extract_concurrent_prompt_for(msg: &Value, session_id: &str) -> Option<(Value, Value)> {
    if msg.get("method").and_then(Value::as_str) != Some("session/prompt") {
        return None;
    }
    let req_id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    if params.get("sessionId").and_then(Value::as_str) != Some(session_id) {
        return None;
    }
    Some((req_id, params))
}

pub(super) fn record_cancel(state: &Arc<Mutex<SimAcpState>>, session_id: &str, now_ms: u64) {
    let mut st = state.lock().unwrap();
    st.received_cancels.push(session_id.to_owned());
    if let Some(rec) = st.sessions.get_mut(session_id) {
        rec.cancelled = true;
        rec.last_active_ms = now_ms;
    }
}

pub(super) struct TurnEmittedPart {
    pub(super) kind: SimAcpEmittedPartKind,
    pub(super) text: String,
    pub(super) tool_call_id: Option<String>,
    expected_tool_status: Option<String>,
    expected_tool_output_markers: Vec<String>,
    emitted_at_ms: u64,
    pre_steer_inflight: bool,
    steer_trigger_message_id: Option<String>,
    steer_client_request_key: Option<String>,
}

fn concurrent_prompt_reject_error(backend_kind: AcpBackendKind, req_id: Value) -> Value {
    let message = match backend_kind {
        AcpBackendKind::Pi => {
            "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
        }
        _ => "Agent is already processing an active prompt",
    };
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": req_id,
        "error": {
            "code": -32603,
            "message": message,
        }
    })
}

pub(super) fn extract_tool_status(update: &Value) -> Option<String> {
    update
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) fn push_unique_marker(out: &mut Vec<String>, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_owned());
    }
}

pub(super) fn extract_tool_output_markers(update: &Value) -> Vec<String> {
    let mut markers = Vec::new();
    if let Some(raw) = update.get("rawOutput").or_else(|| update.get("output")) {
        if let Some(s) = raw.as_str() {
            push_unique_marker(&mut markers, s);
        }
        if let Some(obj) = raw.as_object() {
            for key in ["text", "summary", "output", "message"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    push_unique_marker(&mut markers, s);
                }
            }
        }
    }
    if let Some(items) = update.get("content").and_then(Value::as_array) {
        for item in items {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "content"
                && let Some(text) = item
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
            {
                push_unique_marker(&mut markers, text);
            }
            if kind == "diff" {
                if let Some(new_text) = item.get("newText").and_then(Value::as_str) {
                    push_unique_marker(&mut markers, new_text);
                }
                if let Some(path) = item.get("path").and_then(Value::as_str) {
                    push_unique_marker(&mut markers, path);
                }
            }
        }
    }
    markers
}

pub(super) fn extract_post_cancel_trailing_part(
    backend_kind: AcpBackendKind,
    session_id: &str,
    update: &Value,
) -> Option<(SimAcpEmittedPartKind, String, Option<String>)> {
    if let Some(part) = extract_parent_emitted_part(backend_kind, session_id, update) {
        return Some(part);
    }
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)?;
    if kind == "tool_call_update" {
        let call_id = update
            .get("toolCallId")
            .or_else(|| update.get("tool_call_id"))
            .or_else(|| update.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let title = update
            .get("title")
            .or_else(|| update.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(call_id);
        return Some((
            SimAcpEmittedPartKind::ToolCall,
            title.to_owned(),
            Some(call_id.to_owned()),
        ));
    }
    None
}

pub(super) fn record_turn_update_part(
    backend_kind: AcpBackendKind,
    session_id: &str,
    update: &Value,
    emitted_at_ms: u64,
    parts: &mut Vec<TurnEmittedPart>,
) {
    let kind_str = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind_str == "tool_call_update" {
        if let Some(call_id) = update
            .get("toolCallId")
            .or_else(|| update.get("tool_call_id"))
            .or_else(|| update.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Some(existing) = parts.iter_mut().rev().find(|p| {
                p.kind == SimAcpEmittedPartKind::ToolCall
                    && p.tool_call_id.as_deref() == Some(call_id)
            })
        {
            if let Some(status) = extract_tool_status(update) {
                existing.expected_tool_status = Some(status);
            }
            for marker in extract_tool_output_markers(update) {
                push_unique_marker(&mut existing.expected_tool_output_markers, &marker);
            }
        }
        return;
    }
    if let Some((kind, text, tool_call_id)) =
        extract_parent_emitted_part(backend_kind, session_id, update)
    {
        let expected_tool_status = (kind == SimAcpEmittedPartKind::ToolCall)
            .then(|| extract_tool_status(update))
            .flatten();
        let expected_tool_output_markers = if kind == SimAcpEmittedPartKind::ToolCall {
            extract_tool_output_markers(update)
        } else {
            Vec::new()
        };
        parts.push(TurnEmittedPart {
            kind,
            text,
            tool_call_id,
            expected_tool_status,
            expected_tool_output_markers,
            emitted_at_ms,
            pre_steer_inflight: false,
            steer_trigger_message_id: None,
            steer_client_request_key: None,
        });
    }
}

pub(super) fn take_inflight_pre_steer_text(
    scripted: &mut Option<String>,
    failpoints: &Failpoints,
    session_id: &str,
    prompt_seq: u64,
) -> Option<String> {
    if let Some(text) = scripted.take() {
        return (!text.is_empty()).then_some(text);
    }
    if failpoints.check(FP_ACP_INFLIGHT_PRE_STEER_CHUNK).is_err() {
        return Some(format!(
            " [inflight-pre-steer-{session_id}-p1-{prompt_seq}]"
        ));
    }
    None
}

fn is_swarm_or_team_control_tool(title: &str) -> bool {
    matches!(
        title,
        "swarm"
            | "post_message"
            | "read_board"
            | "swarm_wait"
            | "swarm_add"
            | "swarm_kill"
            | "TeamCreate"
            | "TeammateTool"
            | "TaskCreate"
            | "SendMessage"
            | "TaskUpdate"
            | "TeamDelete"
    )
}

pub(super) fn extract_parent_emitted_part(
    backend_kind: AcpBackendKind,
    session_id: &str,
    update: &Value,
) -> Option<(SimAcpEmittedPartKind, String, Option<String>)> {
    if update.get("codexNotification").is_some() {
        return None;
    }
    if extract_frame_parent_correlation(update).is_some() {
        return None;
    }
    if let Some(override_sid) = update
        .get("sessionId")
        .or_else(|| update.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && override_sid != session_id
    {
        return None;
    }
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)?;
    match kind {
        "agent_message_chunk" | "text_delta" | "text" => {
            let chunk = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))?;
            (!chunk.is_empty()).then(|| (SimAcpEmittedPartKind::Text, chunk.to_owned(), None))
        }
        "agent_thought_chunk" | "thinking_delta" | "thinking" => {
            let chunk = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))?;
            (!chunk.is_empty()).then(|| (SimAcpEmittedPartKind::Thought, chunk.to_owned(), None))
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(call_id);
            if backend_kind != AcpBackendKind::Pi && is_swarm_or_team_control_tool(title) {
                return None;
            }
            Some((
                SimAcpEmittedPartKind::ToolCall,
                title.to_owned(),
                Some(call_id.to_owned()),
            ))
        }
        _ => None,
    }
}

fn record_inbound_permission_response(
    msg: &Value,
    state: &Arc<Mutex<SimAcpState>>,
) -> Option<(AcpJsonRpcId, AcpPermissionResponse)> {
    let id_val = msg.get("id")?.clone();
    let result_val = msg.get("result")?.clone();
    let req_id: AcpJsonRpcId = serde_json::from_value(id_val).ok()?;
    let resp: AcpPermissionResponse = serde_json::from_value(result_val).ok()?;
    state
        .lock()
        .unwrap()
        .received_permission_responses
        .push((req_id.clone(), resp.clone()));
    Some((req_id, resp))
}

fn build_session_update_note(session_id: &str, update: &Value) -> Value {
    let mut params = json!({
        "sessionId": session_id,
        "update": update,
    });
    if let Some(meta) = update.get("_meta").filter(|v| !v.is_null()) {
        params["_meta"] = meta.clone();
    }
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": "session/update",
        "params": params,
    })
}

fn frame_tool_call_id(update: &Value) -> Option<String> {
    update
        .get("toolCallId")
        .or_else(|| update.get("tool_call_id"))
        .or_else(|| update.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_frame_parent_correlation(update: &Value) -> Option<String> {
    canban_acp::extract_parent_correlation(update, update.get("_meta"))
}

fn find_first_parent_child_pair(updates: &[Value]) -> Option<(usize, usize)> {
    for (child_idx, child) in updates.iter().enumerate() {
        let Some(parent_id) = extract_frame_parent_correlation(child) else {
            continue;
        };
        if let Some(parent_idx) = updates[..child_idx]
            .iter()
            .position(|u| frame_tool_call_id(u).as_deref() == Some(parent_id.as_str()))
        {
            return Some((parent_idx, child_idx));
        }
    }
    None
}

fn is_subagent_like_frame(update: &Value) -> bool {
    let su = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if su != "tool_call" && su != "tool_call_update" {
        return false;
    }
    if update
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|k| k.eq_ignore_ascii_case("subagent"))
    {
        return true;
    }
    let name = update
        .get("_meta")
        .and_then(|m| m.get("claudeCode").or_else(|| m.get("claude_code")))
        .and_then(|cc| cc.get("toolName").or_else(|| cc.get("tool_name")))
        .and_then(Value::as_str)
        .or_else(|| {
            update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
        });
    name.is_some_and(canban_acp::is_subagent_tool_name)
}

fn has_subagent_tool_frames(updates: &[Value]) -> bool {
    updates.iter().any(is_subagent_like_frame)
}

fn first_subagent_tool_call_id(updates: &[Value]) -> Option<String> {
    updates
        .iter()
        .find(|u| is_subagent_like_frame(u))
        .and_then(frame_tool_call_id)
}

fn inject_duplicate_and_out_of_order_frames(updates: &mut Vec<Value>) {
    let first_parent_running = updates
        .iter()
        .find(|u| {
            is_subagent_like_frame(u)
                && u.get("status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !canban_acp::AgentRunStatus::from_str_lossy(s).is_terminal())
        })
        .cloned();
    let first_child_running = updates
        .iter()
        .find(|u| {
            extract_frame_parent_correlation(u).is_some()
                && !is_subagent_like_frame(u)
                && u.get("status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !canban_acp::AgentRunStatus::from_str_lossy(s).is_terminal())
        })
        .cloned();
    let last_completed = updates
        .iter()
        .rev()
        .find(|u| {
            u.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| canban_acp::AgentRunStatus::from_str_lossy(s).is_terminal())
        })
        .cloned();

    // Duplicate a terminal completion frame, then replay stale early `running` frames out of order.
    if let Some(done) = last_completed {
        updates.push(done);
    }
    if let Some(child_run) = first_child_running {
        updates.push(child_run.clone());
        updates.push(child_run);
    }
    if let Some(parent_run) = first_parent_running {
        updates.push(parent_run);
    }
}
