//! Mobile `Board` tab: pinned stage pills, horizontally swipeable stage pager (`Carousel`),
//! Linear-style hairline flat Card rows with long-press native context menu, Assignee-enabled
//! Card creation sheet, and searchable Project picker.
use super::{
    CardSegment, MobileRoute, MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, MOBILE_CAPTION, MOBILE_FOOTNOTE, debounced_search_signal, empty_state,
        hairline_divider_inset, hairline_list_inset, is_mobile_os, mobile_button, mobile_field,
        mobile_footnote, mobile_inline_button, mobile_sheet, mobile_subhead, mobile_title,
        section_header, tab_scroll_bottom_pad, trigger_haptic,
    },
    mobile_hosts,
};
use crate::{components::card_tile::CardTileModel, presenter::*};
use canban_types::{Card, HostSummary, Project};
use canban_ui_kit::{pull_refresh_scroll, tokens::*, *};
use nsh_base::{MenuButtonItem, carousel, carousel_content, carousel_item, context_menu};
use nsh_core::{Haptic, HapticImpact, prelude::*};
use serde_json::json;
use std::{collections::BTreeMap, rc::Rc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BoardFilter {
    #[default]
    All,
    Mine,
    NeedsAttention,
    HasPr,
}

impl BoardFilter {
    const ALL: [Self; 4] = [Self::All, Self::Mine, Self::NeedsAttention, Self::HasPr];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Mine => "Mine",
            Self::NeedsAttention => "Needs Attention",
            Self::HasPr => "Has PR",
        }
    }
}

fn card_matches_filter(
    card: &Card,
    snapshot: &canban_types::Snapshot,
    login: Option<&str>,
    filter: BoardFilter,
) -> bool {
    match filter {
        BoardFilter::All => true,
        BoardFilter::Mine => {
            let cached = card.github_issue().and_then(|src| {
                snapshot.github_issues.iter().find(|i| {
                    i.project_id == card.project_id
                        && i.source.repository_id == src.repository_id
                        && i.source.issue_id == src.issue_id
                })
            });
            let mut f = canban_types::BoardFilter::default();
            f.set_author("mine", "");
            f.matches_card(card, cached, login)
        }
        BoardFilter::NeedsAttention => {
            card.human_gate.is_some()
                || card
                    .attention
                    .as_deref()
                    .is_some_and(|a| !a.trim().is_empty())
                || snapshot.terminals.iter().any(|t| {
                    t.agent.as_ref().is_some_and(|a| {
                        a.card_id == card.id && !a.finished() && a.state == "blocked"
                    })
                })
        }
        BoardFilter::HasPr => card.pull_request.is_some() || card.is_github_pr(),
    }
}

#[derive(Clone, PartialEq)]
struct BoardHeaderModel {
    project_id: String,
    project_name: String,
    host_id: String,
    stages: Vec<(String, String, usize)>, // (id, name, count)
}

#[derive(Clone, PartialEq)]
struct StageStructure {
    project_id: String,
    stages: Vec<(String, String)>, // (id, name)
}

fn is_global_project(project_id: &str) -> bool {
    let bare = canban_types::unqualified_entity_id(project_id.trim());
    canban_types::is_global_project_id(bare) || bare == "__global__"
}

fn default_general_stages() -> Vec<(String, String)> {
    vec![
        ("backlog".to_owned(), "Backlog".to_owned()),
        ("develop".to_owned(), "Develop".to_owned()),
        ("review".to_owned(), "Review".to_owned()),
        ("done".to_owned(), "Done".to_owned()),
    ]
}

fn display_project_name(project: &Project) -> String {
    if is_global_project(&project.id) {
        "General".to_owned()
    } else if project.name.trim().is_empty() {
        project.id.clone()
    } else {
        project.name.clone()
    }
}

fn build_board_header(ui: Ui) -> BoardHeaderModel {
    let pid = ui.project.get();
    ui.snapshot.with(|s| {
        if is_global_project(&pid) && !s.projects.iter().any(|p| p.id == pid) {
            let stages = default_general_stages()
                .into_iter()
                .map(|(id, name)| {
                    let count = s
                        .cards
                        .iter()
                        .filter(|c| is_global_project(&c.project_id) && c.active() && c.stage == id)
                        .count();
                    (id, name, count)
                })
                .collect();
            return BoardHeaderModel {
                project_id: pid,
                project_name: "General".into(),
                host_id: String::new(),
                stages,
            };
        }
        let proj = s
            .projects
            .iter()
            .find(|p| p.id == pid)
            .or_else(|| s.projects.first());
        let Some(project) = proj else {
            return BoardHeaderModel {
                project_id: String::new(),
                project_name: "Board".into(),
                host_id: String::new(),
                stages: Vec::new(),
            };
        };
        let host_id = s.project_host(&project.id).to_owned();
        let stages = project
            .workflow
            .stages
            .iter()
            .map(|st| {
                let count = s
                    .cards
                    .iter()
                    .filter(|c| c.project_id == project.id && c.active() && c.stage == st.id)
                    .count();
                (st.id.clone(), st.name.clone(), count)
            })
            .collect();
        BoardHeaderModel {
            project_id: project.id.clone(),
            project_name: display_project_name(project),
            host_id,
            stages,
        }
    })
}

fn card_excerpt(body: &str) -> &str {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
}

fn actor_pill(ic: Icon, label_text: impl Into<SharedString>, tone: Tone, live: bool) -> View {
    let (bg, fg) = tone_colors(tone);
    view()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .flex_row()
        .items_center()
        .gap_1()
        .children(live.then(|| super::chrome::mobile_live_dot(fg)))
        .child(icon_tinted(ic, fg).w(px(12.)).h(px(12.)).flex_shrink_0())
        .child(
            text(label_text.into())
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
}

fn mobile_card_row(
    ui: Ui,
    state: MobileState,
    model: CardTileModel,
    stages: Vec<(String, String)>,
) -> AnyElement {
    let CardTileModel {
        card,
        has_terminal,
        terminal_tint,
        github_cached,
        tags,
        active_tags,
        attention_tooltip,
        status_specs,
        running,
        ephemeral_agents,
        replies,
        review_draft,
        review_running,
        pr_view,
        sync_mark: _,
        active_workflow_step: _,
    } = model;

    let card_id = card.id.clone();
    let open_id = card_id.clone();
    let resolved = card.resolved();
    let num_str = if card.number == 0 {
        "Local".to_owned()
    } else {
        format!("#{}", card.number)
    };

    let mut top_chips: Vec<AnyElement> = Vec::new();
    for (lbl, tone, live) in status_specs.into_iter().take(2) {
        if live {
            top_chips.push(live_status(lbl, tone).into_element());
        } else {
            top_chips.push(status(lbl, tone).into_element());
        }
    }
    if review_running {
        top_chips.push(live_status("Reviewing", Tone::Info).into_element());
    } else if review_draft.is_some() {
        top_chips.push(status("Review ready", Tone::Info).into_element());
    }

    let actor_chip: Option<AnyElement> = if let Some(badge) = running.first() {
        let tone = if badge.herdr_status == canban_types::HerdrStatus::Blocked {
            Tone::Attention
        } else {
            Tone::Info
        };
        let label = ui
            .snapshot
            .with_untracked(|s| {
                let raw = badge.profile_id.trim().trim_start_matches('@');
                let bare = crate::chats::state::strip_host_prefix(raw);
                s.bots
                    .iter()
                    .find(|b| {
                        b.id == raw
                            || crate::chats::state::strip_host_prefix(&b.id) == bare
                            || b.slug.trim() == bare
                    })
                    .map(crate::chats::state::bot_display_name)
                    .or_else(|| canban_runtimes::display_name(raw).map(str::to_owned))
            })
            .unwrap_or_else(|| {
                let raw = badge.profile_id.trim().trim_start_matches('@');
                if !raw.is_empty() && !canban_types::is_legacy_role_id(raw) {
                    if !badge.provider_name.trim().is_empty() {
                        badge.provider_name.clone()
                    } else {
                        raw.to_owned()
                    }
                } else if !badge.provider_name.trim().is_empty() {
                    badge.provider_name.clone()
                } else {
                    "Task Agent".to_owned()
                }
            });
        Some(actor_pill(badge.provider_icon, label, tone, true).into_element())
    } else if let Some(badge) = ephemeral_agents.first() {
        let tone = if badge.herdr_status == canban_types::HerdrStatus::Blocked {
            Tone::Attention
        } else {
            Tone::Info
        };
        Some(
            actor_pill(badge.provider_icon, badge.provider_name.clone(), tone, true).into_element(),
        )
    } else {
        None
    };

    let needs_attention = attention_tooltip.is_some()
        || card.human_gate.is_some()
        || running
            .iter()
            .any(|b| b.herdr_status == canban_types::HerdrStatus::Blocked)
        || ephemeral_agents
            .iter()
            .any(|b| b.herdr_status == canban_types::HerdrStatus::Blocked);
    let move_id_btn = card_id.clone();
    let quick_actions_btn = (!is_mobile_os()).then(|| {
        press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .w(px(44.))
            .h(px(44.))
            .min_w(px(44.))
            .min_h(px(44.))
            .flex_shrink_0()
            .rounded_full()
            .items_center()
            .justify_center()
            .active(|s| s.opacity(0.65).scale(0.94))
            .accessibility_label(Some(SharedString::from("Card actions")))
            .child(icon_tinted(Icon::More, MUTED).w(px(16.)).h(px(16.)))
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                state.open_sheet(MobileSheet::MoveCard(move_id_btn.clone()));
            })
    });

    let top_row = view()
        .w_full()
        .flex_row()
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
                .gap_1p5()
                .child(
                    text(num_str)
                        .text_size(px(MOBILE_FOOTNOTE))
                        .font_family(MONO_FONT)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED)
                        .tabular_nums(),
                )
                .children(
                    attention_tooltip
                        .map(|tip| crate::components::activity::task_attention_icon(tip, 13.0)),
                )
                .children(top_chips),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .children(actor_chip)
                .children(quick_actions_btn),
        );

    let title_view = mobile_title(card.title.clone())
        .text_color(if resolved { MUTED } else { TEXT })
        .number_of_lines(2);

    let excerpt = card_excerpt(&card.body).to_owned();
    let github_meta = card.github_issue().map(|source| {
        let mut row = view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(icon_tinted(Icon::GitHub, MUTED).w(px(13.)).h(px(13.)))
            .child(
                mobile_footnote(format!(
                    "{} #{}",
                    if card.is_github_pr() { "PR" } else { "Issue" },
                    source.number
                ))
                .tabular_nums(),
            );
        if let Some((gh_state, _)) = &github_cached {
            row = row.child(mobile_footnote(format!("· {gh_state}")));
        }
        row
    });

    let has_repo = !is_global_project(&card.project_id)
        && ui.snapshot.with_untracked(|s| {
            s.projects
                .iter()
                .any(|p| p.id == card.project_id && !p.directory.trim().is_empty())
        });
    let branch = if has_repo {
        card.branch.clone().filter(|b| !b.is_empty())
    } else {
        None
    };
    let has_pr = pr_view.is_some();
    #[cfg(target_arch = "wasm32")]
    let _ = (has_terminal, terminal_tint);
    #[cfg(not(target_arch = "wasm32"))]
    let show_terminal = has_repo && has_terminal;
    #[cfg(target_arch = "wasm32")]
    let show_terminal = false;
    let has_footer = !tags.is_empty() || branch.is_some() || replies > 0 || show_terminal || has_pr;

    let mut card_surface = view()
        .w_full()
        .relative()
        .px_4()
        .py_3p5()
        .gap_1p5()
        .bg(BACKGROUND)
        .cursor_pointer()
        .active(|s| s.opacity(0.72))
        .children(needs_attention.then(|| {
            view()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(2.5))
                .bg(ATTENTION)
                .pointer_events(PointerEvents::None)
        }))
        .child(top_row)
        .child(title_view)
        .children(github_meta)
        .children((!excerpt.is_empty()).then(|| mobile_subhead(excerpt).number_of_lines(2)))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_card(open_id.clone(), CardSegment::Conversation);
        });

    if resolved {
        card_surface = card_surface.opacity(0.68);
    }

    if has_footer {
        let mut meta_left = view()
            .flex_1()
            .min_w(px(0.))
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2();

        for tag in tags.iter().take(3) {
            let is_active = active_tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
            meta_left = meta_left.child(
                view()
                    .h(px(22.))
                    .px_1p5()
                    .rounded(px(RADIUS_SM))
                    .bg(if is_active { SELECTED } else { SURFACE })
                    .items_center()
                    .justify_center()
                    .child(
                        text(format!("#{tag}"))
                            .text_size(px(MOBILE_CAPTION))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if is_active { ACCENT } else { MUTED }),
                    ),
            );
        }
        if tags.len() > 3 {
            meta_left = meta_left.child(mobile_footnote(format!("+{}", tags.len() - 3)));
        }

        if let Some(pr) = &pr_view {
            if pr.show_pr_chip {
                let pr_tone = if pr.merged {
                    Tone::Highlight
                } else {
                    Tone::Neutral
                };
                let (bg, fg) = tone_colors(pr_tone);
                meta_left = meta_left.child(
                    view()
                        .h(px(22.))
                        .px_1p5()
                        .rounded(px(RADIUS_SM))
                        .bg(bg)
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .pointer_events(PointerEvents::None)
                        .child(icon_tinted(Icon::GitHub, fg).w(px(12.)).h(px(12.)))
                        .child(
                            text(format!("PR #{}", pr.number))
                                .text_size(px(MOBILE_CAPTION))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .tabular_nums(),
                        ),
                );
            }
            if let Some((ci_text, ci_tone, _, ci_icon)) = pr.ci_label(false) {
                let (bg, fg) = tone_colors(ci_tone);
                meta_left = meta_left.child(
                    view()
                        .h(px(22.))
                        .px_1p5()
                        .rounded(px(RADIUS_SM))
                        .bg(bg)
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .pointer_events(PointerEvents::None)
                        .children(ci_icon.map(|ic| icon_tinted(ic, fg).w(px(12.)).h(px(12.))))
                        .child(
                            text(ci_text)
                                .text_size(px(MOBILE_CAPTION))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg),
                        ),
                );
            }
        }

        if let Some(br) = branch {
            meta_left = meta_left.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .min_w(px(0.))
                    .child(icon_tinted(Icon::Branch, MUTED).w(px(12.)).h(px(12.)))
                    .child(
                        mobile_footnote(crate::components::git_workspace::compact(&br, 20))
                            .font_family(MONO_FONT)
                            .truncate(),
                    ),
            );
        }

        if replies > 0 {
            meta_left = meta_left.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        icon_tinted(Icon::MessageSquare, MUTED)
                            .w(px(12.))
                            .h(px(12.)),
                    )
                    .child(mobile_footnote(replies.to_string()).tabular_nums()),
            );
        }

        #[allow(unused_mut)]
        let mut footer = view()
            .w_full()
            .pt_0p5()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(meta_left);

        #[cfg(not(target_arch = "wasm32"))]
        if show_terminal {
            let term_cid = card.id.clone();
            footer = footer.child(
                press_target()
                    .min_h(px(44.))
                    .min_w(px(44.))
                    .px_2p5()
                    .rounded(px(RADIUS))
                    .bg(SURFACE)
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .active(|s| s.opacity(0.65))
                    .accessibility_label(Some(SharedString::from("Open card terminal")))
                    .child(
                        icon_tinted(Icon::Terminal, terminal_tint)
                            .w(px(13.))
                            .h(px(13.)),
                    )
                    .child(
                        text("Terminal")
                            .text_size(px(MOBILE_CAPTION))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(terminal_tint),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.push_card(term_cid.clone(), CardSegment::Shell);
                    }),
            );
        }

        card_surface = card_surface.child(footer);
    }

    if !is_mobile_os() {
        let move_id = card_id;
        return card_surface
            .on_long_press(move || {
                trigger_haptic(Haptic::Impact(HapticImpact::Medium));
                state.open_sheet(MobileSheet::MoveCard(move_id.clone()));
            })
            .into_element();
    }

    let stages_for_toast = stages.clone();
    let stage_items: Vec<MenuButtonItem> = stages
        .into_iter()
        .map(|(sid, sname)| {
            MenuButtonItem::new(format!("stage:{sid}"), sname).checked(sid == card.stage)
        })
        .collect();

    let mut menu_items = vec![
        MenuButtonItem::new("open", "Open Task").icon("doc.text"),
        MenuButtonItem::new("edit", "Edit Card").icon("pencil"),
    ];
    if has_repo {
        #[cfg(not(target_arch = "wasm32"))]
        menu_items.push(MenuButtonItem::new("terminal", "Open Terminal").icon("terminal"));
        menu_items
            .push(MenuButtonItem::new("diff", "View Diff").icon("arrow.left.arrow.right.square"));
    }
    if !stage_items.is_empty() {
        menu_items
            .push(MenuButtonItem::submenu("Move to…", stage_items).icon("arrow.right.circle"));
    }
    menu_items.push(MenuButtonItem::section(
        "",
        [MenuButtonItem::new(
            "resolve",
            if resolved {
                "Reopen Card"
            } else {
                "Resolve Card"
            },
        )
        .icon(if resolved {
            "arrow.uturn.left.circle"
        } else {
            "checkmark.circle"
        })],
    ));

    let cid_menu = card.id.clone();
    let card_num_menu = card.number;
    let card_stage_menu = card.stage.clone();
    let card_for_resolve = card;
    context_menu()
        .w_full()
        .items(menu_items)
        .trigger(card_surface)
        .on_select(move |choice: &SharedString| {
            trigger_haptic(Haptic::Selection);
            let raw = choice.as_ref();
            if let Some(target_stage) = raw.strip_prefix("stage:") {
                if target_stage != card_stage_menu {
                    move_card(ui, &cid_menu, target_stage);
                    let target_name = stages_for_toast
                        .iter()
                        .find(|(sid, _)| sid == target_stage)
                        .map(|(_, name)| name.as_str())
                        .unwrap_or(target_stage);
                    if card_num_menu > 0 {
                        ui.notify(format!("Moved #{card_num_menu} to {target_name}"));
                    } else {
                        ui.notify(format!("Moved card to {target_name}"));
                    }
                }
                return;
            }
            match raw {
                "open" => state.push_card(cid_menu.clone(), CardSegment::Conversation),
                "edit" => state.open_sheet(MobileSheet::EditCard(cid_menu.clone())),
                #[cfg(not(target_arch = "wasm32"))]
                "terminal" => state.push_card(cid_menu.clone(), CardSegment::Shell),
                "diff" => state.push_card(cid_menu.clone(), CardSegment::Diff),
                "resolve" => {
                    if card_for_resolve.resolved() {
                        crate::card::resolve_reopen(ui, card_for_resolve.clone());
                    } else {
                        crate::card::resolve_start(ui, card_for_resolve.clone());
                    }
                }
                _ => {}
            }
        })
        .into_element()
}

pub(crate) fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    crate::links::set_mobile_card_opener(ui, move |cid| {
        state.push_card(cid, CardSegment::Conversation);
    });
    let archive_open = signal(false);
    let board_filter = signal(BoardFilter::All);
    let header_model = computed(move || build_board_header(ui));
    let stage_structure = computed(move || {
        let hm = header_model.get();
        StageStructure {
            project_id: hm.project_id,
            stages: hm
                .stages
                .into_iter()
                .map(|(id, name, _)| (id, name))
                .collect(),
        }
    });

    let archived_cards_for_project = computed(move || {
        let hm = header_model.get();
        if hm.project_id.is_empty() {
            return Vec::new();
        }
        let is_global = is_global_project(&hm.project_id);
        ui.snapshot.with(|s| {
            let mut list: Vec<Card> = s
                .cards
                .iter()
                .filter(|c| {
                    c.archived_at.is_some()
                        && c.removed_at.is_none()
                        && if is_global {
                            is_global_project(&c.project_id)
                        } else {
                            c.project_id == hm.project_id
                        }
                })
                .cloned()
                .collect();
            list.sort_by(|a, b| {
                b.archived_at
                    .unwrap_or(b.created_at)
                    .cmp(&a.archived_at.unwrap_or(a.created_at))
                    .then_with(|| b.number.cmp(&a.number))
            });
            list
        })
    });

    let active_stage = computed(move || {
        let hm = header_model.get();
        let chosen = state.board_stage.get();
        if !chosen.is_empty() && hm.stages.iter().any(|(id, _, _)| id == &chosen) {
            return chosen;
        }
        hm.stages
            .iter()
            .find(|(_, _, count)| *count > 0)
            .or_else(|| hm.stages.first())
            .map(|(id, _, _)| id.clone())
            .unwrap_or_else(|| "backlog".to_owned())
    });

    let active_stage_idx = computed(move || {
        let hm = header_model.get();
        let cur = active_stage.get();
        hm.stages
            .iter()
            .position(|(id, _, _)| id == &cur)
            .unwrap_or(0)
    });

    let is_board_tab = computed(move || state.tab.get() == super::MobileTab::Board);
    let board_root_visible =
        computed(move || is_board_tab.get() && state.stack.with(Vec::is_empty));

    let stage_raw_cards_map = computed(move || {
        let hm = header_model.get();
        let active_filter = board_filter.get();
        let mut by_stage: BTreeMap<String, Vec<Card>> = BTreeMap::new();
        if hm.project_id.is_empty() {
            return by_stage;
        }
        let gh = ui.github.gh_status.get();
        let cards: Vec<Card> = ui.snapshot.with(|s| {
            let login = crate::github::active_login_from(s, &gh);
            let is_global = is_global_project(&hm.project_id);
            let mut list: Vec<Card> = s
                .cards
                .iter()
                .filter(|c| {
                    c.active()
                        && if is_global {
                            is_global_project(&c.project_id)
                        } else {
                            c.project_id == hm.project_id
                        }
                        && card_matches_filter(c, s, login.as_deref(), active_filter)
                })
                .cloned()
                .collect();
            list.sort_by(Card::board_cmp);
            list
        });
        for card in cards {
            by_stage.entry(card.stage.clone()).or_default().push(card);
        }
        by_stage
    });

    let initial_pager_width = {
        let w = ui.window_size.get_untracked().0;
        if w > 50.0 { w } else { 390.0 }
    };
    let pager_width = signal(initial_pager_width);

    let stage_strip = dynamic(move || {
        let structure = stage_structure.get();
        if structure.stages.is_empty() {
            return view().hidden();
        }
        let stage_count = structure.stages.len();
        let stage_scroll_ref = element_ref();
        let strip_viewport_w = Rc::new(std::cell::Cell::new(390.0_f32));
        let pill_bounds = Rc::new(std::cell::RefCell::new(vec![
            (0.0_f32, 0.0_f32);
            stage_count
        ]));
        {
            let strip_viewport_w = Rc::clone(&strip_viewport_w);
            let pill_bounds = Rc::clone(&pill_bounds);
            effect(move || {
                let cur_idx = active_stage_idx.get();
                let vw = strip_viewport_w.get();
                let target = pill_bounds.borrow().get(cur_idx).copied();
                if let Some((pill_x, pill_w)) = target
                    && pill_w > 0.0
                {
                    let x = (pill_x + pill_w * 0.5 - vw * 0.5).max(0.0);
                    stage_scroll_ref
                        .scroll_to(Point::new(px(x), px(0.)), !canban_ui_kit::motion::reduced());
                }
            });
        }
        let strip_viewport_w_layout = Rc::clone(&strip_viewport_w);
        view()
            .w_full()
            .flex_shrink_0()
            .border_b_1()
            .border_color(BORDER)
            .bg(BACKGROUND)
            .flex_row()
            .items_center()
            .child(
                scroll()
                    .element_ref(&stage_scroll_ref)
                    .horizontal()
                    .scrollbar(false)
                    .flex_1()
                    .min_w(px(0.))
                    .on_layout(move |b: &Bounds<Points>| {
                        if b.size.width.0 > 0.0 {
                            strip_viewport_w_layout.set(b.size.width.0);
                        }
                    })
                    .child(
                        view()
                            .px_4()
                            .py_1p5()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .children(structure.stages.into_iter().enumerate().map(
                                move |(pill_idx, (id, name))| {
                                    let id_bg = id.clone();
                                    let id_name = id.clone();
                                    let id_count = id.clone();
                                    let id_count_style = id.clone();
                                    let next_id = id;
                                    let pill_bounds_layout = Rc::clone(&pill_bounds);
                                    press_target()
                                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                                        .min_h(px(44.))
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .active(|s| s.opacity(0.75).scale(0.96))
                                        .on_layout(move |b: &Bounds<Points>| {
                                            if let Some(slot) =
                                                pill_bounds_layout.borrow_mut().get_mut(pill_idx)
                                            {
                                                *slot = (b.origin.x.0, b.size.width.0);
                                            }
                                        })
                                        .child(
                                            view()
                                                .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                                                .h(px(32.))
                                                .px_3()
                                                .rounded_full()
                                                .bg(SURFACE)
                                                .style_when(
                                                    move || active_stage.with(|cur| cur == &id_bg),
                                                    |s| s.bg(ELEVATED),
                                                )
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .pointer_events(PointerEvents::None)
                                                .child(
                                                    text(name)
                                                        .text_size(px(13.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(MUTED)
                                                        .style_when(
                                                            move || {
                                                                active_stage
                                                                    .with(|cur| cur == &id_name)
                                                            },
                                                            |s| {
                                                                s.font_weight(FontWeight::SEMIBOLD)
                                                                    .text_color(TEXT)
                                                            },
                                                        ),
                                                )
                                                .child(
                                                    text(move || {
                                                        stage_raw_cards_map
                                                            .with(|m| {
                                                                m.get(&id_count).map_or(0, Vec::len)
                                                            })
                                                            .to_string()
                                                    })
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(MUTED)
                                                    .style_when(
                                                        move || {
                                                            active_stage
                                                                .with(|cur| cur == &id_count_style)
                                                        },
                                                        |s| s.text_color(TEXT),
                                                    )
                                                    .tabular_nums(),
                                                ),
                                        )
                                        .on_press(move |_: &()| {
                                            trigger_haptic(Haptic::Selection);
                                            state.board_stage.set(next_id.clone());
                                        })
                                },
                            )),
                    ),
            )
            .child({
                let autopilot_is_off = computed(move || {
                    let pid = ui.project.get();
                    ui.snapshot.with(|s| {
                        crate::autopilot::autopilot_for_project(s, &pid)
                            .is_none_or(|a| a.status == canban_types::AutopilotStatus::Off)
                    })
                });
                dynamic(move || {
                    let has_archived = !archived_cards_for_project.with(Vec::is_empty);
                    let pid = ui.project.get();
                    let ap_off = autopilot_is_off.get();
                    if has_archived {
                        view()
                            .flex_shrink_0()
                            .pr_2()
                            .pl_1()
                            .border_l_1()
                            .border_color(BORDER)
                            .child(
                                press_target()
                                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(RADIUS))
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65).scale(0.94))
                                    .accessibility_label(Some(SharedString::from("Archived cards")))
                                    .child(icon_tinted(Icon::Archive, MUTED).w(px(18.)).h(px(18.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        archive_open.set(true);
                                    }),
                            )
                            .into_element()
                    } else if !pid.is_empty() && ap_off {
                        let pid_open = pid.clone();
                        view()
                            .flex_shrink_0()
                            .pr_2()
                            .pl_1()
                            .border_l_1()
                            .border_color(BORDER)
                            .child(
                                press_target()
                                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(RADIUS))
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65).scale(0.94))
                                    .accessibility_label(Some(SharedString::from("Autopilot")))
                                    .child(icon_tinted(Icon::Agent, ACCENT).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        state
                                            .sheet
                                            .set(Some(MobileSheet::Autopilot(pid_open.clone())));
                                    }),
                            )
                            .into_element()
                    } else {
                        view().into_element()
                    }
                })
            })
    });

    let pager = view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .on_layout(move |bounds: &Bounds<Points>| {
            if bounds.size.width.0 > 50.0 {
                pager_width.set(bounds.size.width.0);
            }
        })
        .child(dynamic(move || {
            let structure = stage_structure.get();
            if structure.project_id.is_empty() || structure.stages.is_empty() {
                return view()
                    .size_full()
                    .p_4()
                    .child(empty_state(
                        Icon::Board,
                        Tone::Neutral,
                        "No Project selected",
                        "",
                        Some(
                            mobile_button("Switch Project", Variant::Secondary, move |_| {
                                state.open_sheet(MobileSheet::ProjectPicker);
                            })
                            .into_element(),
                        ),
                    ))
                    .into_element();
            }

            let stages_for_change = structure.stages.clone();
            #[cfg(target_arch = "wasm32")]
            let stages_for_effect = structure.stages.clone();
            let initial_cur_idx = active_stage_idx.get_untracked();
            let mut stage_hooks = Vec::with_capacity(structure.stages.len());
            let slides: Vec<_> = structure
                .stages
                .clone()
                .into_iter()
                .enumerate()
                .map(|(stage_idx, (stage_id, stage_name))| {
                    let scroll_ref = element_ref();
                    let refreshing = signal(false);
                    let saved_scroll_y = stored(0.0_f32);
                    let stage_mounted = signal(stage_idx.abs_diff(initial_cur_idx) <= 1);
                    #[cfg(target_arch = "wasm32")]
                    let visible_limit = signal(6_usize);
                    #[cfg(target_arch = "wasm32")]
                    let hydration_started = stored(false);
                    #[cfg(target_arch = "wasm32")]
                    stage_hooks.push((
                        stage_mounted,
                        scroll_ref,
                        saved_scroll_y,
                        visible_limit,
                        hydration_started,
                    ));
                    #[cfg(not(target_arch = "wasm32"))]
                    stage_hooks.push((stage_mounted, scroll_ref, saved_scroll_y));
                    let pid_create = structure.project_id.clone();
                    let sid_lookup = stage_id.clone();
                    let all_stages = structure.stages.clone();
                    let stage_models = computed(move || {
                        if !stage_mounted.get() {
                            return Vec::new();
                        }
                        #[cfg(target_arch = "wasm32")]
                        let limit = if state
                            .recent_created_stage
                            .with(|s| s.as_deref() == Some(sid_lookup.as_str()))
                        {
                            usize::MAX
                        } else {
                            visible_limit.get()
                        };
                        let cards: Vec<Card> = stage_raw_cards_map.with(|m| {
                            let Some(list) = m.get(&sid_lookup) else {
                                return Vec::new();
                            };
                            #[cfg(target_arch = "wasm32")]
                            {
                                if list.len() > limit {
                                    list[..limit].to_vec()
                                } else {
                                    list.clone()
                                }
                            }
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                list.clone()
                            }
                        });
                        cards
                            .into_iter()
                            .map(|card| CardTileModel::build(ui, card))
                            .collect()
                    });
                    let stage_list = pull_refresh_scroll(
                        scroll()
                            .size_full()
                            .on_scroll(move |e: &ScrollEvent| {
                                if state.tab.get_untracked() == super::MobileTab::Board
                                    && state.stack.with_untracked(Vec::is_empty)
                                    && active_stage_idx.get_untracked() == stage_idx
                                {
                                    saved_scroll_y.replace(e.offset.y.0);
                                }
                            })
                            .child(
                                view()
                                    .w_full()
                                    .pb(px(tab_scroll_bottom_pad()))
                                    .child(when(
                                        move || {
                                            stage_mounted.get() && stage_models.with(Vec::is_empty)
                                        },
                                        move || {
                                            let pid_btn = pid_create.clone();
                                            let sname = stage_name.clone();
                                            dynamic(move || {
                                                let pid_inner = pid_btn.clone();
                                                if board_filter.get() != BoardFilter::All {
                                                    empty_state(
                                                        Icon::Board,
                                                        Tone::Neutral,
                                                        "No matching Cards",
                                                        "",
                                                        Some(
                                                            mobile_inline_button(
                                                                "Show All",
                                                                Variant::Secondary,
                                                                move |_| {
                                                                    board_filter
                                                                        .set(BoardFilter::All);
                                                                },
                                                            )
                                                            .into_element(),
                                                        ),
                                                    )
                                                } else {
                                                    empty_state(
                                                        Icon::Board,
                                                        Tone::Neutral,
                                                        format!("No Cards in {sname}"),
                                                        "",
                                                        Some(
                                                            mobile_inline_button(
                                                                "New Card",
                                                                Variant::Secondary,
                                                                move |_| {
                                                                    state.open_sheet(
                                                                        MobileSheet::CreateCard(
                                                                            pid_inner.clone(),
                                                                        ),
                                                                    );
                                                                },
                                                            )
                                                            .into_element(),
                                                        ),
                                                    )
                                                }
                                            })
                                        },
                                    ))
                                    .child(each(
                                        move || stage_models.get(),
                                        |m: &CardTileModel| m.card.id.clone(),
                                        move |model_sig, idx_sig| {
                                            let stages = all_stages.clone();
                                            view()
                                                .w_full()
                                                .child(when(
                                                    move || idx_sig.get() > 0,
                                                    || hairline_divider_inset(16.0),
                                                ))
                                                .child(dynamic(move || {
                                                    mobile_card_row(
                                                        ui,
                                                        state,
                                                        model_sig.get(),
                                                        stages.clone(),
                                                    )
                                                }))
                                        },
                                    )),
                            ),
                        scroll_ref,
                        move || refreshing.get(),
                        move || refresh_from_pull(ui, refreshing),
                    );

                    carousel_item()
                        .accessibility_label(Some(SharedString::from(format!("{stage_id} stage"))))
                        .w(move || px(pager_width.get()))
                        .h_full()
                        .flex_shrink_0()
                        .child(stage_list)
                })
                .collect();

            let last_visible_stage = stored(Option::<usize>::None);
            #[cfg(target_arch = "wasm32")]
            let hydration_timers = stored(Vec::new());
            effect(move || {
                let visible = board_root_visible.get();
                if !visible {
                    last_visible_stage.replace(None);
                    return;
                }
                let cur_idx = active_stage_idx.get();
                #[cfg(target_arch = "wasm32")]
                let recent_created = state.recent_created_stage.get();
                let prev_idx = last_visible_stage.replace(Some(cur_idx));
                let neighbor_start = cur_idx.saturating_sub(1);
                let neighbor_end = (cur_idx + 1).min(stage_hooks.len().saturating_sub(1));
                #[cfg(target_arch = "wasm32")]
                {
                    for idx in neighbor_start..=neighbor_end {
                        if let Some(&(stage_mounted, ..)) = stage_hooks.get(idx)
                            && !stage_mounted.get_untracked()
                        {
                            stage_mounted.set(true);
                        }
                    }
                    if let Some(&(
                        stage_mounted,
                        scroll_ref,
                        saved_scroll_y,
                        visible_limit,
                        hydration_started,
                    )) = stage_hooks.get(cur_idx)
                    {
                        let cur_stage_id =
                            stages_for_effect.get(cur_idx).map(|(id, _)| id.as_str());
                        let is_recent_created = recent_created.as_deref().is_some()
                            && recent_created.as_deref() == cur_stage_id;
                        if !stage_mounted.get_untracked() {
                            stage_mounted.set(true);
                        }
                        if is_recent_created {
                            hydration_started.replace(true);
                            if visible_limit.get_untracked() != usize::MAX {
                                visible_limit.set(usize::MAX);
                            }
                            scroll_ref.scroll_to_end(false);
                            let _ = state.recent_created_stage.try_set(None);
                        } else if !hydration_started.get() {
                            hydration_started.replace(true);
                            let scheduled = [(48_u64, 12_usize), (96_u64, usize::MAX)]
                                .into_iter()
                                .map(|(delay_ms, target)| {
                                    set_timeout(
                                        std::time::Duration::from_millis(delay_ms),
                                        move || {
                                            if let Some(n) = visible_limit.try_get()
                                                && n < target
                                            {
                                                let _ = visible_limit.try_set(target);
                                            }
                                        },
                                    )
                                });
                            let mut timers = hydration_timers.replace(Vec::new());
                            timers.extend(scheduled);
                            hydration_timers.replace(timers);
                        }
                        if prev_idx != Some(cur_idx) {
                            let y = saved_scroll_y.get();
                            if y > 0.5 {
                                scroll_ref.scroll_to(Point::new(px(0.), px(y)), false);
                            }
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    for idx in neighbor_start..=neighbor_end {
                        if let Some(&(stage_mounted, ..)) = stage_hooks.get(idx)
                            && !stage_mounted.get_untracked()
                        {
                            stage_mounted.set(true);
                        }
                    }
                    if let Some(&(_, scroll_ref, saved_scroll_y)) = stage_hooks.get(cur_idx)
                        && prev_idx != Some(cur_idx)
                    {
                        let y = saved_scroll_y.get();
                        if y > 0.5 {
                            scroll_ref.scroll_to(Point::new(px(0.), px(y)), false);
                        }
                    }
                }
            });

            carousel()
                .size_full()
                .index(move || Some(active_stage_idx.get() as u32))
                .on_change(move |idx: &u32| {
                    if let Some((next_id, _)) = stages_for_change.get(*idx as usize)
                        && state.board_stage.get_untracked() != *next_id
                    {
                        trigger_haptic(Haptic::Selection);
                        state.board_stage.set(next_id.clone());
                    }
                })
                .child(carousel_content().size_full().flex_row().children(slides))
                .into_element()
        }));

    let filter_strip = when(
        move || !stage_structure.with(|s| s.stages.is_empty()),
        move || {
            view()
                .w_full()
                .flex_shrink_0()
                .px_4()
                .py_1()
                .border_b_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .children(BoardFilter::ALL.into_iter().map(|filter| {
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.75).scale(0.96))
                        .child(
                            view()
                                .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                                .h(px(32.))
                                .px_2p5()
                                .rounded_full()
                                .bg(SURFACE)
                                .style_when(
                                    move || board_filter.get() == filter,
                                    |s| s.bg(ELEVATED),
                                )
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .child(
                                    text(filter.label())
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(MUTED)
                                        .style_when(
                                            move || board_filter.get() == filter,
                                            |s| {
                                                s.font_weight(FontWeight::SEMIBOLD).text_color(TEXT)
                                            },
                                        ),
                                ),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            board_filter.set(filter);
                        })
                }))
        },
    );

    let autopilot_banner = computed(move || {
        let pid = ui.project.get();
        if pid.is_empty() {
            return None;
        }
        ui.snapshot.with(|snap| {
            let ap = crate::autopilot::autopilot_for_project(snap, &pid)?;
            if ap.status == canban_types::AutopilotStatus::Off {
                return None;
            }
            let tone = crate::autopilot::autopilot_tone(ap.status, ap.pause_reason);
            let pill_text = crate::autopilot::autopilot_compact_pill_label(ap, snap, false);
            Some((pid, ap.status, tone, ap.revision, pill_text))
        })
    });

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(stage_strip)
        .child(dynamic(move || {
            let Some((pid, status, tone, revision, pill_text)) = autopilot_banner.get() else {
                return view().into_element();
            };
            let fg = crate::autopilot::autopilot_fg(tone);
            let pid_sheet = pid.clone();
            let pid_act = pid.clone();
            let pid_dis = pid;
            let rev = Some(revision);
            let right_btn: AnyElement = match status {
                canban_types::AutopilotStatus::Running => press_target()
                    .min_w(px(44.))
                    .min_h(px(44.))
                    .px_3()
                    .items_center()
                    .justify_center()
                    .disabled(move || crate::autopilot::is_autopilot_pending(ui, &pid_dis))
                    .disabled_style(|s| s.opacity(0.45))
                    .on_press(move |_: &()| {
                        if crate::autopilot::is_autopilot_pending_untracked(ui, &pid_act) {
                            return;
                        }
                        trigger_haptic(Haptic::Selection);
                        crate::autopilot::dispatch_autopilot_action(
                            ui,
                            "autopilot.pause",
                            pid_act.clone(),
                            rev,
                        );
                    })
                    .child(
                        text("Pause")
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(TEXT),
                    )
                    .into_element(),
                canban_types::AutopilotStatus::Paused => press_target()
                    .min_w(px(44.))
                    .min_h(px(44.))
                    .px_3()
                    .items_center()
                    .justify_center()
                    .disabled(move || crate::autopilot::is_autopilot_pending(ui, &pid_dis))
                    .disabled_style(|s| s.opacity(0.45))
                    .on_press(move |_: &()| {
                        if crate::autopilot::is_autopilot_pending_untracked(ui, &pid_act) {
                            return;
                        }
                        trigger_haptic(Haptic::Selection);
                        crate::autopilot::dispatch_autopilot_action(
                            ui,
                            "autopilot.resume",
                            pid_act.clone(),
                            rev,
                        );
                    })
                    .child(
                        text("Resume")
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ACCENT),
                    )
                    .into_element(),
                _ => view().into_element(),
            };
            canban_ui_kit::accent_rail_row(tone)
                .tinted()
                .padding(8., 0.)
                .child(
                    press_target()
                        .flex_1()
                        .min_h(px(44.))
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            state
                                .sheet
                                .set(Some(MobileSheet::Autopilot(pid_sheet.clone())));
                        })
                        .child(canban_ui_kit::status_dot(fg))
                        .child(
                            text(pill_text)
                                .font_family(MONO_FONT)
                                .text_size(px(CAPTION_SIZE))
                                .text_color(TEXT)
                                .tabular_nums()
                                .truncate(),
                        )
                        .child(text("›").text_size(px(14.)).text_color(MUTED)),
                )
                .trailing(right_btn)
                .into_element()
        }))
        .child(filter_strip)
        .child(pager)
        .child(when(
            move || archive_open.get(),
            move || {
                mobile_sheet(
                    "Archive".to_owned(),
                    false,
                    Rc::new(move || archive_open.set(false)),
                    archive_sheet_body(ui, state, archived_cards_for_project, archive_open),
                )
            },
        ))
}

fn archive_sheet_body(
    ui: Ui,
    state: MobileState,
    archived_cards: Memo<Vec<Card>>,
    archive_open: Signal<bool>,
) -> impl IntoElement {
    let query = signal(String::new());
    let debounced_query = debounced_search_signal(query, 120);

    view()
        .w_full()
        .gap_4()
        .child(mobile_field(query, "Search archived cards…").return_key_type(ReturnKeyType::Search))
        .child(dynamic(move || {
            let cards = archived_cards.get();
            if cards.is_empty() {
                return empty_state(Icon::Archive, Tone::Neutral, "No archived cards", "", None)
                    .into_element();
            }
            let needle = debounced_query.get().trim().to_lowercase();
            let filtered: Vec<Card> = cards
                .into_iter()
                .filter(|c| {
                    needle.is_empty()
                        || c.title.to_lowercase().contains(&needle)
                        || c.body.to_lowercase().contains(&needle)
                        || c.stage.to_lowercase().contains(&needle)
                        || format!("#{}", c.number).contains(&needle)
                })
                .collect();
            if filtered.is_empty() {
                return empty_state(Icon::Search, Tone::Neutral, "No matches", "", None)
                    .into_element();
            }
            let rows: Vec<AnyElement> = filtered
                .into_iter()
                .map(|card| {
                    let cid_open = card.id.clone();
                    let card_restore = card.clone();
                    let num_str = if card.number == 0 {
                        "Local".to_owned()
                    } else {
                        format!("#{}", card.number)
                    };
                    view()
                        .w_full()
                        .min_h(px(56.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            press_target()
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(44.))
                                .justify_center()
                                .gap_0p5()
                                .cursor_pointer()
                                .active(|s| s.opacity(0.72))
                                .child(
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            text(num_str)
                                                .text_size(px(MOBILE_FOOTNOTE))
                                                .font_family(MONO_FONT)
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(MUTED)
                                                .tabular_nums(),
                                        )
                                        .child(mobile_footnote(card.stage.clone()).truncate()),
                                )
                                .child(
                                    text(card.title)
                                        .text_size(px(MOBILE_BODY))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.)),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    archive_open.set(false);
                                    state.push_card(cid_open.clone(), CardSegment::Conversation);
                                }),
                        )
                        .child(
                            mobile_inline_button("Restore", Variant::Secondary, move |_| {
                                archive_or_restore_card(ui, card_restore.clone(), false);
                                ui.notify("Card restored");
                            })
                            .flex_shrink_0(),
                        )
                        .into_element()
                })
                .collect();
            hairline_list_inset(rows, 16.0).into_element()
        }))
}

fn archive_or_restore_card(ui: Ui, card: Card, archive: bool) {
    let card = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card.id).cloned())
        .unwrap_or(card);
    let id = card.id.clone();
    let now_ms = ui.now_ms();
    if !ui.has_rpc_dispatcher() {
        ui.snapshot.update(|s| {
            if let Some(c) = s.cards.iter_mut().find(|c| c.id == id) {
                if archive {
                    c.archived_at = Some(now_ms);
                } else {
                    c.archived_at = None;
                    c.removed_at = None;
                }
                c.revision += 1;
            }
        });
        return;
    }
    let method = if archive {
        "card.archive"
    } else {
        "card.restore"
    };
    if ui.is_entity_mutating_untracked(&id) {
        return;
    }
    let kind = if archive {
        crate::presenter::submission::InFlightMutationKind::CardArchive {
            archived_at: now_ms,
        }
    } else {
        crate::presenter::submission::InFlightMutationKind::CardRestore
    };
    let guard = ui.begin_in_flight_guard(id.clone(), kind);
    let verb = if archive { "archive" } else { "restore" };
    dispatch_complete_concurrent(
        ui,
        method,
        json!({ "card_id": id, "revision": card.revision }),
        move |res| match res {
            Ok(_) => guard.finish(true, None),
            Err(err) => {
                guard.finish(false, Some(format!("Failed to {verb} Card: {err}")));
            }
        },
    );
}

fn action_sheet_row(
    ic: Icon,
    label_text: impl Into<SharedString>,
    tint: ThemeColor,
    on_press: impl Fn(&()) + 'static,
) -> AnyElement {
    press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .w_full()
        .min_h(px(50.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .gap_3()
        .cursor_pointer()
        .active(|s| s.opacity(0.72))
        .child(icon_tinted(ic, tint).w(px(17.)).h(px(17.)).flex_shrink_0())
        .child(
            text(label_text.into())
                .text_size(px(MOBILE_BODY))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tint)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        )
        .on_press(move |ev: &()| {
            trigger_haptic(Haptic::Selection);
            on_press(ev);
        })
        .into_element()
}

pub(crate) fn move_card_sheet_body(
    ui: Ui,
    state: MobileState,
    card_id: String,
) -> impl IntoElement {
    let cid_lookup = card_id.clone();
    let info = computed(move || {
        ui.snapshot.with(|s| {
            let card = s.cards.iter().find(|c| c.id == cid_lookup)?.clone();
            let has_repo = !is_global_project(&card.project_id)
                && s.projects
                    .iter()
                    .any(|p| p.id == card.project_id && !p.directory.trim().is_empty());
            let branch = if has_repo {
                card.branch.clone().filter(|b| !b.is_empty())
            } else {
                None
            };
            let has_deliver_run = s.workflow_runs.iter().any(|r| {
                r.active()
                    && r.card_id.as_deref() == Some(card.id.as_str())
                    && matches!(r.state.as_str(), "waiting_approval" | "stale")
                    && r.step.as_ref().is_some_and(|k| {
                        matches!(
                            r.definition.steps.get(k),
                            Some(canban_types::WorkflowStep::Deliver { .. })
                        )
                    })
            });
            let mut stages: Vec<(String, String)> = s
                .projects
                .iter()
                .find(|p| p.id == card.project_id)
                .map(|p| {
                    p.workflow
                        .stages
                        .iter()
                        .map(|st| (st.id.clone(), st.name.clone()))
                        .collect()
                })
                .unwrap_or_default();
            if stages.is_empty() && is_global_project(&card.project_id) {
                stages = default_general_stages();
            }
            Some((card, stages, has_repo, branch, has_deliver_run))
        })
    });

    dynamic(move || {
        let Some((card, stages, has_repo, branch, has_deliver_run)) = info.get() else {
            return mobile_subhead("Card unavailable").into_element();
        };

        let card_number = card.number;
        let stage_rows: Vec<AnyElement> = stages
            .into_iter()
            .map(|(stage_id, stage_name)| {
                let is_current = stage_id == card.stage;
                let cid = card.id.clone();
                let toast_stage = stage_name.clone();
                press_target()
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.75))
                    .child(
                        text(stage_name)
                            .text_size(px(16.))
                            .font_weight(if is_current {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_current { ACCENT } else { TEXT }),
                    )
                    .children(
                        is_current.then(|| icon_tinted(Icon::Check, ACCENT).w(px(18.)).h(px(18.))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if !is_current {
                            move_card(ui, &cid, &stage_id);
                            if !state.stack.with_untracked(Vec::is_empty) {
                                state.board_stage.set(stage_id.clone());
                            }
                            if card_number > 0 {
                                ui.notify(format!("Moved #{card_number} to {toast_stage}"));
                            } else {
                                ui.notify(format!("Moved card to {toast_stage}"));
                            }
                        }
                        state.close_sheet();
                    })
                    .into_element()
            })
            .collect();

        let mut col = view()
            .w_full()
            .gap_4()
            .child(mobile_title(format!("#{} {}", card.number, card.title)));

        if !stage_rows.is_empty() {
            col = col.child(
                view()
                    .w_full()
                    .child(section_header("MOVE TO STAGE", None))
                    .child(hairline_list_inset(stage_rows, 16.0)),
            );
        }

        let mut action_rows: Vec<AnyElement> = Vec::new();
        let edit_cid = card.id.clone();
        action_rows.push(action_sheet_row(Icon::Edit, "Edit", TEXT, move |_| {
            state.open_sheet(MobileSheet::EditCard(edit_cid.clone()));
        }));

        #[cfg(not(target_arch = "wasm32"))]
        if has_repo {
            let term_cid = card.id.clone();
            action_rows.push(action_sheet_row(
                Icon::Terminal,
                "Terminal",
                TEXT,
                move |_| {
                    state.close_sheet();
                    state.push_card(term_cid.clone(), CardSegment::Shell);
                },
            ));
        }

        let rework_cid = card.id.clone();
        action_rows.push(action_sheet_row(
            Icon::Undo,
            "Return for Rework",
            TEXT,
            move |_| {
                state.open_sheet(MobileSheet::Rework(rework_cid.clone()));
            },
        ));

        if has_repo {
            let deliver_card_obj = card.clone();
            let deliver_cid = card.id.clone();
            let deliver_rev = card.revision;
            action_rows.push(action_sheet_row(
                Icon::GitMerge,
                "Deliver…",
                TEXT,
                move |_| {
                    if !crate::backend::is_connected() {
                        ui.notify("Delivered");
                    } else if has_deliver_run {
                        dispatch(
                            ui,
                            "workflow.deliver",
                            json!({"card_id": deliver_cid, "revision": deliver_rev}),
                        );
                    } else {
                        crate::card::quick_merge_start(ui, deliver_card_obj.clone());
                    }
                    state.close_sheet();
                },
            ));
        }

        if let Some(br) = branch {
            action_rows.push(action_sheet_row(
                Icon::Copy,
                "Copy branch",
                TEXT,
                move |_| {
                    copy_text(ui, br.clone());
                    state.close_sheet();
                },
            ));
        }

        let resolved = card.resolved();
        let resolve_card = card.clone();
        action_rows.push(action_sheet_row(
            if resolved { Icon::Refresh } else { Icon::Check },
            if resolved { "Reopen" } else { "Resolve" },
            TEXT,
            move |_| {
                if resolved {
                    crate::card::resolve_reopen(ui, resolve_card.clone());
                } else {
                    crate::card::resolve_start(ui, resolve_card.clone());
                }
                state.close_sheet();
            },
        ));

        if card.active() {
            let archive_card = card.clone();
            let archived_id = card.id.clone();
            action_rows.push(action_sheet_row(
                Icon::Archive,
                "Archive",
                DANGER,
                move |_| {
                    archive_or_restore_card(ui, archive_card.clone(), true);
                    state.close_sheet();
                    if state.stack.with_untracked(|routes| {
                        matches!(
                            routes.last(),
                            Some(MobileRoute::Card { card_id, .. }) if card_id == &archived_id
                        )
                    }) {
                        state.pop();
                    }
                    ui.notify("Card archived");
                },
            ));
        }

        col.child(
            view()
                .w_full()
                .child(section_header("ACTIONS", None))
                .child(hairline_list_inset(action_rows, 45.0)),
        )
        .into_element()
    })
}

pub(crate) fn create_card_sheet_body(
    ui: Ui,
    state: MobileState,
    project_id: String,
) -> impl IntoElement {
    let title = signal(String::new());
    let body = signal(String::new());
    let mut stages: Vec<(String, String)> = untracked(|| {
        ui.snapshot.with_untracked(|s| {
            s.projects
                .iter()
                .find(|p| p.id == project_id)
                .map(|p| {
                    p.workflow
                        .stages
                        .iter()
                        .map(|st| (st.id.clone(), st.name.clone()))
                        .collect()
                })
                .unwrap_or_default()
        })
    });
    if stages.is_empty() && is_global_project(&project_id) {
        stages = default_general_stages();
    }
    let current_board_stage = state.board_stage.get_untracked();
    let initial_stage = if !current_board_stage.is_empty()
        && stages.iter().any(|(id, _)| id == &current_board_stage)
    {
        current_board_stage
    } else {
        stages
            .first()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "backlog".to_owned())
    };
    let stage = signal(initial_stage);

    view()
        .w_full()
        .gap_4()
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("TITLE", None))
                .child(mobile_field(title, "Card title")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("DESCRIPTION", None))
                .child(
                    nsh_base::input()
                        .value(move || body.get())
                        .on_change(move |v: &str| body.set(v.to_owned()))
                        .multiline(true)
                        .placeholder("Details…")
                        .min_h(px(104.))
                        .px_3p5()
                        .py_2p5()
                        .rounded(px(RADIUS))
                        .bg(INSET)
                        .border_1()
                        .border_color(BORDER)
                        .text_size(px(16.))
                        .text_color(TEXT)
                        .focus(|s| s.border_color(ACCENT)),
                ),
        )
        .children((!stages.is_empty()).then(|| {
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("STAGE", None))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .children(stages.into_iter().map(move |(st_id, st_name)| {
                            let sid = st_id.clone();
                            let sid_bg = sid.clone();
                            let sid_fg = sid;
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .px_3p5()
                                .rounded_full()
                                .bg(move || {
                                    if stage.get() == sid_bg {
                                        SELECTED
                                    } else {
                                        SURFACE
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.75))
                                .child(
                                    text(st_name)
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || {
                                            if stage.get() == sid_fg { ACCENT } else { TEXT }
                                        }),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    stage.set(st_id.clone());
                                })
                        })),
                )
        }))
        .child(
            mobile_button("Create Card", Variant::Primary, move |_| {
                let t = title.get_untracked().trim().to_owned();
                if t.is_empty() {
                    return;
                }
                let b = body.get_untracked();
                let st = stage.get_untracked();
                let next_stage = st.clone();
                let now_ms = ui.now_ms();
                let raw_card_id = ui.next_id();
                let target_host = ui
                    .snapshot
                    .with_untracked(|s| s.project_host(&project_id).to_owned());
                let card_id = if !target_host.is_empty() && target_host != "local" {
                    canban_types::qualify_host_id(&target_host, &raw_card_id)
                } else {
                    raw_card_id.clone()
                };
                let optimistic_card: Card = serde_json::from_value(json!({
                    "id": card_id,
                    "project_id": project_id,
                    "number": if ui.has_rpc_dispatcher() { 0 } else { 99 },
                    "title": t,
                    "body": b,
                    "stage": st,
                    "revision": 1,
                    "created_at": now_ms,
                }))
                .unwrap();
                ui.snapshot.update(|s| {
                    if target_host != "local" {
                        s.client
                            .record_entity_host(card_id.clone(), target_host.clone());
                    }
                    s.cards.push(optimistic_card);
                });
                batch(move || {
                    state.board_stage.set(st.clone());
                    state.recent_created_stage.set(Some(st.clone()));
                    if matches!(
                        state.sheet.get_untracked(),
                        Some(MobileSheet::CreateCard(_))
                    ) {
                        state.close_sheet();
                    }
                });
                if !ui.has_rpc_dispatcher() {
                    return;
                }
                let pid = project_id.clone();
                let params = json!({
                    "id": raw_card_id,
                    "project_id": pid,
                    "title": t,
                    "body": b,
                    "stage": next_stage,
                });
                let card_id_cb = card_id;
                dispatch_complete_concurrent(ui, "card.create", params, move |res| match res {
                    Ok(val) => {
                        if let Ok(created) = serde_json::from_value::<Card>(val) {
                            ui.snapshot.update(|s| {
                                if let Some(existing) = s
                                    .cards
                                    .iter_mut()
                                    .find(|c| c.id == card_id_cb || c.id == created.id)
                                {
                                    *existing = created;
                                } else {
                                    s.cards.push(created);
                                }
                            });
                        }
                    }
                    Err(err) => {
                        ui.snapshot.update(|s| {
                            s.cards.retain(|c| c.id != card_id_cb);
                        });
                        ui.notify_error(format!("Failed to create Card: {err}"));
                    }
                });
            })
            .disabled(move || title.get().trim().is_empty()),
        )
}

pub(crate) fn project_picker_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    let query = signal(String::new());
    let debounced_query = debounced_search_signal(query, 120);

    let grouped = computed(move || {
        let hosts = mobile_hosts(ui);
        let active_pid = ui.project.get();
        let needle = debounced_query.get().trim().to_lowercase();
        ui.snapshot.with(|s| {
            let count_active = |pid: &str| {
                s.cards
                    .iter()
                    .filter(|c| c.project_id == pid && c.active())
                    .count()
            };
            let matches = |host_name: &str, p: &Project| {
                needle.is_empty()
                    || p.name.to_lowercase().contains(&needle)
                    || p.directory.to_lowercase().contains(&needle)
                    || host_name.to_lowercase().contains(&needle)
            };

            type ProjectPickerGroup = (Option<HostSummary>, Vec<(Project, usize)>);
            let mut groups: Vec<ProjectPickerGroup> = Vec::new();
            for host in &hosts {
                let projects: Vec<(Project, usize)> = s
                    .projects
                    .iter()
                    .filter(|p| s.project_host(&p.id) == host.id && matches(&host.name, p))
                    .map(|p| (p.clone(), count_active(&p.id)))
                    .collect();
                if !projects.is_empty() {
                    groups.push((Some(host.clone()), projects));
                }
            }
            let unowned: Vec<(Project, usize)> = s
                .projects
                .iter()
                .filter(|p| {
                    let h = s.project_host(&p.id);
                    !hosts.iter().any(|known| known.id == h) && matches("", p)
                })
                .map(|p| (p.clone(), count_active(&p.id)))
                .collect();
            if !unowned.is_empty() {
                groups.push((None, unowned));
            }
            (active_pid, s.projects.len(), groups)
        })
    });

    view()
        .w_full()
        .gap_4()
        .child(mobile_field(query, "Search projects…").return_key_type(ReturnKeyType::Search))
        .child(dynamic(move || {
            let (active_pid, total_projects, groups) = grouped.get();
            if total_projects == 0 {
                return empty_state(Icon::Projects, Tone::Neutral, "No Projects", "", None)
                    .into_element();
            }
            if groups.is_empty() {
                return empty_state(Icon::Search, Tone::Neutral, "No matches", "", None)
                    .into_element();
            }
            let mut col = view().w_full().gap_5();
            for (host_opt, projects) in groups {
                let header_el = if let Some(host) = host_opt {
                    let (conn_text, conn_tone) = super::chrome::host_connection_status(&host);
                    let badges = status(conn_text, conn_tone).into_element();
                    section_header(host.name.to_uppercase(), Some(badges))
                } else {
                    section_header("PROJECTS", None)
                };

                let rows: Vec<AnyElement> = projects
                    .into_iter()
                    .map(|(project, card_count)| {
                        let is_sel = project.id == active_pid;
                        let pid = project.id.clone();
                        let pid_ap = project.id.clone();
                        let is_global = is_global_project(&project.id);
                        let ap_tint = ui.snapshot.with_untracked(|s| {
                            crate::autopilot::autopilot_for_project(s, &pid_ap)
                                .filter(|a| a.status != canban_types::AutopilotStatus::Off)
                                .map(|a| {
                                    crate::autopilot::autopilot_fg(
                                        crate::autopilot::autopilot_tone(a.status, a.pause_reason),
                                    )
                                })
                                .unwrap_or(MUTED)
                        });
                        let proj_label = display_project_name(&project);
                        let proj_dir = if is_global {
                            String::new()
                        } else {
                            project.directory
                        };
                        view()
                            .w_full()
                            .min_h(px(56.))
                            .pl_4()
                            .pr_2()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                press_target()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .min_h(px(56.))
                                    .py_2p5()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.75))
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .gap_0p5()
                                            .child(
                                                text(proj_label)
                                                    .text_size(px(16.))
                                                    .font_weight(if is_sel {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(if is_sel { ACCENT } else { TEXT })
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .children((!proj_dir.is_empty()).then(|| {
                                                mobile_footnote(proj_dir)
                                                    .font_family(MONO_FONT)
                                                    .truncate()
                                                    .min_w(px(0.))
                                            })),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .flex_shrink_0()
                                            .child(
                                                mobile_footnote(format!("{card_count}"))
                                                    .tabular_nums(),
                                            )
                                            .children(is_sel.then(|| {
                                                icon_tinted(Icon::Check, ACCENT)
                                                    .w(px(18.))
                                                    .h(px(18.))
                                            })),
                                    )
                                    .on_press(move |_: &()| {
                                        super::switch_project(ui, state, pid.clone());
                                        state.close_sheet();
                                    }),
                            )
                            .children((!is_global).then(|| {
                                press_target()
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(RADIUS))
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65).scale(0.94))
                                    .accessibility_label(Some(SharedString::from("Autopilot")))
                                    .child(icon_tinted(Icon::Agent, ap_tint).w(px(18.)).h(px(18.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        super::switch_project(ui, state, pid_ap.clone());
                                        state
                                            .sheet
                                            .set(Some(MobileSheet::Autopilot(pid_ap.clone())));
                                    })
                            }))
                            .into_element()
                    })
                    .collect();

                col = col.child(
                    view()
                        .w_full()
                        .child(header_el)
                        .child(hairline_list_inset(rows, 16.0)),
                );
            }
            col.into_element()
        }))
}
