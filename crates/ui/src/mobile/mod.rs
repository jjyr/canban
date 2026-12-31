//! Mobile UI (`Chats`, `Board`, `Settings`, QR/URI pairing, pushed `Chat`, `Card`,
//! `Terminal`, `Schedules`, & `HostDetail` routes) shared across iOS, Android, and Desktop Gallery phone scenes.
pub mod board;
pub(crate) mod bots;
pub mod card;
pub(crate) mod channels;
mod chat_composer;
mod chat_config;
mod chat_list;
mod chat_messages;
pub mod chats;
pub mod chrome;
pub use chrome::{
    MOBILE_AMBIENT_DEGRADED_RTT_MS, MOBILE_HEADER_RECONNECT_A11Y_LABEL, MobileAmbientKind,
    MobileAmbientStatus, MobileHeaderReconnectStatus, MobileReconnectAction,
    compute_mobile_ambient_status, compute_mobile_ambient_status_for_target,
    compute_mobile_header_reconnect_status,
};
pub mod diff;
pub(crate) mod file_preview;
pub mod insights;
pub mod orchestration;
#[cfg(not(target_arch = "wasm32"))]
pub mod pairing;
pub mod schedules;
pub mod settings;
mod snippets;
#[cfg(not(target_arch = "wasm32"))]
pub mod terminals;
#[cfg(target_arch = "wasm32")]
pub mod web_pair;
mod workflow_trigger;

use crate::presenter::Ui;
#[cfg(not(target_arch = "wasm32"))]
use canban_types::HostTransport;
use canban_types::{DiscoveredCanbanHost, HostSummary};
use canban_ui_kit::{tokens::*, *};
use nsh_base::{nav_page, nav_stack};
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::platform::Lifecycle;
use nsh_core::{
    Haptic, HeaderTitleAlign,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use std::{collections::BTreeSet, rc::Rc};

/// Bottom tab bar destinations on mobile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MobileTab {
    #[default]
    Chats,
    Board,
    Settings,
}

impl MobileTab {
    pub fn index(self) -> u32 {
        match self {
            Self::Chats => 0,
            Self::Board => 1,
            Self::Settings => 2,
        }
    }

    pub fn from_index(index: u32) -> Option<Self> {
        match index {
            0 => Some(Self::Chats),
            1 => Some(Self::Board),
            2 => Some(Self::Settings),
            _ => None,
        }
    }
}

/// Active segment inside a pushed Card workspace (`Conversation | Diff | Shell`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CardSegment {
    #[default]
    Conversation,
    Diff,
    Shell,
}

impl CardSegment {
    pub fn index(self) -> usize {
        match self {
            Self::Conversation => 0,
            Self::Diff => 1,
            Self::Shell => 2,
        }
    }

    pub fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Conversation),
            1 => Some(Self::Diff),
            2 => Some(Self::Shell),
            _ => None,
        }
    }
}

/// Detail view pushed above `MobileRoute::Swarm` (Level 3 of 3-level progressive disclosure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MobileSwarmDetail {
    Worker { run_id: String },
    Board,
}

/// Pushed navigation routes above the root 3-tab view.
#[derive(Clone, Debug, PartialEq)]
pub enum MobileRoute {
    Chat {
        thread_id: String,
    },
    Card {
        card_id: String,
        initial_segment: CardSegment,
    },
    Diff {
        target: diff::DiffTarget,
    },
    Terminal {
        terminal_id: String,
    },
    HostDetail {
        host_id: String,
    },
    Schedules,
    Channels,
    Insights,
    Swarm {
        thread_id: String,
        swarm_id: String,
        title: String,
    },
    SwarmDetail {
        thread_id: String,
        swarm_id: String,
        detail: MobileSwarmDetail,
    },
}

impl MobileRoute {
    fn key(&self) -> String {
        match self {
            Self::Chat { thread_id } => format!("chat:{thread_id}"),
            Self::Card { card_id, .. } => format!("card:{card_id}"),
            Self::Diff { target } => format!("diff:{}", target.route_key()),
            Self::Terminal { terminal_id } => format!("term:{terminal_id}"),
            Self::HostDetail { host_id } => format!("host:{host_id}"),
            Self::Schedules => "schedules".to_owned(),
            Self::Channels => "channels".to_owned(),
            Self::Insights => "insights".to_owned(),
            Self::Swarm { swarm_id, .. } => format!("swarm:{swarm_id}"),
            Self::SwarmDetail {
                swarm_id, detail, ..
            } => match detail {
                MobileSwarmDetail::Worker { .. } => format!("swarm-worker:{swarm_id}"),
                MobileSwarmDetail::Board => format!("swarm-board:{swarm_id}"),
            },
        }
    }
}

/// Bottom sheet modal destinations on mobile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MobileSheet {
    Pairing(Option<String>),
    DiscoverHosts,
    CreateCard(String),
    EditCard(String),
    MoveCard(String),
    CreateTerminal,
    NetworkSync,
    SyncConflicts,
    Diagnostics(String),
    ProjectPicker,
    Rework(String),
    ThemePicker,
    CreateBot,
    BotSettings(String),
    BindChannel(String),
    QuickSearch,
    AgentRun {
        thread_id: String,
        run_id: String,
        role: String,
    },
    ImagePreview(crate::image_preview::ImagePreview),
    FilePreview(file_preview::MobileFilePreview),
    Snippets {
        thread_id: Option<String>,
        project_id: Option<String>,
        initial_body: Option<String>,
    },
    WorkflowTrigger {
        thread_id: String,
        project_id: String,
        is_conversation: bool,
    },
    Autopilot(String),
}

impl MobileSheet {
    fn is_medium_default(&self) -> bool {
        matches!(
            self,
            Self::ProjectPicker
                | Self::MoveCard(_)
                | Self::NetworkSync
                | Self::WorkflowTrigger { .. }
                | Self::Autopilot(_)
        )
    }
}

/// Layout mode for the mobile shell (switches between native/Gallery layout and
/// Mobile Web retained tab layers + safe-area insets for `wasm32` and native DST).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MobileLayoutMode {
    NativeOrGallery,
    MobileWeb,
}

impl Default for MobileLayoutMode {
    fn default() -> Self {
        if cfg!(target_arch = "wasm32") {
            Self::MobileWeb
        } else {
            Self::NativeOrGallery
        }
    }
}

/// Reactive state for the mobile shell (also constructed directly by Gallery mobile scenes).
#[derive(Clone, Copy)]
pub struct MobileState {
    pub layout_mode: Signal<MobileLayoutMode>,
    pub tab: Signal<MobileTab>,
    /// Active tab's pushed routes (synchronized with `tab_stacks[tab.index()]`).
    pub stack: Signal<Vec<MobileRoute>>,
    /// Per-tab preserved navigation stacks for both iOS and Android/Gallery.
    pub tab_stacks: Signal<[Vec<MobileRoute>; 3]>,
    pub sheet: Signal<Option<MobileSheet>>,
    pub board_stage: Signal<String>,
    pub recent_created_stage: Signal<Option<String>>,
    pub terminal_fullscreen: Signal<bool>,
    pub pairing_uri_input: Signal<String>,
    #[cfg(not(target_arch = "wasm32"))]
    pub pairing_probe: Signal<pairing::ProbeState>,
    pub pairing_busy: Signal<bool>,
    pub pairing_error: Signal<String>,
    pub discovered_hosts: Signal<Vec<DiscoveredCanbanHost>>,
    pub discovering_hosts: Signal<bool>,
    pub discover_error: Signal<String>,
    pub joining_host_addrs: Signal<BTreeSet<String>>,
    pub force_onboarding: Signal<bool>,
    pub pending_focus_action: Signal<Option<String>>,
}

impl Default for MobileState {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileState {
    pub fn new() -> Self {
        Self {
            layout_mode: signal(MobileLayoutMode::default()),
            tab: signal(MobileTab::Chats),
            stack: signal(Vec::new()),
            tab_stacks: signal([Vec::new(), Vec::new(), Vec::new()]),
            sheet: signal(None),
            board_stage: signal(String::new()),
            recent_created_stage: signal(None),
            terminal_fullscreen: signal(false),
            pairing_uri_input: signal(String::new()),
            #[cfg(not(target_arch = "wasm32"))]
            pairing_probe: signal(pairing::ProbeState::Idle),
            pairing_busy: signal(false),
            pairing_error: signal(String::new()),
            discovered_hosts: signal(Vec::new()),
            discovering_hosts: signal(false),
            discover_error: signal(String::new()),
            joining_host_addrs: signal(BTreeSet::new()),
            force_onboarding: signal(false),
            pending_focus_action: signal(None),
        }
    }

    pub fn set_web_layout_preview(self, enabled: bool) {
        self.layout_mode.set(if enabled {
            MobileLayoutMode::MobileWeb
        } else {
            MobileLayoutMode::NativeOrGallery
        });
    }

    pub fn is_web_layout(self) -> bool {
        cfg!(target_arch = "wasm32") || self.layout_mode.get() == MobileLayoutMode::MobileWeb
    }

    pub fn is_web_layout_untracked(self) -> bool {
        cfg!(target_arch = "wasm32")
            || self.layout_mode.get_untracked() == MobileLayoutMode::MobileWeb
    }

    pub(crate) fn back_label(self) -> &'static str {
        self.stack.with(|routes| {
            if routes.len() >= 2 {
                match &routes[routes.len() - 2] {
                    MobileRoute::Chat { .. } => "Chat",
                    MobileRoute::Card { .. } => "Card",
                    MobileRoute::Diff { .. } => "Diff",
                    MobileRoute::Terminal { .. } => "Shell",
                    MobileRoute::HostDetail { .. } => "Host",
                    MobileRoute::Schedules => "Schedules",
                    MobileRoute::Channels => "Channels",
                    MobileRoute::Insights => "Insights",
                    MobileRoute::Swarm { .. } => "Overview",
                    MobileRoute::SwarmDetail { .. } => "Swarm",
                }
            } else {
                root_back_title(self.tab.get())
            }
        })
    }

    pub fn select_tab(self, next: MobileTab) {
        let current = self.tab.get_untracked();
        if current == next {
            let at_root = self.stack.with_untracked(Vec::is_empty);
            if current == MobileTab::Board && at_root {
                self.open_sheet(MobileSheet::ProjectPicker);
                return;
            }
            if !at_root {
                batch(move || {
                    self.terminal_fullscreen.set(false);
                    self.stack.set(Vec::new());
                    self.tab_stacks.update(|all| {
                        all[current.index() as usize].clear();
                    });
                });
            }
            return;
        }

        let current_routes = self.stack.get_untracked();
        let next_routes = self
            .tab_stacks
            .with_untracked(|all| all[next.index() as usize].clone());
        let stack_changed = next_routes != current_routes;
        batch(move || {
            self.terminal_fullscreen.set(false);
            self.tab_stacks.update(|all| {
                all[current.index() as usize] = current_routes;
            });
            self.tab.set(next);
            if stack_changed {
                self.stack.set(next_routes);
            }
        });
    }

    fn push_route(self, route: MobileRoute) {
        if self
            .stack
            .with_untracked(|routes| routes.last() == Some(&route))
        {
            return;
        }
        let tab_idx = self.tab.get_untracked().index() as usize;
        batch(move || {
            self.terminal_fullscreen.set(false);
            self.stack.update(|routes| {
                routes.push(route.clone());
            });
            self.tab_stacks.update(|all| {
                all[tab_idx].push(route);
            });
        });
    }

    pub fn push_chat(self, thread_id: String) {
        self.push_route(MobileRoute::Chat { thread_id });
    }

    pub fn push_card(self, card_id: String, segment: CardSegment) {
        self.push_route(MobileRoute::Card {
            card_id,
            initial_segment: segment,
        });
    }

    pub fn push_diff(self, target: diff::DiffTarget) {
        self.push_route(MobileRoute::Diff { target });
    }

    pub fn push_terminal(self, terminal_id: String) {
        self.push_route(MobileRoute::Terminal { terminal_id });
    }

    pub fn push_host_detail(self, host_id: String) {
        self.push_route(MobileRoute::HostDetail { host_id });
    }

    pub fn push_schedules(self) {
        self.push_route(MobileRoute::Schedules);
    }

    pub fn push_channels(self) {
        self.push_route(MobileRoute::Channels);
    }

    pub fn push_insights(self) {
        self.push_route(MobileRoute::Insights);
    }

    pub fn push_swarm(self, thread_id: String, swarm_id: String, title: String) {
        self.push_route(MobileRoute::Swarm {
            thread_id,
            swarm_id,
            title,
        });
    }

    pub fn push_swarm_detail(self, thread_id: String, swarm_id: String, detail: MobileSwarmDetail) {
        self.push_route(MobileRoute::SwarmDetail {
            thread_id,
            swarm_id,
            detail,
        });
    }

    pub fn pop(self) {
        let tab_idx = self.tab.get_untracked().index() as usize;
        batch(move || {
            self.terminal_fullscreen.set(false);
            self.stack.update(|routes| {
                routes.pop();
            });
            self.tab_stacks.update(|all| {
                all[tab_idx].pop();
            });
        });
    }

    pub fn open_sheet(self, sheet: MobileSheet) {
        if let MobileSheet::Pairing(ref uri_opt) = sheet
            && let Some(uri) = uri_opt
        {
            self.pairing_uri_input.set(uri.clone());
        }
        self.sheet.set(Some(sheet));
    }

    pub fn open_pairing(self, prefill_uri: Option<String>) {
        batch(move || {
            self.pairing_error.set(String::new());
            if let Some(uri) = prefill_uri.clone() {
                self.pairing_uri_input.set(uri);
            } else {
                self.pairing_uri_input.set(String::new());
                #[cfg(not(target_arch = "wasm32"))]
                self.pairing_probe.set(pairing::ProbeState::Idle);
            }
            self.sheet.set(Some(MobileSheet::Pairing(prefill_uri)));
        });
    }

    pub fn close_sheet(self) {
        batch(move || {
            let _ = self.pairing_busy.try_set(false);
            let _ = self.sheet.try_set(None);
        });
    }

    pub(crate) fn open_tab_root(self, target_tab: MobileTab) {
        let prev_tab = self.tab.get_untracked();
        let prev_routes = self.stack.get_untracked();
        batch(move || {
            self.terminal_fullscreen.set(false);
            self.sheet.set(None);
            if prev_tab != target_tab {
                self.tab_stacks.update(|all| {
                    all[prev_tab.index() as usize] = prev_routes;
                });
            }
            self.tab_stacks.update(|all| {
                all[target_tab.index() as usize].clear();
            });
            self.tab.set(target_tab);
            self.stack.set(Vec::new());
        });
    }

    pub(crate) fn open_tab_route(self, target_tab: MobileTab, route: MobileRoute) {
        let prev_tab = self.tab.get_untracked();
        let prev_routes = self.stack.get_untracked();
        let next_routes = vec![route];
        batch(move || {
            self.terminal_fullscreen.set(false);
            self.sheet.set(None);
            if prev_tab != target_tab {
                self.tab_stacks.update(|all| {
                    all[prev_tab.index() as usize] = prev_routes;
                });
            }
            self.tab_stacks.update(|all| {
                all[target_tab.index() as usize] = next_routes.clone();
            });
            self.tab.set(target_tab);
            self.stack.set(next_routes);
        });
    }

    pub fn navigate_deep_link(self, ui: Ui, target: DeepLinkTarget) {
        if let Some(thread_id) = target.thread_id {
            if let Some(aid) = target.action_id {
                self.pending_focus_action.set(Some(aid));
            }
            self.open_tab_route(MobileTab::Chats, MobileRoute::Chat { thread_id });
            return;
        }
        if let Some(card_id) = target.card_id {
            if let Some((project_id, stage)) = ui.snapshot.with_untracked(|s| {
                s.cards
                    .iter()
                    .find(|c| c.id == card_id)
                    .map(|c| (c.project_id.clone(), c.stage.clone()))
            }) {
                batch(move || {
                    ui.project.set(project_id);
                    if !stage.is_empty() {
                        self.board_stage.set(stage);
                    }
                });
            }
            self.open_tab_route(
                MobileTab::Board,
                MobileRoute::Card {
                    card_id,
                    initial_segment: target.card_segment.unwrap_or(CardSegment::Conversation),
                },
            );
            return;
        }
        if let Some(action_id) = target.action_id {
            let thread_id = ui
                .snapshot
                .with_untracked(|s| {
                    s.pending_actions
                        .iter()
                        .find(|a| a.id == action_id)
                        .map(|a| a.thread_id.clone())
                })
                .filter(|tid| !tid.trim().is_empty())
                .unwrap_or_else(|| canban_types::MAIN_THREAD_ID.to_owned());
            self.pending_focus_action.set(Some(action_id));
            self.open_tab_route(MobileTab::Chats, MobileRoute::Chat { thread_id });
            return;
        }
        if target.schedules {
            self.open_tab_route(MobileTab::Settings, MobileRoute::Schedules);
            return;
        }
        if target.channels {
            self.open_tab_route(MobileTab::Settings, MobileRoute::Channels);
            return;
        }
        if target.insights {
            self.open_tab_route(MobileTab::Settings, MobileRoute::Insights);
            return;
        }
        if let Some(host_id) = target.host_id {
            self.open_tab_route(MobileTab::Settings, MobileRoute::HostDetail { host_id });
            return;
        }
        if let Some(tab) = target.tab {
            if tab == MobileTab::Board
                && let Some(pid) = target.project_id
                && ui.project.get_untracked() != pid
            {
                batch(move || {
                    ui.project.set(pid);
                    self.board_stage.set(String::new());
                });
            }
            self.open_tab_root(tab);
        }
    }

    /// Computes the canonical WebUI `#hash` route and `document.title` for the current navigation state.
    pub fn current_web_hash_and_title(self, ui: Ui) -> (String, String) {
        let top = self.stack.with(|routes| routes.last().cloned());
        match top {
            Some(MobileRoute::Chat { thread_id }) => {
                let hash = format!("#chat/{}", encode_hash_segment(&thread_id));
                let title = ui.snapshot.with(|s| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == thread_id)
                        .map(|t| t.title.trim())
                        .filter(|t| !t.is_empty())
                        .map(|t| format!("{t} · Canban"))
                        .unwrap_or_else(|| "Chat · Canban".to_owned())
                });
                (hash, title)
            }
            Some(MobileRoute::Card {
                card_id,
                initial_segment,
            }) => {
                let encoded = encode_hash_segment(&card_id);
                let hash = match initial_segment {
                    CardSegment::Diff => format!("#card/{encoded}/diff"),
                    CardSegment::Shell => format!("#card/{encoded}/shell"),
                    CardSegment::Conversation => format!("#card/{encoded}"),
                };
                let title = ui.snapshot.with(|s| {
                    s.cards
                        .iter()
                        .find(|c| c.id == card_id)
                        .map(|c| {
                            let label = c.title.trim();
                            if c.number > 0 && !label.is_empty() {
                                format!("#{} {} · Canban", c.number, label)
                            } else if !label.is_empty() {
                                format!("{label} · Canban")
                            } else if c.number > 0 {
                                format!("#{} · Canban", c.number)
                            } else {
                                "Card · Canban".to_owned()
                            }
                        })
                        .unwrap_or_else(|| "Card · Canban".to_owned())
                });
                (hash, title)
            }
            Some(MobileRoute::Diff { target }) => {
                let hash = format!("#diff/{}", encode_hash_segment(&target.route_key()));
                let title = format!("{} · Diff · Canban", target.title());
                (hash, title)
            }
            Some(MobileRoute::Schedules) => (
                "#settings/schedules".to_owned(),
                "Schedules · Canban".to_owned(),
            ),
            Some(MobileRoute::Channels) => (
                "#settings/channels".to_owned(),
                "Channels · Canban".to_owned(),
            ),
            Some(MobileRoute::Insights) => (
                "#settings/insights".to_owned(),
                "Insights · Canban".to_owned(),
            ),
            Some(MobileRoute::HostDetail { host_id }) => {
                let hash = format!("#settings/host/{}", encode_hash_segment(&host_id));
                let name = ui
                    .snapshot
                    .with(|s| {
                        s.client
                            .summary_for_host(&host_id)
                            .map(|h| h.name.trim().to_owned())
                            .filter(|n| !n.is_empty())
                    })
                    .or_else(|| {
                        ui.hosts.with(|hosts| {
                            hosts
                                .iter()
                                .find(|h| h.id == host_id)
                                .map(|h| h.name.trim().to_owned())
                                .filter(|n| !n.is_empty())
                        })
                    });
                let title = name
                    .map(|n| format!("{n} · Canban"))
                    .unwrap_or_else(|| "Host · Canban".to_owned());
                (hash, title)
            }
            Some(MobileRoute::Terminal { .. }) => {
                ("#board".to_owned(), "Shell · Canban".to_owned())
            }
            Some(MobileRoute::Swarm {
                thread_id, title, ..
            }) => {
                let hash = format!("#chat/{}", encode_hash_segment(&thread_id));
                let label = title.trim();
                let doc_title = if !label.is_empty() {
                    format!("{label} · Canban")
                } else {
                    "Swarm · Canban".to_owned()
                };
                (hash, doc_title)
            }
            Some(MobileRoute::SwarmDetail {
                thread_id, detail, ..
            }) => {
                let hash = format!("#chat/{}", encode_hash_segment(&thread_id));
                let doc_title = match detail {
                    MobileSwarmDetail::Board => "Board · Canban".to_owned(),
                    MobileSwarmDetail::Worker { .. } => "Worker · Canban".to_owned(),
                };
                (hash, doc_title)
            }
            None => match self.tab.get() {
                MobileTab::Chats => ("#chats".to_owned(), "Chats · Canban".to_owned()),
                MobileTab::Board => {
                    let pid = ui.project.get();
                    if pid.trim().is_empty() {
                        ("#board".to_owned(), "Board · Canban".to_owned())
                    } else {
                        let hash = format!("#board/{}", encode_hash_segment(&pid));
                        let title = ui.snapshot.with(|s| {
                            s.projects
                                .iter()
                                .find(|p| p.id == pid)
                                .map(|p| p.name.trim())
                                .filter(|n| !n.is_empty())
                                .map(|n| format!("{n} · Canban"))
                                .unwrap_or_else(|| "Board · Canban".to_owned())
                        });
                        (hash, title)
                    }
                }
                MobileTab::Settings => ("#settings".to_owned(), "Settings · Canban".to_owned()),
            },
        }
    }
}

fn encode_hash_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn decode_hash_segment(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parsed deep-link navigation target (`/?thread=...&card=...&action=...` or `#hash` routes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeepLinkTarget {
    pub tab: Option<MobileTab>,
    pub project_id: Option<String>,
    pub thread_id: Option<String>,
    pub card_id: Option<String>,
    pub card_segment: Option<CardSegment>,
    pub action_id: Option<String>,
    pub host_id: Option<String>,
    pub schedules: bool,
    pub channels: bool,
    pub insights: bool,
}

impl DeepLinkTarget {
    fn parse_hash(fragment: &str) -> Option<Self> {
        let trimmed = fragment.trim().trim_start_matches('#').trim_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let segments: Vec<String> = trimmed
            .split('/')
            .map(decode_hash_segment)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let first = segments.first()?.as_str();
        let mut target = Self::default();
        match first {
            "chats" if segments.len() == 1 => {
                target.tab = Some(MobileTab::Chats);
                Some(target)
            }
            "board" => {
                target.tab = Some(MobileTab::Board);
                if let Some(pid) = segments.get(1) {
                    target.project_id = Some(pid.clone());
                }
                Some(target)
            }
            "chat" => {
                let tid = segments.get(1)?;
                target.thread_id = Some(tid.clone());
                Some(target)
            }
            "card" => {
                let cid = segments.get(1)?;
                target.card_id = Some(cid.clone());
                target.card_segment = match segments.get(2).map(String::as_str) {
                    Some("diff") => Some(CardSegment::Diff),
                    Some("shell") => Some(CardSegment::Shell),
                    _ => Some(CardSegment::Conversation),
                };
                Some(target)
            }
            "settings" => match segments.get(1).map(String::as_str) {
                None => {
                    target.tab = Some(MobileTab::Settings);
                    Some(target)
                }
                Some("schedules") => {
                    target.tab = Some(MobileTab::Settings);
                    target.schedules = true;
                    Some(target)
                }
                Some("channels") => {
                    target.tab = Some(MobileTab::Settings);
                    target.channels = true;
                    Some(target)
                }
                Some("insights") => {
                    target.tab = Some(MobileTab::Settings);
                    target.insights = true;
                    Some(target)
                }
                Some("host") => {
                    let hid = segments.get(2)?;
                    target.tab = Some(MobileTab::Settings);
                    target.host_id = Some(hid.clone());
                    Some(target)
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn parse_url(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with('#') {
            return Self::parse_hash(trimmed);
        }
        let parsed = if trimmed.starts_with('/') {
            if trimmed.starts_with("//") || trimmed.starts_with("/\\") {
                return None;
            }
            let base = url::Url::parse("https://canban.local").ok()?;
            let joined = base.join(trimmed).ok()?;
            if joined.scheme() != "https" || joined.host_str() != Some("canban.local") {
                return None;
            }
            joined
        } else {
            let abs = url::Url::parse(trimmed).ok()?;
            if !matches!(abs.scheme(), "http" | "https") {
                return None;
            }
            abs
        };
        if let Some(query) = parsed.query() {
            let mut target = Self::default();
            for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                match k.as_ref() {
                    "thread" if target.thread_id.is_none() => {
                        target.thread_id = Some(val.to_owned())
                    }
                    "card" if target.card_id.is_none() => target.card_id = Some(val.to_owned()),
                    "action" if target.action_id.is_none() => {
                        target.action_id = Some(val.to_owned())
                    }
                    _ => {}
                }
            }
            if target.thread_id.is_some() || target.card_id.is_some() || target.action_id.is_some()
            {
                return Some(target);
            }
        }
        parsed.fragment().and_then(Self::parse_hash)
    }
}

/// Returns known hosts on mobile without synthesizing a fake local host when none are paired.
pub fn mobile_hosts(ui: Ui) -> Vec<HostSummary> {
    let direct = ui.hosts.get();
    if !direct.is_empty() {
        return direct;
    }
    let from_snap: Vec<HostSummary> = ui.snapshot.with(|s| s.client.sorted_host_summaries());
    from_snap
}

/// Returns `true` when `host_id` is configured to use automatic Tailscale `WhoIs` sign-in.
pub(crate) fn is_tailscale_auto_host(ui: Ui, host_id: &str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        ui.backend()
            .and_then(|b| b.saved_hosts().into_iter().find(|h| h.id == host_id))
            .is_some_and(|saved| {
                matches!(
                    &saved.transport,
                    HostTransport::Tcp {
                        tailscale_auth: true,
                        ..
                    }
                )
            })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (ui, host_id);
        false
    }
}

type NavProjectEntry = (String, String, usize);
type NavHostGroup = (String, String, Vec<NavProjectEntry>);

#[derive(Clone, PartialEq)]
struct RootNavModel {
    tab: MobileTab,
    active_project_id: String,
    active_project_name: String,
    host_projects: Vec<NavHostGroup>,
}

fn build_root_nav_model(ui: Ui, state: MobileState) -> RootNavModel {
    let tab = state.tab.get();
    let selected_pid = ui.project.get();
    let hosts = if chrome::is_mobile_os() {
        mobile_hosts(ui)
    } else {
        Vec::new()
    };

    ui.snapshot.with(|s| {
        let active_proj = s
            .projects
            .iter()
            .find(|p| p.id == selected_pid)
            .or_else(|| s.projects.first());
        let active_project_id = active_proj.map(|p| p.id.clone()).unwrap_or_default();
        let active_project_name = active_proj
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Board".to_owned());

        let mut host_projects = Vec::new();
        if chrome::is_mobile_os() {
            let count_active = |pid: &str| {
                s.cards
                    .iter()
                    .filter(|c| c.project_id == pid && c.active())
                    .count()
            };

            for host in &hosts {
                let projects: Vec<(String, String, usize)> = s
                    .projects
                    .iter()
                    .filter(|p| s.project_host(&p.id) == host.id)
                    .map(|p| (p.id.clone(), p.name.clone(), count_active(&p.id)))
                    .collect();
                if !projects.is_empty() {
                    host_projects.push((host.id.clone(), host.name.clone(), projects));
                }
            }
            let unowned: Vec<(String, String, usize)> = s
                .projects
                .iter()
                .filter(|p| {
                    let h = s.project_host(&p.id);
                    !hosts.iter().any(|known| known.id == h)
                })
                .map(|p| (p.id.clone(), p.name.clone(), count_active(&p.id)))
                .collect();
            if !unowned.is_empty() {
                host_projects.push((String::new(), "Projects".to_owned(), unowned));
            }
        }

        RootNavModel {
            tab,
            active_project_id,
            active_project_name,
            host_projects,
        }
    })
}

fn switch_project(ui: Ui, state: MobileState, pid: String) {
    chrome::trigger_haptic(Haptic::Selection);
    batch(move || {
        ui.project.set(pid);
        state.board_stage.set(String::new());
    });
}

fn root_title(m: &RootNavModel) -> String {
    match m.tab {
        MobileTab::Chats => "Chats".to_owned(),
        MobileTab::Board => m.active_project_name.clone(),
        MobileTab::Settings => "Settings".to_owned(),
    }
}

fn root_back_title(tab: MobileTab) -> &'static str {
    match tab {
        MobileTab::Chats => "Chats",
        MobileTab::Board => "Board",
        MobileTab::Settings => "Settings",
    }
}

fn quick_search_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    #[derive(Clone, PartialEq)]
    enum QuickSearchTarget {
        Project(String),
        Card(String),
        Chat(String),
    }

    #[derive(Clone, PartialEq)]
    struct QuickSearchEntry {
        icon: Icon,
        title: String,
        subtitle: String,
        search_fields: Vec<String>,
        target: QuickSearchTarget,
        category: &'static str,
    }

    let raw_query = signal(String::new());
    let debounced = chrome::debounced_search_signal(raw_query, 80);
    let highlighted_idx = signal(0usize);

    let index = computed(move || {
        let configured_hosts = ui.hosts.get();
        ui.snapshot.with(|s| {
            let mut entries: Vec<QuickSearchEntry> = Vec::new();
            let multi_host = configured_hosts.len() > 1 || s.client.host_summaries.len() > 1;
            let host_label_for = |entity_id: &str| -> Option<String> {
                if !multi_host {
                    return None;
                }
                let hid = s.host_of(entity_id);
                s.client
                    .summary_for_host(hid)
                    .map(|h| h.name.trim().to_owned())
                    .filter(|n| !n.is_empty())
                    .or_else(|| {
                        configured_hosts
                            .iter()
                            .find(|h| h.id == hid)
                            .map(|h| h.name.trim().to_owned())
                            .filter(|n| !n.is_empty())
                    })
                    .or_else(|| (!hid.is_empty()).then(|| hid.to_owned()))
            };
            let with_host_tag = |base: String, host: Option<&str>| -> String {
                match host {
                    Some(h) if !h.is_empty() => format!("{base} · {h}"),
                    _ => base,
                }
            };
            let proj_names: std::collections::BTreeMap<&str, &str> = s
                .projects
                .iter()
                .map(|p| (p.id.as_str(), p.name.as_str()))
                .collect();

            for proj in &s.projects {
                let name = if proj.name.trim().is_empty() {
                    proj.id.clone()
                } else {
                    proj.name.clone()
                };
                let active_count = s
                    .cards
                    .iter()
                    .filter(|c| c.project_id == proj.id && c.active())
                    .count();
                let host_tag = host_label_for(&proj.id);
                let mut search_fields = vec![name.clone(), proj.id.clone()];
                if let Some(ref h) = host_tag {
                    search_fields.push(h.clone());
                }
                entries.push(QuickSearchEntry {
                    icon: Icon::Folder,
                    title: name,
                    subtitle: with_host_tag(
                        format!(
                            "{active_count} active card{}",
                            if active_count == 1 { "" } else { "s" }
                        ),
                        host_tag.as_deref(),
                    ),
                    search_fields,
                    target: QuickSearchTarget::Project(proj.id.clone()),
                    category: "PROJECTS",
                });
            }

            for card in s.cards.iter().filter(|c| c.active()) {
                let num_tag = if card.number > 0 {
                    format!("#{}", card.number)
                } else {
                    "Local".to_owned()
                };
                let proj_name = proj_names
                    .get(card.project_id.as_str())
                    .copied()
                    .unwrap_or("General");
                let title = if card.number > 0 {
                    format!("#{} {}", card.number, card.title)
                } else {
                    card.title.clone()
                };
                let host_tag = host_label_for(&card.id);
                let mut search_fields = vec![
                    card.title.clone(),
                    num_tag,
                    proj_name.to_owned(),
                    card.stage.clone(),
                ];
                if let Some(ref h) = host_tag {
                    search_fields.push(h.clone());
                }
                entries.push(QuickSearchEntry {
                    icon: Icon::Board,
                    title,
                    subtitle: with_host_tag(
                        format!("{proj_name} · {}", card.stage),
                        host_tag.as_deref(),
                    ),
                    search_fields,
                    target: QuickSearchTarget::Card(card.id.clone()),
                    category: "CARDS",
                });
            }

            for bot in &s.bots {
                let name = crate::chats::state::bot_display_name(bot);
                let tid = crate::chats::state::find_bot_primary_thread_id(s, bot);
                let sub = if bot.acp_agent.trim().is_empty() {
                    "Bot".to_owned()
                } else {
                    bot.acp_agent.clone()
                };
                let host_tag = host_label_for(&bot.id);
                let mut search_fields =
                    vec![name.clone(), bot.slug.clone(), bot.id.clone(), sub.clone()];
                if let Some(ref h) = host_tag {
                    search_fields.push(h.clone());
                }
                entries.push(QuickSearchEntry {
                    icon: Icon::Agent,
                    title: name,
                    subtitle: with_host_tag(sub, host_tag.as_deref()),
                    search_fields,
                    target: QuickSearchTarget::Chat(tid),
                    category: "BOTS",
                });
            }

            for thread in s.chat_threads.iter().filter(|t| !t.archived) {
                let title = if thread.title.trim().is_empty() {
                    "Chat".to_owned()
                } else {
                    thread.title.clone()
                };
                let sub = thread
                    .last_preview
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .unwrap_or("Conversation")
                    .to_owned();
                let host_tag = host_label_for(&thread.id);
                let mut search_fields = vec![title.clone(), sub.clone(), thread.id.clone()];
                if let Some(ref h) = host_tag {
                    search_fields.push(h.clone());
                }
                entries.push(QuickSearchEntry {
                    icon: Icon::MessageSquare,
                    title,
                    subtitle: with_host_tag(sub, host_tag.as_deref()),
                    search_fields,
                    target: QuickSearchTarget::Chat(thread.id.clone()),
                    category: "CHATS",
                });
            }

            entries
        })
    });

    let results = computed(move || {
        let q = debounced.get();
        let trimmed = q.trim();
        let all = index.get();
        if trimmed.is_empty() {
            let mut out: Vec<QuickSearchEntry> = Vec::new();
            for cat in ["PROJECTS", "CARDS", "BOTS", "CHATS"] {
                out.extend(all.iter().filter(|e| e.category == cat).take(5).cloned());
            }
            return out;
        }
        let mut scored: Vec<(usize, QuickSearchEntry)> = all
            .into_iter()
            .filter_map(|entry| {
                canban_ui_kit::search::score(&entry.search_fields, trimmed).map(|sc| (sc, entry))
            })
            .collect();
        scored.sort_by_key(|(sc, _)| *sc);
        scored.into_iter().take(40).map(|(_, e)| e).collect()
    });

    // Flattened display order matching rendered category sections so Up/Down/Enter align 1:1.
    let ordered_results = computed(move || {
        let matched = results.get();
        let mut ordered = Vec::with_capacity(matched.len());
        for cat in ["PROJECTS", "CARDS", "BOTS", "CHATS"] {
            ordered.extend(matched.iter().filter(|e| e.category == cat).cloned());
        }
        ordered
    });

    effect(move || {
        let len = ordered_results.with(Vec::len);
        let _ = debounced.get();
        let cur = highlighted_idx.get_untracked();
        if len == 0 {
            if cur != 0 {
                highlighted_idx.set(0);
            }
        } else if cur >= len {
            highlighted_idx.set(0);
        }
    });

    let open_target = move |target: &QuickSearchTarget| {
        chrome::trigger_haptic(Haptic::Selection);
        state.close_sheet();
        match target {
            QuickSearchTarget::Project(pid) => {
                switch_project(ui, state, pid.clone());
                state.select_tab(MobileTab::Board);
            }
            QuickSearchTarget::Card(cid) => {
                state.navigate_deep_link(
                    ui,
                    DeepLinkTarget {
                        card_id: Some(cid.clone()),
                        ..Default::default()
                    },
                );
            }
            QuickSearchTarget::Chat(tid) => {
                state.open_tab_route(
                    MobileTab::Chats,
                    MobileRoute::Chat {
                        thread_id: tid.clone(),
                    },
                );
            }
        }
    };

    for (key, forward) in [("down", true), ("up", false)] {
        on_key_with(
            key,
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                repeat: true,
                ..Default::default()
            },
            move |_| {
                let len = ordered_results.with_untracked(Vec::len);
                if len == 0 {
                    return;
                }
                let cur = highlighted_idx.get_untracked().min(len - 1);
                let next = if forward {
                    (cur + 1) % len
                } else {
                    (cur + len - 1) % len
                };
                highlighted_idx.set(next);
            },
        );
    }
    on_key_with(
        "enter",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            let items = ordered_results.get_untracked();
            if items.is_empty() {
                return;
            }
            let idx = highlighted_idx.get_untracked().min(items.len() - 1);
            if let Some(entry) = items.get(idx) {
                open_target(&entry.target);
            }
        },
    );

    view()
        .w_full()
        .gap_4()
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    chrome::mobile_field(raw_query, "Search projects, cards, bots, chats…")
                        .auto_focus(true)
                        .flex_1()
                        .min_w(px(0.))
                        .return_key_type(ReturnKeyType::Search)
                        .on_submit(move |_: &str| {
                            let items = ordered_results.get_untracked();
                            if items.is_empty() {
                                return;
                            }
                            let idx = highlighted_idx.get_untracked().min(items.len() - 1);
                            if let Some(entry) = items.get(idx) {
                                open_target(&entry.target);
                            }
                        }),
                )
                .child(when(
                    move || !raw_query.with(String::is_empty),
                    move || {
                        press_target()
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .rounded(px(RADIUS))
                            .bg(INSET)
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .active(|s| s.opacity(0.72))
                            .accessibility_label(Some(SharedString::from("Clear search")))
                            .on_press(move |_: &()| {
                                chrome::trigger_haptic(Haptic::Selection);
                                raw_query.set(String::new());
                                highlighted_idx.set(0);
                            })
                            .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                    },
                )),
        )
        .child(dynamic(move || {
            let matched = ordered_results.get();
            let active_idx = highlighted_idx.get();
            if matched.is_empty() {
                return chrome::empty_state(Icon::Search, Tone::Neutral, "No matches", "", None)
                    .into_element();
            }
            let mut sections = view().w_full().gap_5();
            let mut flat_idx = 0usize;
            for cat in ["PROJECTS", "CARDS", "BOTS", "CHATS"] {
                let group: Vec<QuickSearchEntry> = matched
                    .iter()
                    .filter(|e| e.category == cat)
                    .cloned()
                    .collect();
                if group.is_empty() {
                    continue;
                }
                let rows: Vec<AnyElement> = group
                    .into_iter()
                    .map(|entry| {
                        let is_hi = flat_idx == active_idx;
                        flat_idx += 1;
                        let target = entry.target.clone();
                        press_target()
                            .w_full()
                            .min_h(px(50.))
                            .px_2()
                            .py_2p5()
                            .rounded(px(RADIUS_SM))
                            .bg(if is_hi { SELECTED } else { CLEAR })
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_3()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .child(
                                        icon_tinted(entry.icon, MUTED)
                                            .w(px(17.))
                                            .h(px(17.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .gap_0p5()
                                            .child(
                                                text(entry.title)
                                                    .text_size(px(chrome::MOBILE_BODY))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .child(
                                                chrome::mobile_footnote(entry.subtitle)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            ),
                                    ),
                            )
                            .child(chrome::disclosure_chevron())
                            .on_press(move |_: &()| open_target(&target))
                            .into_element()
                    })
                    .collect();
                sections = sections.child(
                    view()
                        .w_full()
                        .child(chrome::section_header(cat, None))
                        .child(chrome::hairline_list_inset(rows, 32.0)),
                );
            }
            sections.into_element()
        }))
}

fn render_sheet_modal(ui: Ui, state: MobileState, active: MobileSheet) -> AnyElement {
    let medium_default = active.is_medium_default();
    let is_agent_run_sheet = matches!(active, MobileSheet::AgentRun { .. });
    let close_cb: Rc<dyn Fn()> = Rc::new(move || {
        if is_agent_run_sheet {
            crate::chats::orchestration::close_inspector(ui);
        }
        state.close_sheet();
    });
    let (title, body): (String, AnyElement) = match active {
        #[cfg(not(target_arch = "wasm32"))]
        MobileSheet::Pairing(_) => (
            "Pair Machine".into(),
            pairing::pairing_panel(ui, state).into_element(),
        ),
        #[cfg(target_arch = "wasm32")]
        MobileSheet::Pairing(_) => ("Pair Machine".into(), view().into_element()),
        #[cfg(not(target_arch = "wasm32"))]
        MobileSheet::DiscoverHosts => (
            "Tailnet Hosts".into(),
            pairing::discover_hosts_sheet_body(ui, state).into_element(),
        ),
        #[cfg(target_arch = "wasm32")]
        MobileSheet::DiscoverHosts => ("Tailnet Hosts".into(), view().into_element()),
        MobileSheet::CreateCard(pid) => (
            "New Card".into(),
            board::create_card_sheet_body(ui, state, pid).into_element(),
        ),
        MobileSheet::EditCard(cid) => (
            "Edit Card".into(),
            card::edit_card_sheet_body(ui, state, cid).into_element(),
        ),
        MobileSheet::MoveCard(cid) => (
            "Card Actions".into(),
            board::move_card_sheet_body(ui, state, cid).into_element(),
        ),
        #[cfg(not(target_arch = "wasm32"))]
        MobileSheet::CreateTerminal => (
            "New Shell".into(),
            terminals::create_terminal_sheet_body(ui, state).into_element(),
        ),
        #[cfg(target_arch = "wasm32")]
        MobileSheet::CreateTerminal => ("New Shell".into(), view().into_element()),
        MobileSheet::NetworkSync => (
            "Network & Sync".into(),
            settings::network_sync_sheet_body(ui).into_element(),
        ),
        MobileSheet::SyncConflicts => (
            "Offline Sync Queue".into(),
            settings::sync_conflicts_sheet_body(ui).into_element(),
        ),
        MobileSheet::Diagnostics(hid) => (
            "Host Diagnostics".into(),
            settings::diagnostics_sheet_body(ui, hid).into_element(),
        ),
        MobileSheet::ProjectPicker => (
            "Switch Project".into(),
            board::project_picker_sheet_body(ui, state).into_element(),
        ),
        MobileSheet::Autopilot(pid) => (
            "Autopilot".into(),
            view()
                .p_4()
                .child(crate::autopilot::autopilot_control_body(
                    ui,
                    pid,
                    true,
                    move || state.sheet.set(None),
                    move |tid| {
                        state.sheet.set(None);
                        state.push_chat(tid);
                    },
                ))
                .into_element(),
        ),
        MobileSheet::Rework(cid) => (
            "Return for Rework".into(),
            card::rework_sheet_body(ui, state, cid).into_element(),
        ),
        MobileSheet::ThemePicker => (
            "Theme".into(),
            settings::theme_picker_sheet_body(ui, state).into_element(),
        ),
        MobileSheet::CreateBot => (
            "New Bot".into(),
            bots::create_bot_sheet_body(ui, state).into_element(),
        ),
        MobileSheet::BotSettings(bot_id) => (
            "Bot Settings".into(),
            bots::bot_settings_sheet_body(ui, state, bot_id).into_element(),
        ),
        MobileSheet::BindChannel(bot_id) => (
            "Bind Channel".into(),
            channels::bind_channel_sheet_body(ui, state, bot_id).into_element(),
        ),
        MobileSheet::QuickSearch => (
            "Search".into(),
            quick_search_sheet_body(ui, state).into_element(),
        ),
        MobileSheet::AgentRun {
            thread_id,
            run_id,
            role,
        } => {
            let header = if role.trim().is_empty() {
                "Subagent".into()
            } else {
                format!("Subagent · {}", role.trim())
            };
            (
                header,
                orchestration::agent_run_sheet_body(ui, state, thread_id, run_id, role)
                    .into_element(),
            )
        }
        MobileSheet::ImagePreview(preview) => {
            let header = preview.display_name();
            let body = crate::image_preview::mobile_image_preview_body(ui, preview);
            (header, body.into_element())
        }
        MobileSheet::FilePreview(req) => {
            let header = req.header_title();
            (
                header,
                file_preview::file_preview_sheet_body(ui, req).into_element(),
            )
        }
        MobileSheet::Snippets {
            thread_id,
            project_id,
            initial_body,
        } => (
            "Snippets".into(),
            snippets::snippets_sheet_body(ui, state, thread_id, project_id, initial_body)
                .into_element(),
        ),
        MobileSheet::WorkflowTrigger {
            thread_id,
            project_id,
            is_conversation,
        } => (
            "Workflow".into(),
            workflow_trigger::workflow_trigger_sheet_body(
                ui,
                state,
                thread_id,
                project_id,
                is_conversation,
            )
            .into_element(),
        ),
    };
    chrome::mobile_sheet(title, medium_default, close_cb, body).into_element()
}

fn gallery_root_header(
    ui: Ui,
    state: MobileState,
    nav_model: Memo<RootNavModel>,
) -> impl IntoElement {
    let left = dynamic(move || {
        let m = nav_model.get();
        if m.tab == MobileTab::Board {
            press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .min_h(px(44.))
                .min_w(px(0.))
                .max_w(px(260.))
                .overflow_hidden()
                .px_3()
                .rounded(px(RADIUS))
                .bg(INSET)
                .flex_row()
                .items_center()
                .gap_1p5()
                .active(|s| s.opacity(0.72).scale(0.97))
                .child(
                    text(m.active_project_name.clone())
                        .text_size(px(15.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    icon_tinted(Icon::ChevronDown, MUTED)
                        .w(px(14.))
                        .h(px(14.))
                        .flex_shrink_0(),
                )
                .on_press(move |_: &()| {
                    chrome::trigger_haptic(Haptic::Selection);
                    state.open_sheet(MobileSheet::ProjectPicker);
                })
                .into_element()
        } else {
            text(root_title(&m))
                .text_size(px(21.))
                .font_weight(FontWeight::BOLD)
                .letter_spacing(px(-0.3))
                .text_color(TEXT)
                .into_element()
        }
    });

    let tab_action = dynamic(move || {
        let m = nav_model.get();
        let search_btn = || {
            press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .w(px(44.))
                .h(px(44.))
                .flex_shrink_0()
                .rounded_full()
                .items_center()
                .justify_center()
                .active(|s| s.opacity(0.65).scale(0.94))
                .accessibility_label(Some(SharedString::from("Search")))
                .child(icon_tinted(Icon::Search, MUTED).w(px(18.)).h(px(18.)))
                .on_press(move |_: &()| {
                    chrome::trigger_haptic(Haptic::Selection);
                    state.open_sheet(MobileSheet::QuickSearch);
                })
        };
        match m.tab {
            MobileTab::Chats => search_btn().into_element(),
            MobileTab::Board => {
                let pid = m.active_project_id.clone();
                let has_proj = !pid.is_empty();
                view()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .flex_shrink_0()
                    .child(search_btn())
                    .child(
                        press_target()
                            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                            .w(px(44.))
                            .h(px(44.))
                            .flex_shrink_0()
                            .rounded_full()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.72).scale(0.94))
                            .disabled(move || !has_proj)
                            .disabled_style(|s| s.opacity(0.4))
                            .accessibility_label(Some(SharedString::from("New Card")))
                            .child(
                                view()
                                    .w(px(34.))
                                    .h(px(34.))
                                    .rounded_full()
                                    .bg(ACCENT_FILL)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(
                                        icon_tinted(Icon::Plus, ON_ACCENT).w(px(17.)).h(px(17.)),
                                    ),
                            )
                            .on_press(move |_: &()| {
                                if has_proj {
                                    chrome::trigger_haptic(Haptic::Selection);
                                    state.open_sheet(MobileSheet::CreateCard(pid.clone()));
                                }
                            }),
                    )
                    .into_element()
            }
            #[cfg(not(target_arch = "wasm32"))]
            MobileTab::Settings => press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .min_h(px(44.))
                .min_w(px(44.))
                .px_3()
                .rounded(px(RADIUS))
                .bg(ACCENT_FILL)
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1()
                .active(|s| s.opacity(0.75).scale(0.97))
                .child(icon_tinted(Icon::Plus, ON_ACCENT).w(px(14.)).h(px(14.)))
                .child(
                    text("Pair")
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ON_ACCENT),
                )
                .on_press(move |_: &()| {
                    chrome::trigger_haptic(Haptic::Selection);
                    state.open_pairing(None);
                })
                .into_element(),
            #[cfg(target_arch = "wasm32")]
            MobileTab::Settings => view().hidden().into_element(),
        }
    });

    // Keep `mobile_header_reconnect_indicator` mounted outside the `nav_model` `dynamic` blocks
    // so tab or project switches never dispose its signals or live reconnect countdown timers.
    let right = view()
        .flex_row()
        .items_center()
        .gap_1p5()
        .flex_shrink_0()
        .child(chrome::mobile_header_reconnect_indicator(ui, state, None))
        .child(tab_action);

    view()
        .relative()
        .w_full()
        .h(px(52.))
        .px_4()
        .border_b_1()
        .border_color(BORDER)
        .bg(BACKGROUND)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(left)
        .child(right)
        .child(chrome::mobile_header_progress_hairline(ui, None))
}

fn render_pushed_route(ui: Ui, state: MobileState, route: MobileRoute) -> AnyElement {
    match route {
        MobileRoute::Chat { thread_id } => chats::pushed_page(ui, state, thread_id).into_element(),
        MobileRoute::Card {
            card_id,
            initial_segment,
        } => card::pushed_page(ui, state, card_id, initial_segment).into_element(),
        MobileRoute::Diff { target } => diff::pushed_page(ui, state, target).into_element(),
        #[cfg(not(target_arch = "wasm32"))]
        MobileRoute::Terminal { terminal_id } => {
            terminals::pushed_page(ui, state, terminal_id).into_element()
        }
        #[cfg(target_arch = "wasm32")]
        MobileRoute::Terminal { .. } => view().into_element(),
        MobileRoute::HostDetail { host_id } => {
            settings::host_detail_page(ui, state, host_id).into_element()
        }
        MobileRoute::Schedules => schedules::pushed_page(ui, state).into_element(),
        MobileRoute::Channels => channels::screen(ui, state).into_element(),
        MobileRoute::Insights => insights::pushed_page(ui, state).into_element(),
        MobileRoute::Swarm {
            thread_id,
            swarm_id,
            title,
        } => orchestration::swarm_pushed_page(ui, state, thread_id, swarm_id, title).into_element(),
        MobileRoute::SwarmDetail {
            thread_id,
            swarm_id,
            detail,
        } => orchestration::swarm_detail_pushed_page(ui, state, thread_id, swarm_id, detail)
            .into_element(),
    }
}

fn ios_tab_right_items(
    ui: Ui,
    state: MobileState,
    root_nav_model: Memo<RootNavModel>,
    tab: MobileTab,
) -> Vec<HeaderItem> {
    let mut items = match tab {
        MobileTab::Chats => vec![
            HeaderItem::symbol("magnifyingglass")
                .key("chats-quick-search")
                .label("Search")
                .on_press(move || {
                    chrome::trigger_haptic(Haptic::Selection);
                    state.open_sheet(MobileSheet::QuickSearch);
                }),
        ],
        MobileTab::Board => {
            let m = root_nav_model.get();
            let active_pid = m.active_project_id;
            let pid_create = active_pid.clone();
            let has_proj = !active_pid.is_empty();

            let mut menu_items: Vec<MenuItem> = Vec::new();
            for (_, host_name, projs) in &m.host_projects {
                let children: Vec<MenuItem> = projs
                    .iter()
                    .map(|(pid, pname, count)| {
                        let pid_sel = pid.clone();
                        MenuItem::new(format!("{pname} ({count})"))
                            .checked(pid == &active_pid)
                            .on_select(move || switch_project(ui, state, pid_sel.clone()))
                    })
                    .collect();
                if !children.is_empty() {
                    menu_items.push(MenuItem::submenu(host_name.clone(), children).inline(true));
                }
            }
            if !menu_items.is_empty() {
                menu_items.push(MenuItem::separator());
            }
            menu_items.push(
                MenuItem::new("All Projects & Search…")
                    .symbol("magnifyingglass")
                    .on_select(move || {
                        chrome::trigger_haptic(Haptic::Selection);
                        state.open_sheet(MobileSheet::ProjectPicker);
                    }),
            );

            vec![
                HeaderItem::symbol("magnifyingglass")
                    .key("board-quick-search")
                    .label("Search")
                    .on_press(move || {
                        chrome::trigger_haptic(Haptic::Selection);
                        state.open_sheet(MobileSheet::QuickSearch);
                    }),
                HeaderItem::symbol("plus")
                    .key("board-add-card")
                    .label("New Card")
                    .disabled(!has_proj)
                    .on_press(move || {
                        if has_proj {
                            chrome::trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::CreateCard(pid_create.clone()));
                        }
                    }),
                HeaderItem::symbol("folder")
                    .key("board-switch-project")
                    .label("Switch Project")
                    .menu(menu_items),
            ]
        }
        MobileTab::Settings => vec![
            HeaderItem::symbol("plus")
                .key("settings-pair")
                .label("Pair Machine")
                .on_press(move || {
                    chrome::trigger_haptic(Haptic::Selection);
                    state.open_pairing(None);
                }),
        ],
    };
    if let Some(item) = chrome::ios_header_reconnect_item(ui, state, None) {
        items.push(item);
    }
    items
}

fn tab_root_content(ui: Ui, state: MobileState, tab: MobileTab) -> AnyElement {
    match tab {
        MobileTab::Chats => chats::screen(ui, state).into_element(),
        MobileTab::Board => board::screen(ui, state).into_element(),
        MobileTab::Settings => settings::screen(ui, state).into_element(),
    }
}

fn ios_retained_tab_stack(
    ui: Ui,
    state: MobileState,
    root_nav_model: Memo<RootNavModel>,
    tab: MobileTab,
) -> View {
    let key = match tab {
        MobileTab::Chats => "tab-chats",
        MobileTab::Board => "tab-board",
        MobileTab::Settings => "tab-settings",
    };

    let large_title = tab != MobileTab::Board;
    let root_page = nav_page()
        .key(key)
        .header_visible(true)
        .header_large_title(large_title)
        .header_shadow_visible(false)
        .header_title_align(HeaderTitleAlign::Center)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .title(move || match tab {
            MobileTab::Chats => "Chats".to_owned(),
            MobileTab::Board => root_nav_model.get().active_project_name,
            MobileTab::Settings => "Settings".to_owned(),
        })
        .header_back_title(root_back_title(tab))
        .header_right_items(move || ios_tab_right_items(ui, state, root_nav_model, tab))
        .child(
            view()
                .size_full()
                .flex_col()
                .min_h(px(0.))
                .child(tab_root_content(ui, state, tab)),
        );

    let tab_idx = tab.index() as usize;
    let stack = nav_stack().child(root_page).child(each(
        move || state.tab_stacks.with(|all| all[tab_idx].clone()),
        MobileRoute::key,
        move |route_sig, _| render_pushed_route(ui, state, route_sig.get_untracked()),
    ));

    view()
        .absolute()
        .inset_0()
        .size_full()
        .style_when(move || state.tab.get() != tab, |s| s.invisible())
        .child(stack.size_full())
}

fn retained_web_tab_layer(ui: Ui, state: MobileState, tab: MobileTab) -> View {
    let mounted = signal(state.tab.get_untracked() == tab);
    effect(move || {
        if !mounted.get_untracked() && state.tab.get() == tab {
            mounted.set(true);
        }
    });
    view()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom(move || px(chrome::web_tab_layer_bottom_inset()))
        .flex_col()
        .min_h(px(0.))
        .style_when(
            move || state.tab.get() != tab,
            |s| s.invisible().pointer_events(PointerEvents::None),
        )
        .child(when(
            move || mounted.get(),
            move || tab_root_content(ui, state, tab),
        ))
}

/// Reusable production mobile shell rendered by [`CanbanMobile`] and Gallery phone scenes.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    ui.set_mobile_shell(true);
    crate::chats::turn_engine::mount_native_steer_reconcile_effect(ui);
    crate::links::set_mobile_card_opener(ui, move |cid| {
        state.push_card(cid, CardSegment::Conversation);
    });
    chrome::install_web_keyboard_bridge();
    let is_web_layout = state.is_web_layout_untracked();
    #[cfg(not(target_arch = "wasm32"))]
    let show_onboarding = computed(move || {
        state.force_onboarding.get()
            || (mobile_hosts(ui).is_empty() && ui.snapshot.with(|s| s.projects.is_empty()))
    });
    let has_pushed_routes = computed(move || state.stack.with(|r| !r.is_empty()));
    let root_nav_model = computed(move || build_root_nav_model(ui, state));

    effect(move || {
        let has_agent_sheet = state
            .sheet
            .with(|s| matches!(s, Some(MobileSheet::AgentRun { .. })));
        let has_swarm_route = state.stack.with(|routes| {
            routes.iter().any(|r| {
                matches!(
                    r,
                    MobileRoute::Swarm { .. } | MobileRoute::SwarmDetail { .. }
                )
            })
        });
        if !has_agent_sheet && !has_swarm_route && ui.chats.orchestration.is_open_untracked() {
            crate::chats::orchestration::close_inspector(ui);
        }
    });

    let tab_bar_el = chrome::mobile_tab_bar(
        state.tab,
        move || chats::badge_count(ui),
        move || has_pushed_routes.get(),
        is_web_layout,
        move |next| state.select_tab(next),
    );

    let main_shell = if chrome::is_ios() {
        view()
            .size_full()
            .relative()
            .bg(BACKGROUND)
            .child(ios_retained_tab_stack(
                ui,
                state,
                root_nav_model,
                MobileTab::Chats,
            ))
            .child(ios_retained_tab_stack(
                ui,
                state,
                root_nav_model,
                MobileTab::Board,
            ))
            .child(ios_retained_tab_stack(
                ui,
                state,
                root_nav_model,
                MobileTab::Settings,
            ))
            .child(tab_bar_el)
    } else {
        let root_body = if is_web_layout {
            view()
                .size_full()
                .relative()
                .flex_col()
                .min_h(px(0.))
                .child(retained_web_tab_layer(ui, state, MobileTab::Chats))
                .child(retained_web_tab_layer(ui, state, MobileTab::Board))
                .child(retained_web_tab_layer(ui, state, MobileTab::Settings))
        } else {
            view()
                .size_full()
                .flex_col()
                .min_h(px(0.))
                .child(dynamic(move || {
                    tab_root_content(ui, state, state.tab.get())
                }))
        };

        let root_page = nav_page()
            .key("mobile-tabs-root")
            .header_visible(true)
            .header_large_title(false)
            .header_shadow_visible(false)
            .header_title_align(HeaderTitleAlign::Center)
            .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
            .title(move || root_title(&root_nav_model.get()))
            .header_back_title(move || root_back_title(root_nav_model.get().tab))
            .header(gallery_root_header(ui, state, root_nav_model))
            .child(root_body);

        let stack = nav_stack().child(root_page).child(each(
            move || state.stack.get(),
            MobileRoute::key,
            move |route_sig, _| render_pushed_route(ui, state, route_sig.get_untracked()),
        ));

        let shell = view().size_full().flex_col().min_h(px(0.)).bg(BACKGROUND);
        if is_web_layout {
            shell.child(
                view()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(stack.size_full())
                    .child(
                        view()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .pointer_events(PointerEvents::BoxNone)
                            .child(tab_bar_el),
                    ),
            )
        } else {
            shell.child(stack.flex_1().min_h(px(0.))).child(tab_bar_el)
        }
    };

    #[cfg(not(target_arch = "wasm32"))]
    let shell_child: AnyElement = dynamic(move || {
        if show_onboarding.get() {
            return pairing::onboarding_screen(ui, state).into_element();
        }
        main_shell.clone().into_element()
    })
    .into_element();
    #[cfg(target_arch = "wasm32")]
    let shell_child: AnyElement = main_shell.into_element();

    let error_open = computed(move || !ui.operation_error.with(String::is_empty));
    let error_presence = canban_ui_kit::motion::Presence::new(error_open);
    let last_error_text = signal(String::new());
    effect(move || {
        let cur = ui.operation_error.get();
        if !cur.is_empty() {
            last_error_text.set(cur);
        }
    });

    let toast_open = computed(move || !ui.toast.with(String::is_empty));
    let toast_presence = canban_ui_kit::motion::Presence::new(toast_open);
    let last_toast_text = signal(String::new());
    effect(move || {
        let cur = ui.toast.get();
        if !cur.is_empty() {
            last_toast_text.set(cur);
        }
    });

    let app_column = {
        #[allow(unused_mut)]
        let mut col = view()
            .relative()
            .overflow_hidden()
            .bg(BACKGROUND)
            .child(shell_child)
            .child(when(
                move || error_presence.mounted.get(),
                move || {
                    view()
                        .element_ref(&error_presence.region)
                        .bind_opacity(&error_presence.opacity)
                        .absolute()
                        .top(move || {
                            px(if chrome::is_mobile_os() {
                                safe_area().top.0 + 8.0
                            } else {
                                8.0
                            })
                        })
                        .left(px(16.))
                        .right(px(16.))
                        .child(
                            view()
                                .w_full()
                                .max_h(px(260.))
                                .overflow_hidden()
                                .rounded(px(RADIUS))
                                .border_1()
                                .border_color(DANGER)
                                .p_3()
                                .bg(ELEVATED)
                                .flex_row()
                                .items_start()
                                .justify_between()
                                .gap_2p5()
                                .child(
                                    icon_tinted(Icon::TriangleAlert, DANGER)
                                        .w(px(16.))
                                        .h(px(16.))
                                        .mt_0p5()
                                        .flex_shrink_0(),
                                )
                                .child(
                                    scroll().flex_1().min_w(px(0.)).max_h(px(236.)).child(
                                        text(move || {
                                            canban_types::sanitize_error_message(
                                                &last_error_text.get(),
                                                canban_types::MAX_ERROR_MESSAGE_BYTES,
                                            )
                                        })
                                        .text_size(px(13.5))
                                        .line_height(px(18.))
                                        .text_color(DANGER)
                                        .select_text()
                                        .w_full()
                                        .min_w(px(0.)),
                                    ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .child(copy_icon_button(
                                            "Copy error message",
                                            "Copy error",
                                            44.,
                                            16.,
                                            CARD_HOVER,
                                            Placement::Bottom,
                                            move || {
                                                let msg = last_error_text.get_untracked();
                                                if !msg.is_empty() {
                                                    drop(set_clipboard_text(&msg));
                                                    ui.status
                                                        .set("Copied error to clipboard".into());
                                                }
                                            },
                                        ))
                                        .child(
                                            press_target()
                                                .min_h(px(44.))
                                                .min_w(px(44.))
                                                .px_2p5()
                                                .rounded(px(RADIUS))
                                                .items_center()
                                                .justify_center()
                                                .active(|s| s.opacity(0.65))
                                                .child(
                                                    text("Dismiss")
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(DANGER),
                                                )
                                                .on_press(move |_: &()| {
                                                    ui.clear_operation_error();
                                                }),
                                        ),
                                ),
                        )
                },
            ))
            .child(when(
                move || toast_presence.mounted.get(),
                move || {
                    view()
                        .element_ref(&toast_presence.region)
                        .bind_opacity(&toast_presence.opacity)
                        .absolute()
                        .bottom(move || {
                            px(if chrome::is_mobile_os() {
                                safe_area().bottom.0 + 76.0
                            } else if state.is_web_layout() {
                                if chrome::effective_keyboard_height() > 0.0 {
                                    72.0
                                } else {
                                    safe_area().bottom.0 + 76.0
                                }
                            } else {
                                72.0
                            })
                        })
                        .left(px(16.))
                        .right(px(16.))
                        .pointer_events(PointerEvents::None)
                        .items_center()
                        .child(
                            view()
                                .px_3p5()
                                .py_2p5()
                                .rounded_full()
                                .border_1()
                                .border_color(BORDER)
                                .bg(ELEVATED)
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    icon_tinted(Icon::Check, SUCCESS)
                                        .w(px(15.))
                                        .h(px(15.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(move || last_toast_text.get())
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(TEXT),
                                ),
                        )
                },
            ));

        #[cfg(target_arch = "wasm32")]
        {
            col = col.child(when(crate::backend_web::sw_update_ready, move || {
                view()
                    .absolute()
                    .top(px(60.))
                    .left(px(16.))
                    .right(px(16.))
                    .pointer_events(PointerEvents::BoxNone)
                    .items_center()
                    .child(
                        press_target()
                            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                            .min_h(px(44.))
                            .px_4()
                            .rounded_full()
                            .bg(ACCENT_FILL)
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .active(|s| s.opacity(0.75).scale(0.96))
                            .child(
                                icon_tinted(Icon::Refresh, ON_ACCENT)
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text("Update ready · Reload")
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ON_ACCENT),
                            )
                            .on_press(move |_: &()| {
                                chrome::trigger_haptic(Haptic::Selection);
                                crate::backend_web::apply_sw_update();
                            }),
                    )
            }));
        }

        if is_web_layout {
            col.w_full().max_w(px(720.)).h_full().min_h(px(0.))
        } else {
            col.size_full()
        }
    };

    let sheet_layer = dynamic(move || {
        if let Some(active) = state.sheet.get() {
            render_sheet_modal(ui, state, active)
        } else {
            view().hidden().into_element()
        }
    });

    if is_web_layout {
        view()
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(BACKGROUND)
            .items_center()
            .child(app_column)
            .child(sheet_layer)
    } else {
        app_column.child(sheet_layer)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn has_configured_host(ui: Ui) -> bool {
    ui.backend().is_some_and(|backend| {
        backend.remote_client().is_none() || !backend.saved_hosts().is_empty()
    }) || ui.hosts.with_untracked(|h| !h.is_empty())
}

/// Standalone mobile application root component hosted on `nsh-platform-ios` and `nsh-platform-android`.
#[cfg(not(target_arch = "wasm32"))]
#[component]
pub fn CanbanMobile() -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let ui = Ui::new();
    ui.set_mobile_shell(true);
    let state = MobileState::new();
    crate::links::install(ui);

    // Seed device-local preferences (theme) synchronously on pure-remote startup
    // so the very first rendered frame uses the saved theme without flashing the default palette.
    if let Some(backend) = ui.backend().filter(|b| b.remote_client().is_some())
        && let Ok(state_val) = backend.call_local("utilities.state", serde_json::json!({}))
    {
        ui.utility_bar.data.set(state_val);
    }

    crate::utilities::init(ui);
    crate::projects::selection::remember(ui);
    crate::github::init(ui);

    if let Some(mut events_rx) = ui.subscribe_backend() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut events = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    events.push(more);
                }
                crate::handle_backend_events(ui, events);
            }
        });
    }

    set_interval(std::time::Duration::from_secs(5), move || {
        let has_active_runtime = ui.snapshot.with_untracked(|s| {
            s.workflow_runs.iter().any(|r| {
                r.active()
                    && matches!(
                        r.state.as_str(),
                        "waiting_agent" | "running" | "waiting_script"
                    )
            }) || s.acp_sessions.iter().any(|a| a.state.is_active())
                || s.terminals.iter().any(|t| {
                    matches!(
                        t.herdr_status(),
                        canban_types::HerdrStatus::Working
                            | canban_types::HerdrStatus::Starting
                            | canban_types::HerdrStatus::Blocked
                    )
                })
        });
        if has_active_runtime {
            ui.runtime_clock.set(canban_types::now());
        }
    });

    // Trigger foreground reconnect & refresh when mobile returns to Active.
    let prev_lifecycle = stored(untracked(lifecycle));
    effect(move || {
        let cur = lifecycle();
        let was = prev_lifecycle.replace(cur);
        if cur == Lifecycle::Active && was != Lifecycle::Active {
            ui.on_foreground();
            if has_configured_host(ui) {
                crate::presenter::refresh(ui);
                crate::utilities::usage_resync(ui, untracked(|| crate::utilities::host(ui)));
            }
        }
    });

    // Listen for cold-launch or runtime `canban://` deep links (e.g. from Camera QR scan).
    ui.spawn(async move {
        loop {
            let incoming = next_url_scheme_open().await;
            if incoming.trim().is_empty() {
                break;
            }
            if incoming.trim().starts_with("canban://") {
                if state.force_onboarding.get_untracked() || mobile_hosts(ui).is_empty() {
                    batch(move || {
                        state.pairing_error.set(String::new());
                        state.pairing_uri_input.set(incoming);
                    });
                } else {
                    state.open_pairing(Some(incoming));
                }
            }
        }
    });

    if has_configured_host(ui) {
        crate::presenter::refresh(ui);
    }
    screen(ui, state)
}
