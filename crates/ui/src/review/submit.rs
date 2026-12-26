use super::model::format_pending_markdown;
use crate::presenter::*;
use canban_types::GitHubReference;
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::element::desktop::{MenuItem, popup_menu};
use nsh_core::prelude::*;
use serde_json::{Value, json};

fn summary_editor(value: Signal<String>, compact: bool) -> View {
    let focused = signal(false);
    let container = if compact {
        view()
            .h(px(64.))
            .min_w(px(0.))
            .border_b_1()
            .border_color(move || if focused.get() { ACCENT } else { BORDER })
            .bg(BACKGROUND)
            .overflow_hidden()
    } else {
        view()
            .h(px(76.))
            .min_w(px(0.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(move || if focused.get() { ACCENT } else { BORDER })
            .bg(BACKGROUND)
            .overflow_hidden()
    };
    container.child(
        nsh_base::editor()
            .value(move || Some(value.get().into()))
            .on_change(move |v: &SharedString| value.set(v.to_string()))
            .on_focus(move |_: &()| {
                let _ = focused.try_set(true);
            })
            .on_blur(move |_: &()| {
                let _ = focused.try_set(false);
            })
            .accessibility_label("Overall review summary")
            .placeholder("Review summary (optional)")
            .line_numbers(false)
            .folding(false)
            .soft_wrap(true)
            .active_line(false)
            .indent_guides(false)
            .auto_close(false)
            .auto_indent(false)
            .font_size(px(12.5))
            .line_height(px(18.))
            .text_color(TEXT)
            .px_2()
            .py_1()
            .size_full(),
    )
}

fn default_profile_id(ui: Ui) -> String {
    crate::sessions::default_profile(ui)
}

/// Encoded value stored in `submit_profile`: `""` (default), `"bot:<slug>"`, or `"runtime:<id>"`.
fn parse_submit_target(raw: &str, bots: &[canban_types::Bot]) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if let Some(b) = trimmed
        .strip_prefix("bot:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return (Some(b.to_owned()), None);
    }
    if let Some(rt) = trimmed
        .strip_prefix("runtime:")
        .map(str::trim)
        .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
    {
        return (None, Some(rt.to_owned()));
    }
    if canban_types::is_legacy_role_id(trimmed) {
        return (None, None);
    }
    if let Some(bot) = bots.iter().find(|b| b.id == trimmed || b.slug == trimmed) {
        return (Some(bot.slug.clone()), None);
    }
    (None, Some(trimmed.to_owned()))
}

pub fn context_label_untracked(ui: Ui) -> String {
    let st = ui.review_state;
    let mode = st.mode.get_untracked();
    if mode == "github_pr"
        && let Some(pr) = st.pr_target.get_untracked()
    {
        return format!(
            "PR {}#{}",
            pr["repository"].as_str().unwrap_or(""),
            pr["number"].as_u64().unwrap_or(0)
        );
    }
    if let Some(card) = ui.current_card()
        && mode != "git"
    {
        let base = st.base_ref.get_untracked();
        let cmp = card
            .branch
            .clone()
            .unwrap_or_else(|| st.compare_ref.get_untracked());
        return format!("Card #{}: {} ({base} ← {cmp})", card.number, card.title);
    }
    let base = st.base_ref.get_untracked();
    let cmp = st.compare_ref.get_untracked();
    let cmp_display = match cmp.as_str() {
        "WORKDIR" => "Working tree",
        "STAGED" => "Staged changes",
        other => other,
    };
    format!("{base} ← {cmp_display}")
}

pub fn open_submit_panel(ui: Ui) {
    let st = ui.review_state;
    let cur = st.submit_profile.get_untracked();
    if !cur.is_empty() && canban_types::is_legacy_role_id(cur.trim()) {
        st.submit_profile.set(String::new());
    }
    let has_card = ui.current_card().is_some()
        && (st.compact.get_untracked() || st.mode.get_untracked() != "git");
    let is_pr = st.mode.get_untracked() == "github_pr" || st.pr_target.get_untracked().is_some();
    let has_agent_drafts = st
        .pending_comments
        .with_untracked(|list| list.iter().any(|c| c.is_included() && c.author.is_some()))
        || st.draft_anchor_sha.with_untracked(Option::is_some);
    let cur_action = st.submit_action.get_untracked();
    if is_pr && has_agent_drafts && st.mode.get_untracked() == "github_pr" {
        st.submit_action.set("github_review".into());
    } else if has_card {
        if !matches!(
            cur_action.as_str(),
            "card_agent" | "card_comment" | "github_review" | "terminal"
        ) {
            st.submit_action
                .set(if st.mode.get_untracked() == "github_pr" && is_pr {
                    "github_review".into()
                } else {
                    "card_agent".into()
                });
        }
    } else if is_pr {
        if !matches!(
            cur_action.as_str(),
            "terminal" | "new_card" | "github_review"
        ) {
            st.submit_action.set("terminal".into());
        }
    } else if !matches!(cur_action.as_str(), "terminal" | "new_card") {
        st.submit_action.set("terminal".into());
    }
    st.submit_open.set(true);
}

pub fn render_bottom_bar(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    dynamic(move || {
        if st.compact.get() {
            // In Right Workbench compact mode, the unified Bottom Annotation Bar is owned
            // at the Workbench level across both Diff and Files tabs.
            return view().into_element();
        }
        render_full_bottom_bar(ui).into_element()
    })
}

fn render_full_bottom_bar(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    view()
        .flex_shrink_0()
        .border_t_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .child(when(
            move || st.submit_open.get(),
            move || render_submit_drawer(ui),
        ))
        .child(
            view()
                .px_3()
                .py_2()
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
                        .child(dynamic(move || {
                            let (total, agent_count) = st.pending_comments.with(|list| {
                                (
                                    list.iter().filter(|c| c.is_included()).count(),
                                    list.iter()
                                        .filter(|c| {
                                            c.is_included()
                                                && c.author.is_some()
                                                && !c.edited_by_user
                                        })
                                        .count(),
                                )
                            });
                            if total == 0 {
                                view().into_element()
                            } else {
                                let label_txt = if agent_count > 0 {
                                    let user_count = total - agent_count;
                                    if user_count > 0 {
                                        format!("{total} draft comments ({agent_count} by Agent, {user_count} by you)")
                                    } else {
                                        format!("{total} Agent draft comment{}", if total == 1 { "" } else { "s" })
                                    }
                                } else {
                                    format!(
                                        "{total} pending inline comment{}",
                                        if total == 1 { "" } else { "s" }
                                    )
                                };
                                let mut row = view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(status(label_txt, if agent_count > 0 { Tone::Highlight } else { Tone::Info }));
                                if agent_count > 0 && agent_count < total {
                                    row = row.child(compact_action(
                                        "Discard Agent drafts",
                                        Variant::Quiet,
                                        move |_| {
                                            super::ensure_active_draft_scope(ui);
                                            st.pending_comments.update(|list| {
                                                list.retain(|c| c.author.is_none() || c.edited_by_user);
                                            });
                                            super::sync_pending_draft_to_server(ui);
                                        },
                                    ));
                                }
                                row.child(compact_action("Clear", Variant::Quiet, move |_| {
                                    super::ensure_active_draft_scope(ui);
                                    st.pending_comments.set(Vec::new());
                                    super::sync_pending_draft_to_server(ui);
                                }))
                                .into_element()
                            }
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(compact_action("Copy Markdown", Variant::Quiet, move |_| {
                            let md = format_pending_markdown(
                                &context_label_untracked(ui),
                                &st.submit_summary.get_untracked(),
                                &st.pending_comments.get_untracked(),
                            );
                            copy_text(ui, md);
                        }))
                        .child(compact_action(
                            move || {
                                let n = st.pending_comments.with(|list| {
                                    list.iter().filter(|c| c.is_included()).count()
                                });
                                let is_pr = st.mode.get() == "github_pr" || st.pr_target.with(Option::is_some);
                                if st.submit_open.get() {
                                    "Hide Review Panel ▾".into()
                                } else if n > 0 && is_pr {
                                    format!("Review & Publish ({n}) ▴")
                                } else if n > 0 {
                                    format!("Finish Review ({n}) ▴")
                                } else {
                                    "Review & Send to @Agent…".into()
                                }
                            },
                            Variant::Primary,
                            move |_| {
                                if st.submit_open.get_untracked() {
                                    st.submit_open.set(false);
                                } else {
                                    open_submit_panel(ui);
                                }
                            },
                        )),
                ),
        )
}

pub(crate) fn render_submit_drawer(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    let has_card = ui.current_card().is_some()
        && (st.compact.get_untracked() || st.mode.get_untracked() != "git");
    let pr_info = st.pr_target.get_untracked().or_else(|| {
        ui.current_card().and_then(|c| {
            if c.is_github_pr() {
                c.github_issue().map(|s| {
                    json!({
                        "repository": s.repository,
                        "number": s.number,
                        "url": s.url,
                    })
                })
            } else {
                c.pull_request.as_ref().map(|pr| {
                    json!({
                        "repository": pr.repository,
                        "number": pr.number,
                        "url": pr.url,
                    })
                })
            }
        })
    });
    let has_pr = pr_info.is_some();

    let is_compact = st.compact.get_untracked();
    let mut choices: Vec<(&'static str, &'static str)> = Vec::new();
    if has_card {
        choices.push((
            "card_agent",
            if is_compact {
                "Card @Agent"
            } else {
                "Send to Card @Agent"
            },
        ));
        choices.push((
            "card_comment",
            if is_compact {
                "Card Timeline"
            } else {
                "Save to Card Timeline"
            },
        ));
    } else {
        choices.push((
            "terminal",
            if is_compact {
                "@Agent Terminal"
            } else {
                "Run @Agent in Terminal"
            },
        ));
        choices.push((
            "new_card",
            if is_compact {
                "New Card"
            } else {
                "Create Card & assign @Agent"
            },
        ));
    }
    if has_pr {
        choices.push((
            "github_review",
            if is_compact {
                "GitHub PR"
            } else {
                "Sync Review to GitHub PR"
            },
        ));
    }
    if has_card {
        choices.push((
            "terminal",
            if is_compact {
                "@Agent Terminal"
            } else {
                "Run @Agent in Terminal"
            },
        ));
    }

    view()
        .w_full()
        .min_w(px(0.))
        .p(px(if is_compact { 8. } else { 12. }))
        .gap_2()
        .border_b_1()
        .border_color(BORDER)
        .bg(INSET)
        .child(
            view()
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
                        .child(label("Dispatch Review").font_weight(FontWeight::SEMIBOLD))
                        .child(muted(move || context_label_untracked(ui))),
                )
                .child(chrome_button(
                    Icon::Close,
                    "Close dispatch panel",
                    move |_| {
                        st.submit_open.set(false);
                    },
                )),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .children(
                    choices
                        .into_iter()
                        .map(|(id, text)| {
                            let target_id = id.to_owned();
                            let check_id = id.to_owned();
                            canban_ui_kit::press_target()
                                .h(px(28.))
                                .px_2p5()
                                .justify_center()
                                .items_center()
                                .rounded(px(RADIUS))
                                .border_1()
                                .border_color(move || {
                                    if st.submit_action.get() == check_id {
                                        ACCENT
                                    } else {
                                        BORDER
                                    }
                                })
                                .bg(move || {
                                    if st.submit_action.get() == target_id {
                                        SELECTED
                                    } else {
                                        SURFACE
                                    }
                                })
                                .hover(|s| s.bg(CARD_HOVER))
                                .child(
                                    label(text)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .on_press({
                                    let set_id = id.to_owned();
                                    move |_: &()| st.submit_action.set(set_id.clone())
                                })
                                .into_element()
                        })
                        .collect::<Vec<_>>(),
                ),
        )
        .child(summary_editor(st.submit_summary, is_compact))
        .child(dynamic(move || {
            let act = st.submit_action.get();
            match act.as_str() {
                "github_review" => view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(muted("Verdict"))
                            .child(crate::github::choice(
                                ui,
                                st.submit_gh_event,
                                vec![
                                    ("COMMENT", "Comment"),
                                    ("APPROVE", "Approve"),
                                    ("REQUEST_CHANGES", "Request changes"),
                                ],
                            )),
                    )
                    .child(submit_primary_button(ui, pr_info.clone()))
                    .into_element(),
                "card_comment" => view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(submit_primary_button(ui, pr_info.clone()))
                    .into_element(),
                "new_card" => view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(profile_picker(ui, st.submit_profile))
                            .child(
                                field(st.submit_new_card_title, "Card title (optional)")
                                    .flex_1()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(submit_primary_button(ui, pr_info.clone()))
                    .into_element(),
                "terminal" => {
                    let cmp_ref = st.compare_ref.get();
                    let can_isolate = !matches!(cmp_ref.as_str(), "" | "WORKDIR" | "STAGED");
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(profile_picker(ui, st.submit_profile))
                                .children(can_isolate.then(|| {
                                    canban_ui_kit::press_target()
                                        .h(px(26.))
                                        .px_2()
                                        .rounded(px(RADIUS_SM))
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .bg(SURFACE)
                                        .border_1()
                                        .border_color(BORDER)
                                        .on_press(move |_: &()| {
                                            st.submit_create_worktree.update(|v| *v = !*v)
                                        })
                                        .child(
                                            label(move || {
                                                if st.submit_create_worktree.get() {
                                                    "☑ Isolated worktree"
                                                } else {
                                                    "☐ Isolated worktree"
                                                }
                                            })
                                            .text_size(px(12.)),
                                        )
                                })),
                        )
                        .child(submit_primary_button(ui, pr_info.clone()))
                        .into_element()
                }
                _ => {
                    // "card_agent"
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(profile_picker(ui, st.submit_profile))
                                .child(
                                    canban_ui_kit::press_target()
                                        .h(px(26.))
                                        .px_2()
                                        .rounded(px(RADIUS_SM))
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .bg(SURFACE)
                                        .border_1()
                                        .border_color(BORDER)
                                        .on_press(move |_: &()| {
                                            st.submit_move_develop.update(|v| *v = !*v)
                                        })
                                        .child(
                                            label(move || {
                                                if st.submit_move_develop.get() {
                                                    "☑ Move to Develop"
                                                } else {
                                                    "☐ Keep stage"
                                                }
                                            })
                                            .text_size(px(12.)),
                                        ),
                                ),
                        )
                        .child(submit_primary_button(ui, pr_info.clone()))
                        .into_element()
                }
            }
        }))
}

fn host_profiles_for_review(ui: Ui) -> Vec<canban_types::RuntimeConfig> {
    let hid = untracked(|| ui.active_project_host());
    let list: Vec<canban_types::RuntimeConfig> = crate::backend::config_for_host(&hid)
        .runtimes
        .into_iter()
        .filter(|p| p.enabled && !p.is_identity())
        .collect();
    if list.is_empty() {
        ui.runtimes
            .get_untracked()
            .into_iter()
            .filter(|p| p.enabled && !p.is_identity())
            .collect()
    } else {
        list
    }
}

fn enabled_bots_for_review(ui: Ui) -> Vec<canban_types::Bot> {
    let proj_id = untracked(|| ui.current_project().map(|p| p.id));
    ui.bots
        .get_untracked()
        .into_iter()
        .filter(|b| {
            b.enabled
                && (b.scope != canban_types::BotScope::Project
                    || proj_id.is_none()
                    || b.scope_id.as_deref() == proj_id.as_deref())
        })
        .collect()
}

fn profile_picker(ui: Ui, selected: Signal<String>) -> impl IntoElement {
    let trigger = computed(move || {
        let profiles = host_profiles_for_review(ui);
        let bots = ui.bots.get();
        let current = selected.get();
        let (bot_opt, rt_opt) = parse_submit_target(&current, &bots);
        if let Some(b_ref) = bot_opt {
            if let Some(bot) = bots.iter().find(|b| b.id == b_ref || b.slug == b_ref) {
                let mark = crate::runtimes::agent_icon(&bot.acp_agent);
                return (mark, format!("{} (@{})", bot.name, bot.slug));
            }
            return (Icon::Agent, format!("@{b_ref}"));
        }
        if let Some(rt_id) = rt_opt {
            let proj_for_icon = ui.current_project();
            let mark = profiles
                .iter()
                .find(|p| p.id == rt_id)
                .map(|p| crate::runtimes::effective_provider(p, proj_for_icon.as_ref()).0)
                .unwrap_or_else(|| crate::runtimes::agent_icon(&rt_id));
            let title = profiles
                .iter()
                .find(|p| p.id == rt_id)
                .and_then(|p| p.name.clone().filter(|n| !n.trim().is_empty()))
                .unwrap_or_else(|| crate::sessions::runtime_display_label(&rt_id));
            return (mark, title);
        }
        let default_id = default_profile_id(ui);
        if default_id.is_empty() {
            (Icon::Agent, "Default".to_owned())
        } else {
            let mark = crate::runtimes::agent_icon(&default_id);
            (
                mark,
                format!(
                    "Default ({})",
                    crate::sessions::runtime_display_label(&default_id)
                ),
            )
        }
    });
    dynamic(move || {
        let (mark, display) = trigger.get();
        action_with_icon(
            mark,
            format!("{display} ▾"),
            Variant::Secondary,
            move |_| {
                let bots = enabled_bots_for_review(ui);
                let list = host_profiles_for_review(ui);
                let proj = untracked(|| ui.current_project());
                let def_id = default_profile_id(ui);
                ui.spawn(async move {
                    let default_lbl = if def_id.is_empty() {
                        "Default".to_owned()
                    } else {
                        format!(
                            "Default ({})",
                            crate::sessions::runtime_display_label(&def_id)
                        )
                    };
                    let mut items: Vec<MenuItem> =
                        vec![MenuItem::new(default_lbl).on_select(move || {
                            selected.try_set(String::new());
                        })];
                    for bot in bots {
                        let slug = bot.slug.clone();
                        items.push(
                            MenuItem::new(format!("{} (@{})", bot.name, bot.slug)).on_select(
                                move || {
                                    selected.try_set(format!("bot:{slug}"));
                                },
                            ),
                        );
                    }
                    for p in list {
                        let pid = p.id.clone();
                        let title = p
                            .name
                            .clone()
                            .filter(|n| !n.trim().is_empty())
                            .unwrap_or_else(|| crate::sessions::runtime_display_label(&p.id));
                        let (prov, overridden) =
                            crate::runtimes::effective_provider_name(&p, proj.as_ref());
                        let label_text = if overridden {
                            format!("{title} ({prov} · Project override)")
                        } else if prov.eq_ignore_ascii_case(&title) {
                            title
                        } else {
                            format!("{title} ({prov})")
                        };
                        items.push(MenuItem::new(label_text).on_select(move || {
                            selected.try_set(format!("runtime:{pid}"));
                        }));
                    }
                    popup_menu(items).await;
                });
            },
        )
    })
}

pub fn build_send_agent_inline_comments(
    pending: &[super::model::PendingInlineComment],
) -> Vec<serde_json::Value> {
    pending
        .iter()
        .filter(|c| c.is_included())
        .map(|c| {
            json!({
                "path": c.path,
                "line": c.line.max(1),
                "side": c.side,
                "snippet": c.snippet,
                "body": if c.section.is_empty() { c.body.clone() } else { format!("[{}]\n{}", c.section, c.body) },
            })
        })
        .collect()
}

pub fn build_github_review_comments(
    pending: &[super::model::PendingInlineComment],
) -> Vec<serde_json::Value> {
    pending
        .iter()
        .filter(|c| c.is_included())
        .map(|c| {
            json!({
                "path": c.path,
                "line": c.line.max(1),
                "side": c.side,
                "body": if c.section.is_empty() { c.body.clone() } else { format!("[{}]\n{}", c.section, c.body) },
            })
        })
        .collect()
}

fn submit_primary_button(ui: Ui, pr_info: Option<Value>) -> impl IntoElement {
    let st = ui.review_state;
    let btn_label = move || {
        let act = st.submit_action.get();
        let pending = ui.is_method_pending("review.send_agent")
            || ui.is_method_pending("github.remote.review");
        if pending {
            match act.as_str() {
                "github_review" => "Submitting…",
                "card_comment" => "Posting…",
                "new_card" => "Creating Card…",
                "terminal" => "Launching @Agent…",
                _ => "Sending…",
            }
        } else {
            match act.as_str() {
                "github_review" => "Submit to GitHub PR",
                "card_comment" => "Post to Card Timeline",
                "new_card" => "Create Card & Dispatch",
                "terminal" => "Launch @Agent Terminal",
                _ => "Send to Card @Agent",
            }
        }
    };

    action(btn_label, Variant::Primary, move |_| {
        let submitted_scope = st
            .active_draft_scope
            .get_untracked()
            .unwrap_or_else(|| super::current_draft_scope(ui));
        let action_kind = st.submit_action.get_untracked();
        let summary = st.submit_summary.get_untracked();
        let pending = st.pending_comments.get_untracked();
        let inline_json = build_send_agent_inline_comments(&pending);

        if !ui.has_rpc_dispatcher() {
            // Gallery mode: simulate clean completion with toast feedback.
            super::clear_draft_for_scope(ui, &submitted_scope);
            ui.notify(format!("Gallery preview · dispatched ({action_kind})"));
            return;
        }

        if action_kind == "github_review" {
            let Some(ref pr) = pr_info else {
                ui.operation_error
                    .set("No GitHub PR associated with this diff".into());
                return;
            };
            let repo = pr["repository"].as_str().unwrap_or("").to_owned();
            let num = pr["number"].as_u64().unwrap_or(0);
            let url = pr["url"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("https://github.com/{repo}/pull/{num}"));
            let head = st.compare_data.get_untracked()["compare_sha"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let gh_comments = build_github_review_comments(&pending);
            let r = GitHubReference {
                repository: repo,
                kind: "pr".into(),
                number: Some(num),
                sha: None,
                url,
            };
            let cid = ui.card.get_untracked();
            let mut gh_payload = json!({
                "reference": r,
                "head": head,
                "body": summary,
                "comments": gh_comments,
                "event": st.submit_gh_event.get_untracked(),
            });
            if !cid.is_empty() {
                gh_payload["card_id"] = json!(cid);
            }
            let clear_scope = submitted_scope.clone();
            dispatch_then(ui, "github.remote.review", gh_payload, move |_| {
                super::clear_draft_for_scope(ui, &clear_scope);
                ui.notify("Review published to GitHub PR");
            });
            return;
        }

        let (bot_opt, runtime_opt) = ui
            .bots
            .with_untracked(|bots| parse_submit_target(&st.submit_profile.get_untracked(), bots));
        let project_id = ui
            .current_card()
            .map(|c| c.project_id)
            .or_else(|| ui.current_project().map(|p| p.id))
            .unwrap_or_else(|| ui.project.get_untracked());
        let ctx_label = context_label_untracked(ui);

        let mut payload = match action_kind.as_str() {
            "card_comment" => json!({
                "mode": "card",
                "card_id": ui.card.get_untracked(),
                "summary": summary,
                "comments": inline_json,
                "context_label": ctx_label,
                "move_to_develop": false,
            }),
            "card_agent" => json!({
                "mode": "card",
                "card_id": ui.card.get_untracked(),
                "ask_agent": true,
                "summary": summary,
                "comments": inline_json,
                "context_label": ctx_label,
                "move_to_develop": st.submit_move_develop.get_untracked(),
            }),
            "new_card" => json!({
                "mode": "new_card",
                "project_id": project_id,
                "ask_agent": true,
                "title": st.submit_new_card_title.get_untracked(),
                "summary": summary,
                "comments": inline_json,
                "context_label": ctx_label,
            }),
            _ => {
                let effective_cwd = st
                    .compare_data
                    .get_untracked()
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        let c = st.checkout_cwd.get_untracked();
                        (!c.is_empty()).then_some(c)
                    })
                    .or_else(|| {
                        ui.current_project()
                            .map(|p| p.directory)
                            .filter(|d| !d.is_empty())
                    });
                json!({
                    "mode": "terminal",
                    "project_id": project_id,
                    "compare_ref": st.compare_ref.get_untracked(),
                    "create_worktree": st.submit_create_worktree.get_untracked(),
                    "cwd": effective_cwd,
                    "summary": summary,
                    "comments": inline_json,
                    "context_label": ctx_label,
                })
            }
        };
        if action_kind != "card_comment" {
            if let Some(bot_id) = bot_opt {
                payload["bot_id"] = json!(bot_id);
            } else if let Some(runtime_id) = runtime_opt {
                payload["runtime_id"] = json!(runtime_id);
            }
        }

        let clear_scope = submitted_scope;
        dispatch_then(ui, "review.send_agent", payload, move |res| {
            super::clear_draft_for_scope(ui, &clear_scope);
            match res["mode"].as_str().unwrap_or("") {
                "terminal" => {
                    if let Some(tid) = res["terminal_id"].as_str() {
                        crate::terminals::open_shell_in_workbench(ui, tid.to_owned());
                    }
                }
                "new_card" => {
                    if let Some(cid) = res["card_id"].as_str() {
                        if st.compact.get_untracked() {
                            let pane = ui.focused_pane();
                            batch(|| {
                                pane.card.set(cid.to_owned());
                                pane.page.set("card".into());
                            });
                        } else {
                            ui.card.set(cid.to_owned());
                            ui.page.set("card".into());
                        }
                    }
                }
                _ => {
                    ui.notify("Review sent to Card");
                }
            }
        });
    })
    .disabled(move || {
        let has_included = st
            .pending_comments
            .with(|c| c.iter().any(|item| item.is_included()));
        let stale_draft = st.submit_action.get() == "github_review"
            && !st.draft_drift_dismissed.get()
            && has_included
            && st.draft_anchor_sha.get().is_some_and(|anchor| {
                let live = st
                    .compare_data
                    .with(|d| d["compare_sha"].as_str().unwrap_or("").to_owned());
                !anchor.is_empty() && !live.is_empty() && anchor != live
            });
        stale_draft
            || ui.is_method_pending("review.send_agent")
            || ui.is_method_pending("github.remote.review")
            || (st.submit_action.get() != "github_review"
                && st.submit_summary.with(|s| s.trim().is_empty())
                && !has_included)
            || (st.submit_action.get() == "github_review"
                && st.submit_gh_event.get() == "COMMENT"
                && st.submit_summary.with(|s| s.trim().is_empty())
                && !has_included)
            || (st.submit_action.get() == "github_review"
                && st.submit_gh_event.get() == "REQUEST_CHANGES"
                && st.submit_summary.with(|s| s.trim().is_empty()))
    })
}
