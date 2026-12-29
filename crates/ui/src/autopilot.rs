//! Shared Bot Autopilot UI projection, pure formatting helpers, RPC dispatchers,
//! live-bound `RichEmbed` renderer, Desktop Board/Chat controls, and Mobile sheet body.

use crate::chats::parts::ChatDensity;
use crate::chats::state::strip_host_prefix;
use crate::presenter::{InFlightMutationKind, Ui, dispatch_complete, dispatch_complete_concurrent};
use canban_types::{
    AUTOPILOT_THREAD_PREFIX, AutopilotPauseReason, AutopilotStatus, Bot, BotScope, MAIN_BOT_ID,
    ProjectAutopilot, RichEmbed, Snapshot, ThreadOwner, autopilot_thread_id,
    effective_autopilot_card_cap,
};
use canban_ui_kit::{
    KpiItem, Tone, Variant, accent_rail_row, action, cell_field, compact_action, kpi_strip, label,
    muted, status_dot, tokens::*, tone_colors,
};
use nsh_core::prelude::*;
use serde_json::json;

/// Returns `true` when `thread_id` (optionally host-qualified) or `owner` represents a
/// project-scoped Autopilot thread (`thread:autopilot:<project_id>`).
pub fn is_autopilot_thread(thread_id: &str, owner: Option<&ThreadOwner>) -> bool {
    if matches!(owner, Some(ThreadOwner::Resource(r)) if r.kind == "autopilot") {
        return true;
    }
    strip_host_prefix(thread_id).starts_with(AUTOPILOT_THREAD_PREFIX)
}

/// Extracts the owning `project_id` for an Autopilot thread, or `None` if not an Autopilot thread.
pub fn autopilot_project_id_for_thread<'a>(
    thread_id: &'a str,
    owner: Option<&'a ThreadOwner>,
) -> Option<&'a str> {
    if let Some(ThreadOwner::Resource(r)) = owner
        && r.kind == "autopilot"
        && !r.id.is_empty()
    {
        return Some(r.id.as_str());
    }
    if let Some(rest) = thread_id.strip_prefix(AUTOPILOT_THREAD_PREFIX)
        && !rest.is_empty()
    {
        return Some(rest);
    }
    if let Some((_, raw)) = canban_types::split_qualified_host_id(thread_id)
        && raw.starts_with(AUTOPILOT_THREAD_PREFIX)
    {
        return raw
            .strip_prefix(AUTOPILOT_THREAD_PREFIX)
            .filter(|s| !s.is_empty());
    }
    None
}

pub fn autopilot_for_project<'a>(
    snap: &'a Snapshot,
    project_id: &str,
) -> Option<&'a ProjectAutopilot> {
    snap.project_autopilots
        .iter()
        .find(|ap| ap.project_id == project_id)
}

pub fn autopilot_tone(status: AutopilotStatus, reason: Option<AutopilotPauseReason>) -> Tone {
    match status {
        AutopilotStatus::Running => Tone::Info,
        AutopilotStatus::Draining => Tone::Attention,
        AutopilotStatus::Paused => match reason {
            Some(
                AutopilotPauseReason::ConsecutiveFailures
                | AutopilotPauseReason::BotUnavailable
                | AutopilotPauseReason::TurnError,
            ) => Tone::Danger,
            Some(AutopilotPauseReason::GoalComplete) => Tone::Success,
            _ => Tone::Attention,
        },
        AutopilotStatus::Off => Tone::Neutral,
    }
}

pub fn autopilot_fg(tone: Tone) -> ThemeColor {
    tone_colors(tone).1
}

pub fn autopilot_status_label(status: AutopilotStatus) -> &'static str {
    match status {
        AutopilotStatus::Off => "Off",
        AutopilotStatus::Running => "Running",
        AutopilotStatus::Draining => "Draining",
        AutopilotStatus::Paused => "Paused",
    }
}

/// Formats compact monospace top-bar pill text (with `narrow` compaction dropping `"Autopilot · "`).
pub fn autopilot_compact_pill_label(
    ap: &ProjectAutopilot,
    snap: &Snapshot,
    narrow: bool,
) -> String {
    let active_num = ap.active_card_ids.first().and_then(|cid| {
        snap.cards
            .iter()
            .find(|c| c.id == *cid)
            .map(|c| format!("#{}", c.number))
    });
    let progress = match ap.card_cap {
        Some(cap) => format!("{}/{cap}", ap.shipped_count),
        None => format!("{} shipped", ap.shipped_count),
    };
    match ap.status {
        AutopilotStatus::Running => match (narrow, active_num) {
            (true, Some(num)) => format!("{num} · {progress}"),
            (true, None) => progress,
            (false, Some(num)) => format!("Autopilot · {num} · {progress}"),
            (false, None) => format!("Autopilot · {progress}"),
        },
        AutopilotStatus::Draining => match active_num {
            Some(num) => format!("Draining · {num}"),
            None => "Draining".to_owned(),
        },
        AutopilotStatus::Paused => {
            if narrow {
                format!("Paused · {}", ap.shipped_count)
            } else {
                format!("Paused · {} shipped", ap.shipped_count)
            }
        }
        AutopilotStatus::Off => "Autopilot".to_owned(),
    }
}

/// Formats compact progress badge for sidebar Autopilot row (`"1/5"`, `"Paused"`, `"Draining"`).
pub fn autopilot_sidebar_badge(ap: &ProjectAutopilot) -> String {
    match ap.status {
        AutopilotStatus::Running => match ap.card_cap {
            Some(cap) => format!("{}/{cap}", ap.shipped_count),
            None => format!("{}", ap.shipped_count),
        },
        AutopilotStatus::Draining => "Draining".to_owned(),
        AutopilotStatus::Paused => "Paused".to_owned(),
        AutopilotStatus::Off => String::new(),
    }
}

/// Resolves the concise active Workflow Step label & semantic rail tone for a Board card.
pub fn active_card_execution_step(snap: &Snapshot, card_id: &str) -> Option<(String, Tone)> {
    let run = snap
        .workflow_runs
        .iter()
        .find(|r| r.card_id.as_deref() == Some(card_id) && r.active())?;
    if run.state == "waiting_human" {
        return Some(("Waiting approval".to_owned(), Tone::Attention));
    }
    let raw_step = run.step.as_deref().unwrap_or("");
    let cleaned = raw_step
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(raw_step)
        .replace(['_', '-'], " ");
    let trimmed = cleaned.trim();
    let step_label = if trimmed.is_empty() {
        "Running".to_owned()
    } else {
        let mut chars = trimmed.chars();
        match chars.next() {
            Some(first) => {
                let mut s = String::with_capacity(trimmed.len());
                s.extend(first.to_uppercase());
                s.push_str(chars.as_str());
                s
            }
            None => "Running".to_owned(),
        }
    };
    Some((step_label, Tone::Info))
}

/// Parses a direct numeric cap input string (`""` or `"0"` -> `Ok(0)` unlimited).
pub fn parse_direct_cap_input(raw: &str) -> Result<u32, std::num::ParseIntError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    trimmed.parse::<u32>()
}

/// Parses a project-level override input (`""` -> `Ok(None)` inherit global, `"0"` -> `Ok(Some(0))`
/// unlimited, positive integer -> `Ok(Some(n))`).
pub fn parse_project_cap_override(raw: &str) -> Result<Option<u32>, std::num::ParseIntError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed.parse::<u32>().map(Some)
}

/// Eligible bots for Autopilot (`enabled` and never retired `BotScope::Project`).
pub fn eligible_autopilot_bots(snap: &Snapshot, project_id: &str) -> Vec<Bot> {
    let host = snap.project_host(project_id);
    let mut bots: Vec<Bot> = snap
        .bots
        .iter()
        .filter(|b| {
            b.enabled
                && b.scope != BotScope::Project
                && (snap.host_of(&b.id) == host || host == "local")
        })
        .cloned()
        .collect();
    bots.sort_by(|a, b| {
        b.is_main()
            .cmp(&a.is_main())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    bots
}

const AUTOPILOT_METHODS: &[&str] = &[
    "autopilot.start",
    "autopilot.pause",
    "autopilot.drain",
    "autopilot.resume",
    "autopilot.stop",
    "autopilot.update",
];

pub fn autopilot_entity_id(project_id: &str) -> String {
    format!("autopilot:{project_id}")
}

/// Reactive check for whether an Autopilot mutation is currently in flight for `project_id`.
pub fn is_autopilot_pending(ui: Ui, project_id: &str) -> bool {
    if !project_id.is_empty() && ui.is_entity_pending(&autopilot_entity_id(project_id)) {
        return true;
    }
    ui.sync_state
        .pending_methods
        .with(|s| AUTOPILOT_METHODS.iter().any(|m| s.contains(m)))
}

/// Untracked check for whether an Autopilot mutation is currently in flight for `project_id`.
pub fn is_autopilot_pending_untracked(ui: Ui, project_id: &str) -> bool {
    if !project_id.is_empty() && ui.is_entity_pending_untracked(&autopilot_entity_id(project_id)) {
        return true;
    }
    ui.sync_state
        .pending_methods
        .with_untracked(|s| AUTOPILOT_METHODS.iter().any(|m| s.contains(m)))
}

pub fn dispatch_autopilot_start(
    ui: Ui,
    project_id: String,
    goal: Option<String>,
    bot_id: Option<String>,
    card_cap: Option<u32>,
    expected_revision: Option<u64>,
) {
    if is_autopilot_pending_untracked(ui, &project_id) {
        return;
    }
    let mut payload = json!({ "project_id": project_id });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(g) = goal.filter(|s| !s.trim().is_empty()) {
            obj.insert("goal".into(), json!(g.trim()));
        }
        if let Some(b) = bot_id.filter(|s| !s.trim().is_empty()) {
            obj.insert("bot_id".into(), json!(b));
        }
        if let Some(cap) = card_cap {
            obj.insert("card_cap".into(), json!(cap));
        }
        if let Some(rev) = expected_revision {
            obj.insert("expected_revision".into(), json!(rev));
        }
    }
    dispatch_complete(ui, "autopilot.start", payload, move |res| {
        if let Err(err) = res {
            ui.notify_error(format!("Autopilot start failed: {err}"));
        }
    });
}

fn optimistic_autopilot_status(method: &str) -> Option<AutopilotStatus> {
    match method {
        "autopilot.pause" => Some(AutopilotStatus::Paused),
        "autopilot.drain" => Some(AutopilotStatus::Draining),
        "autopilot.resume" => Some(AutopilotStatus::Running),
        "autopilot.stop" => Some(AutopilotStatus::Off),
        _ => None,
    }
}

pub fn dispatch_autopilot_action(
    ui: Ui,
    method: &'static str,
    project_id: String,
    expected_revision: Option<u64>,
) {
    if is_autopilot_pending_untracked(ui, &project_id) {
        return;
    }
    let mut payload = json!({ "project_id": project_id });
    if let Some(rev) = expected_revision
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("expected_revision".into(), json!(rev));
    }
    let guard = optimistic_autopilot_status(method).map(|status| {
        ui.begin_in_flight_guard(
            autopilot_entity_id(&project_id),
            InFlightMutationKind::AutopilotTransition {
                project_id: project_id.clone(),
                status: Some(status),
                pause_acknowledged: None,
            },
        )
    });
    dispatch_complete_concurrent(ui, method, payload, move |res| match res {
        Ok(_) => {
            if let Some(g) = guard {
                g.finish(true, None);
            }
        }
        Err(err) => {
            let notice = format!("Autopilot update failed: {err}");
            if let Some(g) = guard {
                g.finish(false, Some(notice));
            } else {
                ui.notify_error(notice);
            }
        }
    });
}

pub fn dispatch_autopilot_acknowledge_pause(ui: Ui, project_id: String, expected_revision: u64) {
    if is_autopilot_pending_untracked(ui, &project_id) {
        return;
    }
    let guard = ui.begin_in_flight_guard(
        autopilot_entity_id(&project_id),
        InFlightMutationKind::AutopilotTransition {
            project_id: project_id.clone(),
            status: None,
            pause_acknowledged: Some(true),
        },
    );
    dispatch_complete_concurrent(
        ui,
        "autopilot.update",
        json!({
            "project_id": project_id,
            "pause_acknowledged": true,
            "expected_revision": expected_revision,
        }),
        move |res| match res {
            Ok(_) => guard.finish(true, None),
            Err(err) => guard.finish(false, Some(format!("Dismiss failed: {err}"))),
        },
    );
}

fn ap_btn(
    text_label: impl IntoReactive<SharedString>,
    variant: Variant,
    is_mobile: bool,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    if is_mobile {
        action(text_label, variant, on_press).min_h(px(44.))
    } else {
        compact_action(text_label, variant, on_press)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AutopilotEmbedModel {
    status: AutopilotStatus,
    pause_reason: Option<AutopilotPauseReason>,
    subtitle: Option<String>,
    progress: String,
    revision: Option<u64>,
    thread_id: String,
}

#[derive(Clone, PartialEq, Eq)]
enum AutopilotControlModel {
    Off {
        revision: Option<u64>,
        bots: Vec<(String, String)>,
    },
    Active {
        status: AutopilotStatus,
        pause_reason: Option<AutopilotPauseReason>,
        pause_summary: Option<String>,
        revision: u64,
        card_cap: Option<u32>,
        shipped_count: u32,
        active_count: usize,
        consecutive_failures: u32,
        wakeup_count: u32,
        max_wakeups: u32,
        goal: Option<String>,
        thread_id: String,
    },
}

/// Renders a live-bound `RichEmbed(kind = "autopilot")` shared across Desktop and Mobile chat.
pub fn render_autopilot_embed(
    ui: Ui,
    embed: &RichEmbed,
    density: ChatDensity,
    on_open_thread: impl Fn(String) + Clone + 'static,
    on_open_board: impl Fn(String) + Clone + 'static,
) -> View {
    let project_id = embed
        .payload
        .get("project_id")
        .and_then(|v| v.as_str())
        .or_else(|| embed.resource_ref.as_ref().map(|r| r.id.as_str()))
        .unwrap_or("")
        .to_owned();
    let fallback_title = embed.title.clone();
    let fallback_status = embed.status.clone().unwrap_or_else(|| "off".to_owned());
    let fallback_subtitle = embed.subtitle.clone();
    let fallback_thread = embed
        .payload
        .get("thread_id")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| autopilot_thread_id(&project_id));
    let is_mobile = matches!(density, ChatDensity::Mobile);

    let pid_model = project_id.clone();
    let embed_model = computed(move || {
        ui.snapshot.with(|snap| {
            if let Some(ap) = autopilot_for_project(snap, &pid_model) {
                let progress = match ap.card_cap {
                    Some(cap) => format!("{}/{cap}", ap.shipped_count),
                    None => format!("{} shipped", ap.shipped_count),
                };
                let subtitle = match ap.status {
                    AutopilotStatus::Paused => ap
                        .pause_summary
                        .clone()
                        .or_else(|| ap.pause_reason.map(|r| r.label().to_owned())),
                    _ => ap.goal.clone(),
                };
                AutopilotEmbedModel {
                    status: ap.status,
                    pause_reason: ap.pause_reason,
                    subtitle,
                    progress,
                    revision: Some(ap.revision),
                    thread_id: ap.thread_id.clone(),
                }
            } else {
                let status = match fallback_status.as_str() {
                    "running" => AutopilotStatus::Running,
                    "draining" => AutopilotStatus::Draining,
                    "paused" => AutopilotStatus::Paused,
                    _ => AutopilotStatus::Off,
                };
                AutopilotEmbedModel {
                    status,
                    pause_reason: None,
                    subtitle: fallback_subtitle.clone(),
                    progress: String::new(),
                    revision: None,
                    thread_id: fallback_thread.clone(),
                }
            }
        })
    });

    view().child(dynamic(move || {
        let AutopilotEmbedModel {
            status,
            pause_reason: reason,
            subtitle,
            progress,
            revision: rev,
            thread_id,
        } = embed_model.get();

        let tone = autopilot_tone(status, reason);
        let fg = autopilot_fg(tone);
        let pid_open = project_id.clone();
        let pid_board = project_id.clone();
        let pid_ctrl = project_id.clone();
        let pid_dis = project_id.clone();
        let tid_open = thread_id.clone();
        let on_open_thread = on_open_thread.clone();
        let on_open_board = on_open_board.clone();

        let mut header = view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(status_dot(fg))
            .child(
                label(fallback_title.clone())
                    .text_size(px(BODY_SIZE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate(),
            )
            .child(
                text(autopilot_status_label(status))
                    .font_family(MONO_FONT)
                    .text_size(px(CAPTION_SIZE))
                    .text_color(fg),
            );
        if !progress.is_empty() {
            header = header.child(
                text(progress)
                    .font_family(MONO_FONT)
                    .text_size(px(CAPTION_SIZE))
                    .text_color(MUTED),
            );
        }

        let mut body = view().flex_col().gap_1().child(header);
        if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
            body = body.child(muted(sub).text_size(px(CAPTION_SIZE)).truncate());
        }

        let mut actions = view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .pt_1()
            .child(ap_btn(
                "Autopilot ↗",
                Variant::Quiet,
                is_mobile,
                move |_| {
                    on_open_thread(tid_open.clone());
                },
            ))
            .child(ap_btn("Board ↗", Variant::Quiet, is_mobile, move |_| {
                on_open_board(pid_board.clone());
            }));

        if !pid_open.is_empty() {
            match status {
                AutopilotStatus::Running => {
                    actions = actions.child(
                        ap_btn("Pause", Variant::Secondary, is_mobile, move |_| {
                            dispatch_autopilot_action(ui, "autopilot.pause", pid_ctrl.clone(), rev);
                        })
                        .disabled(move || is_autopilot_pending(ui, &pid_dis)),
                    );
                }
                AutopilotStatus::Paused => {
                    actions = actions.child(
                        ap_btn("Resume", Variant::Primary, is_mobile, move |_| {
                            dispatch_autopilot_action(
                                ui,
                                "autopilot.resume",
                                pid_ctrl.clone(),
                                rev,
                            );
                        })
                        .disabled(move || is_autopilot_pending(ui, &pid_dis)),
                    );
                }
                _ => {}
            }
        }

        body = body.child(actions);
        accent_rail_row(tone)
            .tinted()
            .padding(10., 8.)
            .child(body)
            .into_element()
    }))
}

/// Shared control form / live status body rendered inside both the Desktop 300px Popover
/// and Mobile `MobileSheet::Autopilot`.
pub fn autopilot_control_body(
    ui: Ui,
    project_id: String,
    is_mobile: bool,
    on_close: impl Fn() + Clone + 'static,
    on_open_thread: impl Fn(String) + Clone + 'static,
) -> View {
    let snap_init = ui.snapshot.get_untracked();
    let proj_init = snap_init.projects.iter().find(|p| p.id == project_id);
    let global_cap = ui.scheduler_prefs.autopilot_card_cap.get_untracked();
    let default_cap = effective_autopilot_card_cap(
        global_cap,
        proj_init.and_then(|p| p.autopilot_card_cap),
        None,
    );
    let cap_draft = signal(default_cap.map(|n| n.to_string()).unwrap_or_default());
    let goal_draft = signal(String::new());
    let selected_bot = signal(
        autopilot_for_project(&snap_init, &project_id)
            .map(|a| a.bot_id.clone())
            .unwrap_or_else(|| MAIN_BOT_ID.to_owned()),
    );
    let cap_error = signal(false);

    let pid_model = project_id.clone();
    let control_model = computed(move || {
        ui.snapshot.with(|snap| {
            let ap = autopilot_for_project(snap, &pid_model);
            let status = ap.map_or(AutopilotStatus::Off, |a| a.status);
            if status == AutopilotStatus::Off {
                let bots = eligible_autopilot_bots(snap, &pid_model)
                    .into_iter()
                    .take(4)
                    .map(|b| (b.id, b.name))
                    .collect();
                AutopilotControlModel::Off {
                    revision: ap.map(|a| a.revision),
                    bots,
                }
            } else {
                let ap = ap.expect("non-Off status implies Some(ap)");
                AutopilotControlModel::Active {
                    status: ap.status,
                    pause_reason: ap.pause_reason,
                    pause_summary: ap.pause_summary.clone(),
                    revision: ap.revision,
                    card_cap: ap.card_cap,
                    shipped_count: ap.shipped_count,
                    active_count: ap.active_card_ids.len(),
                    consecutive_failures: ap.consecutive_failures,
                    wakeup_count: ap.wakeup_count,
                    max_wakeups: ap.max_wakeups,
                    goal: ap.goal.clone(),
                    thread_id: ap.thread_id.clone(),
                }
            }
        })
    });

    view().child(dynamic(move || {
        let on_close = on_close.clone();
        let on_open_thread = on_open_thread.clone();

        match control_model.get() {
            AutopilotControlModel::Off {
                revision: rev_start,
                bots,
            } => {
                let cur_bot = selected_bot.get();
                let pid_start = project_id.clone();
                let pid_dis = project_id.clone();
                let on_close_start = on_close.clone();

                let start_action = move || {
                    if is_autopilot_pending_untracked(ui, &pid_start) {
                        return;
                    }
                    let raw_cap = cap_draft.get_untracked();
                    match parse_direct_cap_input(&raw_cap) {
                        Ok(cap_val) => {
                            cap_error.set(false);
                            let g = goal_draft.get_untracked();
                            let b = selected_bot.get_untracked();
                            dispatch_autopilot_start(
                                ui,
                                pid_start.clone(),
                                Some(g),
                                Some(b),
                                Some(cap_val),
                                rev_start,
                            );
                            on_close_start();
                        }
                        Err(_) => {
                            cap_error.set(true);
                        }
                    }
                };

                let mut bot_row = view().flex_row().items_center().gap_1().flex_wrap();
                for (bid, bname) in bots {
                    let active = cur_bot == bid;
                    let variant = if active {
                        Variant::Primary
                    } else {
                        Variant::Secondary
                    };
                    bot_row = bot_row.child(ap_btn(bname, variant, is_mobile, move |_| {
                        selected_bot.set(bid.clone());
                    }));
                }

                let start_click = start_action.clone();
                let mut start_btn =
                    action("Start Autopilot", Variant::Primary, move |_| start_click())
                        .w_full()
                        .disabled(move || is_autopilot_pending(ui, &pid_dis));
                if is_mobile {
                    start_btn = start_btn.min_h(px(44.));
                }

                let mut col = view()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        view()
                            .flex_col()
                            .gap_1()
                            .child(muted("Goal").text_size(px(CAPTION_SIZE)))
                            .child(
                                view()
                                    .rounded(px(RADIUS_SM))
                                    .bg(INSET)
                                    .px_1()
                                    .overflow_hidden()
                                    .child(
                                        cell_field(
                                            move || goal_draft.get(),
                                            move |v| goal_draft.set(v.to_owned()),
                                            "Optional goal",
                                        )
                                        .label("Goal"),
                                    ),
                            ),
                    )
                    .child(
                        view()
                            .flex_col()
                            .gap_1()
                            .child(muted("Bot").text_size(px(CAPTION_SIZE)))
                            .child(bot_row),
                    )
                    .child(
                        view()
                            .flex_col()
                            .gap_1()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(muted("Card cap").text_size(px(CAPTION_SIZE)))
                                    .child(dynamic(move || {
                                        let v = cap_draft.get();
                                        let t = v.trim();
                                        if cap_error.get() {
                                            label("number")
                                                .text_size(px(CAPTION_SIZE))
                                                .text_color(DANGER)
                                                .into_element()
                                        } else if t.is_empty() || t == "0" {
                                            muted("unlimited")
                                                .text_size(px(CAPTION_SIZE))
                                                .into_element()
                                        } else {
                                            view().into_element()
                                        }
                                    })),
                            )
                            .child(
                                view()
                                    .rounded(px(RADIUS_SM))
                                    .bg(INSET)
                                    .px_1()
                                    .overflow_hidden()
                                    .child(
                                        cell_field(
                                            move || cap_draft.get(),
                                            move |v| {
                                                cap_error.set(false);
                                                cap_draft.set(v.to_owned());
                                            },
                                            "Unlimited",
                                        )
                                        .font_family(MONO_FONT)
                                        .label("Card cap"),
                                    ),
                            ),
                    )
                    .child(start_btn);
                if !is_mobile {
                    col = col.w(px(284.));
                }
                col.into_element()
            }
            AutopilotControlModel::Active {
                status,
                pause_reason,
                pause_summary,
                revision,
                card_cap,
                shipped_count,
                active_count,
                consecutive_failures,
                wakeup_count,
                max_wakeups,
                goal,
                thread_id,
            } => {
                let tone = autopilot_tone(status, pause_reason);
                let fg = autopilot_fg(tone);
                let rev = Some(revision);
                let shipped_val = match card_cap {
                    Some(cap) => format!("{shipped_count}/{cap}"),
                    None => format!("{shipped_count}"),
                };
                let active_val = format!("{active_count}");
                let failed_val = format!("{consecutive_failures}");

                let kpis = vec![
                    KpiItem::new("Shipped", shipped_val),
                    KpiItem::new("Active", active_val),
                    KpiItem::new("Failed", failed_val).tone(if consecutive_failures > 0 {
                        Tone::Danger
                    } else {
                        Tone::Neutral
                    }),
                ];

                let mut col = view().flex_col().gap_2p5().child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(status_dot(fg))
                                .child(
                                    label(autopilot_status_label(status))
                                        .text_size(px(BODY_SIZE))
                                        .font_weight(FontWeight::SEMIBOLD),
                                ),
                        )
                        .child(
                            text(format!("Cycle {wakeup_count}/{max_wakeups}"))
                                .font_family(MONO_FONT)
                                .text_size(px(CAPTION_SIZE))
                                .text_color(MUTED),
                        ),
                );

                if let Some(goal) = goal.as_deref() {
                    col = col.child(
                        muted(goal.to_owned())
                            .text_size(px(CAPTION_SIZE))
                            .truncate(),
                    );
                }
                if status == AutopilotStatus::Paused
                    && let Some(summary) = pause_summary
                        .as_deref()
                        .or_else(|| pause_reason.map(|r| r.label()))
                {
                    col = col.child(
                        accent_rail_row(tone)
                            .tinted()
                            .padding(8., 6.)
                            .child(label(summary.to_owned()).text_size(px(CAPTION_SIZE))),
                    );
                }

                col = col.child(kpi_strip(kpis));

                let tid_open = thread_id;
                let on_close_open = on_close.clone();
                let mut actions = view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .flex_wrap()
                    .child(ap_btn(
                        "Open Thread ↗",
                        Variant::Secondary,
                        is_mobile,
                        move |_| {
                            on_close_open();
                            on_open_thread(tid_open.clone());
                        },
                    ));

                let pid_a = project_id.clone();
                let pid_b = project_id.clone();
                let pid_dis_a = project_id.clone();
                let pid_dis_b = project_id.clone();
                let on_close_a = on_close.clone();
                let on_close_b = on_close.clone();

                match status {
                    AutopilotStatus::Running => {
                        actions = actions
                            .child(
                                ap_btn("Drain", Variant::Secondary, is_mobile, move |_| {
                                    dispatch_autopilot_action(
                                        ui,
                                        "autopilot.drain",
                                        pid_a.clone(),
                                        rev,
                                    );
                                    on_close_a();
                                })
                                .disabled(move || is_autopilot_pending(ui, &pid_dis_a)),
                            )
                            .child(
                                ap_btn("Pause", Variant::Secondary, is_mobile, move |_| {
                                    dispatch_autopilot_action(
                                        ui,
                                        "autopilot.pause",
                                        pid_b.clone(),
                                        rev,
                                    );
                                    on_close_b();
                                })
                                .disabled(move || is_autopilot_pending(ui, &pid_dis_b)),
                            );
                    }
                    AutopilotStatus::Draining => {
                        actions = actions.child(
                            ap_btn("Stop", Variant::Danger, is_mobile, move |_| {
                                dispatch_autopilot_action(ui, "autopilot.stop", pid_a.clone(), rev);
                                on_close_a();
                            })
                            .disabled(move || is_autopilot_pending(ui, &pid_dis_a)),
                        );
                    }
                    AutopilotStatus::Paused => {
                        actions = actions
                            .child(
                                ap_btn("Resume", Variant::Primary, is_mobile, move |_| {
                                    dispatch_autopilot_action(
                                        ui,
                                        "autopilot.resume",
                                        pid_a.clone(),
                                        rev,
                                    );
                                    on_close_a();
                                })
                                .disabled(move || is_autopilot_pending(ui, &pid_dis_a)),
                            )
                            .child(
                                ap_btn("Stop", Variant::Quiet, is_mobile, move |_| {
                                    dispatch_autopilot_action(
                                        ui,
                                        "autopilot.stop",
                                        pid_b.clone(),
                                        rev,
                                    );
                                    on_close_b();
                                })
                                .disabled(move || is_autopilot_pending(ui, &pid_dis_b)),
                            );
                    }
                    AutopilotStatus::Off => {}
                }

                col = col.child(actions);
                if !is_mobile {
                    col = col.w(px(284.));
                }
                col.into_element()
            }
        }
    }))
}
