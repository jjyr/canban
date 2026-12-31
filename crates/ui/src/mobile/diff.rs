//! Mobile `Diff` segment inside pushed Card screen: file selector pills, unified hunk diff
//! with `Wrap / Scroll` toggle, offline notice, and sticky `Return for rework` / `Deliver…` bar.
use super::{
    MobileSheet, MobileState,
    chrome::{
        MOBILE_CODE, effective_keyboard_height, hairline_list, ios_header_reconnect_item, is_ios,
        is_mobile_os, is_web_offline, mobile_button, mobile_button_inline,
        mobile_connection_alert_strip, mobile_field, mobile_footnote, mobile_pushed_header,
        mobile_subhead, mobile_title, trigger_haptic,
    },
};
use crate::{
    presenter::*,
    review::model::{DiffLine, parse_unified_hunks},
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, prelude::*};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// General diff target for Mobile Diff: either a Card (derived via `card_id`) or any
/// physical Project checkout (Main, Managed worktree, or External git worktree).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffTarget {
    Card(String),
    Checkout {
        project_id: String,
        cwd: String,
        branch: Option<String>,
        title: String,
    },
}

impl DiffTarget {
    pub fn route_key(&self) -> String {
        match self {
            Self::Card(cid) => format!("card:{cid}"),
            Self::Checkout {
                project_id, cwd, ..
            } => format!("checkout:{project_id}:{cwd}"),
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Card(_) => "Diff",
            Self::Checkout { title, .. } => title.as_str(),
        }
    }

    pub fn card_id(&self) -> Option<&str> {
        match self {
            Self::Card(cid) => Some(cid.as_str()),
            Self::Checkout { .. } => None,
        }
    }
}

#[derive(Clone, PartialEq)]
struct DiffFileItem {
    filename: String,
    status: String,
    additions: u64,
    deletions: u64,
    patch: String,
}

#[derive(Clone, PartialEq)]
struct DiffModel {
    offline: bool,
    empty_workspace: bool,
    loading: bool,
    error: String,
    total_add: u64,
    total_del: u64,
    truncated: bool,
    files: Vec<DiffFileItem>,
    card_revision: u64,
    can_deliver: bool,
    can_rework: bool,
    rework_run: Option<(String, u32)>,
}

fn parse_files(data: &Value) -> Vec<DiffFileItem> {
    data["files"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let filename = f["filename"].as_str()?.to_owned();
                    Some(DiffFileItem {
                        filename,
                        status: f["status"].as_str().unwrap_or("modified").to_owned(),
                        additions: f["additions"].as_u64().unwrap_or(0),
                        deletions: f["deletions"].as_u64().unwrap_or(0),
                        patch: f["patch"].as_str().unwrap_or("").to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

const DIFF_FONT_SIZES: [(f32, f32); 3] = [(11.5, 17.5), (MOBILE_CODE, 19.0), (14.0, 21.5)];

fn render_diff_line(line: DiffLine, wrap: bool, font_size: f32, line_height: f32) -> AnyElement {
    let (prefix, sign_fg, code_fg, bg_row) = match line.kind {
        '+' => ("+", SUCCESS, TEXT, SUCCESS_SURFACE),
        '-' => ("-", DANGER, TEXT, DANGER_SURFACE),
        '\\' => ("\\", MUTED, MUTED, CLEAR),
        _ => (" ", MUTED, TEXT, CLEAR),
    };
    let ln = line
        .new_line
        .or(line.old_line)
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".to_owned());

    let sign = text(prefix)
        .text_size(px(font_size))
        .line_height(px(line_height))
        .font_family(MONO_FONT)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(sign_fg)
        .flex_shrink_0();

    let code = text(line.text)
        .text_size(px(font_size))
        .line_height(px(line_height))
        .font_family(MONO_FONT)
        .text_color(code_fg);

    view()
        .w_full()
        .flex_row()
        .items_stretch()
        .bg(bg_row)
        .child(
            view()
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .border_r_1()
                .border_color(BORDER)
                .child(
                    text(ln)
                        .text_size(px((font_size - 1.0).max(10.5)))
                        .line_height(px(line_height))
                        .font_family(MONO_FONT)
                        .text_color(MUTED)
                        .tabular_nums(),
                ),
        )
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_start()
                .gap_1()
                .px_2()
                .py_0p5()
                .child(sign)
                .child(if wrap {
                    code.flex_1().min_w(px(0.)).into_element()
                } else {
                    code.flex_shrink_0().into_element()
                }),
        )
        .into_element()
}

pub(crate) fn segment_view(ui: Ui, state: MobileState, card_id: String) -> impl IntoElement {
    diff_view(ui, state, DiffTarget::Card(card_id))
}

pub(crate) fn pushed_page(ui: Ui, state: MobileState, target: DiffTarget) -> impl IntoElement {
    let page_title = target.title().to_owned();
    let target_host = match &target {
        DiffTarget::Card(cid) => ui
            .snapshot
            .with_untracked(|s| Some(s.card_host(cid).to_owned())),
        DiffTarget::Checkout { project_id, .. } => ui
            .snapshot
            .with_untracked(|s| Some(s.project_host(project_id).to_owned())),
    };
    let mut page = nav_page().title(page_title.clone());
    if is_ios() {
        let mut items = Vec::new();
        if let Some(item) = ios_header_reconnect_item(ui, state, target_host.as_deref()) {
            items.push(item);
        }
        page = page.header_right_items(items);
    } else {
        let back = state.back_label();
        page = page.header(mobile_pushed_header(
            ui,
            state,
            target_host.clone(),
            back,
            move || state.pop(),
            mobile_title(page_title).truncate().min_w(px(0.)),
            None,
        ));
    }
    page.child(
        view()
            .flex_1()
            .flex_col()
            .min_h(px(0.))
            .bg(BACKGROUND)
            .child(mobile_connection_alert_strip(ui, state, target_host))
            .child(diff_view(ui, state, target)),
    )
}

pub(crate) fn diff_view(ui: Ui, state: MobileState, target: DiffTarget) -> impl IntoElement {
    let loaded_data = signal(Option::<Value>::None);
    let loading = signal(false);
    let error = signal(String::new());
    let selected_file = signal(String::new());
    let wrap_lines = signal(ui.window_size.get_untracked().0 < 430.0);
    let wrap_user_override = stored(false);
    effect(move || {
        let w = ui.window_size.get().0;
        if w > 0.0 && !wrap_user_override.get() {
            wrap_lines.set(w < 430.0);
        }
    });
    let font_step = signal(1_usize);
    let picker_open = signal(false);
    let picker_query = signal(String::new());
    let collapsed_hunks: Signal<BTreeSet<(String, usize)>> = signal(BTreeSet::new());
    let note_target: Signal<Option<(String, u64, String)>> = signal(None);
    let note_body = signal(String::new());
    let retry_tick = signal(0u64);
    let fetch_epoch = stored(0u64);
    let is_card_target = target.card_id().is_some();
    let card_id = target.card_id().unwrap_or("").to_owned();
    let draft_cid = card_id.clone();

    let query = computed({
        let target = target.clone();
        move || {
            let web_offline = is_web_offline();
            ui.snapshot.with(|s| match &target {
                DiffTarget::Card(cid) => {
                    let card = s.cards.iter().find(|c| c.id == *cid)?.clone();
                    let project = s.projects.iter().find(|p| p.id == card.project_id);
                    let host = s.card_host(&card.id).to_owned();
                    let offline = s.is_host_offline(&host) || web_offline;
                    let has_workspace = card.checkout().is_some()
                        || card.branch.is_some()
                        || card.is_github_pr()
                        || card.pull_request.is_some();
                    let target_branch = crate::review::card_target_branch(&card, project);
                    let params = crate::review::card_compare_params(&card, &target_branch);
                    let rework_run = s
                        .workflow_runs
                        .iter()
                        .find(|r| {
                            r.active()
                                && r.card_id.as_deref() == Some(cid.as_str())
                                && matches!(r.state.as_str(), "waiting_approval" | "stale")
                        })
                        .map(|r| (r.id.clone(), r.visit));
                    let can_deliver =
                        card.active() && card.checkout().is_some() && card.delivery.is_none();
                    Some((
                        card.project_id,
                        card.revision,
                        offline,
                        has_workspace,
                        params,
                        rework_run,
                        can_deliver,
                    ))
                }
                DiffTarget::Checkout {
                    project_id, cwd, ..
                } => {
                    let project = s.projects.iter().find(|p| p.id == *project_id)?;
                    let host = s.project_host(&project.id).to_owned();
                    let offline = s.is_host_offline(&host) || web_offline;
                    let has_workspace = !cwd.trim().is_empty();
                    let params = json!({
                        "project_id": project.id,
                        "cwd": cwd,
                        "base": "HEAD",
                        "compare": "UNCOMMITTED",
                    });
                    Some((
                        project.id.clone(),
                        0,
                        offline,
                        has_workspace,
                        params,
                        None,
                        false,
                    ))
                }
            })
        }
    });

    effect(move || {
        let _r_epoch = ui.reconnect_epoch.get();
        let _r_tick = retry_tick.get();
        let Some((pid, _, offline, has_workspace, params, _, _)) = query.get() else {
            return;
        };
        if !ui.has_rpc_dispatcher() {
            loaded_data.set(Some(ui.review_state.compare_data.get()));
            return;
        }
        if !has_workspace {
            return;
        }
        let mut hydrated_from_cache = false;
        if let Some(cached) = ui.cached_read("git.compare", &params) {
            loaded_data.set(Some(cached));
            error.set(String::new());
            loading.set(false);
            hydrated_from_cache = true;
        }
        if offline {
            loading.set(false);
            return;
        }
        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);
        if !hydrated_from_cache {
            loading.set(true);
        }
        error.set(String::new());
        ui.spawn(async move {
            let res = crate::review::cached_read(ui, "git.compare", params, pid).await;
            if fetch_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            let _ = loading.try_set(false);
            match res {
                Ok(cached) => {
                    let _ = loaded_data.try_set(Some(cached.data.clone()));
                    let _ = error.try_set(String::new());
                }
                Err(e) => {
                    let _ = error.try_set(e);
                }
            }
        });
    });

    let model = computed(move || {
        let Some((_, rev, offline, has_workspace, _, rework_run, can_deliver)) = query.get() else {
            return DiffModel {
                offline: false,
                empty_workspace: true,
                loading: false,
                error: String::new(),
                total_add: 0,
                total_del: 0,
                truncated: false,
                files: Vec::new(),
                card_revision: 0,
                can_deliver: false,
                can_rework: false,
                rework_run: None,
            };
        };
        let data = loaded_data.get();
        let files = data.as_ref().map(parse_files).unwrap_or_default();
        DiffModel {
            offline,
            empty_workspace: !has_workspace,
            loading: loading.get(),
            error: error.get(),
            total_add: data
                .as_ref()
                .and_then(|v| v["total_additions"].as_u64())
                .unwrap_or(0),
            total_del: data
                .as_ref()
                .and_then(|v| v["total_deletions"].as_u64())
                .unwrap_or(0),
            truncated: data
                .as_ref()
                .and_then(|v| v["truncated"].as_bool())
                .unwrap_or(false),
            files,
            card_revision: rev,
            can_deliver,
            can_rework: rework_run.is_some(),
            rework_run,
        }
    });

    let deliver_cid = card_id.clone();
    let rework_cid = card_id.clone();
    let quote_cid = card_id.clone();
    let active_review_memo = computed({
        let cid = card_id.clone();
        move || {
            if !is_card_target {
                return None;
            }
            ui.snapshot
                .with(|s| crate::review::active_review_for_card(s, &cid))
        }
    });

    view()
        .flex_1()
        .flex_col()
        .min_h(px(0.))
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.))
                .child(
                    view()
                        .w_full()
                        .p_4()
                        .gap_3()
                        .pb(px(32.))
                        .child(dynamic(move || {
                            let m = model.get();
                            if m.empty_workspace {
                                return super::chrome::empty_state(
                                    Icon::Compare,
                                    Tone::Neutral,
                                    "No workspace changes",
                                    "",
                                    None,
                                )
                                .into_element();
                            }
                            if m.offline && m.files.is_empty() {
                                return notice("Diff unavailable while offline", Tone::Attention)
                                    .into_element();
                            }
                            if m.loading && m.files.is_empty() {
                                return loading_panel("Loading diff…", "").into_element();
                            }
                            if !m.error.is_empty() && m.files.is_empty() {
                                let tone = if m.offline || is_web_offline() {
                                    Tone::Attention
                                } else {
                                    Tone::Danger
                                };
                                let (bg, fg) = tone_colors(tone);
                                return view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .px_3p5()
                                    .py_2p5()
                                    .rounded(px(RADIUS))
                                    .bg(bg)
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        text(m.error)
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(13.5))
                                            .line_height(px(18.))
                                            .text_color(fg),
                                    )
                                    .child(
                                        press_target()
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .px_3()
                                            .rounded(px(RADIUS))
                                            .bg(SURFACE)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                text("Retry")
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(fg),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                error.set(String::new());
                                                retry_tick.update(|n| *n = n.wrapping_add(1));
                                            }),
                                    )
                                    .into_element();
                            }
                            if m.files.is_empty() {
                                return super::chrome::empty_state(
                                    Icon::Check,
                                    Tone::Success,
                                    "Working tree clean",
                                    "",
                                    None,
                                )
                                .into_element();
                            }

                            let chosen = selected_file.get();
                            let active_idx = m
                                .files
                                .iter()
                                .position(|f| f.filename == chosen)
                                .unwrap_or(0);
                            let active_file = m.files.get(active_idx).cloned();
                            let file_count = m.files.len();
                            let wrap = wrap_lines.get();
                            let cur_font_step = font_step.get().min(DIFF_FONT_SIZES.len() - 1);
                            let (font_size, line_height) = DIFF_FONT_SIZES[cur_font_step];
                            let is_picker_open = picker_open.get();

                            let wrap_btn = press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .px_2p5()
                                .rounded(px(RADIUS))
                                .bg(if wrap { SELECTED } else { SURFACE })
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.7))
                                .child(
                                    text(if wrap { "Wrap" } else { "Scroll" })
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if wrap { ACCENT } else { MUTED }),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    wrap_user_override.replace(true);
                                    wrap_lines.update(|w| *w = !*w);
                                });

                            let font_dec_btn = press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .rounded(px(RADIUS))
                                .bg(SURFACE)
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.7))
                                .disabled(cur_font_step == 0)
                                .disabled_style(|s| s.opacity(0.4))
                                .accessibility_label(Some(SharedString::from(
                                    "Decrease diff font size",
                                )))
                                .child(
                                    text("A-")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    font_step.update(|s| *s = s.saturating_sub(1));
                                });

                            let font_inc_btn = press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .rounded(px(RADIUS))
                                .bg(SURFACE)
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.7))
                                .disabled(cur_font_step + 1 >= DIFF_FONT_SIZES.len())
                                .disabled_style(|s| s.opacity(0.4))
                                .accessibility_label(Some(SharedString::from(
                                    "Increase diff font size",
                                )))
                                .child(
                                    text("A+")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    font_step.update(|s| {
                                        *s = (*s + 1).min(DIFF_FONT_SIZES.len() - 1);
                                    });
                                });

                            let mut out = view().w_full().gap_3().child(
                                view()
                                    .w_full()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                text(format!(
                                                    "{file_count} file{}",
                                                    if file_count == 1 { "" } else { "s" }
                                                ))
                                                .text_size(px(15.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(TEXT)
                                                .tabular_nums(),
                                            )
                                            .child(
                                                text(format!("+{}", m.total_add))
                                                    .text_size(px(14.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(SUCCESS)
                                                    .tabular_nums(),
                                            )
                                            .child(
                                                text(format!("−{}", m.total_del))
                                                    .text_size(px(14.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(DANGER)
                                                    .tabular_nums(),
                                            )
                                            .children(
                                                m.truncated.then(|| mobile_footnote("Partial")),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(font_dec_btn)
                                            .child(font_inc_btn)
                                            .child(wrap_btn),
                                    ),
                            );

                            let prev_file = if active_idx > 0 {
                                m.files.get(active_idx - 1).map(|f| f.filename.clone())
                            } else {
                                None
                            };
                            let next_file = m.files.get(active_idx + 1).map(|f| f.filename.clone());
                            let has_prev = prev_file.is_some();
                            let has_next = next_file.is_some();

                            out = out.child(
                                view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        press_target()
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .rounded(px(RADIUS))
                                            .bg(SURFACE)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.7))
                                            .disabled(!has_prev)
                                            .disabled_style(|s| s.opacity(0.4))
                                            .accessibility_label(Some(SharedString::from(
                                                "Previous file",
                                            )))
                                            .child(
                                                icon_tinted(Icon::Back, TEXT).w(px(16.)).h(px(16.)),
                                            )
                                            .on_press(move |_: &()| {
                                                if let Some(target) = &prev_file {
                                                    trigger_haptic(Haptic::Selection);
                                                    selected_file.set(target.clone());
                                                }
                                            }),
                                    )
                                    .child(
                                        press_target()
                                            .flex_1()
                                            .min_w(px(44.))
                                            .min_h(px(44.))
                                            .px_3()
                                            .rounded(px(RADIUS))
                                            .bg(if is_picker_open { SELECTED } else { SURFACE })
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .active(|s| s.opacity(0.75))
                                            .accessibility_label(Some(SharedString::from(
                                                "Toggle file picker",
                                            )))
                                            .child(
                                                text(
                                                    active_file
                                                        .as_ref()
                                                        .map(|f| f.filename.clone())
                                                        .unwrap_or_default(),
                                                )
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(MONO_FONT)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_picker_open {
                                                    ACCENT
                                                } else {
                                                    TEXT
                                                }),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1()
                                                    .flex_shrink_0()
                                                    .child(
                                                        text(format!(
                                                            "{}/{}",
                                                            active_idx + 1,
                                                            file_count
                                                        ))
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(if is_picker_open {
                                                            ACCENT
                                                        } else {
                                                            MUTED
                                                        })
                                                        .tabular_nums(),
                                                    )
                                                    .child(
                                                        icon_tinted(
                                                            Icon::ChevronDown,
                                                            if is_picker_open {
                                                                ACCENT
                                                            } else {
                                                                MUTED
                                                            },
                                                        )
                                                        .w(px(13.))
                                                        .h(px(13.)),
                                                    ),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                picker_open.update(|o| *o = !*o);
                                            }),
                                    )
                                    .child(
                                        press_target()
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .rounded(px(RADIUS))
                                            .bg(SURFACE)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.7))
                                            .disabled(!has_next)
                                            .disabled_style(|s| s.opacity(0.4))
                                            .accessibility_label(Some(SharedString::from(
                                                "Next file",
                                            )))
                                            .child(
                                                icon_tinted(Icon::Forward, TEXT)
                                                    .w(px(16.))
                                                    .h(px(16.)),
                                            )
                                            .on_press(move |_: &()| {
                                                if let Some(target) = &next_file {
                                                    trigger_haptic(Haptic::Selection);
                                                    selected_file.set(target.clone());
                                                }
                                            }),
                                    ),
                            );

                            if is_picker_open {
                                let picker_files: Vec<(String, u64, u64)> = m
                                    .files
                                    .iter()
                                    .map(|f| (f.filename.clone(), f.additions, f.deletions))
                                    .collect();
                                let active_name = active_file.as_ref().map(|a| a.filename.clone());
                                out = out.child(
                                    super::chrome::surface_block()
                                        .child(
                                            view()
                                                .w_full()
                                                .p_2()
                                                .border_b_1()
                                                .border_color(BORDER)
                                                .child(
                                                    mobile_field(picker_query, "Filter files…")
                                                        .return_key_type(ReturnKeyType::Search),
                                                ),
                                        )
                                        .child(dynamic(move || {
                                            let needle = picker_query.get().trim().to_lowercase();
                                            let rows: Vec<AnyElement> = picker_files
                                                .iter()
                                                .filter(|(filename, _, _)| {
                                                    needle.is_empty()
                                                        || filename.to_lowercase().contains(&needle)
                                                })
                                                .map(|(filename, additions, deletions)| {
                                                    let fname = filename.clone();
                                                    let fname_press = fname.clone();
                                                    let is_sel = active_name.as_deref()
                                                        == Some(fname.as_str());
                                                    press_target()
                                                        .w_full()
                                                        .min_w(px(44.))
                                                        .min_h(px(44.))
                                                        .px_3()
                                                        .py_2()
                                                        .bg(if is_sel { SELECTED } else { SURFACE })
                                                        .flex_row()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .cursor_pointer()
                                                        .active(|s| s.opacity(0.72))
                                                        .child(
                                                            text(fname)
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .font_family(MONO_FONT)
                                                                .text_size(px(12.5))
                                                                .font_weight(if is_sel {
                                                                    FontWeight::SEMIBOLD
                                                                } else {
                                                                    FontWeight::NORMAL
                                                                })
                                                                .text_color(if is_sel {
                                                                    ACCENT
                                                                } else {
                                                                    TEXT
                                                                }),
                                                        )
                                                        .child(
                                                            text(format!(
                                                                "+{additions} −{deletions}"
                                                            ))
                                                            .flex_shrink_0()
                                                            .text_size(px(12.))
                                                            .text_color(MUTED)
                                                            .tabular_nums(),
                                                        )
                                                        .on_press(move |_: &()| {
                                                            trigger_haptic(Haptic::Selection);
                                                            selected_file.set(fname_press.clone());
                                                            picker_open.set(false);
                                                        })
                                                        .into_element()
                                                })
                                                .collect();
                                            if rows.is_empty() {
                                                view()
                                                    .p_3()
                                                    .child(mobile_footnote("No matching files"))
                                            } else {
                                                hairline_list(rows)
                                            }
                                        })),
                                );
                            }

                            if let Some(file) = active_file {
                                let hunks = parse_unified_hunks(&file.patch);
                                let mut diff_card = super::chrome::surface_block().child(
                                    view()
                                        .w_full()
                                        .px_3p5()
                                        .py_2p5()
                                        .border_b_1()
                                        .border_color(BORDER)
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_2()
                                                .child(badge(file.status))
                                                .child(
                                                    text(format!("+{}", file.additions))
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .tabular_nums()
                                                        .text_color(SUCCESS),
                                                )
                                                .child(
                                                    text(format!("−{}", file.deletions))
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .tabular_nums()
                                                        .text_color(DANGER),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .children((!file.filename.is_empty()).then(|| {
                                                    let copy_path = file.filename.clone();
                                                    let a11y_path =
                                                        format!("Copy file path {}", file.filename);
                                                    compact_action_with_icon(
                                                        Icon::Copy,
                                                        "Path",
                                                        Variant::Quiet,
                                                        move |_| {
                                                            trigger_haptic(Haptic::Selection);
                                                            copy_text(ui, copy_path.clone());
                                                        },
                                                    )
                                                    .min_w(px(44.))
                                                    .min_h(px(44.))
                                                    .accessibility_label(Some(
                                                        SharedString::from(a11y_path),
                                                    ))
                                                }))
                                                .children((!file.patch.is_empty()).then(|| {
                                                    let patch_copy = file.patch.clone();
                                                    compact_action_with_icon(
                                                        Icon::Copy,
                                                        "Patch",
                                                        Variant::Quiet,
                                                        move |_| {
                                                            trigger_haptic(Haptic::Selection);
                                                            copy_text(ui, patch_copy.clone());
                                                        },
                                                    )
                                                    .min_w(px(44.))
                                                    .min_h(px(44.))
                                                    .accessibility_label(Some(
                                                        SharedString::from("Copy Patch"),
                                                    ))
                                                })),
                                        ),
                                );
                                if hunks.is_empty() {
                                    diff_card = diff_card.child(
                                        view().p_4().child(mobile_subhead("No patch lines")),
                                    );
                                } else {
                                    let collapsed_set = collapsed_hunks.get();
                                    let can_rework_hunk = m.can_rework;
                                    for (hunk_idx, hunk) in hunks.into_iter().enumerate() {
                                        let hunk_key = (file.filename.clone(), hunk_idx);
                                        let is_collapsed = collapsed_set.contains(&hunk_key);
                                        let line_count = hunk.lines.len();
                                        let citation =
                                            format!("{}:{}", file.filename, hunk.header.trim());
                                        let header_label = if is_collapsed {
                                            format!("{} · {line_count} lines", hunk.header)
                                        } else {
                                            hunk.header
                                        };
                                        let quote_card_id = quote_cid.clone();
                                        diff_card = diff_card.child(
                                    view()
                                        .w_full()
                                        .min_w_0()
                                        .bg(SELECTED)
                                        .flex_row()
                                        .items_center()
                                        .child(
                                            press_target()
                                                .flex_1()
                                                .min_w(px(44.))
                                                .min_h(px(44.))
                                                .px_2p5()
                                                .py_1p5()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .cursor_pointer()
                                                .active(|s| s.opacity(0.72))
                                                .accessibility_label(Some(SharedString::from(
                                                    if is_collapsed {
                                                        "Expand hunk"
                                                    } else {
                                                        "Collapse hunk"
                                                    },
                                                )))
                                                .child(
                                                    icon_tinted(
                                                        if is_collapsed {
                                                            Icon::Forward
                                                        } else {
                                                            Icon::ChevronDown
                                                        },
                                                        ACCENT,
                                                    )
                                                    .w(px(12.))
                                                    .h(px(12.))
                                                    .flex_shrink_0(),
                                                )
                                                .child(
                                                    text(header_label)
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_size(px(11.5))
                                                        .font_family(MONO_FONT)
                                                        .text_color(ACCENT),
                                                )
                                                .on_press(move |_: &()| {
                                                    trigger_haptic(Haptic::Selection);
                                                    collapsed_hunks.update(|set| {
                                                        if !set.remove(&hunk_key) {
                                                            set.insert(hunk_key.clone());
                                                        }
                                                    });
                                                }),
                                        )
                                        .children(is_card_target.then(|| {
                                            press_target()
                                                .min_h(px(44.))
                                                .min_w(px(44.))
                                                .px_2p5()
                                                .flex_shrink_0()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .active(|s| s.opacity(0.65))
                                                .accessibility_label(Some(SharedString::from(
                                                    "Add note",
                                                )))
                                                .child(
                                                    text("Note")
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(ACCENT),
                                                )
                                                .on_press({
                                                    let note_file = file.filename.clone();
                                                    let first_ln = hunk
                                                        .lines
                                                        .iter()
                                                        .find_map(|l| l.new_line.or(l.old_line))
                                                        .unwrap_or(1);
                                                    move |_: &()| {
                                                        trigger_haptic(Haptic::Selection);
                                                        note_target.set(Some((
                                                            note_file.clone(),
                                                            first_ln,
                                                            "RIGHT".into(),
                                                        )));
                                                        note_body.set(String::new());
                                                    }
                                                })
                                        }))
                                        .child(
                                            press_target()
                                                .min_h(px(44.))
                                                .min_w(px(44.))
                                                .px_2p5()
                                                .flex_shrink_0()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .active(|s| s.opacity(0.65))
                                                .accessibility_label(Some(SharedString::from(
                                                    "Quote hunk",
                                                )))
                                                .child(
                                                    text("Quote")
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(ACCENT),
                                                )
                                                .on_press(move |_: &()| {
                                                    trigger_haptic(Haptic::Selection);
                                                    copy_text(ui, citation.clone());
                                                    if is_card_target && can_rework_hunk {
                                                        super::card::set_pending_rework_quote(
                                                            quote_card_id.clone(),
                                                            format!("> {citation}\n\n"),
                                                        );
                                                        state.open_sheet(MobileSheet::Rework(
                                                            quote_card_id.clone(),
                                                        ));
                                                    }
                                                }),
                                        ),
                                );
                                        if !is_collapsed {
                                            let server_draft = if is_card_target {
                                                ui.index
                                                    .with(|idx| idx.review_draft(&draft_cid).cloned())
                                            } else {
                                                None
                                            };
                                            let active_note_target = note_target.get();
                                            let mut lines_col = if wrap {
                                                view().w_full()
                                            } else {
                                                view().min_w(Percentage(1.0))
                                            };
                                            for line in hunk.lines {
                                                let line_num = line.new_line.or(line.old_line);
                                                let side_str = if line.kind == '-' {
                                                    "LEFT"
                                                } else {
                                                    "RIGHT"
                                                };
                                                let row_el = render_diff_line(
                                                    line,
                                                    wrap,
                                                    font_size,
                                                    line_height,
                                                );
                                                lines_col = lines_col.child(row_el);
                                                if let Some(ln) = line_num {
                                                    let is_composing = active_note_target
                                                        .as_ref()
                                                        .is_some_and(|(p, l, s)| {
                                                            p == &file.filename
                                                                && *l == ln
                                                                && s == side_str
                                                        });
                                                    if let Some(ref draft) = server_draft {
                                                        for c in draft.comments.iter().filter(|c| {
                                                            c.path == file.filename
                                                                && c.end_line.unwrap_or(c.line)
                                                                    == ln
                                                                && c.side == side_str
                                                        }) {
                                                            let is_dismissed =
                                                                !c.status.is_included();
                                                            let (rail, bg) = if is_dismissed {
                                                                (BORDER_SUBTLE, INSET)
                                                            } else if c.severity
                                                                == Some(
                                                                    canban_types::ReviewSeverity::Blocker,
                                                                )
                                                            {
                                                                (DANGER, DANGER_FILL)
                                                            } else if c.severity
                                                                == Some(
                                                                    canban_types::ReviewSeverity::Nit,
                                                                )
                                                            {
                                                                (ATTENTION, INSET)
                                                            } else {
                                                                (ACCENT, INSET)
                                                            };
                                                            let header_txt = match (
                                                                c.severity,
                                                                c.author.as_deref(),
                                                            ) {
                                                                (
                                                                    Some(
                                                                        canban_types::ReviewSeverity::Blocker,
                                                                    ),
                                                                    Some(a),
                                                                ) => format!("Blocker · {a}"),
                                                                (
                                                                    Some(
                                                                        canban_types::ReviewSeverity::Nit,
                                                                    ),
                                                                    Some(a),
                                                                ) => format!("Nit · {a}"),
                                                                (_, Some(a)) => a.to_owned(),
                                                                _ => "Note".to_owned(),
                                                            };
                                                            lines_col = lines_col.child(
                                                                view()
                                                                    .w_full()
                                                                    .pl_3()
                                                                    .pr_2()
                                                                    .py_1p5()
                                                                    .border_l(px(2.))
                                                                    .border_color(rail)
                                                                    .bg(bg)
                                                                    .opacity(if is_dismissed {
                                                                        0.45
                                                                    } else {
                                                                        1.0
                                                                    })
                                                                    .gap_0p5()
                                                                    .child(
                                                                        text(header_txt)
                                                                            .text_size(px(11.))
                                                                            .font_weight(
                                                                                FontWeight::SEMIBOLD,
                                                                            )
                                                                            .text_color(rail),
                                                                    )
                                                                    .child(
                                                                        text(c.body.clone())
                                                                            .text_size(px(12.5))
                                                                            .text_color(TEXT),
                                                                    ),
                                                            );
                                                        }
                                                    }
                                                    if is_composing {
                                                        let save_cid = draft_cid.clone();
                                                        let save_file = file.filename.clone();
                                                        let save_side = side_str.to_owned();
                                                        lines_col = lines_col.child(
                                                            view()
                                                                .w_full()
                                                                .px_3()
                                                                .py_2()
                                                                .border_l(px(2.))
                                                                .border_color(ACCENT)
                                                                .bg(SURFACE)
                                                                .gap_2()
                                                                .child(mobile_field(
                                                                    note_body,
                                                                    "Add note…",
                                                                ))
                                                                .child(
                                                                    view()
                                                                        .flex_row()
                                                                        .items_center()
                                                                        .justify_end()
                                                                        .gap_2()
                                                                        .child(mobile_button(
                                                                            "Cancel",
                                                                            Variant::Quiet,
                                                                            move |_| {
                                                                                note_target
                                                                                    .set(None);
                                                                            },
                                                                        ))
                                                                        .child(mobile_button(
                                                                            "Save",
                                                                            Variant::Primary,
                                                                            move |_| {
                                                                                let text = note_body
                                                                                    .get_untracked()
                                                                                    .trim()
                                                                                    .to_owned();
                                                                                if text.is_empty() {
                                                                                    return;
                                                                                }
                                                                                let existing = ui
                                                                                    .index
                                                                                    .with_untracked(
                                                                                        |idx| {
                                                                                            idx.review_draft(
                                                                                                &save_cid,
                                                                                            )
                                                                                            .cloned()
                                                                                        },
                                                                                    );
                                                                                let mut comments =
                                                                                    existing
                                                                                        .as_ref()
                                                                                        .map(|d| {
                                                                                            d.comments
                                                                                                .clone()
                                                                                        })
                                                                                        .unwrap_or_default();
                                                                                comments.push(
                                                                                    canban_types::ReviewDraftComment {
                                                                                        id: canban_types::id(),
                                                                                        path: save_file.clone(),
                                                                                        line: ln,
                                                                                        side: save_side.clone(),
                                                                                        body: text,
                                                                                        ..Default::default()
                                                                                    },
                                                                                );
                                                                                let mut payload =
                                                                                    json!({
                                                                                        "card_id": save_cid,
                                                                                        "summary": existing.as_ref().map(|d| d.summary.as_str()).unwrap_or(""),
                                                                                        "verdict": existing.as_ref().map(|d| d.verdict.as_str()).unwrap_or("comment"),
                                                                                        "comments": comments,
                                                                                    });
                                                                                if let Some(rev) =
                                                                                    existing
                                                                                        .as_ref()
                                                                                        .map(|d| {
                                                                                            d.revision
                                                                                        })
                                                                                {
                                                                                    payload["expected_revision"] =
                                                                                        json!(rev);
                                                                                }
                                                                                dispatch(
                                                                                    ui,
                                                                                    "review.draft.set",
                                                                                    payload,
                                                                                );
                                                                                note_target
                                                                                    .set(None);
                                                                                note_body.set(
                                                                                    String::new(),
                                                                                );
                                                                            },
                                                                        )),
                                                                ),
                                                        );
                                                    }
                                                }
                                            }
                                            if wrap {
                                                diff_card = diff_card.child(lines_col);
                                            } else {
                                                diff_card = diff_card.child(
                                                    scroll().horizontal().w_full().child(lines_col),
                                                );
                                            }
                                        }
                                    }
                                }
                                out = out.child(diff_card);
                            }

                            out.into_element()
                        })),
                ),
        )
        .child(dynamic(move || {
            if !is_card_target {
                return view().hidden();
            }
            let m = model.get();
            let active_rev = active_review_memo.get();
            let show_reviewer = !m.empty_workspace;
            if !m.can_deliver && !m.can_rework && !show_reviewer {
                return view().hidden();
            }
            let deliver_card_id = deliver_cid.clone();
            let review_card_id = deliver_cid.clone();
            let rework_card_id = rework_cid.clone();
            let run_opt_rework = m.rework_run.clone();
            let run_opt_deliver = m.rework_run;
            let rev = m.card_revision;
            let is_offline = m.offline;
            view()
                .w_full()
                .flex_shrink_0()
                .px_4()
                .pt_2p5()
                .pb(move || {
                    if is_mobile_os() {
                        px(safe_area().bottom.0.max(12.))
                    } else if effective_keyboard_height() > 0.0 {
                        px(12.)
                    } else {
                        px(safe_area().bottom.0.max(12.))
                    }
                })
                .border_t_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .flex_row()
                .items_center()
                .gap_2()
                .children(show_reviewer.then(|| {
                    if let Some(ar) = active_rev {
                        let started = ar.started_at;
                        let rid = ar.run_id.clone();
                        let cid_c = review_card_id.clone();
                        mobile_button_inline(
                            move || {
                                let elapsed = crate::components::activity::compact_duration(
                                    ui.runtime_clock.get().saturating_sub(started),
                                );
                                format!("● {elapsed} ×")
                            },
                            Variant::Secondary,
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                crate::review::cancel_ask_reviewer(ui, &cid_c, Some(rid.clone()));
                            },
                        )
                        .min_w(px(88.))
                        .flex_shrink_0()
                    } else {
                        let cid_r = review_card_id.clone();
                        mobile_button_inline(
                            move || {
                                if ui.is_method_pending("review.ask") {
                                    "Starting…"
                                } else {
                                    "Reviewer"
                                }
                            },
                            Variant::Secondary,
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                crate::review::ask_reviewer(ui, &cid_r, None, None);
                            },
                        )
                        .min_w(px(88.))
                        .flex_shrink_0()
                        .disabled(move || is_offline || ui.is_method_pending("review.ask"))
                    }
                }))
                .children(m.can_rework.then(|| {
                    mobile_button_inline("Return for Rework", Variant::Secondary, move |_| {
                        if run_opt_rework.is_some() {
                            state.open_sheet(MobileSheet::Rework(rework_card_id.clone()));
                        }
                    })
                    .min_w(px(0.))
                    .flex_1()
                }))
                .children(m.can_deliver.then(|| {
                    mobile_button_inline("Deliver…", Variant::Primary, move |_| {
                        if !crate::backend::is_connected() {
                            ui.notify("Gallery preview · Deliver Card");
                            return;
                        }
                        if run_opt_deliver.is_some() {
                            dispatch(
                                ui,
                                "workflow.deliver",
                                json!({"card_id": deliver_card_id, "revision": rev}),
                            );
                        } else if let Some(card) = ui.snapshot.with_untracked(|s| {
                            s.cards.iter().find(|c| c.id == deliver_card_id).cloned()
                        }) {
                            crate::card::quick_merge_start(ui, card);
                        }
                    })
                    .min_w(px(0.))
                    .flex_1()
                }))
        }))
}
