//! Right Workbench `Tasks` Command Center: unified high-density list + embedded Task detail.
//!
//! Computes row models from `ui.index` + `ui.views.card_status` (avoiding O(N*M) snapshot scans),
//! decouples chat card links from streaming tokens, and binds `[Diff]` / `[>_]` directly
//! to each Task's worktree inside the Right Workbench.
use super::sidebar::{
    self, WorkbenchProjectContext, WorkbenchTab, card_worktree_option_in_snapshot,
    compact_icon_button, resolve_workbench_project, workbench_project_picker,
};
use super::*;
use std::collections::BTreeSet;
use std::rc::Rc;

const PAGE_SIZE: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskStatusTone {
    Accent,
    Success,
    Attention,
    Danger,
    Highlight,
    Muted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskStatusIcon {
    pub(crate) icon: Icon,
    pub(crate) tone: TaskStatusTone,
    pub(crate) tooltip: String,
}

fn card_attention_trimmed(card: &canban_types::Card) -> Option<&str> {
    card.attention
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
}

fn is_failure_attention(att: &str) -> bool {
    let lower = att.to_ascii_lowercase();
    lower.contains("conflict")
        || lower.contains("fail")
        || lower.contains("error")
        || lower.contains("merge")
}

fn human_gate_status_icon(card: &canban_types::Card) -> Option<TaskStatusIcon> {
    let gate = card.human_gate.as_ref()?;
    let is_review = card.stage == "review";
    let tip = if !gate.reason.trim().is_empty() {
        if is_review {
            format!("Review · {}", gate.reason.trim())
        } else {
            format!("Blocked · {}", gate.reason.trim())
        }
    } else if is_review {
        "Needs review".into()
    } else {
        "Blocked · Needs attention".into()
    };
    Some(TaskStatusIcon {
        icon: if is_review {
            Icon::Eye
        } else {
            Icon::ShieldAlert
        },
        tone: TaskStatusTone::Attention,
        tooltip: tip,
    })
}

fn task_bot_running_icon(st: canban_types::AcpSessionState) -> TaskStatusIcon {
    let tip = match st {
        canban_types::AcpSessionState::Starting => "Starting",
        _ => "Running",
    };
    TaskStatusIcon {
        icon: Icon::Zap,
        tone: TaskStatusTone::Accent,
        tooltip: tip.into(),
    }
}

fn clean_actor_label(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('@');
    if trimmed.is_empty() || canban_types::is_legacy_role_id(trimmed) {
        return "Agent".to_owned();
    }
    canban_runtimes::display_name(trimmed)
        .map(str::to_owned)
        .unwrap_or_else(|| trimmed.to_owned())
}

fn has_blocked_running_agent(digest: Option<&crate::index::CardStatusDigest>) -> bool {
    digest.is_some_and(|d| {
        d.running
            .iter()
            .any(|r| matches!(r.herdr_status, canban_types::HerdrStatus::Blocked))
    })
}

/// O(1) derivation of a Task's compact status icon from `Card` + pre-indexed `CardStatusDigest`.
pub(crate) fn task_status_icon(
    card: &canban_types::Card,
    digest: Option<&crate::index::CardStatusDigest>,
    ui_merging: bool,
) -> Option<TaskStatusIcon> {
    if card.resolved() {
        return Some(TaskStatusIcon {
            icon: Icon::Check,
            tone: TaskStatusTone::Success,
            tooltip: "Resolved".into(),
        });
    }

    let wf = digest.map(|d| d.wf).unwrap_or_default();
    let tb_state = digest.and_then(|d| d.task_bot_state);

    // 1. Conflict / Merge failed / Workflow failed / Agent failed
    if let Some(att) = card_attention_trimmed(card)
        && is_failure_attention(att)
    {
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Danger,
            tooltip: att.to_owned(),
        });
    }
    if wf.failed {
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Danger,
            tooltip: "Workflow failed".into(),
        });
    }
    if let Some(profile_id) = digest.and_then(|d| d.failed_agent_profile.as_deref()) {
        let label = clean_actor_label(profile_id);
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Danger,
            tooltip: format!("{label} failed"),
        });
    }

    // 2. Blocked / Needs approval / Needs attention
    if matches!(
        tb_state,
        Some(canban_types::AcpSessionState::WaitingPermission)
    ) {
        return Some(TaskStatusIcon {
            icon: Icon::ShieldAlert,
            tone: TaskStatusTone::Attention,
            tooltip: "Blocked · Needs approval".into(),
        });
    }
    if has_blocked_running_agent(digest) {
        return Some(TaskStatusIcon {
            icon: Icon::ShieldAlert,
            tone: TaskStatusTone::Attention,
            tooltip: "Blocked".into(),
        });
    }
    if let Some(icon) = human_gate_status_icon(card) {
        return Some(icon);
    }
    if let Some(att) = card_attention_trimmed(card) {
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Attention,
            tooltip: att.to_owned(),
        });
    }

    // 3. Running (Merging / Active Task Bot / Running script / Active Agent)
    if card.active()
        && let Some(batch) = digest.and_then(|d| d.merge_batch.as_ref())
    {
        let (icon, tip) = match batch {
            crate::index::MergeBatchDigest::Queued => (Icon::Clock, "Batch queued".to_owned()),
            crate::index::MergeBatchDigest::Testing => {
                (Icon::GitMerge, "Testing merge batch".to_owned())
            }
            crate::index::MergeBatchDigest::Running(profile_id) => {
                let raw = profile_id.trim().trim_start_matches('@');
                let tip = if raw.is_empty() || canban_types::is_legacy_role_id(raw) {
                    "Merging".to_owned()
                } else {
                    format!("Merging ({})", clean_actor_label(raw))
                };
                (Icon::GitMerge, tip)
            }
            crate::index::MergeBatchDigest::Other => (Icon::GitMerge, "Merging".to_owned()),
        };
        return Some(TaskStatusIcon {
            icon,
            tone: TaskStatusTone::Accent,
            tooltip: tip,
        });
    }
    let merge_queue = digest.and_then(|d| d.merge_queue);
    let merging = ui_merging
        || matches!(
            merge_queue,
            Some(crate::index::MergeQueueDigest::MergingHead)
        )
        || wf.waiting_delivery;
    if card.active() && merging {
        return Some(TaskStatusIcon {
            icon: Icon::GitMerge,
            tone: TaskStatusTone::Accent,
            tooltip: "Merging".into(),
        });
    }
    if let Some(st) = tb_state {
        return Some(task_bot_running_icon(st));
    }
    if digest.is_some_and(|d| !d.running.is_empty()) {
        return Some(TaskStatusIcon {
            icon: Icon::Zap,
            tone: TaskStatusTone::Accent,
            tooltip: "Running".into(),
        });
    }
    if card.active() && wf.running_script {
        return Some(TaskStatusIcon {
            icon: Icon::Zap,
            tone: TaskStatusTone::Accent,
            tooltip: "Running script".into(),
        });
    }

    // 4. Waiting / Queued
    if card.active()
        && !card.hold_auto_merge
        && let Some(queue) = merge_queue
    {
        match queue {
            crate::index::MergeQueueDigest::PausedHead => {
                return Some(TaskStatusIcon {
                    icon: Icon::Clock,
                    tone: TaskStatusTone::Attention,
                    tooltip: "Queue waiting".into(),
                });
            }
            crate::index::MergeQueueDigest::Queued(pos) => {
                return Some(TaskStatusIcon {
                    icon: Icon::Clock,
                    tone: TaskStatusTone::Muted,
                    tooltip: format!("Queued (#{pos})"),
                });
            }
            crate::index::MergeQueueDigest::MergingHead => {}
        }
    }
    if card.hold_auto_merge {
        return Some(TaskStatusIcon {
            icon: Icon::CirclePause,
            tone: TaskStatusTone::Muted,
            tooltip: "Merge held".into(),
        });
    }
    if card.active() && wf.active {
        return Some(TaskStatusIcon {
            icon: Icon::Clock,
            tone: TaskStatusTone::Muted,
            tooltip: "Waiting".into(),
        });
    }

    // 5. Review stage
    if card.stage == "review" {
        return Some(TaskStatusIcon {
            icon: Icon::Eye,
            tone: TaskStatusTone::Highlight,
            tooltip: "In review".into(),
        });
    }

    None
}

pub(crate) fn render_task_status_icon(status: TaskStatusIcon) -> View {
    let tip = status.tooltip.clone();
    let a11y = status.tooltip;
    let color = match status.tone {
        TaskStatusTone::Accent => ACCENT,
        TaskStatusTone::Success => SUCCESS,
        TaskStatusTone::Attention => ATTENTION,
        TaskStatusTone::Danger => DANGER,
        TaskStatusTone::Highlight => HIGHLIGHT,
        TaskStatusTone::Muted => MUTED,
    };
    view()
        .w(px(16.))
        .h(px(16.))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .label(a11y)
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(icon_tinted(status.icon, color).w(px(13.)).h(px(13.)))
}

/// Fast O(N_project_cards) check using `ui.index` + `ui.views.card_status` for the Row 1 `Tasks` tab dot.
pub(super) fn project_has_attention_tasks(ui: Ui, project_id: &str) -> bool {
    ui.index.with(|idx| {
        ui.views.card_status.with(|cs| {
            idx.cards.values().any(|c| {
                c.project_id == project_id
                    && c.removed_at.is_none()
                    && c.archived_at.is_none()
                    && !c.resolved()
                    && (c.human_gate.is_some()
                        || c.attention.as_deref().is_some_and(|a| !a.trim().is_empty())
                        || cs.get(&c.id).is_some_and(|st| {
                            st.attention_tooltip.is_some()
                                || st.running.iter().any(|r| {
                                    matches!(r.herdr_status, canban_types::HerdrStatus::Blocked)
                                })
                        }))
            })
        })
    })
}

/// Open a Task detail in-place inside the Right Workbench `Tasks` tab, binding its project
/// and worktree so switching to `Diff` / `Files` / `>_` immediately reflects that Task.
pub(crate) fn open_task(ui: Ui, card_id: String) {
    let (project_id, worktree) = ui.snapshot.with_untracked(|s| {
        let Some(card) = s
            .cards
            .iter()
            .find(|c| c.id == card_id && c.removed_at.is_none())
        else {
            return (None, None);
        };
        let wt = card_worktree_option_in_snapshot(s, &card.project_id, &card.id).map(|opt| {
            WorkbenchWorktreeTarget {
                project_id: opt.project_id,
                worktree_path: opt.worktree_path,
                branch: opt.branch,
            }
        });
        (Some(card.project_id.clone()), wt)
    });
    let pane = ui.focused_pane();
    let cid_timeline = card_id.clone();
    batch(move || {
        ui.files.workbench_worker_worktree.set(None);
        if let Some(pid) = project_id {
            let page = pane.page.get_untracked();
            if page == "chats" {
                let tid = pane.chats.selected_thread.get_untracked();
                let scoped = ui
                    .snapshot
                    .with_untracked(|s| crate::chats::state::thread_scope_project_id(s, &tid));
                if scoped.as_deref() != Some(pid.as_str()) {
                    ui.files.workbench_project.set(Some(pid));
                }
            } else if pane.project.get_untracked() != pid {
                ui.files.workbench_project.set(Some(pid));
            }
        }
        ui.files.workbench_worktree.set(worktree);
        ui.files.drilled_card.set(Some(card_id));
        sidebar::open_tab(ui, WorkbenchTab::Board);
    });
    pane.ensure_card_timeline(cid_timeline);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskFilter {
    All,
    Active,
    Needs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TaskGroup {
    NeedsYou = 0,
    Running = 1,
    InReview = 2,
    Backlog = 3,
}

impl TaskGroup {
    const ALL: [Self; 4] = [Self::NeedsYou, Self::Running, Self::InReview, Self::Backlog];

    const fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "NEEDS YOU",
            Self::Running => "RUNNING",
            Self::InReview => "IN REVIEW",
            Self::Backlog => "BACKLOG / ACTIVE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccentBar {
    None,
    Danger,
    Attention,
    Accent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TaskRowModel {
    id: String,
    project_id: String,
    project_name: String,
    project_directory: String,
    number: u64,
    title: String,
    stage_name: String,
    branch: Option<String>,
    worktree_path: Option<String>,
    pr_number: Option<u64>,
    group: TaskGroup,
    accent_bar: AccentBar,
    status_icon: Option<TaskStatusIcon>,
    thread_linked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TasksListModel {
    project_id: Option<String>,
    show_project_badge: bool,
    show_bot_scope_toggle: bool,
    groups: [Vec<TaskRowModel>; 4],
    total_count: usize,
}

fn classify_card_fast(
    card: &canban_types::Card,
    digest: Option<&crate::index::CardStatusDigest>,
    ui_merging: bool,
) -> (TaskGroup, AccentBar, Option<TaskStatusIcon>) {
    if card.resolved() {
        return (
            TaskGroup::Backlog,
            AccentBar::None,
            Some(TaskStatusIcon {
                icon: Icon::Check,
                tone: TaskStatusTone::Success,
                tooltip: "Resolved".into(),
            }),
        );
    }

    let wf = digest.map(|d| d.wf).unwrap_or_default();
    let tb_state = digest.and_then(|d| d.task_bot_state);

    // 1. Failure / conflict -> NEEDS YOU (Danger)
    if let Some(att) = card_attention_trimmed(card)
        && is_failure_attention(att)
    {
        return (
            TaskGroup::NeedsYou,
            AccentBar::Danger,
            Some(TaskStatusIcon {
                icon: Icon::TriangleAlert,
                tone: TaskStatusTone::Danger,
                tooltip: att.to_owned(),
            }),
        );
    }
    if wf.failed {
        return (
            TaskGroup::NeedsYou,
            AccentBar::Danger,
            Some(TaskStatusIcon {
                icon: Icon::TriangleAlert,
                tone: TaskStatusTone::Danger,
                tooltip: "Workflow failed".into(),
            }),
        );
    }

    // 2. Blocked / Waiting permission / Human gate / Attention -> NEEDS YOU (Attention)
    if matches!(
        tb_state,
        Some(canban_types::AcpSessionState::WaitingPermission)
    ) {
        return (
            TaskGroup::NeedsYou,
            AccentBar::Attention,
            Some(TaskStatusIcon {
                icon: Icon::ShieldAlert,
                tone: TaskStatusTone::Attention,
                tooltip: "Blocked · Needs approval".into(),
            }),
        );
    }
    if has_blocked_running_agent(digest) {
        return (
            TaskGroup::NeedsYou,
            AccentBar::Attention,
            Some(TaskStatusIcon {
                icon: Icon::ShieldAlert,
                tone: TaskStatusTone::Attention,
                tooltip: "Blocked".into(),
            }),
        );
    }
    if let Some(icon) = human_gate_status_icon(card) {
        return (TaskGroup::NeedsYou, AccentBar::Attention, Some(icon));
    }
    if let Some(att) = card_attention_trimmed(card) {
        return (
            TaskGroup::NeedsYou,
            AccentBar::Attention,
            Some(TaskStatusIcon {
                icon: Icon::TriangleAlert,
                tone: TaskStatusTone::Attention,
                tooltip: att.to_owned(),
            }),
        );
    }
    if let Some(tip) = digest.and_then(|d| d.attention_tooltip.as_ref()) {
        return (
            TaskGroup::NeedsYou,
            AccentBar::Attention,
            Some(TaskStatusIcon {
                icon: Icon::TriangleAlert,
                tone: TaskStatusTone::Attention,
                tooltip: tip.clone(),
            }),
        );
    }

    // 3. Running -> RUNNING (Accent)
    let is_merging = ui_merging || digest.is_some_and(|d| d.is_merging) || wf.waiting_delivery;
    if card.active() && is_merging {
        return (
            TaskGroup::Running,
            AccentBar::Accent,
            Some(TaskStatusIcon {
                icon: Icon::GitMerge,
                tone: TaskStatusTone::Accent,
                tooltip: "Merging".into(),
            }),
        );
    }
    if let Some(st) = tb_state {
        return (
            TaskGroup::Running,
            AccentBar::Accent,
            Some(task_bot_running_icon(st)),
        );
    }
    if digest.is_some_and(|d| !d.running.is_empty()) {
        return (
            TaskGroup::Running,
            AccentBar::Accent,
            Some(TaskStatusIcon {
                icon: Icon::Zap,
                tone: TaskStatusTone::Accent,
                tooltip: "Running".into(),
            }),
        );
    }
    if card.active() && wf.running_script {
        return (
            TaskGroup::Running,
            AccentBar::Accent,
            Some(TaskStatusIcon {
                icon: Icon::Zap,
                tone: TaskStatusTone::Accent,
                tooltip: "Running script".into(),
            }),
        );
    }

    // 4. In Review
    if card.stage == "review" {
        return (
            TaskGroup::InReview,
            AccentBar::None,
            Some(TaskStatusIcon {
                icon: Icon::Eye,
                tone: TaskStatusTone::Highlight,
                tooltip: "In review".into(),
            }),
        );
    }

    // 5. Backlog / Active
    let icon = if card.hold_auto_merge {
        Some(TaskStatusIcon {
            icon: Icon::CirclePause,
            tone: TaskStatusTone::Muted,
            tooltip: "Merge held".into(),
        })
    } else if card.active() && wf.active {
        Some(TaskStatusIcon {
            icon: Icon::Clock,
            tone: TaskStatusTone::Muted,
            tooltip: "Waiting".into(),
        })
    } else {
        None
    };
    (TaskGroup::Backlog, AccentBar::None, icon)
}

fn task_worktree_target(row: &TaskRowModel) -> WorkbenchWorktreeTarget {
    let worktree_path = row
        .worktree_path
        .clone()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| row.project_directory.clone());
    WorkbenchWorktreeTarget {
        project_id: row.project_id.clone(),
        worktree_path,
        branch: row.branch.clone().unwrap_or_default(),
    }
}

/// Reactive filter, scope, pagination, and group-collapse controller for the Workbench Tasks list.
#[derive(Clone, Copy)]
struct TasksViewState {
    filter_query: Signal<String>,
    filter_mode: Signal<TaskFilter>,
    bot_show_all_project: Signal<bool>,
    visible_limit: Signal<usize>,
    collapsed_groups: Signal<[bool; 4]>,
    chat_list_override: Signal<bool>,
}

impl TasksViewState {
    fn new(chat_list_override: Signal<bool>) -> Self {
        Self {
            filter_query: signal(String::new()),
            filter_mode: signal(TaskFilter::All),
            bot_show_all_project: signal(false),
            visible_limit: signal(PAGE_SIZE),
            collapsed_groups: signal([false; 4]),
            chat_list_override,
        }
    }

    fn reset_pagination(self) {
        self.visible_limit.set(PAGE_SIZE);
    }
}

pub(super) fn workbench_tasks(
    ui: Ui,
    focused_task: Memo<Option<String>>,
    chat_list_override: Signal<bool>,
) -> impl IntoElement {
    let on_chats = computed(move || ui.focused_pane().page.get() == "chats");
    let ctx = computed(move || resolve_workbench_project(ui));
    let view_state = TasksViewState::new(chat_list_override);

    // Reset pagination when context/filters change.
    let reset_key = computed(move || {
        (
            ctx.get(),
            on_chats.get(),
            view_state.filter_mode.get(),
            view_state.bot_show_all_project.get(),
            view_state.filter_query.get(),
        )
    });
    let last_reset_key = stored(reset_key.get_untracked());
    effect(move || {
        let next = reset_key.get();
        if last_reset_key.with(|prev| *prev != next) {
            last_reset_key.replace(next);
            view_state.reset_pagination();
        }
    });

    // Decouple chat linked card IDs from streaming tokens so typing/streaming tokens never
    // recompute the Tasks list unless the set of linked card IDs actually changes.
    let linked_card_ids = computed(move || -> BTreeSet<String> {
        let pane = ui.focused_pane();
        if pane.page.get() != "chats" {
            return BTreeSet::new();
        }
        let tid = pane.chats.selected_thread.get();
        pane.chats.threads.with(|threads| {
            threads
                .get(&tid)
                .map(|st| {
                    st.messages
                        .iter()
                        .flat_map(|m| m.parts.iter())
                        .filter_map(|p| match p {
                            canban_types::ChatContentPart::RichEmbed(e) => e
                                .resource_ref
                                .as_ref()
                                .filter(|r| r.kind == "card")
                                .map(|r| r.id.clone())
                                .or_else(|| {
                                    e.payload["card_id"]
                                        .as_str()
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned)
                                }),
                            canban_types::ChatContentPart::ActionCard(a) => a
                                .resource_ref
                                .as_ref()
                                .filter(|r| r.kind == "card")
                                .map(|r| r.id.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    });

    let list_model = computed(move || -> Option<TasksListModel> {
        let chats_mode = on_chats.get();
        let query = view_state.filter_query.get().trim().to_ascii_lowercase();
        let mode = view_state.filter_mode.get();
        let show_all_in_bot = view_state.bot_show_all_project.get();
        let linked = linked_card_ids.get();
        let pane = ui.focused_pane();
        let tid = if chats_mode {
            pane.chats.selected_thread.get()
        } else {
            String::new()
        };

        // Resolve chat context (bot vs project conversation vs general) or non-chat project context.
        let (target_pid, bot_filter, is_main_bot, show_bot_scope_toggle) = if chats_mode {
            let (scoped_pid, bot_info) = ui.snapshot.with(|s| {
                let scoped = crate::chats::state::thread_scope_project_id(s, &tid);
                let bot =
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .and_then(|t| match &t.owner {
                            canban_types::ThreadOwner::Bot { bot_id } => {
                                s.bots.iter().find(|b| b.id == *bot_id).map(|b| {
                                    (
                                        b.id.clone(),
                                        b.slug.clone(),
                                        crate::chats::state::is_main_bot(b),
                                    )
                                })
                            }
                            _ => None,
                        });
                (scoped, bot)
            });
            let wb_pid = ui.files.workbench_project.get();
            let effective_pid = scoped_pid.or(wb_pid);
            let has_bot = bot_info.is_some();
            let is_main = bot_info.as_ref().is_none_or(|(_, _, m)| *m);
            let toggle_avail = has_bot && effective_pid.is_some();
            (effective_pid, bot_info, is_main, toggle_avail)
        } else {
            let pid = match ctx.get() {
                WorkbenchProjectContext::Unselected => return None,
                WorkbenchProjectContext::Locked { project_id, .. }
                | WorkbenchProjectContext::Selected { project_id, .. } => project_id,
            };
            (Some(pid), None, false, false)
        };

        let show_project_badge = target_pid.is_none();

        let rows: Vec<TaskRowModel> = ui.index.with(|idx| {
            ui.views.card_status.with(|cs| {
                ui.merging_cards.with(|merging_ids| {
                    let project_names: BTreeMap<&str, String> = ui.snapshot.with_untracked(|s| {
                        idx.projects
                            .keys()
                            .map(|pid| (pid.as_str(), s.project_display_name(pid)))
                            .collect()
                    });

                    idx.cards
                        .values()
                        .filter(|c| c.removed_at.is_none() && c.archived_at.is_none())
                        .filter_map(|c| {
                            // Project scope filter
                            if let Some(ref pid) = target_pid
                                && c.project_id != *pid
                            {
                                return None;
                            }

                            let is_linked = linked.contains(&c.id);
                            let digest = cs.get(&c.id);
                            let tb_state = digest.and_then(|d| d.task_bot_state);

                            // Bot chat filter (when in a Bot chat and not toggled to "All project").
                            // Project conversations (`bot_filter.is_none() && target_pid.is_some()`)
                            // intentionally show ALL active tasks of that project!
                            if let Some((ref bot_id, ref bot_slug, _)) = bot_filter
                                && !show_all_in_bot
                            {
                                let matches_bot = is_linked
                                    || c.created_by == *bot_id
                                    || c.created_by == *bot_slug
                                    || c.created_by == format!("bot:{bot_id}")
                                    || c.created_by == format!("@{bot_slug}")
                                    || (is_main_bot && tb_state.is_some());
                                if !matches_bot {
                                    return None;
                                }
                            }

                            let ui_merging = merging_ids.contains(&c.id);

                            let (group, accent_bar, status_icon) =
                                classify_card_fast(c, digest, ui_merging);

                            // Mode filter (All | Active | Needs)
                            match mode {
                                TaskFilter::All => {}
                                TaskFilter::Active => {
                                    if c.resolved() {
                                        return None;
                                    }
                                }
                                TaskFilter::Needs => {
                                    if group != TaskGroup::NeedsYou {
                                        return None;
                                    }
                                }
                            }

                            let project = idx.projects.get(&c.project_id);
                            let stage_name = project
                                .and_then(|p| p.workflow.stages.iter().find(|st| st.id == c.stage))
                                .map(|st| st.name.clone())
                                .unwrap_or_else(|| c.stage.clone());
                            let branch =
                                c.branch
                                    .clone()
                                    .filter(|b| !b.trim().is_empty())
                                    .or_else(|| {
                                        c.workspace
                                            .as_ref()
                                            .and_then(|w| w.branch.clone())
                                            .filter(|b| !b.trim().is_empty())
                                    });
                            let worktree_path = c
                                .worktree
                                .clone()
                                .filter(|p| !p.trim().is_empty())
                                .or_else(|| {
                                    c.workspace
                                        .as_ref()
                                        .map(|w| w.path.clone())
                                        .filter(|p| !p.trim().is_empty())
                                });
                            // Text query filter
                            if !query.is_empty() {
                                let num_str = format!("#{}", c.number);
                                let hit = c.title.to_ascii_lowercase().contains(&query)
                                    || num_str.contains(&query)
                                    || stage_name.to_ascii_lowercase().contains(&query)
                                    || branch
                                        .as_deref()
                                        .is_some_and(|b| b.to_ascii_lowercase().contains(&query));
                                if !hit {
                                    return None;
                                }
                            }

                            Some(TaskRowModel {
                                id: c.id.clone(),
                                project_id: c.project_id.clone(),
                                project_name: project_names
                                    .get(c.project_id.as_str())
                                    .cloned()
                                    .unwrap_or_default(),
                                project_directory: project
                                    .map(|p| p.directory.clone())
                                    .unwrap_or_default(),
                                number: c.number,
                                title: c.title.clone(),
                                stage_name,
                                branch,
                                worktree_path,
                                pr_number: c.pull_request.as_ref().map(|pr| pr.number),
                                group,
                                accent_bar,
                                status_icon,
                                thread_linked: is_linked,
                            })
                        })
                        .collect()
                })
            })
        });

        let total_count = rows.len();
        let mut groups: [Vec<TaskRowModel>; 4] = Default::default();
        for row in rows {
            groups[row.group as usize].push(row);
        }
        for bucket in &mut groups {
            // Within each group: thread-linked first, then newest card number first.
            bucket.sort_by(|a, b| {
                b.thread_linked
                    .cmp(&a.thread_linked)
                    .then_with(|| b.number.cmp(&a.number))
            });
        }

        Some(TasksListModel {
            project_id: target_pid,
            show_project_badge,
            show_bot_scope_toggle,
            groups,
            total_count,
        })
    });

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(dynamic(move || {
            if let Some(cid) = focused_task.get() {
                let cid_expand = cid.clone();
                let on_back: Rc<dyn Fn()> = Rc::new(move || {
                    let pane = ui.focused_pane();
                    batch(move || {
                        ui.files.drilled_card.set(None);
                        if pane.page.get_untracked() == "chats" {
                            chat_list_override.set(true);
                        } else {
                            ui.files.workbench_card_preview.set(None);
                            pane.card.set(String::new());
                        }
                    });
                });
                let on_expand: Rc<dyn Fn()> = Rc::new(move || {
                    let pane = ui.focused_pane();
                    let project_id = ui.index.with_untracked(|idx| {
                        idx.cards.get(&cid_expand).map(|c| c.project_id.clone())
                    });
                    let cid_timeline = cid_expand.clone();
                    let cid_set = cid_expand.clone();
                    batch(move || {
                        ui.files.drilled_card.set(None);
                        ui.files.workbench_card_preview.set(None);
                        if let Some(pid) = project_id {
                            pane.project.set(pid);
                        }
                        pane.card.set(cid_set);
                        pane.card_standalone.set(true);
                        pane.page.set("card".into());
                        sidebar::close(ui);
                    });
                    pane.ensure_card_timeline(cid_timeline);
                });
                // Pass `ui.focused_pane()` (never root left-pane `ui`) to avoid split-pane leaks.
                let pane = ui.focused_pane();
                return untracked(|| {
                    crate::card::embedded_task_panel(pane, cid, Some(on_back), on_expand)
                        .into_element()
                });
            }

            if !on_chats.get() && matches!(ctx.get(), WorkbenchProjectContext::Unselected) {
                return workbench_project_picker(ui).into_element();
            }

            view_state.render_list(ui, list_model).into_element()
        }))
}

impl TasksViewState {
    fn render_list(self, ui: Ui, list_model: Memo<Option<TasksListModel>>) -> impl IntoElement {
        let TasksViewState {
            filter_query,
            filter_mode,
            bot_show_all_project,
            visible_limit,
            collapsed_groups,
            chat_list_override,
        } = self;
        let filter_pill = move |text_lbl: &'static str, mode: TaskFilter| {
            press_target()
                .h(px(22.))
                .px_1p5()
                .rounded(px(RADIUS_SM))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .bg(move || {
                    if filter_mode.get() == mode {
                        SELECTED
                    } else {
                        CLEAR
                    }
                })
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .on_press(move || filter_mode.set(mode))
                .child(
                    text(text_lbl)
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if filter_mode.get() == mode {
                                TEXT
                            } else {
                                MUTED
                            }
                        }),
                )
        };

        // 32px Micro-Toolbar
        let toolbar = view()
            .w_full()
            .h(px(32.))
            .px_2()
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(BORDER)
            .child(
                view()
                    .flex_1()
                    .min_w(px(64.))
                    .h(px(22.))
                    .px_1p5()
                    .rounded(px(RADIUS_SM))
                    .bg(INSET)
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        icon_tinted(Icon::Search, MUTED)
                            .w(px(11.))
                            .h(px(11.))
                            .flex_shrink_0(),
                    )
                    .child(
                        bound_field(
                            move || filter_query.get(),
                            move |next| {
                                if filter_query.with_untracked(|cur| cur != next) {
                                    filter_query.set(next.to_owned());
                                }
                            },
                            "Filter tasks…",
                        )
                        .h(px(20.))
                        .px_0()
                        .py_0()
                        .bg(CLEAR)
                        .border_color(CLEAR)
                        .text_size(px(11.5))
                        .flex_1()
                        .min_w(px(0.)),
                    )
                    .child(when(
                        move || !filter_query.get().is_empty(),
                        move || {
                            press_target()
                                .w(px(16.))
                                .h(px(16.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(CARD_HOVER))
                                .accessibility_label("Clear filter")
                                .on_press(move || filter_query.set(String::new()))
                                .child(icon_tinted(Icon::Close, MUTED).w(px(10.)).h(px(10.)))
                        },
                    )),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .flex_shrink_0()
                    .child(filter_pill("All", TaskFilter::All))
                    .child(filter_pill("Active", TaskFilter::Active))
                    .child(filter_pill("Needs", TaskFilter::Needs)),
            )
            .child(when(
                move || list_model.with(|m| m.as_ref().is_some_and(|x| x.show_bot_scope_toggle)),
                move || {
                    press_target()
                        .h(px(22.))
                        .px_1p5()
                        .rounded(px(RADIUS_SM))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .bg(move || {
                            if bot_show_all_project.get() {
                                SELECTED
                            } else {
                                CLEAR
                            }
                        })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .tooltip(hint_tooltip("Show all project tasks"))
                        .on_press(move || bot_show_all_project.update(|v| *v = !*v))
                        .child(
                            text("Project")
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || {
                                    if bot_show_all_project.get() {
                                        ACCENT
                                    } else {
                                        MUTED
                                    }
                                }),
                        )
                },
            ))
            .child(compact_icon_button(Icon::Plus, "New task", move || {
                let pane = ui.focused_pane();
                let target_pid = list_model
                    .with_untracked(|m| m.as_ref().and_then(|x| x.project_id.clone()))
                    .or_else(|| sidebar::resolved_project_id_untracked(ui));
                batch(move || {
                    pane.new_card();
                    if let Some(pid) = target_pid {
                        pane.draft_submit.card_target.set(pid);
                    }
                });
            }));

        view()
            .flex_1()
            .w_full()
            .min_h(px(0.))
            .min_w(px(0.))
            .overflow_hidden()
            .flex_col()
            .child(toolbar)
            .child(
                scroll()
                    .flex_1()
                    .w_full()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .child(dynamic(move || {
                        let Some(m) = list_model.get() else {
                            return view().into_element();
                        };
                        if m.total_count == 0 {
                            return view()
                                .w_full()
                                .min_w(px(0.))
                                .p_5()
                                .items_center()
                                .child(muted("No tasks").text_size(px(12.5)))
                                .into_element();
                        }

                        let limit = visible_limit.get();
                        let collapsed = collapsed_groups.get();
                        let show_project = m.show_project_badge;

                        let mut remaining_budget = limit;
                        let mut shown_count = 0usize;
                        let mut group_slices: Vec<(TaskGroup, usize, bool, Vec<TaskRowModel>)> =
                            Vec::new();
                        for g in TaskGroup::ALL {
                            let bucket = &m.groups[g as usize];
                            if bucket.is_empty() {
                                continue;
                            }
                            let is_collapsed = collapsed[g as usize];
                            let total_in_group = bucket.len();
                            let rows = if is_collapsed || remaining_budget == 0 {
                                Vec::new()
                            } else {
                                let take = total_in_group.min(remaining_budget);
                                remaining_budget = remaining_budget.saturating_sub(take);
                                shown_count += take;
                                bucket[..take].to_vec()
                            };
                            group_slices.push((g, total_in_group, is_collapsed, rows));
                        }
                        let hidden_more = m.total_count.saturating_sub(
                            group_slices
                                .iter()
                                .filter(|(_, _, is_col, _)| !*is_col)
                                .map(|(_, _, _, r)| r.len())
                                .sum::<usize>()
                                + group_slices
                                    .iter()
                                    .filter(|(_, _, is_col, _)| *is_col)
                                    .map(|(_, total, _, _)| *total)
                                    .sum::<usize>(),
                        );
                        let _ = shown_count;

                        let mut container = view().w_full().min_w(px(0.)).flex_col();
                        for (group, group_total, is_collapsed, rows) in group_slices {
                            let g_idx = group as usize;
                            let chevron = if is_collapsed { "▸" } else { "▾" };
                            let header_color = match group {
                                TaskGroup::NeedsYou => ATTENTION,
                                TaskGroup::Running => ACCENT,
                                TaskGroup::InReview => HIGHLIGHT,
                                TaskGroup::Backlog => MUTED,
                            };
                            container = container.child(
                                press_target()
                                    .w_full()
                                    .h(px(26.))
                                    .px_2p5()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .border_b_1()
                                    .border_color(BORDER)
                                    .hover(|s| s.bg(INSET))
                                    .focus(|s| s.border_1().border_color(ACCENT))
                                    .on_press(move || {
                                        collapsed_groups.update(|arr| arr[g_idx] = !arr[g_idx]);
                                    })
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                text(chevron)
                                                    .text_size(px(10.5))
                                                    .text_color(header_color),
                                            )
                                            .child(
                                                text(group.label())
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(header_color),
                                            ),
                                    )
                                    .child(
                                        muted(group_total.to_string())
                                            .font_family(MONO_FONT)
                                            .tabular_nums()
                                            .text_size(px(10.5)),
                                    ),
                            );

                            if !is_collapsed && !rows.is_empty() {
                                container =
                                    container.child(view().w_full().min_w(px(0.)).child(each(
                                        move || rows.clone(),
                                        |r| r.id.clone(),
                                        move |row, _| {
                                            dynamic(move || {
                                                render_task_row(
                                                    ui,
                                                    row.get(),
                                                    show_project,
                                                    chat_list_override,
                                                )
                                                .into_element()
                                            })
                                        },
                                    )));
                            }
                        }

                        if hidden_more > 0 {
                            container = container.child(
                                view()
                                    .w_full()
                                    .py_2()
                                    .items_center()
                                    .justify_center()
                                    .child(compact_action(
                                        format!("Show more ({hidden_more})"),
                                        Variant::Quiet,
                                        move |_| visible_limit.update(|n| *n += PAGE_SIZE),
                                    )),
                            );
                        }

                        container.into_element()
                    })),
            )
    }
}

fn render_task_row(
    ui: Ui,
    row: TaskRowModel,
    show_project: bool,
    chat_list_override: Signal<bool>,
) -> impl IntoElement {
    let cid_open = row.id.clone();
    let title_tip = row.title.clone();
    let has_diff = row.worktree_path.is_some() || row.branch.is_some() || row.pr_number.is_some();
    let wt_for_diff = task_worktree_target(&row);
    let wt_for_shell = wt_for_diff.clone();

    let bar_color = match row.accent_bar {
        AccentBar::Danger => Some(DANGER),
        AccentBar::Attention => Some(ATTENTION),
        AccentBar::Accent => Some(ACCENT),
        AccentBar::None => None,
    };

    let mut meta_row = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5();

    if show_project && !row.project_name.is_empty() {
        meta_row = meta_row.child(
            muted(row.project_name)
                .text_size(px(11.))
                .truncate()
                .max_w(px(96.))
                .flex_shrink_0(),
        );
    }
    if let Some(branch) = row.branch {
        let tip = branch.clone();
        meta_row = meta_row.child(
            muted(format!("⎇ {branch}"))
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .tooltip(hint_tooltip(tip)),
        );
    }
    if let Some(pr) = row.pr_number {
        meta_row = meta_row.child(
            muted(format!("PR #{pr}"))
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(10.5))
                .flex_shrink_0(),
        );
    }

    let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
    if has_diff {
        actions = actions.child(
            press_target()
                .h(px(20.))
                .px_1p5()
                .rounded(px(RADIUS_SM))
                .items_center()
                .justify_center()
                .bg(CLEAR)
                .hover(|s| s.bg(CARD_HOVER))
                .focus(|s| s.border_1().border_color(ACCENT))
                .tooltip(hint_tooltip("Open Task Diff in Workbench"))
                .on_press(move || {
                    sidebar::open_worktree_tab(ui, wt_for_diff.clone(), WorkbenchTab::Diff);
                })
                .child(muted("Diff").text_size(px(11.))),
        );
    }
    actions = actions.child(
        press_target()
            .h(px(20.))
            .px_1p5()
            .rounded(px(RADIUS_SM))
            .items_center()
            .justify_center()
            .bg(CLEAR)
            .hover(|s| s.bg(CARD_HOVER))
            .focus(|s| s.border_1().border_color(ACCENT))
            .tooltip(hint_tooltip("Open Task Shell in Workbench"))
            .on_press(move || {
                sidebar::open_worktree_tab(ui, wt_for_shell.clone(), WorkbenchTab::Shell);
            })
            .child(muted(">_").font_family(MONO_FONT).text_size(px(10.5))),
    );

    let mut outer = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .border_b_1()
        .border_color(BORDER)
        .hover(|s| s.bg(INSET));

    if let Some(color) = bar_color {
        outer = outer.child(view().w(px(2.)).flex_shrink_0().bg(color));
    }

    outer.child(
        view()
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .px_2p5()
            .py_1p5()
            .gap_1()
            .child(
                press_target()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .rounded(px(RADIUS_SM))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .tooltip(hint_tooltip(title_tip))
                    .on_press(move || {
                        chat_list_override.set(false);
                        open_task(ui, cid_open.clone());
                    })
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w(px(0.))
                            .flex_1()
                            .overflow_hidden()
                            .children(row.status_icon.map(render_task_status_icon))
                            .child(
                                muted(format!("#{}", row.number))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.))
                                    .tabular_nums()
                                    .flex_shrink_0(),
                            )
                            .child(
                                label(row.title)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .flex_1()
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(
                        view()
                            .h(px(18.))
                            .px_1p5()
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(muted(row.stage_name).text_size(px(10.5))),
                    ),
            )
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(meta_row)
                    .child(actions),
            ),
    )
}
