use super::model::*;
use crate::backend::{
    AgentRunControlResponse, AgentRunTranscriptResponse, AgentRunsListResponse,
    SwarmBoardListResponse, SwarmGetResponse, agent_run_control_params,
    agent_run_transcript_params, agent_runs_list_params, swarm_board_list_params, swarm_get_params,
};
use crate::chats::state;
use crate::presenter::Ui;
use canban_types::{
    AgentRunControlAction, AgentRunRecord, ChildTranscriptItem, SwarmBoardMessageRecord,
    SwarmBoardPreview, SwarmGroupRecord,
};
use nsh_core::prelude::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// Inspector Actions, RPC Loading & Narrow OrchestrationDelta Refresh
// ---------------------------------------------------------------------------

pub fn close_inspector(ui: Ui) {
    ui.chats.orchestration.close();
    #[cfg(not(target_arch = "wasm32"))]
    if !ui.files.swarm_pinned.get_untracked()
        && ui.files.sidebar_open.get_untracked()
        && ui.files.workbench_tab.get_untracked() == crate::files::sidebar::WorkbenchTab::Swarm
    {
        crate::files::sidebar::close(ui);
    }
}

pub fn open_swarm_inspector(
    ui: Ui,
    thread_id: String,
    swarm_id: String,
    title: String,
    initial_tab: InspectorTab,
    initial_worker_run_id: Option<String>,
) {
    let orch = ui.chats.orchestration;
    let clean_title = if title.trim().is_empty() {
        "Swarm".to_owned()
    } else {
        title.trim().to_owned()
    };
    let initial_worker_for_batch = initial_worker_run_id.clone();
    orch.bump_all_gens();
    batch(move || {
        orch.target.set(Some(InspectorTarget::Swarm {
            thread_id: thread_id.clone(),
            swarm_id: swarm_id.clone(),
            title: clean_title,
        }));
        // Mutual exclusion with Bot Settings drawer; host inside Right Workbench Swarm tab.
        ui.chats.drawer_open.set(false);
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.focused_pane().chats.drawer_open.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Swarm);
        }
        orch.tab.set(initial_tab);
        orch.control_error.set(String::new());
        let switching_swarm = orch
            .swarm_data
            .with_untracked(|d| d.swarm_id != swarm_id || d.thread_id != thread_id);
        if switching_swarm {
            orch.board_worker_filter.set(None);
            orch.plan_expanded.set(false);
            orch.expanded_trace_items.set(BTreeSet::new());
            orch.swarm_steer_draft.set(String::new());
            orch.steer_draft.set(String::new());
            orch.inline_steer_open.set(None);
            orch.inline_steer_draft.set(String::new());
        }
        let swarm_needs_update = orch.swarm_data.with_untracked(|d| {
            d.swarm_id != swarm_id
                || d.thread_id != thread_id
                || (d.swarm.is_none() && !d.loading)
                || !d.error.is_empty()
        });
        if swarm_needs_update {
            orch.swarm_data.update(|d| {
                if d.swarm_id != swarm_id || d.thread_id != thread_id {
                    *d = SwarmInspectorData {
                        thread_id: thread_id.clone(),
                        swarm_id: swarm_id.clone(),
                        loading: true,
                        ..Default::default()
                    };
                } else {
                    if d.swarm.is_none() {
                        d.loading = true;
                    }
                    d.error.clear();
                }
            });
        }
        let board_needs_update = orch.board_data.with_untracked(|b| {
            switching_swarm
                || b.swarm_id != swarm_id
                || (initial_tab == InspectorTab::Board && b.last_seen_seq < b.head_seq)
        });
        if board_needs_update {
            orch.board_data.update(|b| {
                if switching_swarm || b.swarm_id != swarm_id {
                    *b = BoardInspectorData {
                        swarm_id: swarm_id.clone(),
                        loading: initial_tab == InspectorTab::Board,
                        ..Default::default()
                    };
                    orch.board_follow.replace(true);
                } else if initial_tab == InspectorTab::Board {
                    b.last_seen_seq = b.head_seq.max(b.last_seen_seq);
                }
            });
        }
        if let Some(ref wid) = initial_worker_for_batch {
            let transcript_needs_update = orch.transcript_data.with_untracked(|t| {
                switching_swarm || t.selected_run_id != *wid || t.thread_id != thread_id
            });
            if transcript_needs_update {
                orch.transcript_data.update(|t| {
                    *t = TranscriptInspectorData {
                        thread_id: thread_id.clone(),
                        root_run_id: wid.clone(),
                        selected_run_id: wid.clone(),
                        loading: true,
                        ..Default::default()
                    };
                    orch.transcript_follow.replace(true);
                });
            }
        } else {
            let transcript_needs_update = orch
                .transcript_data
                .with_untracked(|t| switching_swarm || t.thread_id != thread_id);
            if transcript_needs_update {
                orch.transcript_data.update(|t| {
                    *t = TranscriptInspectorData {
                        thread_id: thread_id.clone(),
                        ..Default::default()
                    };
                    orch.transcript_follow.replace(true);
                });
            }
        }
    });

    let tid = orch
        .target
        .with_untracked(|t| t.as_ref().map(|x| x.thread_id().to_owned()))
        .unwrap_or_default();
    let sid = orch.swarm_data.with_untracked(|d| d.swarm_id.clone());
    fetch_swarm_get(ui, tid.clone(), sid.clone());
    fetch_swarm_list(ui, Some(tid.clone()), true);
    if initial_tab == InspectorTab::Board {
        fetch_swarm_board_page(ui, tid.clone(), sid, None, None);
    } else if initial_tab == InspectorTab::Transcript
        && let Some(wid) = initial_worker_run_id
    {
        fetch_run_transcript_page(ui, tid.clone(), wid, None, None);
        fetch_nested_runs(
            ui,
            tid,
            None,
            Some(orch.swarm_data.with_untracked(|d| d.swarm_id.clone())),
        );
    }
}

/// Seed the Overview's cached latest board preview and minimum board count without changing
/// `open_swarm_inspector`'s signature or triggering an eager `swarm.board.list` RPC.
pub fn seed_swarm_board_preview(
    ui: Ui,
    swarm_id: &str,
    preview: Option<SwarmBoardPreview>,
    board_message_count: u32,
) {
    if swarm_id.trim().is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let needs_update = orch.swarm_data.with_untracked(|d| {
        if d.swarm_id != swarm_id {
            return false;
        }
        let mut next_head = d.board_head_seq.max(u64::from(board_message_count));
        let mut preview_changed = false;
        if let Some(ref prev) = preview {
            next_head = next_head.max(prev.seq);
            let replace = d
                .latest_board_preview
                .as_ref()
                .is_none_or(|cur| prev.seq >= cur.seq && cur != prev);
            preview_changed = replace;
        }
        next_head != d.board_head_seq || preview_changed
    });
    if !needs_update {
        return;
    }
    orch.swarm_data.update(|d| {
        if d.swarm_id != swarm_id {
            return;
        }
        d.board_head_seq = d.board_head_seq.max(u64::from(board_message_count));
        if let Some(prev) = preview {
            d.board_head_seq = d.board_head_seq.max(prev.seq);
            let replace = d
                .latest_board_preview
                .as_ref()
                .is_none_or(|cur| prev.seq >= cur.seq);
            if replace {
                d.latest_board_preview = Some(prev);
            }
        }
    });
}

pub fn open_subagent_inspector(
    ui: Ui,
    thread_id: String,
    run_id: String,
    role: String,
    message_id: Option<String>,
) {
    let orch = ui.chats.orchestration;
    let clean_role = if role.trim().is_empty() {
        "Subagent".to_owned()
    } else {
        role.trim().to_owned()
    };
    orch.bump_all_gens();
    batch(move || {
        orch.target.set(Some(InspectorTarget::Subagent {
            thread_id: thread_id.clone(),
            run_id: run_id.clone(),
            role: clean_role,
            message_id: message_id.clone(),
        }));
        // Mutual exclusion with Bot Settings drawer; host inside Right Workbench Swarm tab.
        ui.chats.drawer_open.set(false);
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.focused_pane().chats.drawer_open.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Swarm);
        }
        orch.tab.set(InspectorTab::Transcript);
        orch.control_error.set(String::new());
        orch.swarm_data.set(SwarmInspectorData::default());
        orch.board_data.set(BoardInspectorData::default());
        orch.transcript_data.set(TranscriptInspectorData {
            thread_id: thread_id.clone(),
            root_run_id: run_id.clone(),
            selected_run_id: run_id.clone(),
            loading: true,
            ..Default::default()
        });
        orch.board_follow.replace(true);
        orch.transcript_follow.replace(true);
    });

    let (tid, rid, mid) = orch.target.with_untracked(|t| match t {
        Some(InspectorTarget::Subagent {
            thread_id,
            run_id,
            message_id,
            ..
        }) => (thread_id.clone(), run_id.clone(), message_id.clone()),
        _ => (String::new(), String::new(), None),
    });
    if !tid.is_empty() && !rid.is_empty() {
        fetch_run_transcript_page(ui, tid.clone(), rid, None, None);
        fetch_nested_runs(ui, tid.clone(), mid, None);
        if !orch.is_swarm_list_loading_for(&tid) {
            fetch_swarm_list(ui, Some(tid), true);
        }
    }
}

pub fn select_inspector_tab(ui: Ui, tab: InspectorTab) {
    let orch = ui.chats.orchestration;
    orch.tab.set(tab);
    let target = orch.target.get_untracked();
    let Some(InspectorTarget::Swarm {
        thread_id,
        swarm_id,
        ..
    }) = target
    else {
        return;
    };
    match tab {
        InspectorTab::Roster => {
            fetch_swarm_get(ui, thread_id, swarm_id);
        }
        InspectorTab::Board => {
            let head = orch.swarm_data.with_untracked(|s| s.board_head_seq);
            let existing_head = orch.board_data.with_untracked(|b| {
                if b.swarm_id == swarm_id && !b.messages.is_empty() {
                    Some(b.head_seq)
                } else {
                    None
                }
            });
            let needs_seen_update = orch
                .board_data
                .with_untracked(|b| b.last_seen_seq < head.max(b.head_seq));
            if needs_seen_update {
                orch.board_data.update(|b| {
                    b.last_seen_seq = b.last_seen_seq.max(head).max(b.head_seq);
                });
            }
            match existing_head {
                Some(after) if head > after => {
                    fetch_swarm_board_page(ui, thread_id, swarm_id, None, Some(after));
                }
                None => {
                    fetch_swarm_board_page(ui, thread_id, swarm_id, None, None);
                }
                _ => {}
            }
        }
        InspectorTab::Transcript => {
            let current_selected = orch
                .transcript_data
                .with_untracked(|t| t.selected_run_id.clone());
            let target_run = if !current_selected.is_empty() {
                Some(current_selected)
            } else {
                orch.swarm_data
                    .with_untracked(|s| s.roster.first().map(|r| r.id.clone()))
            };
            if let Some(rid) = target_run {
                select_transcript_worker(ui, rid);
            }
        }
    }
}

pub fn select_transcript_worker(ui: Ui, run_id: String) {
    if run_id.trim().is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let Some(target) = orch.target.get_untracked() else {
        return;
    };
    let thread_id = target.thread_id().to_owned();
    let active_status = orch.swarm_data.with_untracked(|s| {
        s.roster
            .iter()
            .find(|r| r.id == run_id)
            .map(|r| r.status.is_active())
    });
    let nested_status = orch.transcript_data.with_untracked(|t| {
        t.nested_runs
            .iter()
            .find(|r| r.id == run_id)
            .map(|r| r.status.is_active())
    });
    let follow = active_status.or(nested_status).unwrap_or(true);
    let preserved_nested = orch
        .transcript_data
        .with_untracked(|t| t.nested_runs.clone());
    let root_id = orch.transcript_data.with_untracked(|t| {
        if t.root_run_id.is_empty() {
            run_id.clone()
        } else {
            t.root_run_id.clone()
        }
    });
    let _ = OrchestrationInspectorState::bump_gen(orch.transcript_gen);
    orch.transcript_follow.replace(follow);
    orch.transcript_data.set(TranscriptInspectorData {
        thread_id: thread_id.clone(),
        root_run_id: root_id,
        selected_run_id: run_id.clone(),
        loading: true,
        nested_runs: preserved_nested,
        ..Default::default()
    });
    let swarm_id_for_nested = match &target {
        InspectorTarget::Swarm { swarm_id, .. } => Some(swarm_id.clone()),
        InspectorTarget::Subagent { .. } => None,
    };
    if target.is_swarm() {
        orch.tab.set(InspectorTab::Transcript);
    }
    fetch_run_transcript_page(ui, thread_id.clone(), run_id, None, None);
    if let Some(sid) = swarm_id_for_nested {
        fetch_nested_runs(ui, thread_id, None, Some(sid));
    }
}

pub fn load_older_board_messages(ui: Ui) {
    let orch = ui.chats.orchestration;
    let Some(InspectorTarget::Swarm {
        thread_id,
        swarm_id,
        ..
    }) = orch.target.get_untracked()
    else {
        return;
    };
    let oldest = orch.board_data.with_untracked(|b| {
        if b.loading_older || !b.has_more {
            None
        } else {
            b.messages.first().map(|m| m.seq)
        }
    });
    if let Some(before_seq) = oldest {
        fetch_swarm_board_page(ui, thread_id, swarm_id, Some(before_seq), None);
    }
}

pub fn load_older_transcript_items(ui: Ui) {
    let orch = ui.chats.orchestration;
    let Some(target) = orch.target.get_untracked() else {
        return;
    };
    let thread_id = target.thread_id().to_owned();
    let (run_id, oldest) = orch.transcript_data.with_untracked(|t| {
        if t.loading_older || !t.has_more || t.selected_run_id.is_empty() {
            (String::new(), None)
        } else {
            (
                t.selected_run_id.clone(),
                t.items.first().map(|i| i.sequence),
            )
        }
    });
    if let Some(before_sequence) = oldest {
        fetch_run_transcript_page(ui, thread_id, run_id, Some(before_sequence), None);
    }
}

/// Handle a lightweight `BackendEvent::OrchestrationDelta` push narrowly:
/// ONLY refreshes the currently open Inspector's active tab, NEVER triggers
/// `ui.chats.epoch` bump or `app.state` snapshot reload!
pub fn apply_orchestration_delta(
    ui: Ui,
    host_id: &str,
    _seq: u64,
    thread_id: &str,
    swarm_id: Option<&str>,
    run_id: Option<&str>,
    board_head_seq: Option<u64>,
) {
    let orch = ui.chats.orchestration;
    let Some(target) = orch.target.get_untracked() else {
        return;
    };
    let qualified_tid = ui.snapshot.with_untracked(|snap| {
        ui.chats.threads.with_untracked(|cached| {
            state::resolve_chat_delta_thread_key(
                snap,
                cached,
                target.thread_id(),
                host_id,
                thread_id,
            )
        })
    });
    if target.thread_id() != qualified_tid {
        return;
    }
    orch.delta_epoch.update(|e| *e = e.wrapping_add(1));

    match target {
        InspectorTarget::Swarm {
            thread_id: target_tid,
            swarm_id: target_sid,
            ..
        } => {
            if swarm_id.is_some_and(|sid| sid != target_sid) {
                if !orch.is_swarm_list_loading_for(&target_tid) {
                    fetch_swarm_list(ui, Some(target_tid), true);
                }
                return;
            }
            if let Some(head) = board_head_seq {
                let needs_head_update = orch
                    .swarm_data
                    .with_untracked(|s| s.swarm_id == target_sid && head > s.board_head_seq);
                if needs_head_update {
                    orch.swarm_data.update(|s| {
                        if s.swarm_id == target_sid {
                            s.board_head_seq = s.board_head_seq.max(head);
                        }
                    });
                }
            }
            match orch.tab.get_untracked() {
                InspectorTab::Roster => {
                    fetch_swarm_get(ui, target_tid, target_sid);
                }
                InspectorTab::Board => {
                    let after_seq = orch.board_data.with_untracked(|b| {
                        if b.swarm_id == target_sid && b.head_seq > 0 {
                            Some(b.head_seq)
                        } else {
                            None
                        }
                    });
                    fetch_swarm_board_page(ui, target_tid, target_sid, None, after_seq);
                }
                InspectorTab::Transcript => {
                    let selected_run = orch
                        .transcript_data
                        .with_untracked(|t| t.selected_run_id.clone());
                    if !selected_run.is_empty() && run_id.is_none_or(|rid| rid == selected_run) {
                        let after_seq = orch
                            .transcript_data
                            .with_untracked(|t| t.items.last().map(|i| i.sequence));
                        fetch_run_transcript_page(ui, target_tid, selected_run, None, after_seq);
                    }
                }
            }
        }
        InspectorTarget::Subagent {
            thread_id: target_tid,
            run_id: root_run_id,
            message_id,
            ..
        } => {
            let selected_run = orch.transcript_data.with_untracked(|t| {
                if t.selected_run_id.is_empty() {
                    root_run_id.clone()
                } else {
                    t.selected_run_id.clone()
                }
            });
            if run_id.is_none_or(|rid| rid == selected_run || rid == root_run_id) {
                let after_seq = orch
                    .transcript_data
                    .with_untracked(|t| t.items.last().map(|i| i.sequence));
                fetch_run_transcript_page(ui, target_tid.clone(), selected_run, None, after_seq);
                fetch_nested_runs(ui, target_tid, message_id, None);
            } else if !orch.is_swarm_list_loading_for(&target_tid) {
                fetch_swarm_list(ui, Some(target_tid), true);
            }
        }
    }
}

fn is_current_swarm_target(
    orch: OrchestrationInspectorState,
    thread_id: &str,
    swarm_id: &str,
) -> bool {
    matches!(
        orch.target.get_untracked(),
        Some(InspectorTarget::Swarm {
            thread_id: ref cur_tid,
            swarm_id: ref cur_sid,
            ..
        }) if cur_tid == thread_id && cur_sid == swarm_id
    )
}

fn spawn_epoch_guarded<T, Fut, Guard, Apply>(
    ui: Ui,
    gen_slot: Stored<u64>,
    fetch: Fut,
    still_current: Guard,
    apply: Apply,
) where
    Fut: std::future::Future<Output = T> + 'static,
    Guard: FnOnce() -> bool + 'static,
    Apply: FnOnce(T) + 'static,
{
    let req_gen = OrchestrationInspectorState::bump_gen(gen_slot);
    ui.spawn(async move {
        let out = fetch.await;
        if gen_slot.with(|g| *g) != req_gen || !still_current() {
            return;
        }
        apply(out);
    });
}

fn spawn_epoch_rpc<Resp, Guard, Apply>(
    ui: Ui,
    gen_slot: Stored<u64>,
    method: &'static str,
    params: serde_json::Value,
    still_current: Guard,
    apply: Apply,
) where
    Resp: serde::de::DeserializeOwned + 'static,
    Guard: FnOnce() -> bool + 'static,
    Apply: FnOnce(Result<Resp, String>) + 'static,
{
    spawn_epoch_guarded(
        ui,
        gen_slot,
        async move {
            ui.call_pane_rpc(method, params)
                .await
                .map_err(|e| e.to_string())
                .and_then(|v| serde_json::from_value::<Resp>(v).map_err(|e| e.to_string()))
        },
        still_current,
        apply,
    );
}

fn normalize_session_thread_id(raw: &str, scope_tid: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        scope_tid.to_owned()
    } else if canban_types::split_qualified_host_id(trimmed).is_none()
        && let Some((host, _)) = canban_types::split_qualified_host_id(scope_tid)
        && !host.is_empty()
        && host != "local"
    {
        canban_types::qualify_host_id(host, trimmed)
    } else {
        trimmed.to_owned()
    }
}

fn upsert_swarm_group(
    merged: &mut BTreeMap<(String, String), SwarmGroupRecord>,
    sw: SwarmGroupRecord,
) {
    let key = (sw.thread_id.clone(), sw.id.clone());
    merged
        .entry(key)
        .and_modify(|cur| {
            if sw.updated_at >= cur.updated_at {
                *cur = sw.clone();
            }
        })
        .or_insert(sw);
}

fn upsert_agent_run(merged: &mut BTreeMap<String, AgentRunRecord>, run: AgentRunRecord) {
    merged
        .entry(run.id.clone())
        .and_modify(|cur| {
            if run.updated_at >= cur.updated_at {
                *cur = run.clone();
            }
        })
        .or_insert(run);
}

/// Strictly session-scoped fetch of swarms (`swarm.list`) and standalone subagent runs
/// (`agent.runs.list`) belonging to `thread_id`. Never fetches workspace-wide swarms.
pub fn fetch_swarm_list(ui: Ui, thread_id: Option<String>, include_completed: bool) {
    let orch = ui.chats.orchestration;
    let Some(tid) = thread_id
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
    else {
        let _ = OrchestrationInspectorState::bump_gen(orch.swarm_list_gen);
        orch.swarm_list_in_flight.replace(None);
        if orch
            .swarm_list
            .with_untracked(|d| *d != SwarmListData::default())
        {
            orch.swarm_list.set(SwarmListData::default());
        }
        return;
    };

    if !ui.has_rpc_dispatcher() {
        let _ = OrchestrationInspectorState::bump_gen(orch.swarm_list_gen);
        orch.swarm_list_in_flight.replace(None);
        let needs_update = orch
            .swarm_list
            .with_untracked(|d| !same_session_thread(&d.thread_id, &tid));
        if needs_update {
            orch.swarm_list.update(|d| {
                *d = SwarmListData {
                    thread_id: tid,
                    ..Default::default()
                };
            });
        }
        return;
    }

    orch.swarm_list_in_flight.replace(Some(tid.clone()));
    let pre_needs_update = orch.swarm_list.with_untracked(|d| {
        !same_session_thread(&d.thread_id, &tid) || (!d.loaded_once && !d.loading)
    });
    if pre_needs_update {
        orch.swarm_list.update(|d| {
            if !same_session_thread(&d.thread_id, &tid) {
                *d = SwarmListData {
                    thread_id: tid.clone(),
                    loading: true,
                    ..Default::default()
                };
            } else if !d.loaded_once {
                d.loading = true;
            }
        });
    }

    let fetch_tid = tid.clone();
    let guard_tid = tid.clone();
    let apply_tid = tid;
    spawn_epoch_guarded(
        ui,
        orch.swarm_list_gen,
        async move {
            let thread_res = ui
                .call_pane_rpc(
                    "swarm.list",
                    json!({
                        "thread_id": fetch_tid,
                        "include_completed": include_completed,
                        "limit": ORCHESTRATION_PAGE_LIMIT,
                    }),
                )
                .await;
            let swarms = match thread_res.map(serde_json::from_value::<SwarmListRpcResponse>) {
                Ok(Ok(resp)) => {
                    let mut merged_swarms: BTreeMap<(String, String), SwarmGroupRecord> =
                        BTreeMap::new();
                    for mut sw in resp.swarms {
                        sw.thread_id = normalize_session_thread_id(&sw.thread_id, &fetch_tid);
                        if same_session_thread(&sw.thread_id, &fetch_tid) {
                            upsert_swarm_group(&mut merged_swarms, sw);
                        }
                    }
                    let mut list: Vec<SwarmGroupRecord> = merged_swarms.into_values().collect();
                    list.sort_by(|a, b| {
                        (!a.status.is_active())
                            .cmp(&!b.status.is_active())
                            .then_with(|| b.updated_at.cmp(&a.updated_at))
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    Some(list)
                }
                _ => None,
            };

            let runs_res = ui
                .call_pane_rpc(
                    "agent.runs.list",
                    agent_runs_list_params(&fetch_tid, None, None, true),
                )
                .await;
            let subagent_runs = match runs_res.map(serde_json::from_value::<AgentRunsListResponse>)
            {
                Ok(Ok(resp)) => {
                    let mut merged_runs: BTreeMap<String, AgentRunRecord> = BTreeMap::new();
                    for mut run in resp.runs {
                        if run
                            .swarm_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            continue;
                        }
                        run.thread_id = normalize_session_thread_id(&run.thread_id, &fetch_tid);
                        if same_session_thread(&run.thread_id, &fetch_tid) {
                            upsert_agent_run(&mut merged_runs, run);
                        }
                    }
                    let mut list: Vec<AgentRunRecord> = merged_runs.into_values().collect();
                    list.sort_by(|a, b| {
                        b.status
                            .is_active()
                            .cmp(&a.status.is_active())
                            .then_with(|| b.updated_at.cmp(&a.updated_at))
                            .then_with(|| b.started_at.cmp(&a.started_at))
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    Some(list)
                }
                _ => None,
            };

            (swarms, subagent_runs)
        },
        move || {
            orch.swarm_list_in_flight.replace(None);
            orch.swarm_list
                .with_untracked(|d| same_session_thread(&d.thread_id, &guard_tid))
        },
        move |(swarms_opt, subagent_runs_opt)| {
            let both_ok = swarms_opt.is_some() && subagent_runs_opt.is_some();
            let needs_update = orch.swarm_list.with_untracked(|d| {
                !same_session_thread(&d.thread_id, &apply_tid)
                    || d.loading
                    || (both_ok && !d.loaded_once)
                    || swarms_opt
                        .as_ref()
                        .is_some_and(|next| !swarms_visible_eq(&d.swarms, next))
                    || subagent_runs_opt
                        .as_ref()
                        .is_some_and(|next| !runs_visible_eq(&d.subagent_runs, next))
            });
            if !needs_update {
                return;
            }
            orch.swarm_list.update(|d| {
                d.thread_id = apply_tid;
                d.loading = false;
                if let Some(swarms) = swarms_opt {
                    d.swarms = swarms;
                }
                if let Some(subagent_runs) = subagent_runs_opt {
                    d.subagent_runs = subagent_runs;
                }
                if both_ok {
                    d.loaded_once = true;
                }
            });
        },
    );
}

pub fn fetch_swarm_get(ui: Ui, thread_id: String, swarm_id: String) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || swarm_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let pre_needs_update = orch.swarm_data.with_untracked(|d| {
        d.thread_id != thread_id
            || d.swarm_id != swarm_id
            || (d.swarm.is_none() && !d.loading)
            || !d.error.is_empty()
    });
    if pre_needs_update {
        orch.swarm_data.update(|d| {
            d.thread_id = thread_id.clone();
            d.swarm_id = swarm_id.clone();
            if d.swarm.is_none() {
                d.loading = true;
            }
            d.error.clear();
        });
    }
    let params = swarm_get_params(&thread_id, &swarm_id);
    let guard_tid = thread_id.clone();
    let guard_sid = swarm_id;
    spawn_epoch_rpc::<SwarmGetResponse, _, _>(
        ui,
        orch.swarm_gen,
        "swarm.get",
        params,
        move || is_current_swarm_target(orch, &guard_tid, &guard_sid),
        move |res| match res {
            Ok(resp) => {
                let head = resp.board_head_seq;
                let default_worker = resp.roster.first().map(|r| r.id.clone());
                let nested_copy = resp.roster.clone();
                let swarm_changed = orch.swarm_data.with_untracked(|d| {
                    d.loading
                        || !d.error.is_empty()
                        || !opt_swarm_visible_eq(d.swarm.as_ref(), Some(&resp.swarm))
                        || !runs_visible_eq(&d.roster, &resp.roster)
                        || d.plan_steps != resp.plan_steps
                        || head > d.board_head_seq
                });
                let transcript_changed = orch.transcript_data.with_untracked(|t| {
                    t.thread_id != thread_id
                        || !runs_visible_eq(&t.nested_runs, &nested_copy)
                        || (t.selected_run_id.is_empty() && default_worker.is_some())
                });
                if !swarm_changed && !transcript_changed {
                    return;
                }
                batch(move || {
                    if swarm_changed {
                        orch.swarm_data.update(|d| {
                            d.loading = false;
                            d.error.clear();
                            d.swarm = Some(resp.swarm);
                            d.roster = resp.roster;
                            d.plan_steps = resp.plan_steps;
                            d.board_head_seq = d.board_head_seq.max(head);
                        });
                    }
                    if transcript_changed {
                        orch.transcript_data.update(|t| {
                            t.thread_id = thread_id;
                            t.nested_runs = nested_copy;
                            if t.selected_run_id.is_empty()
                                && let Some(wid) = default_worker
                            {
                                t.selected_run_id = wid;
                            }
                        });
                    }
                });
            }
            Err(err) => {
                let err_changed = orch
                    .swarm_data
                    .with_untracked(|d| d.loading || d.error != err);
                if err_changed {
                    orch.swarm_data.update(|d| {
                        d.loading = false;
                        d.error = err;
                    });
                }
            }
        },
    );
}

pub fn fetch_swarm_board_page(
    ui: Ui,
    thread_id: String,
    swarm_id: String,
    before_seq: Option<u64>,
    after_seq: Option<u64>,
) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || swarm_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let pre_needs_update = orch.board_data.with_untracked(|b| {
        b.swarm_id != swarm_id
            || (before_seq.is_some() && !b.loading_older)
            || (before_seq.is_none() && b.messages.is_empty() && !b.loaded_once && !b.loading)
            || !b.error.is_empty()
    });
    if pre_needs_update {
        orch.board_data.update(|b| {
            let switched = b.swarm_id != swarm_id;
            b.swarm_id = swarm_id.clone();
            if switched {
                b.loaded_once = false;
            }
            if before_seq.is_some() {
                b.loading_older = true;
            } else if b.messages.is_empty() && !b.loaded_once {
                b.loading = true;
            }
            b.error.clear();
        });
    }
    let params = swarm_board_list_params(
        &thread_id,
        &swarm_id,
        before_seq,
        after_seq,
        Some(ORCHESTRATION_PAGE_LIMIT),
    );
    let guard_tid = thread_id;
    let guard_sid = swarm_id.clone();
    spawn_epoch_rpc::<SwarmBoardListResponse, _, _>(
        ui,
        orch.board_gen,
        "swarm.board.list",
        params,
        move || is_current_swarm_target(orch, &guard_tid, &guard_sid),
        move |res| match res {
            Ok(resp) => {
                let on_board_tab = orch.tab.get_untracked() == InspectorTab::Board;
                let (merged_messages, next_head, next_seen, next_has_more, board_changed) =
                    orch.board_data.with_untracked(|b| {
                        let merged = compute_merged_board_messages(&b.messages, &resp.messages);
                        let next_head = b.head_seq.max(resp.head_seq);
                        let next_seen = if on_board_tab {
                            b.last_seen_seq.max(next_head)
                        } else {
                            b.last_seen_seq
                        };
                        let next_has_more = if before_seq.is_some() || after_seq.is_none() {
                            resp.has_more
                        } else {
                            b.has_more
                        };
                        let changed = b.loading
                            || b.loading_older
                            || !b.loaded_once
                            || !b.error.is_empty()
                            || merged != b.messages
                            || next_head != b.head_seq
                            || next_seen != b.last_seen_seq
                            || next_has_more != b.has_more;
                        (merged, next_head, next_seen, next_has_more, changed)
                    });
                let latest_preview = merged_messages.last().map(|m| SwarmBoardPreview {
                    seq: m.seq,
                    sender: m.sender.clone(),
                    text: m.text.clone(),
                    at: m.created_at,
                });
                let swarm_changed = orch.swarm_data.with_untracked(|s| {
                    if s.swarm_id != swarm_id {
                        return false;
                    }
                    let head_changed = resp.head_seq > s.board_head_seq;
                    let preview_changed = latest_preview.as_ref().is_some_and(|prev| {
                        s.latest_board_preview
                            .as_ref()
                            .is_none_or(|cur| prev.seq >= cur.seq && cur != prev)
                    });
                    head_changed || preview_changed
                });
                if !board_changed && !swarm_changed {
                    return;
                }
                batch(move || {
                    if board_changed {
                        orch.board_data.update(|b| {
                            b.loading = false;
                            b.loading_older = false;
                            b.loaded_once = true;
                            b.error.clear();
                            b.messages = merged_messages;
                            b.head_seq = next_head;
                            b.last_seen_seq = next_seen;
                            b.has_more = next_has_more;
                        });
                    }
                    if swarm_changed {
                        orch.swarm_data.update(|s| {
                            if s.swarm_id == swarm_id {
                                s.board_head_seq = s.board_head_seq.max(resp.head_seq);
                                if let Some(prev) = latest_preview
                                    && s.latest_board_preview
                                        .as_ref()
                                        .is_none_or(|cur| prev.seq >= cur.seq)
                                {
                                    s.latest_board_preview = Some(prev);
                                }
                            }
                        });
                    }
                });
            }
            Err(err) => {
                let err_changed = orch
                    .board_data
                    .with_untracked(|b| b.loading || b.loading_older || b.error != err);
                if err_changed {
                    orch.board_data.update(|b| {
                        b.loading = false;
                        b.loading_older = false;
                        b.error = err;
                    });
                }
            }
        },
    );
}

pub fn fetch_nested_runs(
    ui: Ui,
    thread_id: String,
    message_id: Option<String>,
    swarm_id: Option<String>,
) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let expected_target = orch.target.get_untracked();
    let params =
        agent_runs_list_params(&thread_id, message_id.as_deref(), swarm_id.as_deref(), true);
    spawn_epoch_rpc::<AgentRunsListResponse, _, _>(
        ui,
        orch.nested_gen,
        "agent.runs.list",
        params,
        move || orch.target.get_untracked() == expected_target && expected_target.is_some(),
        move |res| {
            if let Ok(resp) = res {
                let changed = orch.transcript_data.with_untracked(|t| {
                    t.thread_id == thread_id && !runs_visible_eq(&t.nested_runs, &resp.runs)
                });
                if changed {
                    orch.transcript_data.update(|t| {
                        if t.thread_id == thread_id {
                            t.nested_runs = resp.runs;
                        }
                    });
                }
            }
        },
    );
}

pub fn fetch_run_transcript_page(
    ui: Ui,
    thread_id: String,
    run_id: String,
    before_sequence: Option<u64>,
    after_sequence: Option<u64>,
) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || run_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let pre_needs_update = orch.transcript_data.with_untracked(|t| {
        t.thread_id != thread_id
            || t.selected_run_id != run_id
            || (before_sequence.is_some() && !t.loading_older)
            || (before_sequence.is_none() && t.items.is_empty() && !t.loaded_once && !t.loading)
            || !t.error.is_empty()
    });
    if pre_needs_update {
        orch.transcript_data.update(|t| {
            let switched = t.thread_id != thread_id || t.selected_run_id != run_id;
            t.thread_id = thread_id.clone();
            t.selected_run_id = run_id.clone();
            if switched {
                t.loaded_once = false;
            }
            if before_sequence.is_some() {
                t.loading_older = true;
            } else if t.items.is_empty() && !t.loaded_once {
                t.loading = true;
            }
            t.error.clear();
        });
    }
    let params = agent_run_transcript_params(
        &thread_id,
        &run_id,
        before_sequence,
        after_sequence,
        Some(ORCHESTRATION_PAGE_LIMIT),
    );
    let guard_tid = thread_id;
    let guard_rid = run_id;
    spawn_epoch_rpc::<AgentRunTranscriptResponse, _, _>(
        ui,
        orch.transcript_gen,
        "agent.run.transcript",
        params,
        move || {
            orch.target
                .with_untracked(|t| t.as_ref().is_some_and(|x| x.thread_id() == guard_tid))
                && orch
                    .transcript_data
                    .with_untracked(|t| t.selected_run_id == guard_rid && t.thread_id == guard_tid)
        },
        move |res| match res {
            Ok(resp) => {
                let (merged_items, next_has_more, changed) =
                    orch.transcript_data.with_untracked(|t| {
                        let merged = compute_merged_transcript_items(&t.items, &resp.items);
                        let next_has_more = if before_sequence.is_some() || after_sequence.is_none()
                        {
                            resp.has_more
                        } else {
                            t.has_more
                        };
                        let changed = t.loading
                            || t.loading_older
                            || !t.loaded_once
                            || !t.error.is_empty()
                            || !opt_run_visible_eq(t.run.as_ref(), Some(&resp.run))
                            || merged != t.items
                            || next_has_more != t.has_more
                            || t.source != resp.source
                            || t.target_thread_id != resp.target_thread_id;
                        (merged, next_has_more, changed)
                    });
                if !changed {
                    return;
                }
                orch.transcript_data.update(|t| {
                    t.loading = false;
                    t.loading_older = false;
                    t.loaded_once = true;
                    t.error.clear();
                    t.run = Some(resp.run);
                    t.items = merged_items;
                    t.has_more = next_has_more;
                    t.source = resp.source;
                    t.target_thread_id = resp.target_thread_id;
                });
            }
            Err(err) => {
                let err_changed = orch
                    .transcript_data
                    .with_untracked(|t| t.loading || t.loading_older || t.error != err);
                if err_changed {
                    orch.transcript_data.update(|t| {
                        t.loading = false;
                        t.loading_older = false;
                        t.error = err;
                    });
                }
            }
        },
    );
}

pub fn send_run_control(ui: Ui, thread_id: String, run_id: String, action: AgentRunControlAction) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || run_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    if orch.control_busy.with_untracked(|s| s.contains(&run_id)) {
        return;
    }
    let request_key = ui.chats.next_request_key("run-ctrl", ui.now_ms());
    let rid_busy = run_id.clone();
    orch.control_busy.update(|s| {
        s.insert(rid_busy);
    });
    orch.control_error.set(String::new());
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc(
                "agent.run.control",
                agent_run_control_params(&thread_id, &run_id, &action, Some(&request_key)),
            )
            .await;
        orch.control_busy.update(|s| {
            s.remove(&run_id);
        });
        match res.and_then(|v| Ok(serde_json::from_value::<AgentRunControlResponse>(v)?)) {
            Ok(resp) => {
                let updated = resp.run;
                let transcript_changed = orch.transcript_data.with_untracked(|t| {
                    (t.selected_run_id == updated.id
                        && !opt_run_visible_eq(t.run.as_ref(), Some(&updated)))
                        || t.nested_runs
                            .iter()
                            .find(|r| r.id == updated.id)
                            .is_some_and(|r| !agent_run_visible_eq(r, &updated))
                });
                let swarm_changed = orch.swarm_data.with_untracked(|s| {
                    s.roster
                        .iter()
                        .find(|r| r.id == updated.id)
                        .is_some_and(|r| !agent_run_visible_eq(r, &updated))
                });
                let is_steer = matches!(action, AgentRunControlAction::Steer { .. });
                if !transcript_changed && !swarm_changed && !is_steer {
                    return;
                }
                batch(move || {
                    if transcript_changed {
                        orch.transcript_data.update(|t| {
                            if t.selected_run_id == updated.id {
                                t.run = Some(updated.clone());
                            }
                            if let Some(entry) =
                                t.nested_runs.iter_mut().find(|r| r.id == updated.id)
                            {
                                *entry = updated.clone();
                            }
                        });
                    }
                    if swarm_changed {
                        orch.swarm_data.update(|s| {
                            if let Some(entry) = s.roster.iter_mut().find(|r| r.id == updated.id) {
                                *entry = updated.clone();
                            }
                        });
                    }
                    if is_steer {
                        orch.steer_draft.set(String::new());
                        orch.inline_steer_draft.set(String::new());
                        orch.inline_steer_open.set(None);
                    }
                });
            }
            Err(err) => {
                orch.control_error.set(err.to_string());
            }
        }
    });
}

fn compute_merged_board_messages(
    existing: &[SwarmBoardMessageRecord],
    incoming: &[SwarmBoardMessageRecord],
) -> Vec<SwarmBoardMessageRecord> {
    let mut by_seq: BTreeMap<u64, SwarmBoardMessageRecord> =
        existing.iter().map(|m| (m.seq, m.clone())).collect();
    for msg in incoming {
        by_seq.insert(msg.seq, msg.clone());
    }
    by_seq.into_values().collect()
}

fn compute_merged_transcript_items(
    existing: &[ChildTranscriptItem],
    incoming: &[ChildTranscriptItem],
) -> Vec<ChildTranscriptItem> {
    let mut by_seq: BTreeMap<u64, ChildTranscriptItem> = existing
        .iter()
        .map(|item| (item.sequence, item.clone()))
        .collect();
    for item in incoming {
        by_seq.insert(item.sequence, item.clone());
    }
    by_seq.into_values().collect()
}
