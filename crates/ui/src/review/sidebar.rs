use super::{State, git_ops, open_compare, refresh_active_diff, select_git_pair};
use crate::presenter::*;
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::element::desktop::{MenuItem, popup_menu, popup_menu_at};
use nsh_core::prelude::*;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LayoutDensity {
    Full,
    Compact,
}

fn render_refresh_with_density(ui: Ui, density: LayoutDensity) -> impl IntoElement {
    let busy = computed(move || {
        let st = ui.review_state;
        st.refs_loading.get()
            || st.log_loading.get()
            || st.compare_loading.get()
            || git_ops::sync_pending(ui)
    });
    dynamic(move || {
        let is_busy = busy.get();
        let tip = if is_busy {
            "Synchronizing Git…"
        } else {
            "Refresh Git refs, log & diff"
        };
        match density {
            LayoutDensity::Full => canban_ui_kit::chrome::sync_action(
                Icon::Refresh,
                tip.into(),
                is_busy,
                is_busy,
                move |_| super::refresh(ui),
            )
            .into_element(),
            LayoutDensity::Compact => compact_icon_action_button(
                Icon::Refresh,
                if is_busy { ACCENT } else { MUTED },
                tip,
                is_busy,
                move || super::refresh(ui),
            )
            .into_element(),
        }
    })
}

pub fn render_refresh(ui: Ui) -> impl IntoElement {
    render_refresh_with_density(ui, LayoutDensity::Full)
}

fn compact_icon_action_button(
    ic: Icon,
    color: ThemeColor,
    tip: &'static str,
    disabled: bool,
    on_press: impl Fn() + 'static,
) -> View {
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(
            canban_ui_kit::press_target()
                .w(px(22.))
                .h(px(22.))
                .items_center()
                .justify_center()
                .rounded(px(RADIUS_SM))
                .bg(CLEAR)
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .disabled(disabled)
                .accessibility_label(tip)
                .on_press(move |_: &()| on_press())
                .child(icon_tinted(ic, color).w(px(12.5)).h(px(12.5))),
        )
}

fn compact_toggle_pill(
    active: Memo<bool>,
    a11y_label: impl Into<SharedString>,
    on_press: impl Fn() + 'static,
) -> nsh_base::ButtonElement {
    canban_ui_kit::press_target()
        .h(px(22.))
        .px_1p5()
        .flex_row()
        .items_center()
        .rounded(px(RADIUS_SM))
        .bg(move || if active.get() { SELECTED } else { CLEAR })
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label(a11y_label.into())
        .on_press(move |_: &()| on_press())
}

fn compact_toggle_label(text_val: impl Into<SharedString>, active: Memo<bool>) -> Text {
    label(text_val.into())
        .text_size(px(11.))
        .style_with(move |s| {
            s.font_weight(if active.get() {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active.get() { TEXT } else { MUTED })
        })
}

fn render_compare_controls_row(ui: Ui, density: LayoutDensity) -> impl IntoElement {
    let st = ui.review_state;
    when(
        move || st.compare_open.get() && st.mode.get() != "github_pr",
        move || {
            let swap_btn = compact_action("⇄", Variant::Quiet, move |_| {
                let base = st.base_ref.get_untracked();
                let compare = st.compare_ref.get_untracked();
                if !matches!(
                    compare.as_str(),
                    "UNCOMMITTED" | "WORKDIR" | "STAGED" | "UNSTAGED"
                ) {
                    select_git_pair(ui, compare, base);
                }
            })
            .accessibility_label(|| Some("Swap base and compare refs".into()))
            .disabled(move || {
                matches!(
                    st.compare_ref.get().as_str(),
                    "UNCOMMITTED" | "WORKDIR" | "STAGED" | "UNSTAGED"
                )
            });

            let dots_btn = compact_action(
                move || if st.three_dot.get() { "A...B" } else { "A..B" },
                Variant::Quiet,
                move |_| {
                    st.three_dot.update(|v| *v = !*v);
                    refresh_active_diff(ui, false);
                },
            )
            .disabled(move || {
                matches!(
                    st.compare_ref.get().as_str(),
                    "UNCOMMITTED" | "STAGED" | "UNSTAGED"
                )
            });

            match density {
                LayoutDensity::Compact => view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .px_2()
                    .py_1p5()
                    .border_t_1()
                    .border_color(BORDER)
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(render_ref_picker(ui, true))
                    .child(swap_btn)
                    .child(render_ref_picker(ui, false))
                    .child(dots_btn),
                LayoutDensity::Full => view()
                    .px_3()
                    .py_2()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(muted("Base"))
                    .child(render_ref_picker(ui, true))
                    .child(muted("→ Compare"))
                    .child(render_ref_picker(ui, false))
                    .child(swap_btn)
                    .child(dots_btn)
                    .child(chrome_button(
                        Icon::Close,
                        "Close Git comparison controls",
                        move |_| st.compare_open.set(false),
                    )),
            }
        },
    )
}

const COMMITS_AUTO_LOAD_THRESHOLD: f32 = 160.;

pub fn render_left_sidebar(ui: Ui) -> impl IntoElement {
    view()
        .w(px(244.))
        .flex_shrink_0()
        .min_h(px(0.))
        .border_r_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .child(render_commits(ui))
}

fn default_branch_from_refs(r: &Value) -> String {
    r["current_branch"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| r["default_branch"].as_str())
        .unwrap_or("HEAD")
        .to_owned()
}

fn log_branch(st: State) -> String {
    let branch = st.log_branch.get();
    if !branch.is_empty() {
        return branch;
    }
    st.refs_data.with(default_branch_from_refs)
}

fn log_branch_untracked(st: State) -> String {
    let branch = st.log_branch.get_untracked();
    if !branch.is_empty() {
        return branch;
    }
    st.refs_data.with_untracked(default_branch_from_refs)
}

fn maybe_auto_load_more_commits(ui: Ui, e: &ScrollEvent) {
    let st = ui.review_state;
    if !st.log_has_more.get_untracked() || st.log_loading.get_untracked() {
        return;
    }
    let viewport_h = e.size.height.0;
    let content_h = e.content_size.height.0;
    if viewport_h <= 0. || e.offset.y.0 <= 0. || content_h <= viewport_h {
        return;
    }
    let remaining = content_h - e.offset.y.0 - viewport_h;
    if remaining <= COMMITS_AUTO_LOAD_THRESHOLD {
        git_ops::load_branch_log(ui, log_branch_untracked(st), true);
    }
}

/// Mounted outside the changing sidebar rows: asynchronous reads never replace
/// the branch picker or either search field.
fn render_commits(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    let commits_scroll = element_ref();
    let last_commits_metrics = stored(Option::<ScrollEvent>::None);
    watch_scroll(
        move || commits_scroll.node(),
        move |e: &ScrollEvent| {
            last_commits_metrics.replace(Some(*e));
            maybe_auto_load_more_commits(ui, e);
        },
    );
    effect(move || {
        let has_more = st.log_has_more.get();
        let loading = st.log_loading.get();
        let _len = st.log_commits.with(Vec::len);
        if has_more
            && !loading
            && let Some(m) = last_commits_metrics.get()
        {
            untracked(|| maybe_auto_load_more_commits(ui, &m));
        }
    });
    let trigger = canban_ui_kit::press_target()
        .px_1p5()
        .py_0p5()
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(BORDER)
        .bg(INSET)
        .hover(|s| s.bg(CARD_HOVER))
        .flex_row()
        .items_center()
        .gap_1()
        .accessibility_label("Choose or type branch/ref for commit history")
        .child(icon(Icon::Branch).w(px(10.5)).h(px(10.5)))
        .child(
            label(move || {
                let branch = log_branch(st);
                if branch.chars().count() > 16 {
                    format!("{}…", branch.chars().take(14).collect::<String>())
                } else {
                    branch
                }
            })
            .font_family(MONO_FONT)
            .text_size(px(10.5)),
        )
        .child(icon(Icon::ChevronDown).w(px(10.)).h(px(10.)));
    let picker = search_popover(
        trigger,
        move || {
            st.refs_data
                .with(|r| build_log_ref_options(r, &log_branch(st)))
        },
        move |chosen| git_ops::select_log_branch(ui, chosen),
    )
    .loading(move || st.refs_loading.get())
    .placeholder("Search or type branch / ref…")
    .empty_text("No matching branches or tags")
    .custom_option(|q| {
        Some(
            PickerOption::new(q.to_owned(), format!("Use ref \"{q}\""))
                .detail("custom")
                .icon(Icon::Branch)
                .mono(true),
        )
    })
    .width(268.)
    .list_height(260.)
    .align(Align::End);
    let query = input::debounced(st.log_query, std::time::Duration::from_millis(150));
    let previous = stored(st.log_query.get_untracked());
    effect(move || {
        let q = query.get();
        if previous.with(|p| *p != q) {
            previous.replace(q);
            git_ops::load_branch_log(ui, log_branch(st), false);
        }
    });
    view()
        .flex_1()
        .min_h(px(0.))
        .child(
            view()
                .pt_2p5()
                .px_2p5()
                .pb_1p5()
                .gap_1p5()
                .border_b_1()
                .border_color(BORDER)
                .child(
                    view()
                        .px_1p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            muted("Commits")
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(picker),
                )
                .child(
                    view().px_1().child(
                        field(st.log_query, "Filter commits or SHA…")
                            .min_h(px(28.))
                            .px_2()
                            .py_1()
                            .text_size(px(11.5))
                            .on_submit(move |_: &str| {
                                git_ops::load_branch_log(ui, log_branch_untracked(st), false)
                            }),
                    ),
                )
                .child(dynamic(move || {
                    let count = st
                        .refs_data
                        .with(|v| v["dirty_count"].as_u64().unwrap_or(0));
                    sidebar_row(
                        "Uncommitted",
                        count.to_string(),
                        st.mode.get() == "git"
                            && matches!(
                                st.compare_ref.get().as_str(),
                                "UNCOMMITTED" | "WORKDIR" | "STAGED" | "UNSTAGED"
                            ),
                        move || {
                            st.compare_open.set(false);
                            select_git_pair(ui, "HEAD", "UNCOMMITTED");
                        },
                    )
                })),
        )
        .child(pull_refresh_scroll(
            scroll()
                .label("Git commits list")
                .on_scroll(move |e: &ScrollEvent| {
                    last_commits_metrics.replace(Some(*e));
                    maybe_auto_load_more_commits(ui, e);
                })
                .child(
                    view()
                        .px_2p5()
                        .py_1p5()
                        .child(dynamic(move || render_commit_rows(ui))),
                ),
            commits_scroll,
            move || {
                st.pull_refresh
                    .is_refreshing(super::PullRefreshTarget::Commits)
            },
            move || git_ops::pull_refresh(ui, super::PullRefreshTarget::Commits),
        ))
}

fn render_commit_rows(ui: Ui) -> AnyElement {
    let st = ui.review_state;
    let display_commits = st.log_commits.get();
    let loading = st.log_loading.get();
    if display_commits.is_empty() {
        return view()
            .px_2()
            .py_1p5()
            .child(
                muted(if loading {
                    "Loading commits…"
                } else {
                    "No matching commits"
                })
                .text_size(px(11.)),
            )
            .into_element();
    }
    let mode = st.mode.get();
    let selected = st.compare_ref.get();
    let mut rows = view().gap_0p5();
    for cm in display_commits {
        let sha = cm["sha"].as_str().unwrap_or("").to_owned();
        if sha.is_empty() {
            continue;
        }
        let short = cm["short_sha"].as_str().unwrap_or("").to_owned();
        let subject = cm["subject"].as_str().unwrap_or("").to_owned();
        let time = cm["relative_time"].as_str().unwrap_or("").to_owned();
        rows = rows.child(sidebar_commit_row(
            short,
            subject,
            time,
            mode == "git" && selected == sha,
            move || {
                git_ops::select_single_commit(ui, sha.clone(), 0, false);
            },
        ));
    }
    if st.log_has_more.get() {
        rows = rows.child(
            view().pt_1().px_1().child(
                compact_action(
                    if loading {
                        "Loading…"
                    } else {
                        "Load more commits…"
                    },
                    Variant::Quiet,
                    move |_| git_ops::load_branch_log(ui, log_branch(st), true),
                )
                .disabled(move || st.log_loading.get()),
            ),
        );
    }
    rows.into_element()
}

fn sidebar_row(
    title: impl Into<SharedString>,
    meta: String,
    selected: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let title_str = title.into();
    canban_ui_kit::press_target()
        .w_full()
        .min_h(px(28.))
        .px_2()
        .py_1()
        .rounded(px(RADIUS_SM))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .bg(if selected { SELECTED } else { CLEAR })
        .hover(|s| s.bg(if selected { SELECTED } else { CARD_HOVER }))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move |_: &()| on_click())
        .child(
            label(title_str)
                .text_size(px(12.))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .truncate()
                .flex_1()
                .min_w(px(0.)),
        )
        .child(muted(meta).text_size(px(10.5)).flex_shrink_0())
}

fn sidebar_commit_row(
    short_sha: String,
    subject: String,
    rel_time: String,
    selected: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let a11y = format!("Inspect commit {short_sha}");
    view()
        .tooltip(hint_tooltip(format!(
            "{short_sha} · {subject} ({rel_time})"
        )))
        .child(
            canban_ui_kit::press_target()
                .w_full()
                .min_h(px(27.))
                .px_2()
                .py_0p5()
                .rounded(px(RADIUS_SM))
                .flex_row()
                .items_center()
                .gap_1p5()
                .bg(if selected { SELECTED } else { CLEAR })
                .hover(|s| s.bg(if selected { SELECTED } else { CARD_HOVER }))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(a11y)
                .on_press(move |_: &()| on_click())
                .child(
                    label(short_sha)
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(ACCENT)
                        .flex_shrink_0(),
                )
                .child(
                    label(subject)
                        .text_size(px(11.5))
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                ),
        )
}

fn build_log_ref_options(refs: &Value, current_selected: &str) -> Vec<PickerOption> {
    let branches = refs["branches"].as_array().cloned().unwrap_or_default();
    let tags = refs["tags"].as_array().cloned().unwrap_or_default();
    let mut options = Vec::new();

    for br in branches {
        let name = br["name"].as_str().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let is_remote = br["remote"].as_bool().unwrap_or(false) || name.starts_with("origin/");
        let is_cur = br["is_current"].as_bool().unwrap_or(false);
        let is_def = br["is_default"].as_bool().unwrap_or(false);
        let short = br["short_sha"].as_str().unwrap_or("").to_owned();
        let detail = if is_cur {
            "current".to_owned()
        } else if is_def {
            "default".to_owned()
        } else {
            short.clone()
        };
        let grp = if is_remote {
            "Remote Branches"
        } else {
            "Branches"
        };
        options.push(
            PickerOption::new(name.clone(), name)
                .group(grp)
                .detail(detail)
                .icon(Icon::Branch)
                .mono(true)
                .selected(current_selected == br["name"].as_str().unwrap_or(""))
                .keywords([short]),
        );
    }

    for tg in tags {
        let name = tg["name"].as_str().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let short = tg["short_sha"].as_str().unwrap_or("").to_owned();
        options.push(
            PickerOption::new(name.clone(), name.clone())
                .group("Tags")
                .detail(short.clone())
                .mono(true)
                .selected(current_selected == name)
                .keywords([short, "tag".into()]),
        );
    }

    options
}

pub(crate) fn build_git_ref_options(
    refs: &Value,
    is_base: bool,
    current_val: &str,
) -> Vec<PickerOption> {
    let dirty_count = refs["dirty_count"].as_u64().unwrap_or(0);
    let staged_count = refs["staged_count"].as_u64().unwrap_or(0);
    let branches = refs["branches"].as_array().cloned().unwrap_or_default();
    let tags = refs["tags"].as_array().cloned().unwrap_or_default();
    let commits = refs["commits"].as_array().cloned().unwrap_or_default();

    let mut options = Vec::new();

    if !is_base {
        options.push(
            PickerOption::new("UNCOMMITTED", "Uncommitted")
                .group("Workspace")
                .detail("staged + unstaged")
                .icon(Icon::Edit)
                .selected(current_val == "UNCOMMITTED"),
        );
        options.push(
            PickerOption::new("WORKDIR", "Working tree")
                .group("Workspace")
                .detail(if dirty_count > 0 {
                    format!("{dirty_count} uncommitted")
                } else {
                    "clean".into()
                })
                .icon(Icon::Edit)
                .selected(current_val.is_empty() || current_val == "WORKDIR")
                .keywords(["workdir", "uncommitted", "dirty", "working"]),
        );
        options.push(
            PickerOption::new("STAGED", "Staged changes")
                .group("Workspace")
                .detail(if staged_count > 0 {
                    format!("{staged_count} staged")
                } else {
                    "index".into()
                })
                .icon(Icon::Check)
                .selected(current_val == "STAGED")
                .keywords(["staged", "index", "cached"]),
        );
        options.push(
            PickerOption::new("UNSTAGED", "Unstaged changes")
                .group("Workspace")
                .detail("working tree")
                .icon(Icon::Compare)
                .selected(current_val == "UNSTAGED")
                .keywords(["unstaged", "modified"]),
        );
    } else {
        options.push(
            PickerOption::new("HEAD", "HEAD")
                .group("Shortcuts")
                .detail("current commit")
                .icon(Icon::History)
                .mono(true)
                .selected(current_val == "HEAD")
                .keywords(["head", "latest"]),
        );
        options.push(
            PickerOption::new("HEAD~1", "HEAD~1")
                .group("Shortcuts")
                .detail("previous commit")
                .icon(Icon::History)
                .mono(true)
                .selected(current_val == "HEAD~1")
                .keywords(["parent", "last", "previous"]),
        );
    }

    for br in branches {
        let name = br["name"].as_str().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let is_remote = br["remote"].as_bool().unwrap_or(false) || name.starts_with("origin/");
        let is_cur = br["is_current"].as_bool().unwrap_or(false);
        let is_def = br["is_default"].as_bool().unwrap_or(false);
        let short = br["short_sha"].as_str().unwrap_or("").to_owned();
        let ahead = br["ahead"].as_u64().unwrap_or(0);
        let behind = br["behind"].as_u64().unwrap_or(0);
        let sync_tag = match (ahead > 0, behind > 0) {
            (true, true) => format!("↑{ahead} ↓{behind}"),
            (true, false) => format!("↑{ahead}"),
            (false, true) => format!("↓{behind}"),
            (false, false) => String::new(),
        };
        let detail = if !sync_tag.is_empty() {
            sync_tag
        } else if is_cur {
            "current".to_owned()
        } else if is_def {
            "default".to_owned()
        } else {
            short.clone()
        };
        let grp = if is_remote {
            "Remote Branches"
        } else {
            "Branches"
        };
        options.push(
            PickerOption::new(name.clone(), name.clone())
                .group(grp)
                .detail(detail)
                .icon(Icon::Branch)
                .mono(true)
                .selected(current_val == name)
                .keywords([short]),
        );
    }

    for tg in tags {
        let name = tg["name"].as_str().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let short = tg["short_sha"].as_str().unwrap_or("").to_owned();
        options.push(
            PickerOption::new(name.clone(), name.clone())
                .group("Tags")
                .detail(short.clone())
                .mono(true)
                .selected(current_val == name)
                .keywords([short, "tag".into()]),
        );
    }

    for cm in commits {
        let sha = cm["sha"].as_str().unwrap_or("").to_owned();
        if sha.is_empty() {
            continue;
        }
        let short = cm["short_sha"].as_str().unwrap_or("").to_owned();
        let subj: String = cm["subject"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(40)
            .collect();
        options.push(
            PickerOption::new(sha.clone(), format!("{short} · {subj}"))
                .group("Recent Commits")
                .icon(Icon::History)
                .selected(current_val == sha || (!short.is_empty() && current_val == short))
                .keywords([sha, short]),
        );
    }

    options
}

fn render_ref_picker(ui: Ui, is_base: bool) -> impl IntoElement {
    let st = ui.review_state;
    let is_compact = st.compact.get_untracked();

    let mut trigger = canban_ui_kit::press_target()
        .h(px(if is_compact { 24. } else { 28. }))
        .px(px(if is_compact { 8. } else { 10. }))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(BORDER)
        .bg(INSET)
        .hover(|s| s.bg(CARD_HOVER))
        .flex_row()
        .items_center()
        .gap_1()
        .accessibility_label(if is_base {
            "Choose or type Base (target) branch or ref"
        } else {
            "Choose or type Compare (source) branch, ref, or Working tree"
        })
        .child(icon(Icon::Branch).w(px(11.)).h(px(11.)).flex_shrink_0())
        .child(
            label(move || {
                if is_base {
                    let b = st.base_ref.get();
                    if b.chars().count() > 18 && !b.contains('/') {
                        let s: String = b.chars().take(10).collect();
                        format!("{s}…")
                    } else if b.is_empty() {
                        "main".into()
                    } else {
                        b
                    }
                } else {
                    let c = st.compare_ref.get();
                    match c.as_str() {
                        "UNCOMMITTED" => "Uncommitted".into(),
                        "" | "WORKDIR" => "Working tree".into(),
                        "STAGED" => "Staged".into(),
                        "UNSTAGED" => "Unstaged".into(),
                        other if other.chars().count() > 18 && !other.contains('/') => {
                            let s: String = other.chars().take(10).collect();
                            format!("{s}…")
                        }
                        other => other.to_owned(),
                    }
                }
            })
            .font_family(MONO_FONT)
            .text_size(px(if is_compact { 11. } else { 11.5 }))
            .font_weight(FontWeight::MEDIUM)
            .truncate()
            .min_w(px(0.)),
        )
        .child(
            icon(Icon::ChevronDown)
                .w(px(10.5))
                .h(px(10.5))
                .flex_shrink_0(),
        );
    if is_compact {
        trigger = trigger.max_w(px(128.)).overflow_hidden();
    }

    search_popover(
        trigger,
        move || {
            let refs = st.refs_data.get();
            let cur = if is_base {
                st.base_ref.get()
            } else {
                st.compare_ref.get()
            };
            build_git_ref_options(&refs, is_base, &cur)
        },
        move |chosen| {
            if is_base {
                let compare = st.compare_ref.get_untracked();
                select_git_pair(
                    ui,
                    chosen,
                    if compare == "UNCOMMITTED" {
                        "WORKDIR".into()
                    } else {
                        compare
                    },
                );
            } else {
                let cur_b = st.base_ref.get_untracked();
                let b = match chosen.as_str() {
                    "UNCOMMITTED" => "HEAD".into(),
                    "WORKDIR" | "STAGED" => {
                        if cur_b.is_empty() {
                            "HEAD".into()
                        } else {
                            cur_b
                        }
                    }
                    "UNSTAGED" => "HEAD".into(),
                    other => {
                        if cur_b.is_empty() {
                            if other.len() >= 7 && other.chars().all(|ch| ch.is_ascii_hexdigit()) {
                                format!("{other}~1")
                            } else {
                                st.refs_data.with_untracked(|v| {
                                    v["default_base_ref"]
                                        .as_str()
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            v["default_branch"].as_str().filter(|s| !s.is_empty())
                                        })
                                        .unwrap_or("main")
                                        .to_owned()
                                })
                            }
                        } else {
                            cur_b
                        }
                    }
                };
                select_git_pair(ui, b, chosen);
            }
        },
    )
    .placeholder(if is_base {
        "Search or type base branch, tag, SHA, HEAD~2…"
    } else {
        "Search or type compare branch, SHA, WORKDIR…"
    })
    .empty_text("No matching Git refs")
    .custom_option(|q| {
        Some(
            PickerOption::new(q.to_owned(), format!("Use ref \"{q}\""))
                .detail("custom")
                .icon(Icon::Branch)
                .mono(true),
        )
    })
    .width(if is_compact { 260. } else { 320. })
    .list_height(if is_compact { 240. } else { 300. })
}

pub fn repository_picker(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    when(
        move || st.repository_picker.get(),
        move || {
            let hosts = crate::hosts::effective_hosts(ui);
            let current_host = super::git_host(ui);
            let initial = hosts
                .iter()
                .find(|h| h.id == current_host && h.is_connected())
                .or_else(|| hosts.iter().find(|h| h.is_connected()))
                .map(|h| h.id.clone())
                .unwrap_or(current_host);
            let host = signal(initial);
            let directory = signal(String::new());
            let busy = signal(false);
            let error = signal(String::new());
            let close = move || st.repository_picker.set(false);
            let open = move || {
                if busy.get_untracked() {
                    return;
                }
                let host_id = host.get_untracked();
                let path = directory.get_untracked();
                if path.trim().is_empty() {
                    return;
                }
                busy.set(true);
                error.set(String::new());
                ui.spawn(async move {
                    let params = json!({"host_id":host_id, "repository_path":path});
                    let result = ui.call_in_window("git.open", params, String::new()).await;
                    if busy.try_get().is_none() || !st.repository_picker.get_untracked() {
                        return;
                    }
                    busy.set(false);
                    match result {
                        Ok(value) => {
                            if let Some(root) = value["cwd"].as_str() {
                                close();
                                super::open_repository(
                                    ui,
                                    super::RepositoryLocation {
                                        host_id,
                                        root: root.to_owned(),
                                    },
                                );
                            } else {
                                error.set("Git worktree path is unavailable".into());
                            }
                        }
                        Err(e) => error.set(format!("{e:#}")),
                    }
                });
            };

            nsh_base::dialog()
                .animation(canban_ui_kit::motion::modal)
                .close_on_escape(true)
                .close_on_backdrop_press(true)
                .on_cancel(close)
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x00000055))
                        .child(
                            panel()
                                .w(px(500.))
                                .max_w(Percentage(0.95))
                                .gap_3()
                                .child(
                                    label("Open Git Repository").font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(when(move || hosts.len() > 1, {
                                    let hosts = crate::hosts::effective_hosts(ui);
                                    move || {
                                        segmented().children(hosts.iter().map(|entry| {
                                            let pick = entry.id.clone();
                                            let selected = pick.clone();
                                            let enabled = entry.is_connected();
                                            compact_segment(
                                                entry.name.clone(),
                                                Some(Icon::Server),
                                                move || host.get() == selected,
                                                move |_| {
                                                    if enabled
                                                        && !busy.get_untracked()
                                                        && host.get_untracked() != pick
                                                    {
                                                        host.set(pick.clone());
                                                        directory.set(String::new());
                                                        error.set(String::new());
                                                    }
                                                },
                                            )
                                        }))
                                    }
                                }))
                                .child(crate::projects::directory_picker_for_host(
                                    ui, host, directory,
                                ))
                                .child(when(
                                    move || !error.get().is_empty(),
                                    move || notice(error.get(), Tone::Danger),
                                ))
                                .child(
                                    view()
                                        .flex_row()
                                        .justify_end()
                                        .gap_2()
                                        .child(action("Cancel", Variant::Quiet, move |_| close()))
                                        .child(
                                            action("Open", Variant::Primary, move |_| open())
                                                .disabled(move || {
                                                    busy.get()
                                                        || directory.with(|d| d.trim().is_empty())
                                                }),
                                        ),
                                ),
                        ),
                )
        },
    )
}

/// Returns `(base_ref, is_non_default_branch)` for compact branch diff controls, preferring
/// the repository's upstream/remote default ref (`default_base_ref`, e.g. `upstream/develop`
/// or `origin/main`) over legacy `project.target_branch`.
pub(crate) fn compact_branch_base(ui: Ui) -> Option<(String, bool)> {
    let st = ui.review_state;
    let (current_branch, default_branch, default_base_ref) = st.refs_data.with(|r| {
        (
            r["current_branch"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            r["default_branch"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            r["default_base_ref"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        )
    });
    let base = default_base_ref.or_else(|| default_branch.clone())?;
    let on_non_default = current_branch.as_deref().is_some_and(|cur| {
        cur != base.as_str() && default_branch.as_deref().is_none_or(|def| cur != def)
    });
    on_non_default.then_some((base, true))
}

fn is_single_commit_ref(base_ref: &str, compare_ref: &str) -> bool {
    !compare_ref.is_empty()
        && !matches!(
            compare_ref,
            "UNCOMMITTED" | "WORKDIR" | "STAGED" | "UNSTAGED" | "HEAD"
        )
        && (base_ref.ends_with("~1")
            || base_ref.contains('^')
            || (compare_ref.len() >= 7
                && compare_ref.len() <= 40
                && compare_ref.bytes().all(|b| b.is_ascii_hexdigit())))
}

/// Compact Commits panel for the Right Workbench `Diff` tab:
/// - `as_left_column = true` (`>= 780px`): renders as a 220px left sidebar column.
/// - `as_left_column = false` (`< 780px`): renders as a collapsible top drawer (`h 240px`).
pub(super) fn render_compact_commits_panel(ui: Ui, as_left_column: bool) -> impl IntoElement {
    let base = view()
        .flex_shrink_0()
        .flex_col()
        .min_h(px(0.))
        .bg(SURFACE)
        .overflow_hidden()
        .label("Compact commits panel")
        .child(render_commits(ui));
    if as_left_column {
        base.w(px(220.)).h_full().border_r_1().border_color(BORDER)
    } else {
        base.w_full().h(px(240.)).border_b_1().border_color(BORDER)
    }
}

/// Single-line active commit context strip rendered above the compact Diff when inspecting a commit.
pub(super) fn render_compact_active_commit_bar(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    dynamic(move || {
        if !st.compact.get() || st.mode.get() != "git" || st.three_dot.get() {
            return view().into_element();
        }
        let base_ref = st.base_ref.get();
        let compare_ref = st.compare_ref.get();
        if !is_single_commit_ref(&base_ref, &compare_ref) {
            return view().into_element();
        }
        let (short_sha, subject) = st.log_commits.with(|list| {
            list.iter()
                .find(|c| c["sha"].as_str() == Some(compare_ref.as_str()))
                .map(|c| {
                    let s = c["short_sha"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| compare_ref.chars().take(8).collect());
                    let subj = c["subject"].as_str().unwrap_or("").to_owned();
                    (s, subj)
                })
                .unwrap_or_else(|| (compare_ref.chars().take(8).collect(), String::new()))
        });
        view()
            .w_full()
            .min_w(px(0.))
            .h(px(26.))
            .px_2()
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5()
            .bg(INSET)
            .border_b_1()
            .border_color(BORDER)
            .label("Active commit banner")
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .overflow_hidden()
                    .child(
                        label(short_sha)
                            .font_family(MONO_FONT)
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ACCENT)
                            .flex_shrink_0(),
                    )
                    .children(
                        (!subject.is_empty())
                            .then(|| muted(subject).text_size(px(11.)).truncate().min_w(px(0.))),
                    ),
            )
            .child(
                compact_action("Working", Variant::Quiet, move |_| {
                    st.compare_open.set(false);
                    st.three_dot.set(false);
                    select_git_pair(ui, "HEAD", "UNCOMMITTED");
                })
                .accessibility_label("Return to working tree diff"),
            )
            .into_element()
    })
}

pub fn render_compact_top_bar(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    let file_count = computed(move || {
        st.compare_data
            .with(|d| d["files"].as_array().map_or(0, Vec::len))
    });
    let all_collapsed = computed(move || {
        let keys: Vec<String> = st.compare_data.with(|d| {
            d["files"]
                .as_array()
                .into_iter()
                .flatten()
                .map(super::model::file_key)
                .collect()
        });
        !keys.is_empty()
            && st
                .collapsed_files
                .with(|set| keys.iter().all(|k| set.contains(k)))
    });
    let branch_base = computed(move || compact_branch_base(ui));

    let working_active = computed(move || {
        st.mode.get() == "git"
            && matches!(
                st.compare_ref.get().as_str(),
                "" | "UNCOMMITTED" | "STAGED" | "UNSTAGED"
            )
            && matches!(st.base_ref.get().as_str(), "" | "HEAD")
    });

    let working_btn = compact_toggle_pill(working_active, "Working tree diff", move || {
        st.compare_open.set(false);
        st.three_dot.set(false);
        select_git_pair(ui, "HEAD", "UNCOMMITTED");
    })
    .flex_shrink_0()
    .justify_center()
    .child(compact_toggle_label("Working", working_active));

    let branch_btn = dynamic(move || {
        if st.mode.get() == "github_pr" {
            return view().into_element();
        }
        let default_base = st.refs_data.with(|refs| {
            refs["default_base_ref"]
                .as_str()
                .or_else(|| refs["default_branch"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let cur_branch_base = branch_base.get();
        let has_branches = st
            .refs_data
            .with(|refs| refs["branches"].as_array().is_some_and(|a| !a.is_empty()));
        if cur_branch_base.is_none() && (!has_branches || default_base.is_none()) {
            return view().into_element();
        }
        let is_active = computed(move || {
            st.mode.get() == "git"
                && st.three_dot.get()
                && !st.compare_ref.get().is_empty()
                && !matches!(
                    st.compare_ref.get().as_str(),
                    "UNCOMMITTED" | "STAGED" | "UNSTAGED"
                )
        });
        let pill_label = computed(move || {
            if is_active.get() {
                let cmp = st.compare_ref.get();
                if cmp == "WORKDIR" {
                    st.base_ref.get()
                } else {
                    cmp
                }
            } else {
                "Branch".to_owned()
            }
        });
        let trigger = press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .h(px(22.))
            .px_1p5()
            .max_w(px(92.))
            .overflow_hidden()
            .flex_shrink(1.)
            .rounded(px(RADIUS_SM))
            .flex_row()
            .items_center()
            .gap_1()
            .bg(move || if is_active.get() { SELECTED } else { CLEAR })
            .hover(|s| s.bg(INSET))
            .focus(|s| s.bg(INSET))
            .accessibility_label("Diff branch")
            .tooltip(
                hint_tooltip("Compare any local or remote branch").placement(Placement::Bottom),
            )
            .child(
                icon_tinted(
                    Icon::Branch,
                    move || if is_active.get() { ACCENT } else { MUTED },
                )
                .w(px(10.5))
                .h(px(10.5))
                .flex_shrink_0(),
            )
            .child(
                text(move || pill_label.get())
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || if is_active.get() { ACCENT } else { MUTED })
                    .truncate()
                    .min_w(px(0.)),
            )
            .child(
                icon_tinted(Icon::ChevronDown, move || {
                    if is_active.get() { ACCENT } else { MUTED }
                })
                .w(px(9.5))
                .h(px(9.5))
                .flex_shrink_0(),
            );

        let cur_branch_base_opts = cur_branch_base.clone();
        let default_base_opts = default_base.clone();
        let cur_branch_base_sel = cur_branch_base;
        let default_base_sel = default_base;

        search_popover(
            trigger,
            move || {
                let mut opts = Vec::new();
                let active_cmp = st.compare_ref.get_untracked();
                let active_three = st.three_dot.get_untracked();
                if let Some((ref base, _)) = cur_branch_base_opts {
                    opts.push(
                        PickerOption::new("__WORKDIR__", format!("Current ({base}...WORKDIR)"))
                            .icon(Icon::Branch)
                            .selected(active_three && active_cmp == "WORKDIR")
                            .keywords(["current", "workdir", base.as_str()]),
                    );
                }
                let base_filter = default_base_opts.as_deref().unwrap_or("");
                st.refs_data.with_untracked(|refs| {
                    if let Some(arr) = refs["branches"].as_array() {
                        for item in arr {
                            let Some(name) = item["name"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            if name == base_filter {
                                continue;
                            }
                            let is_remote = item["kind"].as_str() == Some("remote");
                            let detail = if is_remote { "remote" } else { "local" };
                            opts.push(
                                PickerOption::new(name, name)
                                    .detail(detail)
                                    .icon(Icon::Branch)
                                    .selected(active_three && active_cmp == name)
                                    .keywords([name, detail]),
                            );
                        }
                    }
                });
                opts
            },
            move |selected| {
                if selected == "__WORKDIR__" {
                    if let Some((ref base, _)) = cur_branch_base_sel
                        && !base.trim().is_empty()
                    {
                        batch(|| {
                            st.compare_open.set(false);
                            st.compact_commits_open.set(false);
                            st.three_dot.set(true);
                        });
                        select_git_pair(ui, base.clone(), "WORKDIR");
                    }
                } else if let Some(ref base) = default_base_sel
                    && !base.trim().is_empty()
                {
                    batch(|| {
                        st.compare_open.set(false);
                        st.compact_commits_open.set(false);
                        st.three_dot.set(true);
                    });
                    select_git_pair(ui, base.clone(), selected);
                }
            },
        )
        .loading(move || st.refs_loading.get())
        .align(Align::Start)
        .placeholder("Filter branches…")
        .empty_text("No branches")
        .width(268.)
        .list_height(260.)
        .into_element()
    });

    let commits_btn = when(
        move || st.mode.get() != "github_pr",
        move || {
            let commits_active = computed(move || {
                st.compact_commits_open.get()
                    || (st.mode.get() == "git"
                        && !st.three_dot.get()
                        && is_single_commit_ref(&st.base_ref.get(), &st.compare_ref.get()))
            });
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Browse commit history").placement(Placement::Bottom))
                .child(
                    compact_toggle_pill(commits_active, "Toggle commits", move || {
                        let next = !st.compact_commits_open.get_untracked();
                        st.compact_commits_open.set(next);
                        if next {
                            st.compare_open.set(false);
                            if !st.compact_wide.get_untracked() {
                                st.sidebar_open.set(false);
                            }
                            if !st.log_loading.get_untracked()
                                && st.log_commits.with_untracked(Vec::is_empty)
                            {
                                git_ops::load_branch_log(ui, log_branch_untracked(st), false);
                            }
                        }
                    })
                    .child(compact_toggle_label("Commits", commits_active)),
                )
        },
    );

    let compare_btn = when(
        move || st.mode.get() != "github_pr",
        move || {
            let cmp_open = computed(move || st.compare_open.get());
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Compare refs").placement(Placement::Bottom))
                .child(
                    compact_toggle_pill(cmp_open, "Compare refs", move || {
                        super::toggle_comparison(ui)
                    })
                    .gap_0p5()
                    .child(compact_toggle_label("Compare", cmp_open))
                    .child(
                        icon_tinted(Icon::ChevronDown, move || {
                            if cmp_open.get() { ACCENT } else { MUTED }
                        })
                        .w(px(10.))
                        .h(px(10.)),
                    ),
                )
        },
    );

    let files_btn = {
        let files_open = computed(move || st.sidebar_open.get());
        view()
            .flex_shrink_0()
            .tooltip(hint_tooltip("Toggle changed files").placement(Placement::Bottom))
            .child(
                compact_toggle_pill(files_open, "Toggle changed files", move || {
                    let next = !st.sidebar_open.get_untracked();
                    st.sidebar_open.set(next);
                    if next && !st.compact_wide.get_untracked() {
                        st.compact_commits_open.set(false);
                    }
                })
                .gap_1()
                .child(compact_toggle_label("Files", files_open))
                .child(dynamic(move || {
                    let count = file_count.get();
                    if count == 0 {
                        view().into_element()
                    } else {
                        view()
                            .min_w(px(16.))
                            .h(px(15.))
                            .px_1()
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .items_center()
                            .justify_center()
                            .child(
                                text(count.to_string())
                                    .font_family(MONO_FONT)
                                    .tabular_nums()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if files_open.get() { ACCENT } else { MUTED }),
                            )
                            .into_element()
                    }
                })),
            )
    };

    let ask_reviewer_state = computed(move || {
        let card_id = match st.active_draft_scope.get() {
            Some(super::model::ReviewDraftScope::Card { card_id, .. }) => card_id,
            _ => return None,
        };
        ui.snapshot.with(|s| {
            let card = s.cards.iter().find(|c| c.id == card_id)?;
            let active = super::active_review_run(s, &card_id);
            if active.is_none() && (!card.active() || card.resolved()) {
                return None;
            }
            let (author, started) = active.unwrap_or_else(|| (String::new(), None));
            Some((
                card_id,
                started.is_some() || !author.is_empty(),
                author,
                started,
            ))
        })
    });

    let ask_reviewer_btn = dynamic(move || {
        let Some((card_id, is_reviewing, author_lbl, started_at)) = ask_reviewer_state.get() else {
            return view().into_element();
        };
        let cid_quick = card_id.clone();
        let cid_menu = card_id.clone();
        let cid_cancel = card_id.clone();
        let default_pref = super::resolved_default_reviewer_target(ui, Some(&card_id));
        let default_label = super::reviewer_target_display_label(ui, &default_pref);
        let tip = format!("Ask Reviewer ({default_label})");
        split_action_button("Reviewer", Variant::Secondary, move |_| {
            super::ask_reviewer(ui, &cid_quick, None, None);
        })
        .compact()
        .height(22.)
        .radius(RADIUS_SM)
        .bg(INSET)
        .icon(Icon::Eye)
        .icon_color(ACCENT)
        .primary_a11y(tip.clone())
        .primary_tooltip(move || tip.clone().into(), Placement::Bottom)
        .dynamic_label(move || {
            if ui.is_method_pending("review.ask") {
                "Starting…".into()
            } else {
                "Reviewer".into()
            }
        })
        .dynamic_running(
            move || {
                let elapsed = started_at
                    .map(|t| {
                        crate::components::activity::compact_duration(
                            ui.runtime_clock.get().saturating_sub(t),
                        )
                    })
                    .unwrap_or_default();
                if elapsed.is_empty() {
                    if author_lbl.trim().is_empty() {
                        "Reviewing".into()
                    } else {
                        author_lbl.clone().into()
                    }
                } else {
                    elapsed.into()
                }
            },
            move || is_reviewing,
        )
        .running_live_dot()
        .disabled(move || ui.is_method_pending("review.ask"))
        .on_cancel("Cancel Ask Reviewer", move |_| {
            super::cancel_ask_reviewer(ui, &cid_cancel, None);
        })
        .chevron_icon()
        .menu("Choose reviewer", move |_| {
            let items = build_reviewer_menu_items(ui, &cid_menu);
            if !items.is_empty() {
                ui.spawn(async move {
                    let _ = nsh_core::element::desktop::popup_menu(items).await;
                });
            }
        })
        .into_element()
    });

    let fold_all_btn = dynamic(move || {
        let collapsed = all_collapsed.get();
        let has_files = file_count.get() > 0;
        let tip = if collapsed {
            "Expand all files"
        } else {
            "Collapse all files"
        };
        compact_icon_action_button(
            if collapsed {
                Icon::Expand
            } else {
                Icon::Collapse
            },
            MUTED,
            tip,
            !has_files,
            move || super::toggle_fold_all(ui),
        )
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_shrink_0()
        .border_b_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .child(
            toolbar_strip()
                .height(32.)
                .padding_x(SPACE_SM)
                .padding_y(0.)
                .gap(SPACE_XS)
                .left_gap(2.)
                .right_gap(2.)
                .clip()
                .borderless()
                .left(working_btn)
                .left(branch_btn)
                .left(commits_btn)
                .left(compare_btn)
                .right(ask_reviewer_btn)
                .right(files_btn)
                .right(fold_all_btn)
                .right(render_refresh_with_density(ui, LayoutDensity::Compact)),
        )
        .child(render_compare_controls_row(ui, LayoutDensity::Compact))
}

pub fn render_top_bar(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    let project_anchor = element_ref();
    view()
        .border_b_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .child(
            view()
                .min_h(px(42.))
                .px_3()
                .py_1p5()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(chrome_button(
                            Icon::Sidebar,
                            "Toggle Git sidebar",
                            move |_| st.sidebar_open.update(|v| *v = !*v),
                        ))
                        .child(
                            canban_ui_kit::press_target()
                                .element_ref(&project_anchor)
                                .min_w(px(0.))
                                .max_w(px(220.))
                                .overflow_hidden()
                                .h(px(28.))
                                .px_2p5()
                                .rounded(px(RADIUS))
                                .border_1()
                                .border_color(BORDER)
                                .bg(INSET)
                                .hover(|s| s.bg(CARD_HOVER))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Select project or repository")
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(icon(Icon::Projects).w(px(12.)).h(px(12.)).flex_shrink_0())
                                .child(
                                    label(move || {
                                        if st.repository.with(Option::is_some) {
                                            return "Repository".to_owned();
                                        }
                                        ui.current_project()
                                            .map(|p| {
                                                ui.snapshot.with(|s| {
                                                    let name = s.project_display_name(&p.id);
                                                    if s.is_host_offline(s.project_host(&p.id)) {
                                                        format!("{name} (offline)")
                                                    } else {
                                                        name
                                                    }
                                                })
                                            })
                                            .unwrap_or_else(|| "Open Git…".into())
                                    })
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .min_w(px(0.)),
                                )
                                .child(
                                    icon(Icon::ChevronDown)
                                        .w(px(11.))
                                        .h(px(11.))
                                        .flex_shrink_0(),
                                )
                                .on_press(move |_: &()| {
                                    let entries = ui.snapshot.with_untracked(|s| {
                                        let has_remote = s.has_remote_hosts();
                                        let mut rows = s
                                            .projects
                                            .iter()
                                            .map(|p| {
                                                let hid = s.project_host(&p.id).to_owned();
                                                let host_name =
                                                    s.host_display_name(&hid).to_owned();
                                                let offline = s.is_host_offline(&hid);
                                                let label = if has_remote {
                                                    if offline {
                                                        format!("{} (offline)", p.name)
                                                    } else {
                                                        p.name.clone()
                                                    }
                                                } else {
                                                    p.name.clone()
                                                };
                                                (p.id.clone(), hid, host_name, label, has_remote)
                                            })
                                            .collect::<Vec<_>>();
                                        rows.sort_by(|a, b| {
                                            (a.1 != "local")
                                                .cmp(&(b.1 != "local"))
                                                .then_with(|| a.2.cmp(&b.2))
                                        });
                                        rows
                                    });
                                    let cur_pid = if st.repository.with_untracked(Option::is_some) {
                                        String::new()
                                    } else {
                                        ui.project.get_untracked()
                                    };
                                    ui.spawn(async move {
                                        let mut items = vec![
                                            MenuItem::new("Open Repository…")
                                                .on_select(move || st.repository_picker.set(true)),
                                        ];
                                        if !entries.is_empty() {
                                            items.push(MenuItem::separator());
                                        }
                                        let mut last_host: Option<String> = None;
                                        for (pid, hid, host_name, proj_label, grouped) in entries {
                                            if grouped && last_host.as_deref() != Some(hid.as_str())
                                            {
                                                if last_host.is_some() {
                                                    items.push(MenuItem::separator());
                                                }
                                                items.push(MenuItem::new(host_name).disabled(true));
                                                last_host = Some(hid);
                                            }
                                            let is_cur = cur_pid == pid;
                                            let prefix = if is_cur { "✓ " } else { "" };
                                            let item_label = if grouped {
                                                format!("  {prefix}{proj_label}")
                                            } else {
                                                format!("{prefix}{proj_label}")
                                            };
                                            items.push(MenuItem::new(item_label).on_select(
                                                move || {
                                                    crate::navigation::checkpoint(ui);
                                                    super::bind_repository(ui, None);
                                                    ui.select_project(pid.clone());
                                                    open_compare(ui);
                                                    crate::navigation::checkpoint(ui);
                                                },
                                            ));
                                        }
                                        if let Some(bounds) = project_anchor.measure().await {
                                            popup_menu_at(
                                                items,
                                                point(
                                                    bounds.page.x,
                                                    bounds.page.y + bounds.frame.size.height,
                                                ),
                                            )
                                            .await;
                                        } else {
                                            popup_menu(items).await;
                                        }
                                    });
                                }),
                        )
                        .child(when(
                            move || st.mode.get() != "github_pr",
                            move || git_ops::render_checkout_picker(ui),
                        ))
                        .child(when(
                            move || st.mode.get() != "github_pr",
                            move || {
                                compact_action("Compare…", Variant::Quiet, move |_| {
                                    super::toggle_comparison(ui)
                                })
                            },
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(when(
                            move || {
                                st.mode.get() != "github_pr" || !st.checkout_cwd.get().is_empty()
                            },
                            move || git_ops::render_sync_controls(ui),
                        ))
                        .child(render_refresh(ui))
                        .child({
                            let related_num = computed(move || {
                                (st.mode.get() != "github_pr")
                                    .then(|| super::related_card(ui).map(|card| card.number))
                                    .flatten()
                            });
                            dynamic(move || {
                                if let Some(num) = related_num.get() {
                                    compact_action(
                                        format!("#{num} ↗"),
                                        Variant::Quiet,
                                        move |_| super::open_related_card(ui),
                                    )
                                    .into_element()
                                } else {
                                    view().into_element()
                                }
                            })
                        }),
                ),
        )
        .child(render_compare_controls_row(ui, LayoutDensity::Full))
}

#[derive(Clone, PartialEq)]
enum DeliveryBannerModel {
    Hidden,
    StandalonePr {
        repo: String,
        number: u64,
        url: String,
    },
    Delivered {
        card: Box<canban_types::Card>,
        commit_short: String,
        target_branch: String,
        archived: bool,
    },
    Active(Box<ActiveDeliveryModel>),
}

#[derive(Clone, PartialEq)]
struct ActiveDeliveryModel {
    card: canban_types::Card,
    has_worktree: bool,
    has_local: bool,
    is_remote: bool,
    has_remote_hosts: bool,
    pr_view: Option<crate::components::pr_status::CardPrView>,
    pr_summary_state: Option<(String, String)>,
    pr_target: Option<(u64, String)>,
    merge_remote_pr: Option<(String, bool)>,
    active_review: Option<(String, Option<u64>)>,
    default_prof: String,
}

fn build_reviewer_menu_items(ui: Ui, card_id: &str) -> Vec<nsh_core::element::desktop::MenuItem> {
    let task_running = ui.snapshot.with_untracked(|s| {
        s.terminals.iter().any(|t| {
            t.agent
                .as_ref()
                .is_some_and(|a| a.card_id == card_id && !a.finished() && !a.agent_stopped())
        })
    });
    let task_rt = ui.snapshot.with_untracked(|s| {
        s.terminals.iter().rev().find_map(|t| {
            t.agent
                .as_ref()
                .filter(|a| a.card_id == card_id)
                .map(|a| a.profile.id.clone())
        })
    });
    let mut items: Vec<nsh_core::element::desktop::MenuItem> = Vec::new();
    let bots = ui.bots.get_untracked();
    let enabled_bots: Vec<_> = bots.into_iter().filter(|b| b.enabled).collect();
    if !enabled_bots.is_empty() {
        for b in enabled_bots {
            let cid_b = card_id.to_owned();
            let is_codex = b.acp_agent.eq_ignore_ascii_case("codex");
            let blocked = task_running && !is_codex;
            let title = if let Some(ref m) = b.model {
                format!("@{} · {m}", b.slug)
            } else {
                format!("@{}", b.slug)
            };
            let pref = canban_types::ReviewerTargetPref {
                kind: "bot".to_owned(),
                id: b.id.clone(),
                model: None,
                reasoning_effort: None,
            };
            let mut item = nsh_core::element::desktop::MenuItem::new(title).on_select(move || {
                super::ask_reviewer(ui, &cid_b, Some(pref.clone()), None);
            });
            if blocked {
                item = item.disabled(true);
            }
            items.push(item);
        }
        items.push(nsh_core::element::desktop::MenuItem::separator());
    }
    let runtimes: Vec<String> = ui.runtimes.with_untracked(|profiles| {
        profiles
            .iter()
            .filter(|r| r.enabled && !r.is_identity())
            .map(|r| r.id.clone())
            .collect()
    });
    for rt_id in runtimes {
        let cid_r = card_id.to_owned();
        let is_codex = rt_id.eq_ignore_ascii_case("codex");
        let blocked = task_running && !is_codex;
        let disp = crate::sessions::runtime_display_label(&rt_id);
        let title = if task_rt.as_deref() == Some(rt_id.as_str()) {
            format!("{disp} · Task")
        } else {
            disp
        };
        let pref = canban_types::ReviewerTargetPref {
            kind: "runtime".to_owned(),
            id: rt_id,
            model: None,
            reasoning_effort: None,
        };
        let mut item = nsh_core::element::desktop::MenuItem::new(title).on_select(move || {
            super::ask_reviewer(ui, &cid_r, Some(pref.clone()), None);
        });
        if blocked {
            item = item.disabled(true);
        }
        items.push(item);
    }
    items
}

pub fn render_card_delivery_banner(ui: Ui) -> impl IntoElement {
    let st = ui.review_state;
    let model = computed(move || {
        let mode = st.mode.get();
        let Some(c) = ui.current_card() else {
            if mode == "github_pr"
                && let Some(pr) = st.pr_target.get()
            {
                return DeliveryBannerModel::StandalonePr {
                    repo: pr["repository"].as_str().unwrap_or("").to_owned(),
                    number: pr["number"].as_u64().unwrap_or(0),
                    url: pr["url"].as_str().unwrap_or("").to_owned(),
                };
            }
            return DeliveryBannerModel::Hidden;
        };
        if mode == "git" {
            return DeliveryBannerModel::Hidden;
        }
        if let Some(d) = c.delivery.clone()
            && ui.review.with(Option::is_none)
        {
            let commit_short = d.commit[..d.commit.len().min(10)].to_owned();
            let archived = c.archived_at.is_some();
            return DeliveryBannerModel::Delivered {
                card: Box::new(c),
                commit_short,
                target_branch: d.target_branch,
                archived,
            };
        }

        let has_worktree = c.worktree.is_some();
        let has_local = c.worktree.is_some() || c.branch.is_some();
        let pr_target = st.pr_target.get().map(|prt| {
            (
                prt["number"].as_u64().unwrap_or(0),
                prt["url"].as_str().unwrap_or("").to_owned(),
            )
        });
        let is_remote = mode == "github_pr";
        let pr_view = c.pull_request.as_ref().and_then(|_| {
            ui.snapshot.with(|s| {
                ui.index
                    .with(|idx| crate::components::pr_status::from_card(s, idx, &c))
            })
        });
        let pr_summary_state = c
            .pull_request
            .as_ref()
            .filter(|_| pr_view.is_none())
            .map(|pr| (pr.state.clone(), pr.url.clone()));
        let merge_remote_pr = c
            .pull_request
            .as_ref()
            .filter(|pr| {
                pr.number > 0 && pr.state == "open" && !pr.merged && (is_remote || !has_worktree)
            })
            .map(|pr| (pr.head.clone(), true));
        let active_review = if c.active() && !c.resolved() {
            ui.snapshot.with(|s| super::active_review_run(s, &c.id))
        } else {
            None
        };
        let default_prof = if c.active() && !c.resolved() && active_review.is_none() {
            let _ = ui.snapshot.with(|s| s.default_acp_agent.clone());
            let _ = ui.scheduler_prefs.default_agent.get();
            crate::sessions::default_profile(ui)
        } else {
            String::new()
        };

        DeliveryBannerModel::Active(Box::new(ActiveDeliveryModel {
            card: c,
            has_worktree,
            has_local,
            is_remote,
            has_remote_hosts: ui.snapshot.with(|s| s.has_remote_hosts()),
            pr_view,
            pr_summary_state,
            pr_target,
            merge_remote_pr,
            active_review,
            default_prof,
        }))
    });

    dynamic(move || match model.get() {
        DeliveryBannerModel::Hidden => view().into_element(),
        DeliveryBannerModel::StandalonePr { repo, number, url } => {
            let disabled = url.is_empty();
            view()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(BORDER)
                .bg(INSET)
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
                        .child(icon(Icon::GitHub).w(px(13.)).h(px(13.)))
                        .child(
                            label(format!("{repo} · PR #{number}"))
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(
                    compact_action("GitHub ↗", Variant::Quiet, move |_| {
                        crate::github::open_url(ui, url.clone());
                    })
                    .disabled(disabled),
                )
                .into_element()
        }
        DeliveryBannerModel::Delivered {
            card: c,
            commit_short,
            target_branch,
            archived,
        } => {
            let archive_card = (*c).clone();
            view()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(SUCCESS)
                .bg(SUCCESS_SURFACE)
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
                        .child(
                            label(format!(
                                "Delivered · merged into {target_branch} ({commit_short})"
                            ))
                            .text_color(SUCCESS)
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(muted(format!("#{} {}", c.number, c.title))),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            compact_action("Archive Card", Variant::Primary, move |_| {
                                crate::card_actions::apply(
                                    ui,
                                    archive_card.clone(),
                                    crate::card_actions::Action::Archive,
                                );
                            })
                            .disabled(move || ui.is_method_pending("card.archive") || archived),
                        )
                        .child(chrome_button(Icon::Refresh, "Refresh diff", move |_| {
                            refresh_active_diff(ui, true)
                        })),
                )
                .into_element()
        }
        DeliveryBannerModel::Active(active) => render_active_delivery_banner(ui, st, *active),
    })
}

fn render_active_delivery_banner(ui: Ui, st: State, model: ActiveDeliveryModel) -> AnyElement {
    let c = model.card;
    let default_commit_msg = format!("Canban #{}: {}", c.number, c.title);
    let message_key = format!("review-msg:{}", c.id);
    let msg_draft = crate::drafts::document(
        ui,
        message_key,
        crate::drafts::Draft {
            body: default_commit_msg.clone(),
            ..Default::default()
        },
    );
    let commit_msg = signal(msg_draft.get_untracked().body);
    effect(move || {
        let m = commit_msg.get();
        msg_draft.update(|d| d.body = m);
    });

    let mut left_info = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .min_w(px(0.))
        .child(badge(format!("#{}", c.number)))
        .child(
            label(c.title.clone())
                .font_weight(FontWeight::SEMIBOLD)
                .max_w(px(280.))
                .truncate(),
        )
        .child(status(c.stage.clone(), Tone::Neutral));

    if c.pull_request.is_some() {
        if let Some(pr_view) = &model.pr_view
            && let Some(pr_pill) = crate::components::pr_status::pill(ui, pr_view, false)
        {
            left_info = left_info.child(pr_pill);
        } else if let Some((pr_state, pr_url)) = &model.pr_summary_state {
            let pr_summary: String = if pr_state == "not_published" {
                "No PR yet".into()
            } else {
                "PR sync needed".into()
            };
            left_info = left_info.child(status(pr_summary, Tone::Neutral));
            if !pr_url.is_empty() {
                let url = pr_url.clone();
                left_info =
                    left_info.child(compact_action("GitHub ↗", Variant::Quiet, move |_| {
                        crate::github::open_url(ui, url.clone());
                    }));
            }
        }
        let refresh_cid = c.id.clone();
        left_info = left_info.child(chrome_button(
            Icon::Refresh,
            "Refresh PR status",
            move |_| {
                dispatch(ui, "github.pr.refresh", json!({ "card_id": refresh_cid }));
            },
        ));
    } else if let Some((num, url)) = &model.pr_target {
        if *num > 0 {
            left_info = left_info.child(status(format!("PR #{num}"), Tone::Info));
        }
        if !url.is_empty() {
            let url = url.clone();
            left_info = left_info.child(compact_action("GitHub ↗", Variant::Quiet, move |_| {
                crate::github::open_url(ui, url.clone());
            }));
        }
    }

    let mut right_controls = view().flex_row().flex_wrap().items_center().gap_1p5();

    if model.active_review.is_some() || (c.active() && !c.resolved()) {
        // In-place live Reviewing morph (XF-P0-2: zero layout shift, no extra progress strip).
        let is_reviewing = model.active_review.is_some();
        let (author_lbl, started_at) = model
            .active_review
            .clone()
            .unwrap_or_else(|| (String::new(), None));
        let cid_quick = c.id.clone();
        let cid_menu = c.id.clone();
        let cid_cancel = c.id.clone();
        let default_pref = super::resolved_default_reviewer_target(ui, Some(&c.id));
        let default_label = super::reviewer_target_display_label(ui, &default_pref);
        let default_label_dyn = default_label.clone();
        right_controls = right_controls.child(
            split_action_button("Ask Reviewer", Variant::Secondary, move |_| {
                super::ask_reviewer(ui, &cid_quick, None, None);
            })
            .compact()
            .height(26.)
            .radius(RADIUS)
            .bg(INSET)
            .icon(Icon::Eye)
            .icon_color(ACCENT)
            .primary_a11y(format!("Ask Reviewer ({default_label})"))
            .dynamic_label(move || {
                if ui.is_method_pending("review.ask") {
                    "Starting…".into()
                } else {
                    format!("Ask Reviewer · {default_label_dyn}").into()
                }
            })
            .dynamic_running(
                move || {
                    let elapsed = started_at
                        .map(|t| {
                            format!(
                                " · {}",
                                crate::components::activity::compact_duration(
                                    ui.runtime_clock.get().saturating_sub(t)
                                )
                            )
                        })
                        .unwrap_or_default();
                    if author_lbl.trim().is_empty() {
                        format!("Reviewing{elapsed}").into()
                    } else {
                        format!("Reviewing · {author_lbl}{elapsed}").into()
                    }
                },
                move || is_reviewing,
            )
            .running_live_dot()
            .disabled(move || ui.is_method_pending("review.ask"))
            .on_cancel("Cancel Ask Reviewer", move |_| {
                super::cancel_ask_reviewer(ui, &cid_cancel, None);
            })
            .chevron_icon()
            .menu("Choose reviewer", move |_| {
                let items = build_reviewer_menu_items(ui, &cid_menu);
                if !items.is_empty() {
                    ui.spawn(async move {
                        let _ = nsh_core::element::desktop::popup_menu(items).await;
                    });
                }
            }),
        );
    }

    if let Some((pr_num, _)) = model.pr_target
        && model.has_local
    {
        let is_remote = model.is_remote;
        right_controls = right_controls.child(
            segmented()
                .child(compact_segment(
                    "Local",
                    None,
                    move || !is_remote,
                    move |_| {
                        st.mode.set("card_local".into());
                        refresh_active_diff(ui, false);
                    },
                ))
                .child(compact_segment(
                    format!("PR #{pr_num}"),
                    None,
                    move || is_remote,
                    move |_| {
                        st.mode.set("github_pr".into());
                        refresh_active_diff(ui, false);
                    },
                )),
        );
    }

    if c.stage != "develop" {
        let cid_outer = c.id.clone();
        let cid_disabled = c.id.clone();
        let fallback_rev = c.revision;
        right_controls = right_controls.child(
            compact_action("Return to Develop", Variant::Secondary, move |_| {
                let cid = cid_outer.clone();
                if ui.is_method_pending("card.move") || ui.is_entity_mutating_untracked(&cid) {
                    return;
                }
                let rev = ui
                    .snapshot
                    .with_untracked(|s| s.cards.iter().find(|c| c.id == cid).map(|c| c.revision))
                    .unwrap_or(fallback_rev);
                let guard = ui.begin_in_flight_guard(
                    cid.clone(),
                    submission::InFlightMutationKind::CardMove {
                        stage: "develop".into(),
                    },
                );
                dispatch_complete(
                    ui,
                    "card.move",
                    json!({"card_id": cid, "revision": rev, "stage": "develop"}),
                    move |res| match res {
                        Ok(_) => {
                            guard.finish(true, None);
                            ui.review.set(None);
                            ui.page.set("card".into());
                        }
                        Err(err) => {
                            guard.finish(
                                false,
                                Some(format!("Failed to return Card to Develop: {err}")),
                            );
                        }
                    },
                );
            })
            .disabled(move || {
                ui.is_method_pending("card.move") || ui.is_entity_mutating(&cid_disabled)
            }),
        );
    }

    if let Some((head, _)) = model.merge_remote_pr {
        let merge_cid = c.id.clone();
        let fallback_rev = c.revision;
        right_controls = right_controls.child(
            compact_action("Merge PR", Variant::Primary, move |_| {
                let rev = ui
                    .snapshot
                    .with_untracked(|s| {
                        s.cards
                            .iter()
                            .find(|c| c.id == merge_cid)
                            .map(|c| c.revision)
                    })
                    .unwrap_or(fallback_rev);
                dispatch(
                    ui,
                    "github.pr.merge",
                    json!({"card_id": merge_cid, "revision": rev, "head": head}),
                );
            })
            .disabled(move || ui.is_method_pending("github.pr.merge")),
        );
    }

    if model.has_worktree && !model.is_remote {
        let default_msg_check = default_commit_msg;
        let has_remote = model.has_remote_hosts;
        right_controls = right_controls
            .child(crate::github::choice(
                ui,
                st.delivery_mode,
                vec![
                    (
                        "local",
                        if has_remote {
                            "Direct merge"
                        } else {
                            "Local merge"
                        },
                    ),
                    ("github_pr", "GitHub PR"),
                ],
            ))
            .child(when(
                move || st.delivery_mode.get() == "local",
                move || {
                    crate::github::choice(
                        ui,
                        st.delivery_strategy,
                        vec![
                            ("rebase", "Rebase"),
                            ("squash", "Squash"),
                            ("merge", "Merge commit"),
                        ],
                    )
                },
            ))
            .child(
                view()
                    .tooltip(hint_tooltip("Customize delivery commit message"))
                    .child(chrome_button(
                        Icon::Edit,
                        "Customize delivery commit message",
                        move |_| st.delivery_customize.update(|v| *v = !*v),
                    )),
            )
            .child(
                compact_action(
                    move || {
                        if st.delivery_mode.get() == "github_pr" {
                            "Publish PR"
                        } else {
                            "Merge"
                        }
                    },
                    Variant::Primary,
                    move |_| {
                        if let Some(p) = ui.review.get_untracked() {
                            let source = ui.location();
                            let msg = commit_msg.get_untracked();
                            let customized = st.delivery_customize.get_untracked()
                                && msg.trim() != default_msg_check;
                            dispatch_then(
                                ui,
                                if st.delivery_mode.get_untracked() == "github_pr" {
                                    "github.pr.publish"
                                } else {
                                    "review.merge"
                                },
                                json!({
                                    "card_id": p.card_id,
                                    "revision": p.revision,
                                    "token": p.token,
                                    "target_branch": p.target_branch,
                                    "strategy": st.delivery_strategy.get_untracked(),
                                    "message": msg,
                                    "message_customized": customized,
                                }),
                                move |_| {
                                    if ui.location() == source {
                                        ui.review.set(None);
                                    }
                                },
                            );
                        }
                    },
                )
                .disabled(move || {
                    ui.is_method_pending("review.merge")
                        || ui.is_method_pending("github.pr.publish")
                        || ui.review.get().is_none_or(|p| {
                            !p.merge_allowed
                                || ui.current_card().is_none_or(|cur| {
                                    cur.revision != p.revision || cur.id != p.card_id
                                })
                        })
                }),
            );
    }

    let warning_model = computed(move || {
        let p = ui.review.get()?;
        let live_warning = ui
            .snapshot
            .with(|s| canban_types::agent_activity_warning(&p.card_id, &s.terminals));
        (p.reason.is_some() || live_warning.is_some()).then_some((
            p.card_id,
            p.reason,
            live_warning,
        ))
    });

    view()
        .px_3()
        .py_1p5()
        .border_b_1()
        .border_color(BORDER)
        .bg(INSET)
        .gap_1p5()
        .child(
            toolbar_strip()
                .borderless()
                .wrap()
                .padding_x(0.)
                .padding_y(0.)
                .gap(SPACE_SM)
                .left(left_info)
                .right(right_controls),
        )
        .child(when(
            move || st.delivery_customize.get(),
            move || {
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(muted(move || match st.delivery_strategy.get().as_str() {
                        "squash" => "Squash message:",
                        "merge" => "Merge message:",
                        _ => "Commit message:",
                    }))
                    .child(field(commit_msg, "Commit message").flex_1())
            },
        ))
        .child(dynamic(move || {
            let Some((cid, reason, live_warning)) = warning_model.get() else {
                return view().into_element();
            };
            let mut col = view().flex_col().gap_1p5();
            if let Some(reason) = reason {
                col = col.child(notice(reason, Tone::Attention));
            }
            if let Some(warning) = live_warning {
                col = col.child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(notice(warning, Tone::Info))
                        .child(compact_action("Terminals ↗", Variant::Quiet, move |_| {
                            crate::terminals::open_card(ui, &cid);
                        })),
                );
            }
            col.into_element()
        }))
        .into_element()
}
