//! Codex App-Server JSON-RPC 2.0 protocol loop (`SimAcpTransport::run_codex_app_server_agent`)
//! and Codex notification, prompt-block, MCP server, and approval response helpers.

use super::{
    AbortTaskGuard, ActiveProcessGuard, ActivePromptGuard, FP_ACP_CANCEL_RACE,
    FP_ACP_EOF_ON_INITIALIZE, FP_ACP_INTERLEAVE_PERMISSION, FP_ACP_LOAD_UNSUPPORTED,
    FP_ACP_MALFORMED_JSON, FP_ACP_MID_STREAM_EOF, FP_ACP_NATIVE_STEER_REJECT,
    FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT, SimAcpEmittedPartKind, SimAcpEmittedReply,
    SimAcpPermissionSpec, SimAcpPromptTelemetry, SimAcpScriptedTurn, SimAcpSessionRecord,
    SimAcpState, SimAcpSteerTelemetry, SimAcpTransport, SimCodexChildTurn,
    acp_v1::{
        extract_parent_emitted_part, extract_system_prompt_text, extract_tool_output_markers,
        extract_tool_status, push_unique_marker, record_cancel, take_inflight_pre_steer_text,
    },
    active_chunk_bytes, extract_canban_meta, write_json_line, write_wire_bytes,
};
use canban_acp::{
    AcpBackendKind, AcpJsonRpcId, AcpMcpServerConfig, AcpMcpServerEnv, AcpPermissionOutcome,
    AcpPermissionResponse, JSONRPC_VERSION,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncBufReadExt, BufReader, DuplexStream},
    sync::mpsc,
};

impl SimAcpTransport {
    pub(super) async fn run_codex_app_server_agent(
        self,
        agent_rx: DuplexStream,
        mut agent_tx: DuplexStream,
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

        while let Some(msg) = inbound_rx.recv().await {
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                record_codex_approval_response(&msg, &self.state);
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
                                "userAgent": format!("{}-codex-sim/1.0", self.backend_name),
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "initialized" => {}
                "thread/start" => {
                    if let Some(req_id) = id {
                        let thread_id = format!("thr-sim-{}", self.id_gen.next_id());
                        let cwd = params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let mcp_servers = extract_codex_mcp_servers(&params);
                        let now_ms = self.clock.now_ms();
                        let start_defaults = {
                            let mut st = self.state.lock().unwrap();
                            st.sessions.insert(
                                thread_id.clone(),
                                SimAcpSessionRecord {
                                    session_id: thread_id.clone(),
                                    cwd,
                                    mcp_servers,
                                    meta: None,
                                    prompt_history: Vec::new(),
                                    image_blocks: Vec::new(),
                                    replay_history: Vec::new(),
                                    load_count: 0,
                                    cancelled: false,
                                    current_model: None,
                                    current_mode: None,
                                    created_at_ms: now_ms,
                                    last_active_ms: now_ms,
                                },
                            );
                            st.active_session_by_conn
                                .insert(connection_id, thread_id.clone());
                            st.codex_thread_start_defaults.clone()
                        };
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let mut result_obj = json!({
                            "thread": { "id": thread_id }
                        });
                        if let Some((default_model, default_effort)) = start_defaults {
                            if let Some(m) = default_model {
                                result_obj["model"] = Value::String(m);
                            }
                            if let Some(e) = default_effort {
                                result_obj["reasoningEffort"] = Value::String(e);
                            }
                        }
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": result_obj
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "thread/resume" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_LOAD_UNSUPPORTED).is_err() {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "thread/resume not supported by simulated codex backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let now_ms = self.clock.now_ms();
                        let found = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(&thread_id) {
                                rec.load_count += 1;
                                rec.cancelled = false;
                                rec.last_active_ms = now_ms;
                                st.active_session_by_conn
                                    .insert(connection_id, thread_id.clone());
                                true
                            } else if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                                child.resumed_count += 1;
                                child.status = "active".to_owned();
                                true
                            } else {
                                false
                            }
                        };
                        if found {
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "thread": { "id": thread_id } }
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
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "thread/read" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if let Err(err_msg) = self
                            .failpoints
                            .check(FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT)
                        {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32050,
                                    "message": format!("thread/read failed: {err_msg}")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let now_sec = self.clock.now_ms() / 1000;
                        let thread_json = {
                            let st = self.state.lock().unwrap();
                            if let Some(child) = st.codex_child_threads.get(&thread_id) {
                                let status_type = if child.status.trim().is_empty() {
                                    "idle"
                                } else {
                                    child.status.as_str()
                                };
                                let status_obj = if status_type == "active" {
                                    json!({ "type": "active", "activeFlags": [] })
                                } else {
                                    json!({ "type": status_type })
                                };
                                Some(json!({
                                    "id": child.thread_id,
                                    "parentThreadId": child.parent_thread_id,
                                    "agentRole": child.agent_role,
                                    "agentNickname": child.agent_nickname,
                                    "model": child.model,
                                    "reasoningEffort": child.reasoning_effort,
                                    "createdAt": now_sec,
                                    "status": status_obj,
                                    "source": {
                                        "subAgent": {
                                            "thread_spawn": {
                                                "parent_thread_id": child.parent_thread_id.clone().unwrap_or_default(),
                                                "depth": child.depth.max(1),
                                                "agent_path": child.agent_path,
                                                "agent_role": child.agent_role,
                                                "agent_nickname": child.agent_nickname,
                                            }
                                        }
                                    },
                                    "turns": [],
                                }))
                            } else {
                                st.sessions.get(&thread_id).map(|rec| {
                                    json!({
                                        "id": rec.session_id,
                                        "createdAt": rec.created_at_ms / 1000,
                                        "status": { "type": "idle" },
                                        "turns": [],
                                    })
                                })
                            }
                        };
                        if let Some(thread_obj) = thread_json {
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "thread": thread_obj }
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
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "thread/turns/list" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let sort_desc = params
                            .get("sortDirection")
                            .and_then(Value::as_str)
                            .unwrap_or("desc")
                            == "desc";
                        let limit = params
                            .get("limit")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(50)
                            .clamp(1, 200);
                        let offset = params
                            .get("cursor")
                            .and_then(Value::as_str)
                            .and_then(|c| c.strip_prefix("turn-off:"))
                            .and_then(|n| n.parse::<usize>().ok())
                            .unwrap_or(0);
                        let turns_opt = {
                            let st = self.state.lock().unwrap();
                            st.codex_child_threads
                                .get(&thread_id)
                                .map(|c| c.turns.clone())
                        };
                        if let Some(mut turns) = turns_opt {
                            if sort_desc {
                                turns.reverse();
                            }
                            let total = turns.len();
                            let page: Vec<Value> = turns
                                .into_iter()
                                .skip(offset)
                                .take(limit)
                                .map(|t| json!({ "id": t.id, "status": t.status, "items": [] }))
                                .collect();
                            let next_off = offset + page.len();
                            let next_cursor =
                                (next_off < total).then(|| format!("turn-off:{next_off}"));
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "data": page,
                                    "nextCursor": next_cursor,
                                    "backwardsCursor": Value::Null,
                                }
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
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "thread/items/list" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if let Err(err_msg) = self
                            .failpoints
                            .check(FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT)
                        {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32050,
                                    "message": format!("thread/items/list failed: {err_msg}")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let turn_filter = params
                            .get("turnId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let sort_desc = params
                            .get("sortDirection")
                            .and_then(Value::as_str)
                            .unwrap_or("asc")
                            == "desc";
                        let limit = params
                            .get("limit")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(50)
                            .clamp(1, 200);
                        let offset = params
                            .get("cursor")
                            .and_then(Value::as_str)
                            .and_then(|c| c.strip_prefix("item-off:"))
                            .and_then(|n| n.parse::<usize>().ok())
                            .unwrap_or(0);
                        let items_opt = {
                            let st = self.state.lock().unwrap();
                            st.codex_child_threads
                                .get(&thread_id)
                                .map(|c| c.items.clone())
                        };
                        if let Some(mut items) = items_opt {
                            if let Some(ref tf) = turn_filter {
                                items.retain(|entry| {
                                    entry.get("turnId").and_then(Value::as_str) == Some(tf.as_str())
                                });
                            }
                            if sort_desc {
                                items.reverse();
                            }
                            let total = items.len();
                            let page: Vec<Value> =
                                items.into_iter().skip(offset).take(limit).collect();
                            let next_off = offset + page.len();
                            let next_cursor =
                                (next_off < total).then(|| format!("item-off:{next_off}"));
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "data": page,
                                    "nextCursor": next_cursor,
                                    "backwardsCursor": Value::Null,
                                }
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
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "turn/steer" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let expected_turn_id = params
                            .get("expectedTurnId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let text = extract_codex_prompt_blocks(&params).join("\n");
                        let (_, _, meta_req_key) = extract_canban_meta(&params);
                        let steer_req_key = meta_req_key.or_else(|| {
                            params
                                .get("clientRequestKey")
                                .or_else(|| params.get("client_request_key"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        });
                        let now_ms = self.clock.now_ms();
                        let steer_res: std::result::Result<String, String> = {
                            let mut st = self.state.lock().unwrap();
                            st.steer_telemetry.push(SimAcpSteerTelemetry {
                                child_session_id: thread_id.clone(),
                                expected_turn_id: expected_turn_id.clone(),
                                client_request_key: steer_req_key,
                                text: text.clone(),
                                received_at_ms: now_ms,
                            });
                            if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                                let active_matches = child
                                    .turns
                                    .iter()
                                    .any(|t| t.id == expected_turn_id && t.status == "inProgress");
                                if active_matches {
                                    child.steered_messages.push(text.clone());
                                    let item_idx = child.items.len() + 1;
                                    child.items.push(json!({
                                        "turnId": expected_turn_id,
                                        "startedAtMs": now_ms,
                                        "completedAtMs": now_ms,
                                        "item": {
                                            "type": "userMessage",
                                            "id": format!("steer-item-{item_idx}"),
                                            "content": [{ "type": "text", "text": text }],
                                        }
                                    }));
                                    Ok(expected_turn_id)
                                } else {
                                    Err(format!(
                                        "expectedTurnId '{expected_turn_id}' is not active on thread '{thread_id}'"
                                    ))
                                }
                            } else {
                                Err(format!("unknown threadId '{thread_id}'"))
                            }
                        };
                        let frame = match steer_res {
                            Ok(turn_id) => json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "turnId": turn_id }
                            }),
                            Err(msg) => json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": { "code": -32002, "message": msg }
                            }),
                        };
                        if write_json_line(&mut agent_tx, &frame, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "thread/unsubscribe" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let status = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                                child.unsubscribed_count += 1;
                                child.status = "notLoaded".to_owned();
                                for turn in &mut child.turns {
                                    if turn.status == "inProgress" {
                                        turn.status = "interrupted".to_owned();
                                    }
                                }
                                "unsubscribed"
                            } else {
                                "notLoaded"
                            }
                        };
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": { "status": status }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "turn/interrupt" => {
                    if let Some(tid) = params.get("threadId").and_then(Value::as_str) {
                        record_cancel(&self.state, tid, self.clock.now_ms());
                        let target_turn = params.get("turnId").and_then(Value::as_str);
                        let mut st = self.state.lock().unwrap();
                        if let Some(child) = st.codex_child_threads.get_mut(tid) {
                            child.interrupted_count += 1;
                            child.status = "idle".to_owned();
                            for turn in &mut child.turns {
                                if turn.status == "inProgress"
                                    && target_turn.is_none_or(|t| t == turn.id)
                                {
                                    turn.status = "interrupted".to_owned();
                                }
                            }
                        }
                    }
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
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
                "model/list" => {
                    if let Some(req_id) = id {
                        let (configured, page_size_opt) = {
                            let st = self.state.lock().unwrap();
                            (st.available_models.clone(), st.codex_model_list_page_size)
                        };
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = if let Some(models) = configured {
                            let all_data: Vec<Value> = models
                                .into_iter()
                                .enumerate()
                                .filter_map(|(idx, m)| {
                                    let mid = m
                                        .get("modelId")
                                        .or_else(|| m.get("model"))
                                        .or_else(|| m.get("id"))
                                        .and_then(Value::as_str)?
                                        .to_owned();
                                    let name = m
                                        .get("displayName")
                                        .or_else(|| m.get("name"))
                                        .and_then(Value::as_str)
                                        .unwrap_or(&mid)
                                        .to_owned();
                                    let is_default = m
                                        .get("isDefault")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(idx == 0);
                                    let mut obj = json!({
                                        "id": mid,
                                        "model": mid,
                                        "displayName": name,
                                        "isDefault": is_default,
                                    });
                                    if let Some(effs) = m.get("supportedReasoningEfforts") {
                                        obj["supportedReasoningEfforts"] = effs.clone();
                                    }
                                    if let Some(levels) = m.get("supported_reasoning_levels") {
                                        obj["supported_reasoning_levels"] = levels.clone();
                                    }
                                    if let Some(def_eff) = m.get("defaultReasoningEffort") {
                                        obj["defaultReasoningEffort"] = def_eff.clone();
                                    }
                                    if let Some(def_lvl) = m.get("default_reasoning_level") {
                                        obj["default_reasoning_level"] = def_lvl.clone();
                                    }
                                    if let Some(def_eff) = m.get("defaultEffort") {
                                        obj["defaultEffort"] = def_eff.clone();
                                    }
                                    Some(obj)
                                })
                                .collect();
                            let offset = params
                                .get("cursor")
                                .and_then(Value::as_str)
                                .and_then(|c| c.strip_prefix("page:"))
                                .and_then(|n| n.parse::<usize>().ok())
                                .unwrap_or(0)
                                .min(all_data.len());
                            let req_limit = params
                                .get("limit")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize)
                                .filter(|&n| n > 0);
                            let effective_limit =
                                match (page_size_opt.filter(|&n| n > 0), req_limit) {
                                    (Some(p), Some(r)) => Some(p.min(r)),
                                    (Some(p), None) => Some(p),
                                    (None, r) => r,
                                };
                            let end = effective_limit
                                .map(|lim| offset.saturating_add(lim).min(all_data.len()))
                                .unwrap_or(all_data.len());
                            let page_data = all_data[offset..end].to_vec();
                            let mut result_obj = json!({ "data": page_data });
                            if end < all_data.len() {
                                result_obj["nextCursor"] = Value::String(format!("page:{end}"));
                            }
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": result_obj
                            })
                        } else {
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "method 'model/list' not found in SimAcpTransport (codex app-server)"
                                }
                            })
                        };
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "skills/list" => {
                    if let Some(req_id) = id {
                        let cwd = params
                            .get("cwds")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "data": [{
                                    "cwd": cwd,
                                    "skills": [
                                        {
                                            "name": "dst",
                                            "description": "Deterministic Simulation Testing workflow",
                                            "path": "/sim/skills/dst/SKILL.md",
                                            "scope": "user",
                                            "enabled": true
                                        },
                                        {
                                            "name": "disabled-skill",
                                            "description": "Disabled skill must be filtered",
                                            "path": "/sim/skills/disabled/SKILL.md",
                                            "scope": "user",
                                            "enabled": false
                                        }
                                    ]
                                }]
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "thread/compact/start" => {
                    if let Some(req_id) = id {
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let compact_turn_id = format!("turn-compact-{}", self.id_gen.next_id());
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "turn": { "id": compact_turn_id },
                                "turnId": compact_turn_id,
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                        let done_notif = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "turn/completed",
                            "params": {
                                "threadId": thread_id,
                                "turnId": compact_turn_id,
                                "turn": { "id": compact_turn_id, "status": "completed" },
                            }
                        });
                        if write_json_line(&mut agent_tx, &done_notif, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                "turn/start" => {
                    let Some(req_id) = id else {
                        continue;
                    };
                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let turn_id = format!("turn-sim-{}", self.id_gen.next_id());
                    let prompt_blocks = extract_codex_prompt_blocks(&params);
                    let prompt_text = prompt_blocks.join("\n");

                    // Child thread `turn/start` (e.g. from `control_child(Resume { text })`)
                    // updates the simulated child thread directly without consuming a parent scripted turn.
                    let (child_meta_tid, child_meta_trig, child_meta_key) =
                        extract_canban_meta(&params);
                    let child_burst_count = {
                        let mut st = self.state.lock().unwrap();
                        if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                            let now_ms = self.clock.now_ms();
                            child.status = "active".to_owned();
                            child.turns.push(SimCodexChildTurn {
                                id: turn_id.clone(),
                                status: "inProgress".to_owned(),
                            });
                            if !prompt_text.is_empty() {
                                let idx = child.items.len() + 1;
                                child.items.push(json!({
                                    "turnId": turn_id,
                                    "startedAtMs": now_ms,
                                    "completedAtMs": now_ms,
                                    "item": {
                                        "type": "userMessage",
                                        "id": format!("resume-item-{idx}"),
                                        "content": [{ "type": "text", "text": prompt_text }],
                                    }
                                }));
                            }
                            let burst = child.emit_stream_burst_on_start;
                            if child_meta_key.is_some() {
                                let prompt_bytes: usize =
                                    prompt_blocks.iter().map(String::len).sum();
                                let turn_index = st
                                    .prompt_telemetry
                                    .iter()
                                    .filter(|t| t.session_id == thread_id)
                                    .count();
                                let child_prompt_seq = st.next_prompt_seq(&thread_id);
                                st.prompt_telemetry.push(SimAcpPromptTelemetry {
                                    session_id: thread_id.clone(),
                                    acp_session_id: thread_id.clone(),
                                    thread_id: child_meta_tid.or_else(|| Some(thread_id.clone())),
                                    trigger_message_id: child_meta_trig,
                                    client_request_key: child_meta_key,
                                    prompt_seq: child_prompt_seq,
                                    prompt_received_at_ms: now_ms,
                                    completed_at_ms: Some(now_ms),
                                    chunk_emitted_at_ms: Vec::new(),
                                    turn_index,
                                    system_prompt_text: None,
                                    prompt_blocks: prompt_blocks.clone(),
                                    prompt_bytes,
                                    system_prompt_bytes: 0,
                                });
                            }
                            Some(burst)
                        } else {
                            None
                        }
                    };
                    if let Some(burst_count) = child_burst_count {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let start_resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "turn": {
                                    "id": turn_id,
                                    "status": "inProgress",
                                }
                            }
                        });
                        if write_json_line(&mut agent_tx, &start_resp, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        // Emit child-thread streaming notifications (which must NOT leak into
                        // parent chat or deadlock `run_reader` when parent is idle).
                        for idx in 0..burst_count {
                            let child_notif = match idx % 3 {
                                0 => json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": turn_id,
                                        "itemId": format!("child-msg-{idx}"),
                                        "delta": format!("child-stream-chunk-{idx}"),
                                    }
                                }),
                                1 => json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "item/started",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": turn_id,
                                        "item": {
                                            "type": "commandExecution",
                                            "id": format!("child-cmd-{idx}"),
                                            "command": "echo child-isolated",
                                        }
                                    }
                                }),
                                _ => json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "turn/plan/updated",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": turn_id,
                                        "plan": [{ "step": "child private plan", "status": "in_progress" }],
                                    }
                                }),
                            };
                            if write_json_line(&mut agent_tx, &child_notif, chunk)
                                .await
                                .is_err()
                            {
                                reader_task.abort();
                                return;
                            }
                        }
                        continue;
                    }

                    let prompt_images = extract_codex_prompt_images(&params);
                    let (meta_thread_id, meta_trigger_msg_id, meta_client_req_key) =
                        extract_canban_meta(&params);
                    let concurrency_key =
                        meta_thread_id.clone().unwrap_or_else(|| thread_id.clone());
                    let _active_prompt_guard =
                        ActivePromptGuard::enter(Arc::clone(&self.state), concurrency_key);
                    let prompt_received_at_ms = self.clock.now_ms();
                    let (base_prompt_seq, telemetry_idx, turn) = {
                        let mut st = self.state.lock().unwrap();
                        let base_prompt_seq = st.next_prompt_seq(&thread_id);
                        if !prompt_images.is_empty() {
                            st.received_image_blocks
                                .extend(prompt_images.iter().cloned());
                        }
                        let (turn_index, system_prompt_text) =
                            if let Some(rec) = st.sessions.get(&thread_id) {
                                (
                                    rec.prompt_history.len(),
                                    extract_system_prompt_text(rec.meta.as_ref()),
                                )
                            } else {
                                (
                                    st.prompt_telemetry
                                        .iter()
                                        .filter(|t| t.session_id == thread_id)
                                        .count(),
                                    None,
                                )
                            };
                        let prompt_bytes: usize = prompt_blocks.iter().map(String::len).sum();
                        let system_prompt_bytes = system_prompt_text.as_deref().map_or(0, str::len);
                        let telemetry_idx = st.prompt_telemetry.len();
                        st.prompt_telemetry.push(SimAcpPromptTelemetry {
                            session_id: thread_id.clone(),
                            acp_session_id: thread_id.clone(),
                            thread_id: meta_thread_id.clone(),
                            trigger_message_id: meta_trigger_msg_id.clone(),
                            client_request_key: meta_client_req_key.clone(),
                            prompt_seq: base_prompt_seq,
                            prompt_received_at_ms,
                            completed_at_ms: None,
                            chunk_emitted_at_ms: Vec::new(),
                            turn_index,
                            system_prompt_text,
                            prompt_blocks,
                            prompt_bytes,
                            system_prompt_bytes,
                        });
                        if let Some(rec) = st.sessions.get_mut(&thread_id) {
                            rec.prompt_history.push(prompt_text);
                            rec.image_blocks.extend(prompt_images);
                            if let Some(policy) =
                                params.get("approvalPolicy").and_then(Value::as_str)
                            {
                                rec.current_mode = Some(policy.to_owned());
                            }
                            rec.cancelled = false;
                            rec.last_active_ms = self.clock.now_ms();
                        }
                        let is_merge_queue = st
                            .sessions
                            .get(&thread_id)
                            .is_some_and(|r| r.cwd.ends_with("_merge_queue"));
                        let turn = if st.hold_merge_queue_turns && is_merge_queue {
                            SimAcpScriptedTurn {
                                permission_request: Some(SimAcpPermissionSpec::default()),
                                ..SimAcpScriptedTurn::default()
                            }
                        } else {
                            st.scripted_turns.pop_front().unwrap_or_default()
                        };
                        (base_prompt_seq, telemetry_idx, turn)
                    };

                    let chunk = active_chunk_bytes(&self.failpoints, turn.partial_chunk_bytes);
                    let inject_malformed = turn.inject_malformed_line
                        || self.failpoints.check(FP_ACP_MALFORMED_JSON).is_err();
                    let inject_eof = turn.inject_mid_stream_eof
                        || self.failpoints.check(FP_ACP_MID_STREAM_EOF).is_err();
                    let inject_cancel_race = turn.cancel_race_yields > 0
                        || self.failpoints.check(FP_ACP_CANCEL_RACE).is_err();
                    let perm_spec = turn.permission_request.or_else(|| {
                        (self.failpoints.check(FP_ACP_INTERLEAVE_PERMISSION).is_err())
                            .then(SimAcpPermissionSpec::default)
                    });

                    // Respond immediately to `turn/start` with `inProgress` turn metadata.
                    let start_resp = json!({
                        "jsonrpc": JSONRPC_VERSION,
                        "id": req_id,
                        "result": {
                            "turn": {
                                "id": turn_id,
                                "status": "inProgress",
                            }
                        }
                    });
                    if write_json_line(&mut agent_tx, &start_resp, chunk)
                        .await
                        .is_err()
                    {
                        break;
                    }

                    let mut cancelled = false;
                    let item_id = format!("item-sim-{}", self.id_gen.next_id());
                    let mut active_trigger_msg_id = meta_trigger_msg_id.clone();
                    let mut active_client_req_key = meta_client_req_key.clone();
                    let mut active_prompt_seq = base_prompt_seq;
                    let mut active_is_steer = false;
                    let mut codex_turn_replies: Vec<SimAcpEmittedReply> = Vec::new();
                    let mut inflight_pre_steer_chunk = turn.inflight_pre_steer_chunk;

                    if let Some(first_update) = turn.updates.first() {
                        if let Some(tel) = self
                            .state
                            .lock()
                            .unwrap()
                            .prompt_telemetry
                            .get_mut(telemetry_idx)
                        {
                            tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                        }
                        let mut write_failed = false;
                        for note in codex_notifications_from_update(
                            &thread_id,
                            &turn_id,
                            &item_id,
                            first_update,
                        ) {
                            if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                write_failed = true;
                                break;
                            }
                        }
                        if write_failed {
                            break;
                        }
                        if let Some((kind, text, tool_call_id)) = extract_parent_emitted_part(
                            AcpBackendKind::Codex,
                            &thread_id,
                            first_update,
                        ) {
                            let expected_tool_status = (kind == SimAcpEmittedPartKind::ToolCall)
                                .then(|| extract_tool_status(first_update))
                                .flatten();
                            let expected_tool_output_markers =
                                if kind == SimAcpEmittedPartKind::ToolCall {
                                    extract_tool_output_markers(first_update)
                                } else {
                                    Vec::new()
                                };
                            codex_turn_replies.push(SimAcpEmittedReply {
                                session_id: thread_id.clone(),
                                thread_id: meta_thread_id.clone(),
                                trigger_message_id: active_trigger_msg_id.clone(),
                                client_request_key: active_client_req_key.clone(),
                                prompt_seq: active_prompt_seq,
                                is_steer_reply: active_is_steer,
                                emitted_at_ms: self.clock.now_ms(),
                                kind,
                                text,
                                tool_call_id,
                                expected_tool_status,
                                expected_tool_output_markers,
                                pre_steer_inflight: false,
                                steer_trigger_message_id: None,
                                steer_client_request_key: None,
                                unsolicited: false,
                                tainted: false,
                                conn_crashed: false,
                            });
                        }
                    }

                    if inject_eof {
                        break;
                    }

                    if inject_malformed
                        && write_wire_bytes(&mut agent_tx, b"{malformed-codex-json-line\n", chunk)
                            .await
                            .is_err()
                    {
                        break;
                    }

                    if inject_cancel_race {
                        let yields = turn.cancel_race_yields.max(4);
                        for _ in 0..yields {
                            tokio::task::yield_now().await;
                            while let Ok(next_msg) = inbound_rx.try_recv() {
                                if is_codex_interrupt_for(&next_msg, &thread_id) {
                                    cancelled = true;
                                    record_cancel(&self.state, &thread_id, self.clock.now_ms());
                                    if let Some(int_id) = next_msg.get("id") {
                                        let _ = write_json_line(
                                        &mut agent_tx,
                                        &json!({ "jsonrpc": JSONRPC_VERSION, "id": int_id, "result": {} }),
                                        chunk,
                                    )
                                    .await;
                                    }
                                } else {
                                    record_codex_approval_response(&next_msg, &self.state);
                                }
                            }
                            if cancelled {
                                break;
                            }
                        }
                    }

                    if !cancelled && let Some(perm) = perm_spec {
                        let perm_id =
                            AcpJsonRpcId::String(format!("codex-perm-{}", self.id_gen.next_id()));
                        let cmd = perm
                            .tool_call
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Run workspace command");
                        let perm_req = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": perm_id,
                            "method": "item/commandExecution/requestApproval",
                            "params": {
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "itemId": perm.tool_call.get("toolCallId").and_then(Value::as_str).unwrap_or("tc-codex-1"),
                                "command": cmd,
                            }
                        });
                        if write_json_line(&mut agent_tx, &perm_req, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }

                        loop {
                            let Some(next_msg) = inbound_rx.recv().await else {
                                reader_task.abort();
                                return;
                            };
                            if is_codex_interrupt_for(&next_msg, &thread_id) {
                                cancelled = true;
                                record_cancel(&self.state, &thread_id, self.clock.now_ms());
                                if let Some(int_id) = next_msg.get("id") {
                                    let _ = write_json_line(
                                    &mut agent_tx,
                                    &json!({ "jsonrpc": JSONRPC_VERSION, "id": int_id, "result": {} }),
                                    chunk,
                                )
                                .await;
                                }
                                break;
                            }
                            if let Some((resp_id, outcome)) =
                                record_codex_approval_response(&next_msg, &self.state)
                                && resp_id == perm_id
                            {
                                if matches!(outcome.outcome, AcpPermissionOutcome::Cancelled) {
                                    cancelled = true;
                                }
                                break;
                            }
                        }
                    }

                    if !cancelled {
                        for update in turn.updates.iter().skip(1) {
                            if turn.inter_chunk_delay_ms > 0 {
                                let sleep = tokio::time::sleep(std::time::Duration::from_millis(
                                    turn.inter_chunk_delay_ms,
                                ));
                                tokio::pin!(sleep);
                                loop {
                                    tokio::select! {
                                        biased;
                                        maybe_msg = inbound_rx.recv() => {
                                            let Some(next_msg) = maybe_msg else {
                                                reader_task.abort();
                                                return;
                                            };
                                            if is_codex_interrupt_for(&next_msg, &thread_id) {
                                                cancelled = true;
                                                record_cancel(&self.state, &thread_id, self.clock.now_ms());
                                                if let Some(int_id) = next_msg.get("id") {
                                                    let _ = write_json_line(
                                                        &mut agent_tx,
                                                        &json!({ "jsonrpc": JSONRPC_VERSION, "id": int_id, "result": {} }),
                                                        chunk,
                                                    )
                                                    .await;
                                                }
                                                break;
                                            }
                                            if next_msg.get("method").and_then(Value::as_str) == Some("turn/steer") {
                                                let steer_params = next_msg.get("params").cloned().unwrap_or_else(|| json!({}));
                                                let steer_tid = steer_params
                                                    .get("threadId")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default()
                                                    .to_owned();
                                                let expected_tid = steer_params
                                                    .get("expectedTurnId")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default()
                                                    .to_owned();
                                                let steer_text = extract_codex_prompt_blocks(&steer_params).join("\n");
                                                let (steer_meta_tid, steer_meta_trig, meta_req_key) =
                                                    extract_canban_meta(&steer_params);
                                                if let Some(inflight_text) = take_inflight_pre_steer_text(
                                                    &mut inflight_pre_steer_chunk,
                                                    &self.failpoints,
                                                    &thread_id,
                                                    active_prompt_seq,
                                                ) {
                                                    let inflight_delta = json!({
                                                        "jsonrpc": JSONRPC_VERSION,
                                                        "method": "item/agentMessage/delta",
                                                        "params": {
                                                            "threadId": thread_id,
                                                            "turnId": turn_id,
                                                            "itemId": item_id,
                                                            "delta": inflight_text,
                                                        }
                                                    });
                                                    if write_json_line(&mut agent_tx, &inflight_delta, chunk)
                                                        .await
                                                        .is_ok()
                                                    {
                                                        let emitted_at = self.clock.now_ms();
                                                        if let Some(tel) = self.state
                                                            .lock()
                                                            .unwrap()
                                                            .prompt_telemetry
                                                            .get_mut(telemetry_idx)
                                                        {
                                                            tel.chunk_emitted_at_ms.push(emitted_at);
                                                        }
                                                        codex_turn_replies.push(SimAcpEmittedReply {
                                                            session_id: thread_id.clone(),
                                                            thread_id: meta_thread_id.clone(),
                                                            trigger_message_id: active_trigger_msg_id.clone(),
                                                            client_request_key: active_client_req_key.clone(),
                                                            prompt_seq: active_prompt_seq,
                                                            is_steer_reply: active_is_steer,
                                                            emitted_at_ms: emitted_at,
                                                            kind: SimAcpEmittedPartKind::Text,
                                                            text: inflight_text,
                                                            tool_call_id: None,
                                                            expected_tool_status: None,
                                                            expected_tool_output_markers: Vec::new(),
                                                            pre_steer_inflight: true,
                                                            steer_trigger_message_id: steer_meta_trig.clone(),
                                                            steer_client_request_key: meta_req_key.clone(),
                                                            unsolicited: false,
                                                            tainted: false,
                                                            conn_crashed: false,
                                                        });
                                                    }
                                                }
                                                let reject_steer = self.failpoints.check(FP_ACP_NATIVE_STEER_REJECT).is_err();
                                                if !reject_steer && steer_tid == thread_id && expected_tid == turn_id {
                                                    let steer_prompt_seq = {
                                                        let mut st = self.state.lock().unwrap();
                                                        st.native_steer_count += 1;
                                                        st.steer_telemetry.push(SimAcpSteerTelemetry {
                                                            child_session_id: steer_tid.clone(),
                                                            expected_turn_id: expected_tid.clone(),
                                                            client_request_key: meta_req_key.clone(),
                                                            text: steer_text.clone(),
                                                            received_at_ms: self.clock.now_ms(),
                                                        });
                                                        st.next_prompt_seq(&thread_id)
                                                    };
                                                    active_trigger_msg_id = steer_meta_trig;
                                                    active_client_req_key = meta_req_key;
                                                    active_prompt_seq = steer_prompt_seq;
                                                    active_is_steer = true;
                                                    if let Some(steer_id) = next_msg.get("id") {
                                                        let _ = write_json_line(
                                                            &mut agent_tx,
                                                            &json!({
                                                                "jsonrpc": JSONRPC_VERSION,
                                                                "id": steer_id,
                                                                "result": { "turnId": turn_id }
                                                            }),
                                                            chunk,
                                                        )
                                                        .await;
                                                    }
                                                    let steered_chunk = format!(" [steered: {steer_text}]");
                                                    let steer_delta = json!({
                                                        "jsonrpc": JSONRPC_VERSION,
                                                        "method": "item/agentMessage/delta",
                                                        "params": {
                                                            "threadId": thread_id,
                                                            "turnId": turn_id,
                                                            "itemId": item_id,
                                                            "delta": steered_chunk,
                                                        }
                                                    });
                                                    if write_json_line(&mut agent_tx, &steer_delta, chunk).await.is_ok() {
                                                        codex_turn_replies.push(SimAcpEmittedReply {
                                                            session_id: thread_id.clone(),
                                                            thread_id: steer_meta_tid.or_else(|| meta_thread_id.clone()),
                                                            trigger_message_id: active_trigger_msg_id.clone(),
                                                            client_request_key: active_client_req_key.clone(),
                                                            prompt_seq: active_prompt_seq,
                                                            is_steer_reply: true,
                                                            emitted_at_ms: self.clock.now_ms(),
                                                            kind: SimAcpEmittedPartKind::Text,
                                                            text: steered_chunk,
                                                            tool_call_id: None,
                                                            expected_tool_status: None,
                                                            expected_tool_output_markers: Vec::new(),
                                                            pre_steer_inflight: false,
                                                            steer_trigger_message_id: None,
                                                            steer_client_request_key: None,
                                                            unsolicited: false,
                                                            tainted: false,
                                                            conn_crashed: false,
                                                        });
                                                    }
                                                } else if let Some(steer_id) = next_msg.get("id") {
                                                    let _ = write_json_line(
                                                        &mut agent_tx,
                                                        &json!({
                                                            "jsonrpc": JSONRPC_VERSION,
                                                            "id": steer_id,
                                                            "error": {
                                                                "code": -32002,
                                                                "message": "ActiveTurnNotSteerable"
                                                            }
                                                        }),
                                                        chunk,
                                                    )
                                                    .await;
                                                }
                                                continue;
                                            }
                                            record_codex_approval_response(&next_msg, &self.state);
                                        }
                                        () = &mut sleep => {
                                            break;
                                        }
                                    }
                                }
                                if cancelled {
                                    break;
                                }
                            }
                            if let Some(tel) = self
                                .state
                                .lock()
                                .unwrap()
                                .prompt_telemetry
                                .get_mut(telemetry_idx)
                            {
                                tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                            }
                            for note in codex_notifications_from_update(
                                &thread_id, &turn_id, &item_id, update,
                            ) {
                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                    reader_task.abort();
                                    return;
                                }
                            }
                            if update.get("sessionUpdate").and_then(Value::as_str)
                                == Some("tool_call_update")
                            {
                                if let Some(call_id) = update
                                    .get("toolCallId")
                                    .or_else(|| update.get("tool_call_id"))
                                    .or_else(|| update.get("id"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    && let Some(existing) =
                                        codex_turn_replies.iter_mut().rev().find(|r| {
                                            r.kind == SimAcpEmittedPartKind::ToolCall
                                                && r.tool_call_id.as_deref() == Some(call_id)
                                        })
                                {
                                    if let Some(status) = extract_tool_status(update) {
                                        existing.expected_tool_status = Some(status);
                                    }
                                    for marker in extract_tool_output_markers(update) {
                                        push_unique_marker(
                                            &mut existing.expected_tool_output_markers,
                                            &marker,
                                        );
                                    }
                                }
                            } else if let Some((kind, text, tool_call_id)) =
                                extract_parent_emitted_part(
                                    AcpBackendKind::Codex,
                                    &thread_id,
                                    update,
                                )
                            {
                                let expected_tool_status = (kind
                                    == SimAcpEmittedPartKind::ToolCall)
                                    .then(|| extract_tool_status(update))
                                    .flatten();
                                let expected_tool_output_markers =
                                    if kind == SimAcpEmittedPartKind::ToolCall {
                                        extract_tool_output_markers(update)
                                    } else {
                                        Vec::new()
                                    };
                                codex_turn_replies.push(SimAcpEmittedReply {
                                    session_id: thread_id.clone(),
                                    thread_id: meta_thread_id.clone(),
                                    trigger_message_id: active_trigger_msg_id.clone(),
                                    client_request_key: active_client_req_key.clone(),
                                    prompt_seq: active_prompt_seq,
                                    is_steer_reply: active_is_steer,
                                    emitted_at_ms: self.clock.now_ms(),
                                    kind,
                                    text,
                                    tool_call_id,
                                    expected_tool_status,
                                    expected_tool_output_markers,
                                    pre_steer_inflight: false,
                                    steer_trigger_message_id: None,
                                    steer_client_request_key: None,
                                    unsolicited: false,
                                    tainted: false,
                                    conn_crashed: false,
                                });
                            }
                        }
                    }

                    if cancelled && turn.cancel_settle_delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            turn.cancel_settle_delay_ms,
                        ))
                        .await;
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
                    let is_cancelled_codex_turn =
                        cancelled || turn.stop_reason.eq_ignore_ascii_case("cancelled");
                    let status = if is_cancelled_codex_turn {
                        "interrupted"
                    } else {
                        "completed"
                    };
                    let mut emitted_codex_token_usage = false;
                    for token_usage_payload in &turn.codex_token_usage_steps {
                        let notif = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "thread/tokenUsage/updated",
                            "params": {
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "tokenUsage": token_usage_payload,
                            }
                        });
                        if write_json_line(&mut agent_tx, &notif, chunk).await.is_err() {
                            break;
                        }
                        emitted_codex_token_usage = true;
                    }
                    let mut turn_obj = json!({
                        "id": turn_id,
                        "status": status,
                    });
                    if !emitted_codex_token_usage {
                        turn_obj["usage"] = turn
                            .usage
                            .unwrap_or_else(|| json!({ "inputTokens": 42, "outputTokens": 18 }));
                    }
                    let completed = json!({
                        "jsonrpc": JSONRPC_VERSION,
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": turn_obj,
                        }
                    });
                    if write_json_line(&mut agent_tx, &completed, chunk)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if !codex_turn_replies.is_empty() {
                        let mut st = self.state.lock().unwrap();
                        let conn_tainted = st.tainted_connections.contains(&connection_id);
                        for mut reply in codex_turn_replies {
                            if is_cancelled_codex_turn && !reply.pre_steer_inflight {
                                continue;
                            }
                            reply.tainted = conn_tainted || is_cancelled_codex_turn;
                            reply.conn_crashed = conn_tainted;
                            st.emitted_parent_replies.push(reply);
                        }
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
                                "message": format!("method '{other}' not found in SimAcpTransport (codex app-server)")
                            }
                        });
                        if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }

        reader_task.abort();
    }
}

fn codex_notifications_from_update(
    thread_id: &str,
    turn_id: &str,
    default_item_id: &str,
    update: &Value,
) -> Vec<Value> {
    // Allow scenarios to inject authentic raw Codex v0.174 JSON-RPC notifications verbatim.
    if let Some(raw_notif) = update.get("codexNotification") {
        let Some(method) = raw_notif.get("method").and_then(Value::as_str) else {
            return Vec::new();
        };
        let mut params = raw_notif
            .get("params")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = params.as_object_mut() {
            if method.starts_with("item/") || method.starts_with("turn/") {
                obj.entry("threadId")
                    .or_insert_with(|| Value::String(thread_id.to_owned()));
                obj.entry("turnId")
                    .or_insert_with(|| Value::String(turn_id.to_owned()));
            }
            if method == "thread/started"
                && let Some(thread_obj) = obj.get_mut("thread").and_then(Value::as_object_mut)
            {
                if thread_obj
                    .get("parentThreadId")
                    .and_then(Value::as_str)
                    .is_some_and(str::is_empty)
                {
                    thread_obj.insert(
                        "parentThreadId".to_owned(),
                        Value::String(thread_id.to_owned()),
                    );
                }
                if let Some(spawn_obj) = thread_obj
                    .get_mut("source")
                    .and_then(|s| s.get_mut("subAgent"))
                    .and_then(|sa| sa.get_mut("thread_spawn"))
                    .and_then(Value::as_object_mut)
                    && spawn_obj
                        .get("parent_thread_id")
                        .and_then(Value::as_str)
                        .is_some_and(str::is_empty)
                {
                    spawn_obj.insert(
                        "parent_thread_id".to_owned(),
                        Value::String(thread_id.to_owned()),
                    );
                }
            }
            if let Some(item_obj) = obj.get_mut("item").and_then(Value::as_object_mut)
                && item_obj.get("type").and_then(Value::as_str) == Some("collabAgentToolCall")
            {
                item_obj
                    .entry("senderThreadId")
                    .or_insert_with(|| Value::String(thread_id.to_owned()));
            }
        }
        return vec![json!({
            "jsonrpc": JSONRPC_VERSION,
            "method": method,
            "params": params,
        })];
    }

    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            let Some(delta) = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))
            else {
                return Vec::new();
            };
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/agentMessage/delta",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "itemId": default_item_id,
                    "delta": delta,
                }
            })]
        }
        "agent_thought_chunk" => {
            let Some(delta) = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))
            else {
                return Vec::new();
            };
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/reasoning/summaryTextDelta",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "itemId": format!("{default_item_id}-reason"),
                    "delta": delta,
                }
            })]
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or(default_item_id);
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Run command");
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/started",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": {
                        "type": "commandExecution",
                        "id": call_id,
                        "command": title,
                    }
                }
            })]
        }
        "tool_call_update" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or(default_item_id);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let output = update
                .get("output")
                .or_else(|| update.get("rawOutput"))
                .cloned()
                .unwrap_or(Value::Null);
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/completed",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": {
                        "type": "commandExecution",
                        "id": call_id,
                        "status": status,
                        "aggregatedOutput": output,
                    }
                }
            })]
        }
        "subagent_update" => {
            let subagent_id = update
                .get("agentThreadId")
                .or_else(|| update.get("subagentId"))
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or(default_item_id);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            let is_terminal = matches!(
                status,
                "completed" | "done" | "failed" | "error" | "cancelled" | "canceled"
            );
            let agent_status = match status {
                "pending_init" | "pendingInit" => "pendingInit",
                "completed" | "done" => "completed",
                "failed" | "error" => "errored",
                "cancelled" | "canceled" => "interrupted",
                _ => "running",
            };
            let tool = if is_terminal {
                "wait"
            } else if update.get("latestActivity").is_some() && update.get("task").is_none() {
                "sendInput"
            } else {
                "spawnAgent"
            };
            let agent_message = if is_terminal {
                update
                    .get("summary")
                    .or_else(|| update.get("error"))
                    .and_then(Value::as_str)
            } else {
                update.get("latestActivity").and_then(Value::as_str)
            };
            let mut agent_state = json!({ "status": agent_status });
            if let Some(msg) = agent_message {
                agent_state["message"] = Value::String(msg.to_owned());
            }
            let mut out = Vec::new();
            // Emit real Codex v0.174 `thread/started` carrying `source.subAgent.thread_spawn`
            // on initial spawn (never placing a fictional `source` field on `collabAgentToolCall`).
            if tool == "spawnAgent"
                && let Some(role) = update.get("role").and_then(Value::as_str)
            {
                out.push(json!({
                    "jsonrpc": JSONRPC_VERSION,
                    "method": "thread/started",
                    "params": {
                        "thread": {
                            "id": subagent_id,
                            "parentThreadId": thread_id,
                            "agentRole": role,
                            "model": update.get("model").cloned().unwrap_or(Value::Null),
                            "status": { "type": "active", "activeFlags": [] },
                            "source": {
                                "subAgent": {
                                    "thread_spawn": {
                                        "parent_thread_id": thread_id,
                                        "depth": 1,
                                        "agent_role": role,
                                    }
                                }
                            }
                        }
                    }
                }));
            }
            let mut item = json!({
                "type": "collabAgentToolCall",
                "id": format!("call-{tool}-{subagent_id}"),
                "tool": tool,
                "status": "completed",
                "senderThreadId": thread_id,
                "receiverThreadIds": [subagent_id],
                "agentsStates": {
                    subagent_id: agent_state,
                },
            });
            if let Some(model) = update.get("model") {
                item["model"] = model.clone();
            }
            if let Some(task) = update.get("task") {
                item["prompt"] = task.clone();
            }
            out.push(json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/completed",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": item,
                }
            }));
            out
        }
        _ => Vec::new(),
    }
}

fn extract_codex_mcp_servers(params: &Value) -> Vec<AcpMcpServerConfig> {
    let Some(map) = params
        .get("config")
        .and_then(|c| c.get("mcp_servers"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    map.iter()
        .map(|(name, cfg)| {
            let command = cfg
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let args = cfg
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let env = cfg
                .get("env")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            Some(AcpMcpServerEnv {
                                name: k.clone(),
                                value: v.as_str()?.to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            AcpMcpServerConfig {
                name: name.clone(),
                command,
                args,
                env,
            }
        })
        .collect()
}

fn extract_codex_prompt_blocks(params: &Value) -> Vec<String> {
    params
        .get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_codex_prompt_images(params: &Value) -> Vec<(String, String)> {
    params
        .get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(|b| {
                    let url = b.get("url").and_then(Value::as_str)?;
                    let rest = url.strip_prefix("data:")?;
                    let (mime, data) = rest.split_once(";base64,")?;
                    Some((mime.to_owned(), data.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_codex_interrupt_for(msg: &Value, thread_id: &str) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("turn/interrupt")
        && msg
            .get("params")
            .and_then(|p| p.get("threadId"))
            .and_then(Value::as_str)
            == Some(thread_id)
}

fn record_codex_approval_response(
    msg: &Value,
    state: &Arc<Mutex<SimAcpState>>,
) -> Option<(AcpJsonRpcId, AcpPermissionResponse)> {
    let id_val = msg.get("id")?.clone();
    let decision = msg.get("result")?.get("decision")?.as_str()?;
    let req_id: AcpJsonRpcId = serde_json::from_value(id_val).ok()?;
    let resp = match decision {
        "cancel" => AcpPermissionResponse::cancelled(),
        "decline" => AcpPermissionResponse::selected("reject_once"),
        "acceptForSession" => AcpPermissionResponse::selected("allow_always"),
        _ => AcpPermissionResponse::selected("allow_once"),
    };
    state
        .lock()
        .unwrap()
        .received_permission_responses
        .push((req_id.clone(), resp.clone()));
    Some((req_id, resp))
}
