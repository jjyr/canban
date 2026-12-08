//! Curated command catalog for global bindings, Terminal keys and Command Palette (`⌘/`, `/`, `>…`).
//!
//! Focuses on primary navigation, workspace operations, and high-frequency actions rather than
//! duplicating every in-page form control, sort toggle, or low-frequency settings button.
use crate::presenter::*;
use nsh_core::{keymap::When, prelude::*};
use serde_json::json;

#[derive(Clone, Copy)]
pub struct Command {
    pub id: &'static str,
    pub title: &'static str,
    pub key: &'static str,
    pub display: &'static str,
    pub context: &'static str,
    pub keywords: &'static str,
}

macro_rules! platform_str {
    ($mac:expr, $other:expr) => {{
        #[cfg(target_os = "macos")]
        {
            $mac
        }
        #[cfg(not(target_os = "macos"))]
        {
            $other
        }
    }};
}

pub mod shortcuts {
    pub const SUBMIT_KEY: &str = platform_str!("mod+enter", "ctrl+enter");
    pub const SUBMIT_DISPLAY: &str = platform_str!("⌘Enter", "Ctrl+Enter");

    pub const SAVE_WORKFLOW_KEY: &str = platform_str!("mod+s", "ctrl+s");
    pub const SAVE_WORKFLOW_DISPLAY: &str = platform_str!("⌘S", "Ctrl+S");

    pub const NOTIFICATIONS_KEY: &str = platform_str!("mod+i", "ctrl+shift+i");
    pub const NOTIFICATIONS_DISPLAY: &str = platform_str!("⌘I", "Ctrl+Shift+I");

    pub const NEW_CARD_KEY: &str = platform_str!("mod+n", "ctrl+shift+n");
    pub const NEW_CARD_DISPLAY: &str = platform_str!("⌘N", "Ctrl+Shift+N");

    pub const QUICK_OPEN_KEY: &str = platform_str!("mod+o", "ctrl+shift+o");
    pub const QUICK_OPEN_DISPLAY: &str = platform_str!("⌘O", "Ctrl+Shift+O");

    pub const COMMANDS_KEY: &str = platform_str!("mod+/", "ctrl+shift+/");
    pub const COMMANDS_DISPLAY: &str = platform_str!("⌘/", "Ctrl+Shift+/");

    pub const CARD_TERMINAL_KEY: &str = platform_str!("mod+j", "ctrl+shift+j");
    pub const CARD_TERMINAL_DISPLAY: &str = platform_str!("⌘J", "Ctrl+Shift+J");

    pub const NEW_TERMINAL_KEY: &str = platform_str!("mod+t", "ctrl+shift+t");
    pub const NEW_TERMINAL_DISPLAY: &str = platform_str!("⌘T", "Ctrl+Shift+T");

    pub const CLOSE_TERMINAL_KEY: &str = platform_str!("mod+w", "ctrl+shift+w");
    pub const CLOSE_TERMINAL_DISPLAY: &str = platform_str!("⌘W", "Ctrl+Shift+W");

    pub const NEXT_TAB_KEY: &str = platform_str!("mod+shift+]", "ctrl+shift+]");
    pub const NEXT_TAB_DISPLAY: &str = platform_str!("⌘⇧]", "Ctrl+Shift+]");

    pub const PREV_TAB_KEY: &str = platform_str!("mod+shift+[", "ctrl+shift+[");
    pub const PREV_TAB_DISPLAY: &str = platform_str!("⌘⇧[", "Ctrl+Shift+[");

    pub const BACK_KEY: &str = platform_str!("mod+[", "ctrl+alt+[");
    pub const BACK_DISPLAY: &str = platform_str!("⌘[", "Ctrl+Alt+[");

    pub const FORWARD_KEY: &str = platform_str!("mod+]", "ctrl+alt+]");
    pub const FORWARD_DISPLAY: &str = platform_str!("⌘]", "Ctrl+Alt+]");
}

pub const CREATE_CARD: Command = Command {
    id: "create-card",
    title: "Create Card",
    key: shortcuts::SUBMIT_KEY,
    display: shortcuts::SUBMIT_DISPLAY,
    context: "New Card",
    keywords: "submit",
};

pub const SEND_COMMENT: Command = Command {
    id: "send-comment",
    title: "Send comment",
    key: shortcuts::SUBMIT_KEY,
    display: shortcuts::SUBMIT_DISPLAY,
    context: "Card comment",
    keywords: "reply",
};

pub const CATALOG: &[Command] = &[
    Command {
        id: "toggle-notifications",
        title: "Toggle Live Activity & Notifications",
        key: shortcuts::NOTIFICATIONS_KEY,
        display: shortcuts::NOTIFICATIONS_DISPLAY,
        context: "Global",
        keywords: "live activity pulse notifications overview alerts running blocked queued status slots",
    },
    Command {
        id: "toggle-hosts",
        title: "Toggle Connected Hosts",
        key: "",
        display: "Hosts",
        context: "Global",
        keywords: "hosts machines tailscale ssh remote server canband",
    },
    Command {
        id: "connect-machine",
        title: "Connect a Machine…",
        key: "",
        display: "Hosts",
        context: "Global",
        keywords: "connect pair machine host tailscale ssh linux remote canband",
    },
    Command {
        id: "go-diagnostics",
        title: "Open Diagnostics",
        key: "",
        display: "Settings",
        context: "Preferences",
        keywords: "diagnostics health logs server.log herdr sqlite latency tailscale",
    },
    Command {
        id: "new-card",
        title: "New Card",
        key: shortcuts::NEW_CARD_KEY,
        display: shortcuts::NEW_CARD_DISPLAY,
        context: "Global",
        keywords: "task create",
    },
    Command {
        id: "quick-open",
        title: "Quick Open",
        key: shortcuts::QUICK_OPEN_KEY,
        display: shortcuts::QUICK_OPEN_DISPLAY,
        context: "Global",
        keywords: "search jump",
    },
    Command {
        id: "open-file",
        title: "Open File…",
        key: "",
        display: "",
        context: "Global",
        keywords: "file editor path code remote",
    },
    Command {
        id: "open-editor",
        title: "Toggle Editor Sidebar",
        key: "",
        display: "",
        context: "Global",
        keywords: "files source tabs",
    },
    Command {
        id: "editor-new-file",
        title: "Editor: New File",
        key: "",
        display: "Editor",
        context: "Editor",
        keywords: "new untitled buffer file create",
    },
    Command {
        id: "editor-save",
        title: "Editor: Save",
        key: "mod+s",
        display: platform_str!("⌘S", "Ctrl+S"),
        context: "Editor",
        keywords: "save write file disk",
    },
    Command {
        id: "editor-save-as",
        title: "Editor: Save As…",
        key: "mod+shift+s",
        display: platform_str!("⇧⌘S", "Ctrl+Shift+S"),
        context: "Editor",
        keywords: "save as copy duplicate path",
    },
    Command {
        id: "editor-save-all",
        title: "Editor: Save All",
        key: "",
        display: "Editor",
        context: "Editor",
        keywords: "save all dirty tabs files",
    },
    Command {
        id: "editor-reload",
        title: "Editor: Reload from Disk",
        key: "",
        display: "Editor",
        context: "Editor",
        keywords: "reload refresh revert disk file",
    },
    Command {
        id: "editor-revert",
        title: "Editor: Revert Changes",
        key: "",
        display: "Editor",
        context: "Editor",
        keywords: "revert discard restore baseline",
    },
    Command {
        id: "editor-toggle-read-only",
        title: "Editor: Toggle Read-Only",
        key: "",
        display: "Editor",
        context: "Editor",
        keywords: "read only lock unlock edit",
    },
    Command {
        id: "editor-close-tab",
        title: "Editor: Close Tab",
        key: "mod+w",
        display: platform_str!("⌘W", "Ctrl+W"),
        context: "Editor",
        keywords: "close tab file",
    },
    Command {
        id: "open-other-pane",
        title: "Open in Other Pane…",
        key: "",
        display: "",
        context: "Global",
        keywords: "split right left side navigation",
    },
    Command {
        id: "close-pane",
        title: "Close Split Pane",
        key: "",
        display: "",
        context: "Global",
        keywords: "split right single pane",
    },
    Command {
        id: "shortcuts",
        title: "Commands & Shortcuts",
        key: shortcuts::COMMANDS_KEY,
        display: shortcuts::COMMANDS_DISPLAY,
        context: "Global",
        keywords: "commands palette >",
    },
    Command {
        id: "toggle-card-terminal",
        title: "Toggle Card Live Terminal",
        key: shortcuts::CARD_TERMINAL_KEY,
        display: shortcuts::CARD_TERMINAL_DISPLAY,
        context: "Card",
        keywords: "split cli side-by-side discuss conversation",
    },
    Command {
        id: "new-terminal",
        title: "New Terminal",
        key: shortcuts::NEW_TERMINAL_KEY,
        display: shortcuts::NEW_TERMINAL_DISPLAY,
        context: "Global",
        keywords: "shell pty standalone",
    },
    Command {
        id: "new-worktree",
        title: "New Managed Branch Worktree…",
        key: "",
        display: "Terminals",
        context: "Worktrees",
        keywords: "git branch checkout worktree spike standalone",
    },
    Command {
        id: "close-terminal",
        title: "Close Terminal",
        key: shortcuts::CLOSE_TERMINAL_KEY,
        display: shortcuts::CLOSE_TERMINAL_DISPLAY,
        context: "Terminals",
        keywords: "tab",
    },
    Command {
        id: "next-tab",
        title: "Next Terminal tab",
        key: shortcuts::NEXT_TAB_KEY,
        display: shortcuts::NEXT_TAB_DISPLAY,
        context: "Terminals",
        keywords: "",
    },
    Command {
        id: "previous-tab",
        title: "Previous Terminal tab",
        key: shortcuts::PREV_TAB_KEY,
        display: shortcuts::PREV_TAB_DISPLAY,
        context: "Terminals",
        keywords: "",
    },
    Command {
        id: "back",
        title: "Back",
        key: shortcuts::BACK_KEY,
        display: shortcuts::BACK_DISPLAY,
        context: "Global",
        keywords: "history",
    },
    Command {
        id: "forward",
        title: "Forward",
        key: shortcuts::FORWARD_KEY,
        display: shortcuts::FORWARD_DISPLAY,
        context: "Global",
        keywords: "history",
    },
    Command {
        id: "mark-all-read",
        title: "Mark All Updates as Read",
        key: "",
        display: "Notifications",
        context: "Notifications",
        keywords: "notifications clear unread overview",
    },
    Command {
        id: "go-board",
        title: "Go to Board",
        key: "",
        display: "Board",
        context: "Navigation",
        keywords: "kanban cards",
    },
    Command {
        id: "filter-board-mine",
        title: "Filter Board: Mine",
        key: "",
        display: "Board",
        context: "Board",
        keywords: "author me my cards created by me filter",
    },
    Command {
        id: "filter-board-more",
        title: "Filter Board: GitHub State or Scheduled…",
        key: "",
        display: "Board",
        context: "Board",
        keywords: "more filters open closed draft merged scheduled",
    },
    Command {
        id: "clear-board-filters",
        title: "Clear Board Filters",
        key: "",
        display: "Board",
        context: "Board",
        keywords: "tag filter reset show all",
    },
    Command {
        id: "go-terminals",
        title: "Go to Terminals",
        key: "",
        display: "Terminals",
        context: "Navigation",
        keywords: "shell cli",
    },
    Command {
        id: "go-review",
        title: "Go to Git",
        key: "",
        display: "Git",
        context: "Navigation",
        keywords: "diff review compare patch branch commit",
    },
    Command {
        id: "go-inbox",
        title: "Go to Today Inbox",
        key: "",
        display: "Inbox",
        context: "Navigation",
        keywords: "inbox today daily triage github notifications schedule defer",
    },
    Command {
        id: "inbox-defer-all",
        title: "Inbox: Defer All Remaining Items…",
        key: "",
        display: "Inbox",
        context: "Inbox",
        keywords: "inbox defer postpone tomorrow end of day clear sweep",
    },
    Command {
        id: "go-insights",
        title: "Go to Insights",
        key: "",
        display: "Insights",
        context: "Navigation",
        keywords: "statistics metrics charts kanban merged completion scheduling throughput cadence",
    },
    Command {
        id: "go-workflows",
        title: "Open Project Workflows",
        key: "",
        display: "Project",
        context: "Navigation",
        keywords: "studio stages yaml",
    },
    Command {
        id: "go-schedules",
        title: "Open Scheduled Tasks",
        key: "",
        display: "Schedules",
        context: "Global",
        keywords: "cron timer schedule global host periodic automation attention",
    },
    Command {
        id: "new-scheduled-workflow",
        title: "New Scheduled Task",
        key: "",
        display: "Schedules",
        context: "Schedules",
        keywords: "cron timer schedule workflow create global project periodic",
    },
    Command {
        id: "edit-workflow-agent",
        title: "Edit Workflows with Default Agent",
        key: "",
        display: "Workflows",
        context: "Project",
        keywords: "edit with agent configuration assistant yaml terminal",
    },
    Command {
        id: "go-agent-setup",
        title: "Agents · Setup & Enabled Providers",
        key: "",
        display: "Agents",
        context: "Preferences",
        keywords: "agent-setup setup agent onboard enable disable herdr identities default",
    },
    Command {
        id: "go-project-agents",
        title: "Agents · Project Identities & Overrides",
        key: "",
        display: "Project",
        context: "Preferences",
        keywords: "project-agents setup agent identity override roles model effort",
    },
    Command {
        id: "go-settings-agents",
        title: "Agents · Identities & Custom Commands",
        key: "",
        display: "Settings",
        context: "Preferences",
        keywords: "agents identities command argv custom cli model effort defaults",
    },
    Command {
        id: "go-drafts",
        title: "Open Drafts",
        key: "",
        display: "Workspace",
        context: "Navigation",
        keywords: "unsent",
    },
    Command {
        id: "go-archive",
        title: "Open Archived Cards",
        key: "",
        display: "Project",
        context: "Navigation",
        keywords: "archived closed cards project archive",
    },
    Command {
        id: "go-settings",
        title: "Open Settings",
        key: "",
        display: "App",
        context: "Navigation",
        keywords: "preferences config identities",
    },
    Command {
        id: "go-project-location",
        title: "Configure Project Work Location",
        key: "",
        display: "Project",
        context: "Navigation",
        keywords: "directory folder repository path",
    },
    Command {
        id: "go-github-repo",
        title: "Configure Project GitHub Repository",
        key: "",
        display: "GitHub",
        context: "Navigation",
        keywords: "sync repo owner",
    },
    Command {
        id: "sync-github-repo",
        title: "Sync Project GitHub Repository",
        key: "",
        display: "GitHub",
        context: "Project",
        keywords: "refresh issues pull requests intake",
    },
    Command {
        id: "go-github-account",
        title: "GitHub Account & Access",
        key: "",
        display: "GitHub",
        context: "Preferences",
        keywords: "oauth login token",
    },
    Command {
        id: "new-project",
        title: "Create New Project…",
        key: "",
        display: "Workspace",
        context: "Navigation",
        keywords: "add repository",
    },
    Command {
        id: "switch-project",
        title: "Switch Project",
        key: "",
        display: "Workspace",
        context: "Navigation",
        keywords: "choose project",
    },
    Command {
        id: "archive-project",
        title: "Archive Current Project…",
        key: "",
        display: "Project",
        context: "Project",
        keywords: "archive hide project workspace",
    },
    Command {
        id: "go-archived-projects",
        title: "Archived Projects",
        key: "",
        display: "Settings",
        context: "Navigation",
        keywords: "archived projects restore storage cold archive",
    },
    Command {
        id: "popout-card-terminal",
        title: "Pop Out Card Terminal to Terminals",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "full screen expand pty",
    },
    Command {
        id: "open-terminal-diff",
        title: "View Terminal Changes in Git",
        key: "",
        display: "Terminal",
        context: "Terminal",
        keywords: "diff compare branch current directory",
    },
    Command {
        id: "sync-terminal-git",
        title: "Sync Terminal Git Branch (Pull & Push)",
        key: "",
        display: "Terminal",
        context: "Terminal",
        keywords: "git sync pull push remote branch upstream terminal",
    },
    Command {
        id: "copy-card-branch",
        title: "Copy Card Branch",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "git branch clipboard",
    },
    Command {
        id: "open-card-diff",
        title: "Open Card Diff in Git",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "git review compare patch changes pr diff",
    },
    Command {
        id: "agent-review-pr",
        title: "Run Agent PR Review",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "agent reviewer pr diff draft comments",
    },
    Command {
        id: "discard-review-draft",
        title: "Discard Local PR Review Drafts",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "discard clear review draft comments",
    },
    Command {
        id: "advance-card-stage",
        title: "Advance Card to Next Stage",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "move next stage workflow pipeline column develop review",
    },
    Command {
        id: "quick-merge-card",
        title: "Quick Merge Current Card",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "accept deliver merge branch",
    },
    Command {
        id: "retry-auto-merge",
        title: "Retry Auto-Merge",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "deliver queue merge conflict auto-merge merger",
    },
    Command {
        id: "edit-card",
        title: "Edit Card Description",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "task body title",
    },
    Command {
        id: "open-card-pr",
        title: "Open Card PR on GitHub",
        key: "",
        display: "GitHub",
        context: "Card",
        keywords: "pull request github browser link jump",
    },
    Command {
        id: "resolve-card",
        title: "Mark Current Card as Resolved",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "resolve done finish complete close outcome",
    },
    Command {
        id: "reopen-card",
        title: "Reopen Resolved Card",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "reopen unresolve undo restore",
    },
    Command {
        id: "archive-card",
        title: "Archive or Restore Current Card",
        key: "",
        display: "Card",
        context: "Card",
        keywords: "close reopen lifecycle",
    },
    Command {
        id: "toggle-terminal-sidebar",
        title: "Toggle Terminal Sidebar",
        key: "",
        display: "Terminals",
        context: "Terminals",
        keywords: "tree panel hide show",
    },
    Command {
        id: "terminals-collapse-others",
        title: "Terminals: Collapse Other Worktrees",
        key: "",
        display: "Terminals",
        context: "Terminals",
        keywords: "fold collapse worktree project sidebar tree",
    },
    Command {
        id: "terminals-expand-all",
        title: "Terminals: Expand All Worktrees",
        key: "",
        display: "Terminals",
        context: "Terminals",
        keywords: "unfold expand worktree project sidebar tree",
    },
    Command {
        id: "rename-terminal",
        title: "Rename Current Terminal Tab…",
        key: "",
        display: "Terminals",
        context: "Terminals",
        keywords: "label title",
    },
    Command {
        id: "interrupt-terminal",
        title: "Interrupt Active Terminal",
        key: "",
        display: "Terminals",
        context: "Terminals",
        keywords: "stop sigint ctrl-c",
    },
    Command {
        id: "choose-theme",
        title: "Choose Theme",
        key: "",
        display: "Appearance",
        context: "Preferences",
        keywords: "dark light color",
    },
    Command {
        id: "choose-terminal-font",
        title: "Choose Terminal Font…",
        key: "",
        display: "Appearance",
        context: "Preferences",
        keywords: "monospace family size",
    },
    Command {
        id: "toggle-awake",
        title: "Toggle Keep Host Awake",
        key: "",
        display: "System",
        context: "Preferences",
        keywords: "coffee sleep caffeinate power",
    },
    Command {
        id: "refresh-usage",
        title: "Refresh Subscription Usage",
        key: "",
        display: "System",
        context: "Preferences",
        keywords: "quota codex claude limits",
    },
    Command {
        id: "check-updates",
        title: "Check for Application Updates",
        key: "",
        display: "System",
        context: "Preferences",
        keywords: "upgrade version release",
    },
    Command {
        id: "report-issue",
        title: "Report an Issue…",
        key: "",
        display: "Support",
        context: "Preferences",
        keywords: "bug feedback diagnostics",
    },
    Command {
        id: "git-related-card",
        title: "Git: Open Related Card",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "worktree path card",
    },
    Command {
        id: "git-fold-file",
        title: "Git: Toggle Selected File Diff",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "collapse expand fold changes",
    },
    Command {
        id: "git-refresh",
        title: "Git: Refresh",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "reload refresh refs log diff",
    },
    Command {
        id: "git-fetch",
        title: "Git: Fetch Remote",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "fetch origin remote sync prune",
    },
    Command {
        id: "git-pull",
        title: "Git: Pull (Fast-Forward Only)",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "pull ff-only fast-forward sync update",
    },
    Command {
        id: "git-push",
        title: "Git: Push Current Branch",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "push origin publish upstream",
    },
    Command {
        id: "git-stage-all",
        title: "Git: Stage All Changes",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "stage add working tree index",
    },
    Command {
        id: "git-unstage-all",
        title: "Git: Unstage All Changes",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "unstage reset index",
    },
    Command {
        id: "git-working-tree",
        title: "Git: Open Working Tree & Commit Composer",
        key: "",
        display: "Git",
        context: "Git",
        keywords: "commit amend stage status diff",
    },
];

pub fn execute(ui: Ui, id: &str) {
    if id == "toggle-notifications" || id == "go-overview" {
        ui.quick_open.set(false);
        crate::overview::toggle(ui);
        return;
    }
    match id {
        "open-file" => {
            crate::files::show_picker(ui);
            return;
        }
        "open-editor" => {
            ui.quick_open.set(false);
            crate::files::sidebar::toggle(ui);
            return;
        }
        "editor-new-file" => {
            ui.quick_open.set(false);
            crate::files::new_file(ui);
            return;
        }
        "editor-save" => {
            ui.quick_open.set(false);
            crate::files::save_active(ui);
            return;
        }
        "editor-save-as" => {
            ui.quick_open.set(false);
            crate::files::save_as_active(ui);
            return;
        }
        "editor-save-all" => {
            ui.quick_open.set(false);
            crate::files::save_all(ui);
            return;
        }
        "editor-reload" => {
            ui.quick_open.set(false);
            crate::files::reload_active(ui);
            return;
        }
        "editor-revert" => {
            ui.quick_open.set(false);
            crate::files::revert_active(ui);
            return;
        }
        "editor-toggle-read-only" => {
            ui.quick_open.set(false);
            crate::files::toggle_read_only_active(ui);
            return;
        }
        "editor-close-tab" => {
            ui.quick_open.set(false);
            crate::files::close_active_tab(ui);
            return;
        }
        "open-other-pane" => {
            ui.quick_open.set(false);
            if let Some(other) = ui.open_other_pane() {
                other.show_search(false);
            }
            return;
        }
        "close-pane" => {
            ui.quick_open.set(false);
            crate::panes::close(ui);
            return;
        }
        _ => {}
    }
    crate::utilities::close(ui);
    ui.quick_open.set(false);

    if let Some(key) = id.strip_prefix("git-fold:") {
        crate::review::toggle_file(ui, key.to_owned());
        return;
    }
    if let Some(key) = id.strip_prefix("git-file:") {
        crate::review::focus_file(ui, key.to_owned());
        return;
    }
    if let Some(path) = id.strip_prefix("git-checkout:") {
        crate::review::git_ops::select_checkout(ui, path.to_owned());
        return;
    }
    if let Some(stage_id) = id.strip_prefix("move-card:") {
        if let Some(card) = ui.current_card().filter(|c| c.active()) {
            crate::presenter::move_card(ui, &card.id, stage_id);
        }
        return;
    }
    if let Some(kind) = id.strip_prefix("filter-board-type:") {
        let pid = ui.project.get_untracked();
        crate::github::filters::edit(ui, &pid, |f| f.set_kind(kind));
        ui.navigate("board");
        return;
    }
    if let Some(author) = id.strip_prefix("filter-board-author:") {
        let pid = ui.project.get_untracked();
        crate::github::filters::edit(ui, &pid, |f| {
            f.set_author(if author.is_empty() { "" } else { "author" }, author)
        });
        ui.navigate("board");
        return;
    }
    if let Some(tag) = id.strip_prefix("filter-tag:") {
        let pid = ui.project.get_untracked();
        if !pid.is_empty() {
            crate::tags::toggle_board_filter(ui, &pid, tag);
            ui.navigate("board");
        }
        return;
    }
    if let Some(wt_id) = id.strip_prefix("worktree-shell:") {
        if let Some(wt) = ui
            .snapshot
            .with_untracked(|s| s.worktrees.iter().find(|w| w.id == wt_id).cloned())
        {
            crate::terminals::worktrees::open_shell(ui, &wt);
        }
        return;
    }
    if let Some(wt_id) = id.strip_prefix("worktree-promote:") {
        if ui
            .snapshot
            .with_untracked(|s| s.worktrees.iter().any(|w| w.id == wt_id))
        {
            ui.worktree_promote.set(Some(wt_id.to_owned()));
        }
        return;
    }
    if let Some(wt_id) = id.strip_prefix("worktree-diff:") {
        if let Some(wt) = ui
            .snapshot
            .with_untracked(|s| s.worktrees.iter().find(|w| w.id == wt_id).cloned())
        {
            crate::terminals::worktrees::open_diff(ui, &wt);
        }
        return;
    }
    if let Some(wt_id) = id.strip_prefix("worktree-delete:") {
        if ui
            .snapshot
            .with_untracked(|s| s.worktrees.iter().any(|w| w.id == wt_id))
        {
            crate::terminals::worktrees::request_remove(ui, wt_id.to_owned(), false);
        }
        return;
    }
    if let Some(sched_id) = id.strip_prefix("schedule-open:") {
        let scope = ui.snapshot.with_untracked(|s| {
            s.schedule_states
                .iter()
                .find(|st| st.id == sched_id)
                .map(|st| {
                    let hid = if st.host_id.is_empty() {
                        s.schedule_host(&st.id)
                    } else {
                        st.host_id.as_str()
                    };
                    crate::schedules::encode_scope_key(&st.project_id, hid)
                })
        });
        crate::schedules::open(ui, scope, Some(sched_id.to_owned()));
        return;
    }
    if let Some(sched_id) = id.strip_prefix("schedule-run:") {
        crate::workflows::trigger_schedule_by_id(ui, sched_id);
        return;
    }
    if let Some(sched_id) = id.strip_prefix("schedule-toggle:") {
        crate::workflows::toggle_schedule_by_id(ui, sched_id);
        return;
    }

    match id {
        "back" => crate::navigation::go(ui, false),
        "forward" => crate::navigation::go(ui, true),
        "new-card" => ui.new_card(),
        "create-card" if ui.page.get_untracked() == "new-card" => {
            ui.card_submit.update(|n| *n += 1)
        }
        "save-card" => ui.task_submit.update(|n| *n += 1),
        "send-comment" if ui.current_card().is_some() => ui.comment_submit.update(|n| *n += 1),
        "quick-open" => ui.show_search(false),
        "shortcuts" => {
            ui.utility_popup.set(String::new());
            ui.project_picker.set(false);
            ui.search_query.set(">".into());
            ui.quick_open.set(true);
        }
        "mark-all-read" => crate::overview::mark_all_read(ui, None),
        "go-board" => ui.open_board(),
        "clear-board-filters" => {
            crate::github::filters::reset(ui);
            ui.navigate("board");
        }
        "filter-board-mine" => {
            crate::github::filters::mine(ui);
            ui.navigate("board");
        }
        "filter-board-more" => {
            ui.navigate("board");
            crate::github::filters::open_more(ui, ui.project.get_untracked());
        }
        "go-terminals" => ui.navigate("terminals"),
        "go-review" => crate::review::open_compare(ui),
        "go-inbox" => ui.navigate("inbox"),
        "inbox-defer-all" => {
            ui.navigate("inbox");
            crate::inbox::defer_remaining_all(ui);
        }
        "go-insights" => ui.navigate("insights"),
        "insights-today" => {
            crate::insights::intent(ui, "today");
            ui.navigate("insights");
        }
        "insights-previous-day" => {
            crate::insights::intent(ui, "previous-day");
            ui.navigate("insights");
        }
        "insights-next-day" => {
            crate::insights::intent(ui, "next-day");
            ui.navigate("insights");
        }
        "insights-apply-date" => {
            crate::insights::intent(ui, "apply-date");
            ui.navigate("insights");
        }
        "insights-compare-previous" => {
            crate::insights::intent(ui, "compare-previous");
            ui.navigate("insights");
        }
        "insights-compare-week" => {
            crate::insights::intent(ui, "compare-week");
            ui.navigate("insights");
        }
        "insights-metric-merged" => {
            crate::insights::intent(ui, "metric-merged");
            ui.navigate("insights");
        }
        "insights-metric-dwell" => {
            crate::insights::intent(ui, "metric-dwell");
            ui.navigate("insights");
        }
        "insights-metric-agent" => {
            crate::insights::intent(ui, "metric-agent");
            ui.navigate("insights");
        }
        "insights-group-profile" => {
            crate::insights::intent(ui, "group-profile");
            ui.navigate("insights");
        }
        "insights-group-model" => {
            crate::insights::intent(ui, "group-model");
            ui.navigate("insights");
        }
        "insights-sort-time" => {
            crate::insights::intent(ui, "sort-time");
            ui.navigate("insights");
        }
        "insights-sort-created" => {
            crate::insights::intent(ui, "sort-created");
            ui.navigate("insights");
        }
        "insights-sort-merged" => {
            crate::insights::intent(ui, "sort-merged");
            ui.navigate("insights");
        }
        "insights-cards-created" => {
            crate::insights::intent(ui, "cards-created");
            ui.navigate("insights");
        }
        "insights-cards-merged" => {
            crate::insights::intent(ui, "cards-merged");
            ui.navigate("insights");
        }
        "insights-cards-close" => {
            crate::insights::intent(ui, "cards-close");
            ui.navigate("insights");
        }
        "insights-hourly-merged" => {
            crate::insights::intent(ui, "hourly-merged");
            ui.navigate("insights");
        }
        "insights-hourly-created" => {
            crate::insights::intent(ui, "hourly-created");
            ui.navigate("insights");
        }
        "insights-hourly-runs" => {
            crate::insights::intent(ui, "hourly-runs");
            ui.navigate("insights");
        }
        "insights-toggle-initial-sync" => {
            crate::insights::intent(ui, "toggle-initial-sync");
            ui.navigate("insights");
        }
        "insights-sort-wip" => {
            crate::insights::intent(ui, "sort-wip");
            ui.navigate("insights");
        }
        "insights-sort-runs" => {
            crate::insights::intent(ui, "sort-runs");
            ui.navigate("insights");
        }
        "insights-range-7d" => {
            crate::insights::set_range(ui, crate::insights::model::RangeWindow::Days7);
            ui.navigate("insights");
        }
        "insights-range-30d" => {
            crate::insights::set_range(ui, crate::insights::model::RangeWindow::Days30);
            ui.navigate("insights");
        }
        "insights-range-90d" => {
            crate::insights::set_range(ui, crate::insights::model::RangeWindow::Days90);
            ui.navigate("insights");
        }
        "insights-all-projects" => {
            ui.insights.scope_project.set(String::new());
            ui.navigate("insights");
        }
        "insights-current-project" => {
            let pid = ui.project.get_untracked();
            if !pid.is_empty() {
                ui.insights.scope_project.set(pid);
                ui.navigate("insights");
            } else {
                ui.notify("Select a Project first");
            }
        }
        "insights-toggle-24h" => {
            crate::insights::intent(ui, "toggle-timeline-24h");
            ui.navigate("insights");
        }
        "go-workflows" => {
            ui.workflows.section.set("workflows".into());
            ui.navigate("workflows");
        }
        "go-schedules" => crate::schedules::open(ui, None, None),
        "go-schedules-global" => {
            crate::schedules::open(ui, Some(canban_types::GLOBAL_PROJECT_ID.into()), None)
        }
        "go-schedules-attention" => {
            crate::schedules::open(ui, None, None);
            ui.schedules.status_filter.set("attention".into());
        }
        "new-scheduled-workflow" => crate::schedules::new_scheduled_workflow(ui),
        "edit-workflow-agent" => crate::workflows::edit_agent(ui),
        "set-default-workflow" => crate::workflows::set_default_workflow(ui),
        "reset-default-workflow" => crate::workflows::reset_default_workflow(ui),
        "go-project-agents" => {
            if ui.current_project().is_some() {
                ui.navigate("project-agents");
            } else {
                ui.navigate("agent-setup");
            }
        }
        "go-agent-setup" => ui.navigate("agent-setup"),
        "go-settings-agents" => ui.open_settings_section("agents"),
        "go-drafts" => ui.navigate("drafts"),
        "go-archive" => ui.navigate("archive"),
        "go-settings" => ui.navigate("settings"),
        "go-hosts" => ui.open_settings_section("hosts"),
        "go-diagnostics" => {
            let target = ui.active_project_host();
            crate::hosts::open_host_settings(ui, target, "diagnostics");
        }
        "toggle-hosts" => crate::hosts::toggle_popover(ui),
        "connect-machine" => crate::hosts::open_connect_modal(ui),
        "reconnect-hosts" => crate::hosts::reconnect_host(ui, None),
        "go-acknowledgements" => ui.open_settings_section("acknowledgements"),
        "go-project-location" => {
            if ui.current_project().is_some() {
                ui.navigate("project-location");
            } else {
                ui.navigate("new-project");
            }
        }
        "archive-project" => {
            if let Some(p) = ui.current_project() {
                ui.project_archive_confirm.set(Some(p.id));
            } else {
                ui.notify("Select a Project first");
            }
        }
        "go-archived-projects" => {
            let target = ui.active_project_host();
            crate::hosts::open_host_settings(ui, target, "storage");
        }
        "go-github-repo" => {
            if ui.current_project().is_some() {
                ui.navigate("github-repository");
            } else {
                ui.navigate("github-account");
            }
        }
        "link-detected-github-repo" => {
            if let Some(p) = ui.current_project() {
                if let Some(det) = p.detected_github {
                    let delivery = serde_json::to_value(&p.delivery_mode)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "local".into());
                    dispatch(
                        ui,
                        "project.github",
                        json!({
                            "project_id": p.id,
                            "repository": det.repository,
                            "intake": "off",
                            "pr_intake": "off",
                            "authors": [],
                            "labels": [],
                            "include_drafts": false,
                            "paused": false,
                            "delivery_mode": delivery,
                        }),
                    );
                } else {
                    ui.navigate("github-repository");
                }
            } else {
                ui.notify("Select or create a Project first");
            }
        }
        "sync-github-repo" => {
            if let Some(p) = ui.current_project() {
                if p.github.is_some() {
                    dispatch(ui, "github.sync.request", json!({"project_id": p.id}));
                } else {
                    ui.navigate("github-repository");
                }
            } else {
                ui.notify("Select or create a Project first");
            }
        }
        "disconnect-github-repo" => {
            if let Some(p) = ui.current_project() {
                if p.github.is_some() {
                    dispatch(ui, "github.source.disconnect", json!({"project_id": p.id}));
                } else {
                    ui.notify("Current Project has no linked GitHub repository");
                }
            } else {
                ui.notify("Select or create a Project first");
            }
        }
        "go-github-account" => ui.navigate("github-account"),
        "new-project" => ui.navigate("new-project"),
        "switch-project" => ui.show_search(true),
        "toggle-card-terminal" => {
            if ui.page.get_untracked() == "card" && !ui.card.get_untracked().is_empty() {
                crate::card::terminal::toggle(ui);
            } else if let Some(c) = ui.current_card() {
                crate::terminals::open_card_quick(ui, &c.id);
            } else {
                ui.notify("Open a Card first to toggle its Live Terminal");
            }
        }
        "popout-card-terminal" => {
            if !ui.card_id().is_empty() {
                crate::card::terminal::pop_out(ui);
            } else {
                ui.navigate("terminals");
            }
        }
        "open-terminal-diff" => crate::terminals::worktrees::open_current_diff(ui),
        "sync-terminal-git" => crate::terminals::worktrees::sync_current_git(ui),
        "copy-card-branch" => crate::card::changes::copy_branch(ui),
        "refresh-card-diff" => crate::card::changes::refresh(ui),
        "open-card-diff" => crate::card::changes::open(ui),
        "open-pr-diff" => {
            if let Some(c) = ui.current_card() {
                crate::review::open_card_pr(ui, &c.id);
            } else {
                ui.notify("Select a Card first");
            }
        }
        "agent-review-pr" => {
            if let Some(c) = ui.current_card() {
                if c.active()
                    && !c.resolved()
                    && (crate::review::card_has_pr(&c)
                        || c.worktree.is_some()
                        || c.branch.is_some())
                {
                    crate::review::start_agent_review(ui, &c.id, None, None);
                } else {
                    ui.notify("Current Card is not eligible for Agent PR review");
                }
            } else {
                ui.notify("Select a Card first");
            }
        }
        "discard-review-draft" => {
            if let Some(c) = ui.current_card() {
                crate::review::discard_review_draft(ui, &c.id);
            } else {
                ui.notify("Select a Card first");
            }
        }
        "advance-card-stage" => crate::card::advance_stage(ui),
        "quick-merge-card" => {
            if let Some(c) = ui.current_card() {
                let project = ui.current_project();
                if crate::card::quick_merge_eligible(&c, project.as_ref()) {
                    crate::card::quick_merge_start(ui, c);
                } else {
                    ui.notify("Current Card is not eligible for local quick merge");
                }
            } else {
                ui.notify("Select a Card first");
            }
        }
        "retry-auto-merge" => {
            if let Some(c) = ui.current_card() {
                let (has_deliver_in_project, active_non_deliver) =
                    ui.snapshot.with_untracked(|s| {
                        let has_deliver = s.workflow_revisions.iter().any(|w| {
                            w.project_id == c.project_id
                                && w.definition.steps.values().any(|st| {
                                    matches!(st, canban_types::WorkflowStep::Deliver { .. })
                                })
                        });
                        let non_deliver = s.workflow_runs.iter().any(|r| {
                            r.card_id.as_deref() == Some(c.id.as_str())
                                && r.active()
                                && !r.step_is_deliver()
                        });
                        (has_deliver, non_deliver)
                    });
                if !c.active() || c.resolved() || c.worktree.is_none() || !has_deliver_in_project {
                    ui.notify("Current Card cannot retry auto-merge");
                } else if active_non_deliver {
                    ui.notify("Card workflow is currently active at another step");
                } else {
                    dispatch(
                        ui,
                        "workflow.deliver",
                        json!({"card_id": c.id, "revision": c.revision}),
                    );
                }
            } else {
                ui.notify("Select a Card first");
            }
        }
        "edit-card" => {
            if let Some(c) = ui.current_card() {
                let key = format!("card:{}", c.id);
                let mut d = ui
                    .drafts
                    .with(|m| m.get(&key).cloned())
                    .unwrap_or_else(|| crate::drafts::Draft::card(&c));
                d.editing = !d.editing;
                crate::drafts::put(ui, key, d);
            }
        }
        "edit-last-comment" => {
            if let Some(c) = ui.current_card().filter(|c| c.active()) {
                let latest = ui.card_timelines.with_untracked(|timelines| {
                    timelines
                        .get(&c.id)
                        .into_iter()
                        .flat_map(|st| st.events.iter())
                        .filter(|e| {
                            e.card_id == c.id && e.kind == "comment.created" && e.actor == "user"
                        })
                        .max_by_key(|e| e.sequence)
                        .map(|e| (e.id.clone(), e.sequence))
                });
                if let Some((eid, seq)) = latest {
                    if ui.page.get_untracked() != "card"
                        && !(ui.page.get_untracked() == "review"
                            && ui.review_state.card_drawer_open.get_untracked())
                    {
                        ui.open_card(c.id);
                    }
                    ui.card_event.set(Some(seq));
                    ui.deleting_comment.set(None);
                    ui.editing_comment.set(Some(eid));
                } else {
                    ui.notify("No user comments to edit on this Card");
                }
            } else {
                ui.notify("Open an active Card or GitHub conversation first");
            }
        }
        "delete-last-comment" => {
            if ui.page.get_untracked() == "review"
                && ui.review_state.mode.get_untracked() == "github_pr"
            {
                let my_login = crate::github::active_login_untracked(ui);
                let target = ui.review_state.compare_data.with_untracked(|cd| {
                    cd["threads"].as_array().and_then(|arr| {
                        arr.iter().rev().find_map(|entry| {
                            let cid = entry["id"].as_u64().unwrap_or(0);
                            let author = entry["user"]["login"].as_str().unwrap_or("");
                            (cid > 0
                                && my_login
                                    .as_deref()
                                    .is_some_and(|me| author.eq_ignore_ascii_case(me)))
                            .then_some(cid)
                        })
                    })
                });
                if let Some(cid) = target {
                    batch(move || {
                        ui.review_state.remote_delete_error.set(String::new());
                        ui.review_state.editing_remote_comment.set(None);
                        ui.review_state.deleting_remote_comment.set(Some(cid));
                    });
                } else {
                    ui.notify("No inline PR comments authored by you on this diff");
                }
            } else if let Some(c) = ui.current_card().filter(|c| c.active()) {
                let latest = ui.card_timelines.with_untracked(|timelines| {
                    timelines
                        .get(&c.id)
                        .into_iter()
                        .flat_map(|st| st.events.iter())
                        .filter(|e| {
                            e.card_id == c.id && e.kind == "comment.created" && e.actor == "user"
                        })
                        .max_by_key(|e| e.sequence)
                        .map(|e| (e.id.clone(), e.sequence))
                });
                if let Some((eid, seq)) = latest {
                    if ui.page.get_untracked() != "card"
                        && !(ui.page.get_untracked() == "review"
                            && ui.review_state.card_drawer_open.get_untracked())
                    {
                        ui.open_card(c.id);
                    }
                    ui.card_event.set(Some(seq));
                    ui.editing_comment.set(None);
                    ui.deleting_comment.set(Some(eid));
                } else {
                    ui.notify("No user comments to delete on this Card");
                }
            } else {
                ui.notify("Open an active Card or GitHub conversation first");
            }
        }
        "open-last-github-comment" => {
            if ui.page.get_untracked() == "review"
                && let Some(pr) = ui.review_state.pr_target.get_untracked()
            {
                let base_url = pr["url"]
                    .as_str()
                    .filter(|u| !u.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        let repo = pr["repository"].as_str().unwrap_or("");
                        let num = pr["number"].as_u64().unwrap_or(0);
                        (!repo.is_empty() && num > 0)
                            .then(|| format!("https://github.com/{repo}/pull/{num}"))
                    });
                let url = ui.review_state.compare_data.with_untracked(|cd| {
                    cd["threads"].as_array().and_then(|arr| {
                        arr.iter().rev().find_map(|entry| {
                            crate::github::comment_web_url(entry, base_url.as_deref(), "threads")
                        })
                    })
                });
                if let Some(url) = url.or(base_url) {
                    crate::github::open_url(ui, url);
                } else {
                    ui.notify("No GitHub pull request link available");
                }
            } else if let Some(c) = ui.current_card()
                && let Some(src) = c.github_issue()
            {
                crate::github::open_url(ui, src.url.clone());
            } else {
                ui.notify("Open a GitHub conversation or GitHub Card first");
            }
        }
        "open-card-pr" => {
            if let Some(c) = ui.current_card()
                && let Some(pr_view) = ui.snapshot.with_untracked(|s| {
                    ui.index
                        .with_untracked(|idx| crate::components::pr_status::from_card(s, idx, &c))
                })
            {
                crate::github::open_url(ui, pr_view.pr_url);
            } else {
                ui.notify("This Card has no linked GitHub PR");
            }
        }
        "open-card-ci" => {
            if let Some(c) = ui.current_card()
                && let Some(pr_view) = ui.snapshot.with_untracked(|s| {
                    ui.index
                        .with_untracked(|idx| crate::components::pr_status::from_card(s, idx, &c))
                })
                && let Some(url) = pr_view.checks_url()
            {
                crate::github::open_url(ui, url);
            } else {
                ui.notify("This Card has no linked GitHub PR CI checks");
            }
        }
        "refresh-card-pr" => {
            if let Some(c) = ui.current_card() {
                dispatch(ui, "github.pr.refresh", json!({ "card_id": c.id }));
            } else {
                ui.notify("Open a Card first to refresh its PR");
            }
        }
        "card-workspace-details" => {
            if let Some(c) = ui.current_card() {
                let key = format!("card:{}", c.id);
                let mut d = ui
                    .drafts
                    .with(|m| m.get(&key).cloned())
                    .unwrap_or_else(|| crate::drafts::Draft::card(&c));
                d.workspace_details = !d.workspace_details;
                crate::drafts::put(ui, key, d);
            }
        }
        "card-attachments" => {
            if let Some(c) = ui.current_card() {
                let key = format!("card:{}", c.id);
                let mut d = ui
                    .drafts
                    .with(|m| m.get(&key).cloned())
                    .unwrap_or_else(|| crate::drafts::Draft::card(&c));
                d.details = !d.details;
                crate::drafts::put(ui, key, d);
            }
        }
        "resolve-card" => {
            if let Some(c) = ui.current_card() {
                if !c.active() {
                    ui.notify("Restore the Card before resolving");
                } else if c.resolved() {
                    ui.notify("Card is already resolved");
                } else {
                    crate::card::resolve_start(ui, c);
                }
            } else {
                ui.notify("Select a Card first");
            }
        }
        "reopen-card" => {
            if let Some(c) = ui.current_card() {
                if !c.active() {
                    ui.notify("Restore the Card before reopening");
                } else if !c.resolved() {
                    ui.notify("Card is not resolved");
                } else if c.merged() {
                    ui.notify("Cards with merged code cannot be reopened");
                } else {
                    crate::card::resolve_reopen(ui, c);
                }
            } else {
                ui.notify("Select a Card first");
            }
        }
        "archive-card" => {
            if let Some(c) = ui.current_card() {
                let inactive = c.archived_at.is_some() || c.removed_at.is_some();
                crate::card_actions::apply(
                    ui,
                    c,
                    if inactive {
                        crate::card_actions::Action::Restore
                    } else {
                        crate::card_actions::Action::Archive
                    },
                );
            }
        }
        "new-terminal" => {
            if ui.page.get_untracked() == "card"
                && ui.card_terminal_open.get_untracked()
                && let Some(c) = ui.current_card()
            {
                crate::terminals::create_in_card(ui, c.project_id, c.id, false);
                ui.terminal_focus.update(|v| *v += 1);
            } else if ui.page.get_untracked() == "terminals" {
                crate::terminals::new_tab(ui);
                ui.terminal_focus.update(|v| *v += 1);
            } else {
                crate::terminals::open_global(ui);
            }
        }
        "new-worktree" => {
            let pid = ui.project.get_untracked();
            let target = if pid.is_empty() {
                ui.snapshot
                    .with_untracked(|s| s.projects.first().map(|p| p.id.clone()))
                    .unwrap_or_default()
            } else {
                pid
            };
            if target.is_empty() {
                ui.navigate("new-project");
            } else {
                ui.navigate("terminals");
                ui.worktree_modal.set(Some(target));
            }
        }
        "close-terminal" if ui.page.get_untracked() == "terminals" => {
            crate::terminals::close_tab(ui, &ui.terminal_selection.get_untracked())
        }
        "close-terminal"
            if ui.page.get_untracked() == "card" && ui.card_terminal_open.get_untracked() =>
        {
            let cid = ui.card_id();
            if let Some(entry) = crate::card::terminal::select_entry_for_card(ui, &cid) {
                crate::terminals::close_entry(ui, &entry.saved.id);
            }
        }
        "next-tab" => {
            if ui.page.get_untracked() == "card" && ui.card_terminal_open.get_untracked() {
                crate::terminals::cycle(ui, true);
            } else {
                ui.navigate("terminals");
                crate::terminals::cycle(ui, true);
            }
        }
        "previous-tab" => {
            if ui.page.get_untracked() == "card" && ui.card_terminal_open.get_untracked() {
                crate::terminals::cycle(ui, false);
            } else {
                ui.navigate("terminals");
                crate::terminals::cycle(ui, false);
            }
        }
        id if id.starts_with("terminal-tab-") => {
            if let Some(n) = id
                .strip_prefix("terminal-tab-")
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|&n| (1..=9).contains(&n))
            {
                if !(ui.page.get_untracked() == "card" && ui.card_terminal_open.get_untracked()) {
                    ui.navigate("terminals");
                }
                crate::terminals::select_tab_index(ui, n - 1);
            }
        }
        "toggle-terminal-sidebar" => {
            ui.navigate("terminals");
            ui.terminal_sidebar.update(|v| *v = !*v);
        }
        "terminals-collapse-others" => {
            ui.navigate("terminals");
            ui.terminal_sidebar.set(true);
            crate::terminals::tree::collapse_other_worktrees(ui);
        }
        "terminals-expand-all" => {
            ui.navigate("terminals");
            ui.terminal_sidebar.set(true);
            crate::terminals::tree::expand_all_worktrees(ui);
        }
        "rename-terminal" => {
            if ui.page.get_untracked() == "card" && ui.card_terminal_open.get_untracked() {
                let cid = ui.card_id();
                if let Some(entry) = crate::card::terminal::select_entry_for_card(ui, &cid) {
                    ui.terminal_rename.set(Some(entry.saved.id));
                }
            } else {
                let sel = ui.terminal_selection.get_untracked();
                if !sel.is_empty() {
                    ui.navigate("terminals");
                    ui.terminal_rename.set(Some(sel));
                }
            }
        }
        "interrupt-terminal" => {
            let entry =
                if ui.page.get_untracked() == "card" && ui.card_terminal_open.get_untracked() {
                    let cid = ui.card_id();
                    crate::card::terminal::select_entry_for_card(ui, &cid)
                } else {
                    crate::terminals::current(ui)
                };
            if let Some(e) = entry {
                if e.agent
                    .as_ref()
                    .and_then(|a| a.agent())
                    .is_some_and(|a| !a.finished() && a.terminal.is_some())
                {
                    dispatch(ui, "agent.interrupt", json!({"terminal_id": e.saved.id}));
                } else if !e.ended() && e.binding().is_some() {
                    dispatch(ui, "terminal.interrupt", json!({"terminal_id": e.saved.id}));
                }
            }
        }
        "choose-theme" => crate::utilities::open(ui, "theme"),
        "choose-terminal-font" => crate::utilities::open(ui, "terminal-font"),
        "toggle-awake" => crate::utilities::toggle_awake(ui),
        "refresh-usage" => crate::utilities::usage(ui, crate::utilities::host(ui), true),
        "reload-config" => dispatch(ui, "config.reload", json!({})),
        "copy-skill-command" => crate::agents_setup::copy_skill_command(ui),
        "check-herdr" => dispatch(ui, "herdr.status", json!({})),
        "check-updates" => crate::updates::check(ui),
        "install-update" => crate::updates::install(ui),
        "report-issue" => crate::utilities::report::open(ui),
        "git-compare" => crate::review::toggle_comparison(ui),
        "git-related-card" => crate::review::open_related_card(ui),
        "git-fold-file" => {
            let key = ui.review_state.selected_file.get_untracked();
            if !key.is_empty() {
                crate::review::toggle_file(ui, key);
            }
        }
        "git-refresh" => crate::review::refresh(ui),
        "git-more-files" => crate::review::show_more_files(ui),
        "git-fetch" => {
            if ui.page.get_untracked() != "review" {
                crate::review::open_compare(ui);
            }
            crate::review::git_ops::run_fetch(ui);
        }
        "git-pull" => {
            if ui.page.get_untracked() != "review" {
                crate::review::open_compare(ui);
            }
            crate::review::git_ops::run_pull(ui);
        }
        "git-push" => {
            if ui.page.get_untracked() != "review" {
                crate::review::open_compare(ui);
            }
            crate::review::git_ops::run_push(ui);
        }
        "git-stage-all" => {
            if ui.page.get_untracked() != "review" {
                crate::review::open_compare(ui);
            }
            crate::review::select_git_pair(ui, "HEAD", "UNCOMMITTED");
            crate::review::git_ops::run_stage(ui, Vec::new(), true);
        }
        "git-unstage-all" => {
            if ui.page.get_untracked() != "review" {
                crate::review::open_compare(ui);
            }
            crate::review::select_git_pair(ui, "HEAD", "UNCOMMITTED");
            crate::review::git_ops::run_unstage(ui, Vec::new(), true);
        }
        "git-working-tree" => {
            crate::review::open_compare(ui);
            crate::review::select_git_pair(ui, "HEAD", "UNCOMMITTED");
        }
        _ if id.starts_with("assign-card:") => {
            let prof = &id["assign-card:".len()..];
            if let Some(c) = ui.current_card().filter(|c| c.active()) {
                crate::presenter::assign_card(ui, &c.id, Some(prof));
            } else {
                ui.notify("Select an active Card first");
            }
        }
        "unassign-card" => {
            if let Some(c) = ui.current_card().filter(|c| c.active()) {
                crate::presenter::assign_card(ui, &c.id, None);
            } else {
                ui.notify("Select an active Card first");
            }
        }
        _ => {}
    }
}

pub(crate) fn pane_bindings(ui: Ui) {
    effect(move || {
        if ui.pane_is_active()
            && ui.page.get() == "new-card"
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
        {
            on_key_with(
                CREATE_CARD.key,
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| {
                    ui.card_submit.update(|n| *n += 1);
                },
            );
        }
    });
    effect(move || {
        if ui.pane_is_active()
            && ui.page.get() == "card"
            && !ui.card.get().is_empty()
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
            && !ui.native_modal.get()
        {
            on_key_with(
                shortcuts::CARD_TERMINAL_KEY,
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| crate::card::terminal::toggle(ui),
            );
        }
    });
}

pub fn bindings(ui: Ui) {
    crate::navigation::watch(ui);
    crate::terminals::watch(ui);
    pane_bindings(ui);
    for command in CATALOG
        .iter()
        .filter(|c| c.context == "Global" && !c.key.is_empty())
    {
        on_key_with(
            command.key,
            KeyOptions {
                when: When::Always,
                ..Default::default()
            },
            move |_| {
                let ui = ui.focused_pane();
                if command.id == "new-terminal"
                    && (ui.quick_open.get_untracked()
                        || !ui.utility_popup.get_untracked().is_empty()
                        || ui.native_modal.get_untracked()
                        || ui.terminal_rename.get_untracked().is_some()
                        || ui.terminal_close_confirm.get_untracked().is_some()
                        || ui.worktree_modal.get_untracked().is_some()
                        || ui.worktree_promote.get_untracked().is_some()
                        || ui.worktree_remove_confirm.get_untracked().is_some()
                        || ui.project_archive_confirm.get_untracked().is_some()
                        || ui.project_restore_modal.get_untracked().is_some()
                        || ui.files.has_modal_open_untracked())
                {
                    return;
                }
                execute(ui, command.id);
            },
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        for (extra_key, id) in [
            ("ctrl+shift+p", "shortcuts"),
            ("alt+left", "back"),
            ("alt+right", "forward"),
        ] {
            let when = if extra_key.starts_with("alt+") {
                When::NotEditing
            } else {
                When::Always
            };
            on_key_with(
                extra_key,
                KeyOptions {
                    when,
                    ..Default::default()
                },
                move |_| execute(ui.focused_pane(), id),
            );
        }
    }
    // Plain `/` opens the command palette (`>` prefix) whenever focus is not in a text input or hosted terminal.
    on_key_with(
        "/",
        KeyOptions {
            when: When::NotEditing,
            ..Default::default()
        },
        move |_| {
            let ui = ui.focused_pane();
            if !ui.quick_open.get_untracked()
                && ui.utility_popup.get_untracked().is_empty()
                && !ui.native_modal.get_untracked()
                && ui.terminal_rename.get_untracked().is_none()
                && ui.terminal_close_confirm.get_untracked().is_none()
                && ui.worktree_modal.get_untracked().is_none()
                && ui.worktree_promote.get_untracked().is_none()
                && ui.worktree_remove_confirm.get_untracked().is_none()
                && ui.project_archive_confirm.get_untracked().is_none()
                && ui.project_restore_modal.get_untracked().is_none()
                && !ui.files.has_modal_open_untracked()
            {
                ui.files.leave_picker();
                ui.project_picker.set(false);
                ui.search_query.set(">".into());
                ui.quick_open.set(true);
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_are_unique_and_shortcuts_parse() {
        let mut seen = std::collections::BTreeSet::new();
        for cmd in CATALOG {
            assert!(
                seen.insert(cmd.id),
                "duplicate command id in CATALOG: {}",
                cmd.id
            );
            if !cmd.key.is_empty() {
                nsh_core::desktop::Shortcut::parse(cmd.key, false).unwrap();
            }
        }
        let new_term = CATALOG
            .iter()
            .find(|c| c.id == "new-terminal")
            .expect("new-terminal registered");
        assert_eq!(new_term.context, "Global");
        assert_eq!(new_term.key, shortcuts::NEW_TERMINAL_KEY);
        assert!(
            !crate::terminals::TAB_KEYS
                .iter()
                .any(|(k, _)| *k == shortcuts::NEW_TERMINAL_KEY)
        );
        #[cfg(not(target_os = "macos"))]
        {
            for cmd in CATALOG {
                assert!(
                    !cmd.display.contains('⌘')
                        && !cmd.display.contains('⇧')
                        && !cmd.display.contains('⌥'),
                    "non-macOS shortcut label must not contain Apple symbols: {} -> {}",
                    cmd.id,
                    cmd.display
                );
            }
        }
        assert!(CATALOG.iter().any(|c| c.id == "advance-card-stage"));
        assert!(CATALOG.iter().any(|c| c.id == "retry-auto-merge"));
        assert!(CATALOG.iter().any(|c| c.id == "sync-terminal-git"));
        assert!(CATALOG.iter().any(|c| c.id == "go-insights"));
        assert!(!CATALOG.iter().any(|c| c.id.starts_with("insights-")));
        assert!(!CATALOG.iter().any(|c| c.id.starts_with("terminal-tab-")));
        let go_git = CATALOG.iter().find(|c| c.id == "go-review").unwrap();
        assert_eq!(go_git.title, "Go to Git");
        assert_eq!(go_git.display, "Git");
        assert!(go_git.keywords.contains("diff"));
    }

    #[test]
    fn linux_shortcut_matrix_parses_cleanly_and_avoids_pty_control_collisions() {
        let linux_bindings = [
            "ctrl+enter",
            "ctrl+s",
            "ctrl+shift+i",
            "ctrl+shift+n",
            "ctrl+shift+o",
            "ctrl+shift+/",
            "ctrl+shift+p",
            "ctrl+shift+j",
            "ctrl+shift+t",
            "ctrl+shift+w",
            "ctrl+shift+]",
            "ctrl+shift+[",
            "ctrl+alt+[",
            "ctrl+alt+]",
            "alt+1",
            "alt+2",
            "alt+3",
            "alt+4",
            "alt+5",
            "alt+6",
            "alt+7",
            "alt+8",
            "alt+9",
        ];
        let pty_ctrl_hazards = [
            "ctrl+i", "ctrl+j", "ctrl+w", "ctrl+n", "ctrl+o", "ctrl+t", "ctrl+[", "ctrl+]",
        ];
        for key in linux_bindings {
            nsh_core::keymap::Keystroke::parse(key, nsh_core::platform::Os::Linux)
                .unwrap_or_else(|e| panic!("Linux keystroke `{key}` failed to parse: {e:?}"));
            assert!(
                !pty_ctrl_hazards.contains(&key),
                "Linux global/terminal binding `{key}` collides with PTY control codes or GTK window close"
            );
        }
    }
}
