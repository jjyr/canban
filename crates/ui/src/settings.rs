//! Settings workspace: 1-of-1 section switching, unified host scope, and single-boundary groups.
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use serde_json::json;

pub const SECTION_COUNT: usize = 13;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionId {
    Appearance,
    Terminal,
    Environment,
    Snippets,
    Channels,
    GitHub,
    Hosts,
    Updates,
    Scheduling,
    Agents,
    Diagnostics,
    Storage,
    Acknowledgements,
}

impl SectionId {
    pub const ALL: [Self; SECTION_COUNT] = [
        Self::Appearance,
        Self::Terminal,
        Self::Environment,
        Self::Snippets,
        Self::Channels,
        Self::GitHub,
        Self::Hosts,
        Self::Updates,
        Self::Scheduling,
        Self::Agents,
        Self::Diagnostics,
        Self::Storage,
        Self::Acknowledgements,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Appearance => "appearance",
            Self::Terminal => "terminal",
            Self::Environment => "environment",
            Self::Snippets => "snippets",
            Self::Channels => "channels",
            Self::GitHub => "github",
            Self::Hosts => "hosts",
            Self::Updates => "updates",
            Self::Scheduling => "scheduling",
            Self::Agents => "agents",
            Self::Diagnostics => "diagnostics",
            Self::Storage => "storage",
            Self::Acknowledgements => "acknowledgements",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "appearance" | "theme" => Some(Self::Appearance),
            "terminal" | "terminal-env" => Some(Self::Terminal),
            "environment" => Some(Self::Environment),
            "snippets" | "prompt-snippets" => Some(Self::Snippets),
            "channels" | "telegram" | "channel" => Some(Self::Channels),
            "github" | "github-account" => Some(Self::GitHub),
            "hosts" => Some(Self::Hosts),
            "updates" => Some(Self::Updates),
            "scheduling" => Some(Self::Scheduling),
            "agents" | "engines" | "runtimes" => Some(Self::Agents),
            "diagnostics" => Some(Self::Diagnostics),
            "storage" => Some(Self::Storage),
            "acknowledgements" | "about" | "licenses" => Some(Self::Acknowledgements),
            _ => None,
        }
    }

    pub fn resolve(raw: &str) -> Self {
        Self::from_id(raw).unwrap_or(Self::Appearance)
    }

    pub const fn nav_label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Terminal => "Terminal",
            Self::Environment => "Environment & Secrets",
            Self::Snippets => "Snippets",
            Self::Channels => "Channels",
            Self::GitHub => "GitHub",
            Self::Hosts => "Hosts & Pairing",
            Self::Updates => "Updates",
            Self::Scheduling => "Scheduling",
            Self::Agents => "Runtimes",
            Self::Diagnostics => "Diagnostics & Runtime",
            Self::Storage => "Storage & Archives",
            Self::Acknowledgements => "About & Licenses",
        }
    }

    pub const fn group_heading(self) -> Option<&'static str> {
        match self {
            Self::Appearance => Some("GENERAL"),
            Self::Scheduling => Some("HOST"),
            _ => None,
        }
    }

    pub const fn is_host_scoped(self) -> bool {
        matches!(
            self,
            Self::Scheduling | Self::Agents | Self::Diagnostics | Self::Storage
        )
    }
}

#[derive(Clone, Copy)]
pub struct CreditEntry {
    pub name: &'static str,
    pub subtitle: &'static str,
    pub license: &'static str,
    pub description: &'static str,
    pub links: &'static [(&'static str, &'static str)],
}

pub const RUNTIME_CREDITS: &[CreditEntry] = &[
    CreditEntry {
        name: "sheprd",
        subtitle: "formerly herdr-gpui",
        license: "Apache-2.0",
        description: "Referenced for VT/frame/input terminal integration, subscription usage contracts, host power utilities, and provider marks.",
        links: &[("GitHub", "https://github.com/sheprd-labs/sheprd")],
    },
    CreditEntry {
        name: "NSH",
        subtitle: "longbridge/nsh",
        license: "Apache-2.0",
        description: "Cross-platform native Rust UI framework powering Canban's desktop interface.",
        links: &[("GitHub", "https://github.com/longbridge/nsh")],
    },
    CreditEntry {
        name: "Ghostty",
        subtitle: "libghostty-vt",
        license: "MIT",
        description: "Terminal VT parser and state machine built from ghostty-org/ghostty.",
        links: &[("GitHub", "https://github.com/ghostty-org/ghostty")],
    },
];

pub const ASSET_CREDITS: &[CreditEntry] = &[
    CreditEntry {
        name: "CodexBar",
        subtitle: "",
        license: "MIT",
        description: "Upstream subscription quota probe contracts referenced via sheprd (herdr-gpui).",
        links: &[("GitHub", "https://github.com/steipete/CodexBar")],
    },
    CreditEntry {
        name: "iTerm2-Color-Schemes",
        subtitle: "",
        license: "MIT",
        description: "16 classic terminal ANSI palettes adapted from Ghostty-format themes.",
        links: &[(
            "GitHub",
            "https://github.com/mbadolato/iTerm2-Color-Schemes",
        )],
    },
    CreditEntry {
        name: "Lucide Icons",
        subtitle: "",
        license: "ISC",
        description: "24-unit stroke interface icons rendered natively across Canban.",
        links: &[("GitHub", "https://github.com/lucide-icons/lucide")],
    },
    CreditEntry {
        name: "Lobe Icons & Primer Octicons",
        subtitle: "",
        license: "MIT",
        description: "Provider brand (monochrome & multi-color) and GitHub vector marks.",
        links: &[
            ("Lobe Icons", "https://github.com/lobehub/lobe-icons"),
            ("Octicons", "https://github.com/primer/octicons"),
        ],
    },
];

struct BundledDoc {
    title: &'static str,
    markdown: bool,
    content: &'static str,
}

const BUNDLED_DOCS: &[BundledDoc] = &[
    BundledDoc {
        title: "Third-Party Notices",
        markdown: true,
        content: include_str!("../../../THIRD_PARTY_NOTICES.md"),
    },
    BundledDoc {
        title: "Canban · Apache-2.0",
        markdown: false,
        content: include_str!("../../../LICENSE"),
    },
    BundledDoc {
        title: "Ghostty · MIT",
        markdown: false,
        content: include_str!("../../../third_party/Ghostty-LICENSE.txt"),
    },
    BundledDoc {
        title: "Lucide · ISC",
        markdown: false,
        content: include_str!("../../../third_party/Lucide-LICENSE.txt"),
    },
    BundledDoc {
        title: "Octicons · MIT",
        markdown: false,
        content: include_str!("../../../third_party/octicons-LICENSE.txt"),
    },
    BundledDoc {
        title: "iTerm2 Themes · MIT",
        markdown: false,
        content: include_str!("../../../third_party/iTerm2-Color-Schemes-LICENSE.txt"),
    },
    BundledDoc {
        title: "Provider Marks Notice",
        markdown: true,
        content: include_str!("../../ui-kit/assets/providers/NOTICE.md"),
    },
];

fn credit_card(
    ui: Ui,
    group_title: &'static str,
    entries: &'static [CreditEntry],
) -> impl IntoElement {
    settings_group()
        .title(group_title)
        .rows(entries.iter().map(|entry| {
            let mut title_row = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(label(entry.name).font_weight(FontWeight::SEMIBOLD));
            if !entry.subtitle.is_empty() {
                title_row = title_row.child(
                    muted(entry.subtitle)
                        .font_family(MONO_FONT)
                        .text_size(px(11.5)),
                );
            }

            let mut actions_row = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .child(badge(entry.license));
            for &(link_label, url) in entry.links {
                actions_row = actions_row.child(
                    view().tooltip(hint_tooltip(url)).child(
                        compact_action(format!("{link_label} ↗"), Variant::Quiet, move |_| {
                            crate::links::open(ui, url);
                        })
                        .accessibility_label(format!("Open {} {}", entry.name, link_label)),
                    ),
                );
            }

            view()
                .px_0()
                .py_3()
                .gap_1()
                .min_w(px(0.))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .min_w(px(0.))
                        .child(title_row)
                        .child(actions_row),
                )
                .child(muted(entry.description))
        }))
}

pub fn acknowledgements_section(ui: Ui) -> impl IntoElement {
    let notices_open = signal(false);
    let selected_doc = signal(0_usize);

    settings_section(
        "About & Licenses",
        "Canban is Copyright 2026 JJy <jjyruby@gmail.com>, licensed under Apache-2.0. Built with and inspired by open-source software:",
    )
    .trailing(badge("Apache-2.0"))
    .child(credit_card(ui, "Core & UI Runtime", RUNTIME_CREDITS))
    .child(credit_card(ui, "Assets & Upstream Credits", ASSET_CREDITS))
    .child(dynamic(move || {
        let open = notices_open.get();
        let body = if open {
            view()
                .gap_3()
                .pt_1()
                .min_w(px(0.))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .min_w(px(0.))
                        .child(segmented().children(
                            BUNDLED_DOCS.iter().enumerate().map(|(idx, doc)| {
                                compact_segment(
                                    doc.title,
                                    None,
                                    move || selected_doc.get() == idx,
                                    move |_| selected_doc.set(idx),
                                )
                            }),
                        ))
                        .child(compact_action("Copy text", Variant::Quiet, move |_| {
                            let doc = &BUNDLED_DOCS[selected_doc.get_untracked()];
                            copy_text(ui, doc.content.to_owned());
                        })),
                )
                .child(dynamic(move || {
                    let doc = &BUNDLED_DOCS[selected_doc.get()];
                    let content = if doc.markdown {
                        crate::links::reader(ui, move || doc.content.to_owned()).into_element()
                    } else {
                        text(doc.content)
                            .font_family(MONO_FONT)
                            .text_size(px(11.5))
                            .text_color(MUTED)
                            .min_w(px(0.))
                            .into_element()
                    };
                    view()
                        .rounded(px(RADIUS))
                        .bg(SURFACE)
                        .border_1()
                        .border_color(BORDER)
                        .p_3p5()
                        .min_w(px(0.))
                        .child(content)
                        .into_element()
                }))
                .into_element()
        } else {
            view().into_element()
        };

        collapsible_section_group(
            "Third-Party Notices & License Texts",
            Some(BUNDLED_DOCS.len()),
            open,
            move |_| notices_open.update(|v| *v = !*v),
            body,
        )
        .into_element()
    }))
}

#[derive(Clone)]
struct SyncBarPresentation {
    status_text: String,
    button_label: &'static str,
    variant: Variant,
    disabled: bool,
    highlights_unsynced: bool,
}

fn describe_sync_bar(
    status: &canban_types::GlobalEnvSyncStatus,
    dirty: bool,
) -> SyncBarPresentation {
    let total = status.total_remote_hosts;
    let synced_count = status.synced_hosts.len();
    if dirty {
        return SyncBarPresentation {
            status_text: "Save changes before syncing.".into(),
            button_label: "Sync to hosts",
            variant: Variant::Secondary,
            disabled: true,
            highlights_unsynced: false,
        };
    }
    if total == 0 {
        return SyncBarPresentation {
            status_text:
                "Local only — connect a remote host in Hosts & Pairing to replicate global env & secrets."
                    .into(),
            button_label: "Sync to hosts",
            variant: Variant::Secondary,
            disabled: true,
            highlights_unsynced: false,
        };
    }
    if !status.syncing_hosts.is_empty() {
        let mut msg = format!(
            "Syncing to {} in background…",
            status.syncing_hosts.join(", ")
        );
        if !status.queued_hosts.is_empty() {
            msg.push_str(&format!(
                " Queued for offline: {}.",
                status.queued_hosts.join(", ")
            ));
        }
        return SyncBarPresentation {
            status_text: msg,
            button_label: "Syncing…",
            variant: Variant::Secondary,
            disabled: true,
            highlights_unsynced: false,
        };
    }
    if !status.failed_hosts.is_empty() {
        let failed_names: Vec<&str> = status
            .failed_hosts
            .iter()
            .map(|f| f.host_name.as_str())
            .collect();
        let mut msg = format!("Sync failed for {}.", failed_names.join(", "));
        if synced_count > 0 {
            msg.push_str(&format!(" {synced_count}/{total} hosts synced."));
        }
        if !status.unsynced_hosts.is_empty() {
            msg.push_str(&format!(
                " Not yet synced: {}.",
                status.unsynced_hosts.join(", ")
            ));
        }
        return SyncBarPresentation {
            status_text: msg,
            button_label: "Retry sync",
            variant: Variant::Primary,
            disabled: false,
            highlights_unsynced: false,
        };
    }
    if !status.queued_hosts.is_empty() {
        let mut parts = Vec::new();
        if synced_count > 0 {
            parts.push(format!("{synced_count}/{total} synced"));
        }
        parts.push(format!(
            "Queued for offline: {} (will sync automatically on reconnect)",
            status.queued_hosts.join(", ")
        ));
        if !status.unsynced_hosts.is_empty() {
            parts.push(format!(
                "Not yet synced: {}",
                status.unsynced_hosts.join(", ")
            ));
        }
        return SyncBarPresentation {
            status_text: format!("{}.", parts.join(" · ")),
            button_label: "Sync to hosts",
            variant: if status.unsynced_hosts.is_empty() {
                Variant::Secondary
            } else {
                Variant::Primary
            },
            disabled: false,
            highlights_unsynced: !status.unsynced_hosts.is_empty(),
        };
    }
    if !status.unsynced_hosts.is_empty() {
        let msg = if synced_count == 0 {
            format!(
                "Not yet synced to {total} host{}: {}.",
                if total == 1 { "" } else { "s" },
                status.unsynced_hosts.join(", ")
            )
        } else {
            format!(
                "Not yet synced to {} ({synced_count}/{total} synced).",
                status.unsynced_hosts.join(", ")
            )
        };
        return SyncBarPresentation {
            status_text: msg,
            button_label: "Sync to hosts",
            variant: Variant::Primary,
            disabled: false,
            highlights_unsynced: true,
        };
    }
    SyncBarPresentation {
        status_text: format!(
            "Synced to {synced_count}/{total} host{} ({}).",
            if total == 1 { "" } else { "s" },
            status.synced_hosts.join(", ")
        ),
        button_label: "Sync to hosts",
        variant: Variant::Secondary,
        disabled: false,
        highlights_unsynced: false,
    }
}

/// Reusable bottom cross-host sync status & trigger bar for Global Environment & Secrets.
pub fn global_env_sync_bar(
    status: canban_types::GlobalEnvSyncStatus,
    dirty: bool,
    trigger_error: Option<&str>,
    on_sync: impl Fn() + 'static,
) -> impl IntoElement {
    let pres = describe_sync_bar(&status, dirty);
    let status_line = if !status.failed_hosts.is_empty() || trigger_error.is_some() {
        text(pres.status_text)
            .text_size(px(12.))
            .text_color(DANGER)
            .into_element()
    } else if pres.highlights_unsynced {
        text(pres.status_text)
            .text_size(px(12.))
            .text_color(ATTENTION)
            .into_element()
    } else {
        muted(pres.status_text).text_size(px(12.)).into_element()
    };

    let mut box_view = view()
        .flex_col()
        .gap_1p5()
        .pt_3()
        .border_t_1()
        .border_color(BORDER)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .flex_col()
                        .gap_0p5()
                        .flex_1()
                        .min_w_0()
                        .child(
                            label("Cross-host sync")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(status_line),
                )
                .child(
                    compact_action_with_icon(
                        Icon::Refresh,
                        pres.button_label,
                        pres.variant,
                        move |_| on_sync(),
                    )
                    .flex_shrink_0()
                    .disabled(pres.disabled),
                ),
        );

    for failure in &status.failed_hosts {
        box_view = box_view.child(
            text(format!("{}: {}", failure.host_name, failure.message))
                .text_size(px(12.))
                .text_color(DANGER),
        );
    }
    if let Some(err) = trigger_error.filter(|s| !s.trim().is_empty()) {
        box_view = box_view.child(text(err.to_owned()).text_size(px(12.)).text_color(DANGER));
    }
    box_view
}

pub(crate) fn global_env_section(ui: Ui) -> impl IntoElement {
    let local_host = signal("local".to_owned());
    let scope_key = computed(|| "global".to_owned());
    let source_meta = computed(move || ui.snapshot.with(|s| s.global_env.clone()));
    let on_save =
        crate::components::env_table::env_save_callback(ui, local_host, "global", || None);
    let env_dirty = signal(false);
    let sync_error = signal(String::new());
    let triggering = signal(false);

    settings_section("Environment & Secrets", "")
        .child(crate::components::env_table::env_table(
            ui,
            crate::components::env_table::EnvTableConfig {
                host_id: local_host,
                project_id: None,
                scope_key,
                source_meta,
                save_label: "Save Global Env",
                on_save,
                dirty_out: Some(env_dirty),
            },
        ))
        .child(dynamic(move || {
            let _ = ui.sync_state.env_sync_epoch.get();
            let _ = ui.snapshot_epoch.get();
            let _ = ui.hosts.get();
            let is_dirty = env_dirty.get();
            let is_triggering = triggering.get();
            let err_msg = sync_error.get();
            let mut status = crate::backend::global_env_sync_status();
            if is_triggering
                && status.total_remote_hosts > 0
                && status.syncing_hosts.is_empty()
                && !is_dirty
            {
                let mut active: Vec<String> = Vec::new();
                active.append(&mut status.unsynced_hosts);
                active.append(&mut status.synced_hosts);
                active.extend(status.failed_hosts.drain(..).map(|f| f.host_name));
                if active.is_empty() {
                    active.push(format!(
                        "{} remote host{}",
                        status.total_remote_hosts,
                        if status.total_remote_hosts == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ));
                }
                status.syncing_hosts = active;
            }
            let trigger_err = (!err_msg.is_empty()).then_some(err_msg.as_str());
            global_env_sync_bar(status, is_dirty, trigger_err, move || {
                if triggering.get_untracked() || env_dirty.get_untracked() {
                    return;
                }
                triggering.set(true);
                sync_error.set(String::new());
                ui.spawn(async move {
                    let res = blocking(crate::backend::trigger_global_env_sync).await;
                    triggering.set(false);
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => sync_error.set(format!("{e:#}")),
                        Err(e) => sync_error.set(format!("Sync trigger failed: {e}")),
                    }
                    ui.sync_state.env_sync_epoch.update(|v| *v += 1);
                });
            })
            .into_element()
        }))
}

fn open_host_menu(ui: Ui, hosts: Vec<canban_types::HostSummary>, cur: String) {
    use nsh_core::element::desktop::{MenuItem, popup_menu};
    ui.spawn(async move {
        let items: Vec<MenuItem> = hosts
            .into_iter()
            .map(|h| {
                let hid = h.id.clone();
                let prefix = if h.id == cur { "✓ " } else { "" };
                MenuItem::new(format!("{prefix}{}", h.name)).on_select(move || {
                    ui.settings_host.set(hid.clone());
                })
            })
            .collect();
        if !items.is_empty() {
            popup_menu(items).await;
        }
    });
}

fn terminal_section(ui: Ui) -> impl IntoElement {
    use canban_types::HostTerminalEnvMode;

    let save_error = signal(String::new());
    let refresh_note = signal(Option::<(String, Tone)>::None);
    let tracked_host = stored(ui.settings_host.get_untracked());
    effect(move || {
        let cur_host = ui.settings_host.get();
        if tracked_host.get() != cur_host {
            tracked_host.replace(cur_host);
            save_error.set(String::new());
            refresh_note.set(None);
        }
    });

    let save_mode = move |mode: HostTerminalEnvMode| {
        if ui.is_method_pending("config.agents.save")
            || ui.scheduler_prefs.terminal_env_mode.get_untracked() == mode
        {
            return;
        }
        dispatch_complete(
            ui,
            "config.agents.save",
            json!({
                "op": "set_terminal_env_mode",
                "terminal_env_mode": mode.as_str(),
            }),
            move |res| match res {
                Ok(_) => {
                    ui.scheduler_prefs.terminal_env_mode.set(mode);
                    save_error.try_set(String::new());
                }
                Err(e) => {
                    save_error.try_set(e);
                }
            },
        );
    };

    let hosts_memo = computed(move || crate::hosts::effective_hosts(ui));
    let env_group = settings_group()
        .title("Automation Environment")
        .trailing(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .child(dynamic(move || {
                    let hosts = hosts_memo.get();
                    if hosts.len() <= 1 {
                        return view().into_element();
                    }
                    let cur = ui.settings_host.get();
                    let cur_name = hosts
                        .iter()
                        .find(|h| h.id == cur)
                        .map(|h| h.name.clone())
                        .unwrap_or_else(|| crate::platform::LOCAL_HOST_NAME.into());
                    compact_action(format!("{cur_name} ▾"), Variant::Quiet, move |_| {
                        open_host_menu(ui, hosts.clone(), cur.clone());
                    })
                    .into_element()
                }))
                .child(
                    compact_action_with_icon(
                        Icon::Refresh,
                        move || {
                            if ui.is_method_pending("host.env.refresh") {
                                "Refreshing…"
                            } else {
                                "Refresh env"
                            }
                        },
                        Variant::Secondary,
                        move |_| {
                            if ui.is_method_pending("host.env.refresh") {
                                return;
                            }
                            dispatch_complete(ui, "host.env.refresh", json!({}), move |res| {
                                match res {
                                    Ok(v) => {
                                        let shell = v["shell"].as_str().unwrap_or("shell");
                                        let var_count = v["var_count"].as_u64().unwrap_or(0);
                                        let full =
                                            v["full_env_captured"].as_bool().unwrap_or(false);
                                        let (msg, tone) = if full {
                                            (
                                                format!(
                                                    "Captured {var_count} environment variables from {shell}."
                                                ),
                                                Tone::Success,
                                            )
                                        } else {
                                            (
                                                format!(
                                                    "Captured PATH from {shell}; full environment snapshot was unavailable."
                                                ),
                                                Tone::Attention,
                                            )
                                        };
                                        refresh_note.try_set(Some((msg, tone)));
                                    }
                                    Err(e) => {
                                        refresh_note.try_set(Some((e, Tone::Danger)));
                                    }
                                }
                            });
                        },
                    )
                    .disabled(move || ui.is_method_pending("host.env.refresh")),
                ),
        )
        .row(settings_row(
            "Environment mode",
            "",
            segmented()
                .child(
                    compact_segment(
                        "Inherit Shell Env",
                        None,
                        move || ui.scheduler_prefs.terminal_env_mode.get() == HostTerminalEnvMode::Inherit,
                        move |_| save_mode(HostTerminalEnvMode::Inherit),
                    )
                    .disabled(move || ui.is_method_pending("config.agents.save")),
                )
                .child(
                    compact_segment(
                        "Minimal (PATH only)",
                        None,
                        move || ui.scheduler_prefs.terminal_env_mode.get() == HostTerminalEnvMode::Minimal,
                        move |_| save_mode(HostTerminalEnvMode::Minimal),
                    )
                    .disabled(move || ui.is_method_pending("config.agents.save")),
                ),
        ));

    settings_section("Terminal", "")
        .child(crate::utilities::terminal_appearance_group(ui))
        .child(env_group)
        .child(dynamic(move || {
            let err = save_error.get();
            if !err.is_empty() {
                return notice(err, Tone::Danger).into_element();
            }
            if let Some((msg, tone)) = refresh_note.get() {
                return notice(msg, tone).into_element();
            }
            view().into_element()
        }))
}

fn storage_section(ui: Ui) -> impl IntoElement {
    let home_str = move || crate::backend::home_for(&ui.settings_host.get());

    settings_section("Storage & Archives", "")
        .child(
            settings_group().title("Application Home").row(
                view()
                    .px_0()
                    .py_3()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .min_w(px(0.))
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(200.))
                            .gap_0p5()
                            .child(label("Application home").font_weight(FontWeight::MEDIUM))
                            .child(
                                label(home_str)
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.))
                                    .text_color(MUTED)
                                    .truncate(),
                            ),
                    )
                    .child(compact_action("Copy path", Variant::Quiet, move |_| {
                        copy_text(
                            ui,
                            crate::backend::home_for(&ui.settings_host.get_untracked()),
                        );
                    })),
            ),
        )
        .child(archived_projects_section(ui))
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let scroll_ref = element_ref();
    let active = computed(move || SectionId::resolve(&ui.settings_section.get()));
    let hosts_memo = computed(move || crate::hosts::effective_hosts(ui));

    let last_section = stored(active.get_untracked());
    effect(move || {
        let cur = active.get();
        if last_section.get() != cur {
            last_section.replace(cur);
            scroll_ref.scroll_to(Point::new(px(0.), px(0.)), false);
        }
    });

    let last_host = stored(ui.settings_host.get_untracked());
    effect(move || {
        let cur = ui.settings_host.get();
        if last_host.get() != cur {
            last_host.replace(cur);
            ui.diagnostics_ui.data.set(serde_json::Value::Null);
            ui.diagnostics_ui.logs.set(serde_json::Value::Null);
            ui.catalog_sync.catalog.set(serde_json::Value::Null);
        }
    });

    let select_section = move |section: SectionId| {
        ui.settings_section.set(section.id().into());
        scroll_ref.scroll_to(Point::new(px(0.), px(0.)), false);
    };

    let middle_nav = move || {
        let mut col = view().p_2p5().gap_0p5().min_w(px(0.));
        for section in SectionId::ALL {
            if let Some(heading_text) = section.group_heading() {
                col = col.child(settings_nav_heading(heading_text));
                if section == SectionId::Scheduling {
                    col = col.child(dynamic(move || {
                        let hosts = hosts_memo.get();
                        if hosts.len() <= 1 {
                            return view().into_element();
                        }
                        let cur = ui.settings_host.get();
                        let cur_name = hosts
                            .iter()
                            .find(|h| h.id == cur)
                            .map(|h| h.name.clone())
                            .unwrap_or_else(|| crate::platform::LOCAL_HOST_NAME.into());
                        view()
                            .px_2()
                            .pb_1p5()
                            .child(
                                compact_action(
                                    format!("{cur_name} ▾"),
                                    Variant::Secondary,
                                    move |_| {
                                        open_host_menu(ui, hosts.clone(), cur.clone());
                                    },
                                )
                                .w_full(),
                            )
                            .into_element()
                    }));
                }
            }
            if section == SectionId::Acknowledgements {
                col = col.child(view().my_2().mx_2().h(px(1.)).bg(BORDER));
            }
            col = col.child(settings_nav_item(
                section.nav_label(),
                move || active.get() == section,
                move |_| select_section(section),
            ));
        }
        view()
            .w(px(208.))
            .h_full()
            .flex_shrink_0()
            .bg(SURFACE)
            .border_r_1()
            .border_color(BORDER)
            .child(scroll().flex_1().min_h(px(0.)).child(col))
    };

    let narrow_nav = move || {
        let mut strip = view()
            .w_full()
            .px_3()
            .py_2()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1();
        for section in SectionId::ALL {
            strip = strip.child(compact_segment(
                section.nav_label(),
                None,
                move || active.get() == section,
                move |_| select_section(section),
            ));
        }
        view()
            .w_full()
            .flex_shrink_0()
            .bg(SURFACE)
            .border_b_1()
            .border_color(BORDER)
            .child(strip)
    };

    let host_scope_bar = move || {
        dynamic(move || {
            if !active.get().is_host_scoped() {
                return view().into_element();
            }
            let hosts = hosts_memo.get();
            if hosts.len() <= 1 {
                return view().into_element();
            }
            let cur = ui.settings_host.get();
            let cur_host = hosts.iter().find(|h| h.id == cur);
            let cur_name = cur_host
                .map(|h| h.name.clone())
                .unwrap_or_else(|| crate::platform::LOCAL_HOST_NAME.into());
            let is_local = cur_host.is_none_or(|h| h.is_local);

            view()
                .pb_2p5()
                .border_b_1()
                .border_color(BORDER)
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
                        .min_w(px(0.))
                        .child(muted("Host").text_size(px(12.)))
                        .child(
                            icon_tinted(
                                if is_local {
                                    Icon::Projects
                                } else {
                                    Icon::Server
                                },
                                TEXT,
                            )
                            .w(px(13.))
                            .h(px(13.)),
                        )
                        .child(label(cur_name).font_weight(FontWeight::MEDIUM)),
                )
                .child(compact_action(
                    "Switch host ▾",
                    Variant::Quiet,
                    move |_| {
                        open_host_menu(ui, hosts.clone(), cur.clone());
                    },
                ))
                .into_element()
        })
    };

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_row()
        .child(when(move || !ui.narrow.get(), middle_nav))
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .child(when(move || ui.narrow.get(), narrow_nav))
                .child(
                    scroll()
                        .flex_1()
                        .min_h(px(0.))
                        .element_ref(&scroll_ref)
                        .child(
                            view().w_full().p_5().pb_10().child(
                                view()
                                    .w_full()
                                    .max_w(px(880.))
                                    .min_w(px(0.))
                                    .gap_5()
                                    .child(host_scope_bar())
                                    .child(dynamic(move || match active.get() {
                                        SectionId::Appearance => {
                                            crate::utilities::settings(ui).into_element()
                                        }
                                        SectionId::Terminal => terminal_section(ui).into_element(),
                                        SectionId::Environment => {
                                            global_env_section(ui).into_element()
                                        }
                                        SectionId::Snippets => snippets_section(ui).into_element(),
                                        SectionId::Channels => {
                                            crate::channels_settings::section_view(ui)
                                                .into_element()
                                        }
                                        SectionId::GitHub => github_section(ui).into_element(),
                                        SectionId::Hosts => {
                                            crate::hosts::settings_section_view(ui).into_element()
                                        }
                                        SectionId::Updates => {
                                            crate::updates::settings(ui).into_element()
                                        }
                                        SectionId::Scheduling => {
                                            crate::components::scheduling::settings(ui)
                                                .into_element()
                                        }
                                        SectionId::Agents => view()
                                            .gap_5()
                                            .child(acp_runtimes_section(ui))
                                            .child(crate::runtimes_setup::global_settings_section(
                                                ui,
                                            ))
                                            .into_element(),
                                        SectionId::Diagnostics => {
                                            crate::diagnostics::section_view(ui).into_element()
                                        }
                                        SectionId::Storage => storage_section(ui).into_element(),
                                        SectionId::Acknowledgements => {
                                            acknowledgements_section(ui).into_element()
                                        }
                                    })),
                            ),
                        ),
                ),
        )
}

fn github_section(ui: Ui) -> impl IntoElement {
    let model = computed(move || {
        let gh = ui.github.gh_status.get();
        let app = ui.views.github_account.get();
        let gh_connected = gh["state"].as_str() == Some("connected");
        let gh_login = gh["login"]
            .as_str()
            .filter(|_| gh_connected)
            .map(str::to_owned);
        let app_connected = app.state == "connected";
        let app_login = app.login.filter(|_| app_connected);
        (gh_connected, gh_login, app_connected, app_login)
    });
    settings_section("GitHub", "Account & access (gh CLI primary)").child(
        settings_group().row(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .child(dynamic(move || {
                    let (gh_ok, gh_login, app_ok, app_login) = model.get();
                    let (status_label, tone) = if let Some(login) = gh_login {
                        (format!("gh CLI · @{login}"), Tone::Success)
                    } else if let Some(login) = app_login {
                        (format!("GitHub App · @{login}"), Tone::Success)
                    } else if gh_ok || app_ok {
                        ("Connected".to_owned(), Tone::Success)
                    } else {
                        ("Not connected".to_owned(), Tone::Neutral)
                    };
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon(Icon::GitHub).w(px(16.)).h(px(16.)))
                        .child(label("GitHub Account & Access").font_weight(FontWeight::MEDIUM))
                        .child(status(status_label, tone))
                        .into_element()
                }))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(compact_action(
                            "Account & Access…",
                            Variant::Primary,
                            move |_| ui.navigate("github-account"),
                        )),
                ),
        ),
    )
}

fn acp_runtimes_section(ui: Ui) -> impl IntoElement {
    let host_id = computed(move || {
        let h = ui.settings_host.get();
        if h.trim().is_empty() {
            ui.effective_config_host()
        } else {
            h
        }
    });

    effect(move || {
        let hid = host_id.get();
        crate::chats::state::ensure_acp_runtimes_for_host(ui, &hid);
    });

    let state = computed(move || {
        let hid = host_id.get();
        crate::chats::state::acp_runtimes_for_host(ui, &hid)
    });
    let is_loading = computed(move || state.with(|s| s.loading) || ui.catalog_sync.loading.get());

    settings_section("Agent Runtimes", "")
        .trailing(
            compact_action_with_icon(
                Icon::Refresh,
                move || {
                    if is_loading.get() {
                        "Refreshing…"
                    } else {
                        "Refresh Models"
                    }
                },
                Variant::Quiet,
                move |_| {
                    let hid = host_id.get_untracked();
                    crate::chats::state::force_refresh_acp_runtimes_for_host(ui, &hid);
                    crate::runtimes_setup::force_refresh_catalog_for_host(ui, &hid);
                },
            )
            .disabled(move || is_loading.get()),
        )
        .child(dynamic(move || {
            let st = state.get();
            let mut col = view().min_w(px(0.)).gap_0();
            if !st.error.is_empty() {
                col = col.child(notice(st.error.clone(), Tone::Attention));
            }
            if st.loading && st.runtimes.is_empty() {
                return col
                    .child(view().py_3().child(muted("Detecting agent runtimes…")))
                    .into_element();
            }
            let entries = if st.runtimes.is_empty() {
                crate::chats::state::AcpRuntimesState::fallback_preview().runtimes
            } else {
                st.runtimes
            };
            for rt in entries {
                let rid = rt.id.clone();
                let icon_kind = crate::runtimes::agent_icon(&rt.id.trim().to_ascii_lowercase());
                let subtitle = if let Some(path) = rt.path.as_deref().filter(|p| !p.is_empty()) {
                    path.to_owned()
                } else {
                    rt.binary.clone()
                };
                let mut meta_parts = Vec::new();
                if let Some(caps) = &rt.capabilities {
                    if !caps.models.is_empty() {
                        meta_parts.push(format!("{} models", caps.models.len()));
                    }
                    if !caps.modes.is_empty() {
                        meta_parts.push(format!("{} modes", caps.modes.len()));
                    }
                    if caps.supports_image {
                        meta_parts.push("images".to_owned());
                    }
                }
                let mut actions = view().flex_row().items_center().gap_1p5().flex_shrink_0();
                if rt.installed {
                    actions = actions.child(status("Installed", Tone::Success));
                } else {
                    actions = actions.child(status("Missing", Tone::Neutral));
                }
                if rt.is_default {
                    actions = actions.child(status("Default", Tone::Info));
                } else {
                    actions = actions.child(compact_action(
                        "Set Default",
                        Variant::Secondary,
                        move |_| {
                            let hid = ui.effective_config_host();
                            crate::chats::state::set_default_acp_runtime_for_host(
                                ui,
                                &hid,
                                rid.clone(),
                            );
                        },
                    ));
                }

                let probe_error = rt
                    .probe_error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                col = col.child(
                    view()
                        .w_full()
                        .py_2p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .min_w(px(0.))
                                .flex_1()
                                .child(
                                    icon_tinted(icon_kind, if rt.installed { TEXT } else { MUTED })
                                        .w(px(16.))
                                        .h(px(16.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    view()
                                        .min_w(px(0.))
                                        .flex_1()
                                        .gap_0p5()
                                        .child(
                                            label(if rt.name.is_empty() {
                                                rt.id.clone()
                                            } else {
                                                rt.name.clone()
                                            })
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_size(px(13.))
                                            .truncate(),
                                        )
                                        .child(
                                            muted(if meta_parts.is_empty() {
                                                subtitle
                                            } else {
                                                format!("{subtitle} · {}", meta_parts.join(" · "))
                                            })
                                            .font_family(MONO_FONT)
                                            .text_size(px(11.5))
                                            .truncate(),
                                        )
                                        .children(probe_error.map(|err| {
                                            view()
                                                .min_w(px(0.))
                                                .tooltip(hint_tooltip(err.clone()))
                                                .child(
                                                    text(err)
                                                        .text_size(px(11.5))
                                                        .text_color(ATTENTION)
                                                        .truncate(),
                                                )
                                        })),
                                ),
                        )
                        .child(actions),
                );
            }
            col.into_element()
        }))
}

fn gallery_archived_projects(host_id: &str) -> Vec<crate::projects::ArchivedProjectSummary> {
    if host_id.is_empty() || host_id == "local" {
        vec![
            crate::projects::ArchivedProjectSummary {
                project_id: "arch-fiber".into(),
                name: "Fiber".into(),
                source_directory: "/Users/demo/Workspace/fiber".into(),
                archived_at: canban_types::now().saturating_sub(2 * 86_400_000),
                bytes: 428_032,
                archive_path: "/Users/demo/.canban/project-archives/arch-fiber.canban.tar.zst"
                    .into(),
                active_cards: 12,
                archived_cards: 120,
                total_cards: 132,
                files_count: 18,
                required_profiles: vec!["codex".into(), "claude".into()],
                secret_keys: vec!["GITHUB_PAT".into()],
            },
            crate::projects::ArchivedProjectSummary {
                project_id: "arch-docs".into(),
                name: "Docs Portal".into(),
                source_directory: "/Users/demo/Workspace/docs-portal".into(),
                archived_at: canban_types::now().saturating_sub(14 * 86_400_000),
                bytes: 64_512,
                archive_path: "/Users/demo/.canban/project-archives/arch-docs.canban.tar.zst"
                    .into(),
                active_cards: 3,
                archived_cards: 4,
                total_cards: 7,
                files_count: 2,
                required_profiles: Vec::new(),
                secret_keys: Vec::new(),
            },
        ]
    } else {
        vec![crate::projects::ArchivedProjectSummary {
            project_id: "arch-linux".into(),
            name: "Core Daemon".into(),
            source_directory: "/home/builder/workspaces/core-daemon".into(),
            archived_at: canban_types::now().saturating_sub(5 * 86_400_000),
            bytes: 192_000,
            archive_path: "/home/builder/.canban/project-archives/arch-linux.canban.tar.zst".into(),
            active_cards: 6,
            archived_cards: 9,
            total_cards: 15,
            files_count: 5,
            required_profiles: vec!["codex".into()],
            secret_keys: Vec::new(),
        }]
    }
}

pub fn archived_projects_section(ui: Ui) -> impl IntoElement {
    let items: Signal<Vec<crate::projects::ArchivedProjectSummary>> = signal(Vec::new());
    let loading = signal(false);
    let error = signal(String::new());
    let ticket = signal(0_u64);

    effect(move || {
        let hid = ui.settings_host.get();
        let _reload = ui.archive.projects_reload.get();
        if !crate::backend::is_connected() {
            let preview = ui
                .archive
                .projects_preview
                .get()
                .unwrap_or_else(|| gallery_archived_projects(&hid));
            items.set(preview);
            loading.set(false);
            error.set(String::new());
            return;
        }
        let next_ticket = ticket.get_untracked() + 1;
        ticket.set(next_ticket);
        loading.set(true);
        error.set(String::new());
        let req_host = hid.clone();
        ui.spawn(async move {
            let res = blocking(move || {
                crate::routed_call(
                    "project.archived.list",
                    json!({ "host_id": req_host }),
                    None,
                )
            })
            .await;
            if ticket.try_get() != Some(next_ticket) {
                return;
            }
            let _ = loading.try_set(false);
            match res {
                Ok(Ok(val)) => {
                    let parsed: Vec<crate::projects::ArchivedProjectSummary> = val["projects"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                                .collect()
                        })
                        .unwrap_or_default();
                    let _ = items.try_set(parsed);
                    let _ = error.try_set(String::new());
                }
                Ok(Err(e)) => {
                    let _ = error.try_set(format!("{e:#}"));
                }
                Err(e) => {
                    let _ = error.try_set(e.to_string());
                }
            }
        });
    });

    view()
        .gap_2()
        .min_w(px(0.))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(200.))
                        .child(label("Archived Projects").font_weight(FontWeight::SEMIBOLD)),
                )
                .child(
                    compact_action(
                        move || {
                            if loading.get() {
                                "Refreshing…"
                            } else {
                                "Refresh"
                            }
                        },
                        Variant::Secondary,
                        move |_| {
                            ui.archive.projects_reload.update(|n| *n += 1);
                        },
                    )
                    .disabled(move || loading.get()),
                ),
        )
        .child(dynamic(move || {
            let err = error.get();
            if !err.is_empty() {
                return notice(err, Tone::Danger).into_element();
            }
            let list = items.get();
            if loading.get() && list.is_empty() {
                return loading_panel(
                    "Loading archived Projects…",
                    "Checking cold archive bundles on this host.",
                )
                .into_element();
            }
            if list.is_empty() {
                return view()
                    .border_t_1()
                    .border_color(BORDER)
                    .py_3()
                    .child(muted("No archived Projects on this host."))
                    .into_element();
            }
            let hid = ui.settings_host.get();
            settings_group()
                .rows(list.into_iter().map(|item| {
                    let host_for_restore = hid.clone();
                    let item_for_restore = item.clone();
                    let path_for_copy = item.archive_path.clone();
                    let cards_text = if item.archived_cards > 0 {
                        format!(
                            "{} active · {} archived Cards",
                            item.active_cards, item.archived_cards
                        )
                    } else if item.total_cards == 1 {
                        "1 Card".to_owned()
                    } else {
                        format!("{} Cards", item.total_cards)
                    };
                    let meta_text = format!(
                        "{} · {cards_text} · archived {}",
                        crate::diagnostics::format_bytes(item.bytes),
                        crate::components::activity::age(item.archived_at),
                    );
                    view()
                        .px_0()
                        .py_3()
                        .min_w(px(0.))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(200.))
                                .gap_0p5()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            label(item.name.clone())
                                                .font_weight(FontWeight::SEMIBOLD),
                                        )
                                        .child(
                                            label(item.project_id.clone())
                                                .font_family(MONO_FONT)
                                                .text_xs()
                                                .text_color(MUTED),
                                        ),
                                )
                                .child(label(meta_text).text_xs().text_color(MUTED))
                                .child(
                                    label(item.source_directory.clone())
                                        .font_family(MONO_FONT)
                                        .text_xs()
                                        .text_color(MUTED)
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(compact_action(
                                    "Copy archive path",
                                    Variant::Quiet,
                                    move |_| copy_text(ui, path_for_copy.clone()),
                                ))
                                .child(compact_action(
                                    "Restore…",
                                    Variant::Secondary,
                                    move |_| {
                                        ui.overlays.project_restore_modal.set(Some((
                                            host_for_restore.clone(),
                                            item_for_restore.clone(),
                                        )));
                                    },
                                )),
                        )
                }))
                .into_element()
        }))
}

fn snippets_section(ui: Ui) -> impl IntoElement {
    let editing_id: Signal<Option<String>> = signal(None);
    let editing_rev = signal(1_u64);
    let form_open = signal(false);
    let form_title = signal(String::new());
    let form_body = signal(String::new());
    let form_scope = signal(canban_types::PromptSnippetScope::Global);
    let form_project_id = signal(String::new());
    let form_pinned = signal(false);
    let form_error = signal(String::new());
    let saving = signal(false);

    let reset_form = move || {
        let _ = editing_id.try_set(None);
        let _ = editing_rev.try_set(1);
        let _ = form_title.try_set(String::new());
        let _ = form_body.try_set(String::new());
        let _ = form_scope.try_set(canban_types::PromptSnippetScope::Global);
        let _ = form_project_id.try_set(String::new());
        let _ = form_pinned.try_set(false);
        let _ = form_error.try_set(String::new());
        let _ = form_open.try_set(false);
    };

    let submit_form = move || {
        if saving.get_untracked() {
            return;
        }
        let title = form_title.get_untracked();
        let body = form_body.get_untracked();
        let scope = form_scope.get_untracked();
        let pid = form_project_id.get_untracked();
        let project_opt = if scope == canban_types::PromptSnippetScope::Project && !pid.is_empty() {
            Some(pid)
        } else {
            None
        };
        let pinned = form_pinned.get_untracked();
        saving.set(true);
        form_error.set(String::new());
        if let Some(id) = editing_id.get_untracked() {
            let rev = editing_rev.get_untracked();
            crate::snippets::update_snippet(
                ui,
                crate::snippets::SnippetUpdateRequest {
                    id,
                    scope,
                    project_id: project_opt,
                    title,
                    body,
                    pinned,
                    expected_revision: rev,
                },
                move |res| {
                    let _ = saving.try_set(false);
                    match res {
                        Ok(_) => reset_form(),
                        Err(err) => {
                            if !form_error.try_set(err.clone()) {
                                ui.notify_error(format!("Failed to save snippet: {err}"));
                            }
                        }
                    }
                },
            );
        } else {
            crate::snippets::create_snippet(
                ui,
                scope,
                project_opt,
                title,
                body,
                pinned,
                move |res| {
                    let _ = saving.try_set(false);
                    match res {
                        Ok(_) => reset_form(),
                        Err(err) => {
                            if !form_error.try_set(err.clone()) {
                                ui.notify_error(format!("Failed to save snippet: {err}"));
                            }
                        }
                    }
                },
            );
        }
    };

    let header_actions = compact_action(
        move || if form_open.get() { "Cancel" } else { "+ New" },
        Variant::Secondary,
        move |_| {
            if form_open.get_untracked() {
                reset_form();
            } else {
                reset_form();
                form_open.set(true);
            }
        },
    );

    settings_section("Snippets", "")
        .trailing(header_actions)
        .child(when(
            move || form_open.get(),
            move || {
                let projects = ui.snapshot.with(|s| {
                    s.projects
                        .iter()
                        .map(|p| (p.id.clone(), p.name.clone()))
                        .collect::<Vec<_>>()
                });
                let has_projects = !projects.is_empty();
                let first_pid = projects
                    .first()
                    .map(|(id, _)| id.clone())
                    .unwrap_or_default();
                settings_group()
                    .title(if editing_id.with(Option::is_some) {
                        "EDIT SNIPPET"
                    } else {
                        "NEW SNIPPET"
                    })
                    .row(
                        view()
                            .py_3()
                            .gap_2p5()
                            .child(
                                nsh_base::input()
                                    .w_full()
                                    .h(px(32.))
                                    .px_2p5()
                                    .rounded(px(RADIUS_SM))
                                    .bg(INSET)
                                    .text_size(px(13.))
                                    .text_color(TEXT)
                                    .placeholder("Title")
                                    .value(move || form_title.get())
                                    .on_change(move |v: &str| {
                                        form_title.set(v.to_owned());
                                    }),
                            )
                            .child(when(
                                move || has_projects,
                                move || {
                                    let fp = first_pid.clone();
                                    let projects_for_list = projects.clone();
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            segmented()
                                                .child(compact_segment(
                                                    "Global",
                                                    None,
                                                    move || {
                                                        form_scope.get()
                                                            == canban_types::PromptSnippetScope::Global
                                                    },
                                                    move |_| {
                                                        form_scope.set(
                                                            canban_types::PromptSnippetScope::Global,
                                                        );
                                                    },
                                                ))
                                                .child(compact_segment(
                                                    "Project",
                                                    None,
                                                    move || {
                                                        form_scope.get()
                                                            == canban_types::PromptSnippetScope::Project
                                                    },
                                                    move |_| {
                                                        form_scope.set(
                                                            canban_types::PromptSnippetScope::Project,
                                                        );
                                                        if form_project_id
                                                            .with_untracked(String::is_empty)
                                                        {
                                                            form_project_id.set(fp.clone());
                                                        }
                                                    },
                                                )),
                                        )
                                        .child(when(
                                            move || {
                                                form_scope.get()
                                                    == canban_types::PromptSnippetScope::Project
                                            },
                                            move || {
                                                let mut row = view()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap_1();
                                                for (pid, pname) in projects_for_list.clone() {
                                                    let pid_cmp = pid.clone();
                                                    let pid_set = pid.clone();
                                                    row = row.child(
                                                        press_target()
                                                            .h(px(26.))
                                                            .px_2()
                                                            .rounded(px(RADIUS_SM))
                                                            .bg(move || {
                                                                if form_project_id.get() == pid_cmp
                                                                {
                                                                    SELECTED.resolve()
                                                                } else {
                                                                    INSET.resolve()
                                                                }
                                                            })
                                                            .items_center()
                                                            .justify_center()
                                                            .on_press(move || {
                                                                form_project_id
                                                                    .set(pid_set.clone());
                                                            })
                                                            .child(
                                                                label(pname)
                                                                    .text_size(px(12.))
                                                                    .text_color(TEXT),
                                                            ),
                                                    );
                                                }
                                                row
                                            },
                                        ))
                                },
                            ))
                            .child(
                                nsh_base::input()
                                    .multiline(true)
                                    .w_full()
                                    .h(px(96.))
                                    .px_2p5()
                                    .py_2()
                                    .rounded(px(RADIUS_SM))
                                    .bg(INSET)
                                    .text_size(px(13.))
                                    .text_color(TEXT)
                                    .placeholder("Prompt text")
                                    .value(move || form_body.get())
                                    .on_change(move |v: &str| {
                                        form_body.set(v.to_owned());
                                    }),
                            )
                            .child(when(
                                move || !form_error.with(String::is_empty),
                                move || {
                                    label(move || form_error.get())
                                        .text_xs()
                                        .text_color(DANGER)
                                },
                            ))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_end()
                                    .gap_2()
                                    .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                        reset_form();
                                    }))
                                    .child(
                                        compact_action("Save", Variant::Primary, move |_| {
                                            submit_form()
                                        })
                                        .disabled(move || saving.get()),
                                    ),
                            ),
                    )
            },
        ))
        .child({
            let saved_snippets = computed(move || {
                ui.snapshot.with(|s| {
                    let map = s
                        .projects
                        .iter()
                        .map(|p| (p.id.clone(), p.name.clone()))
                        .collect::<std::collections::BTreeMap<_, _>>();
                    let mut snippets = s.prompt_snippets.clone();
                    crate::snippets::sort_snippets(&mut snippets);
                    (snippets, map)
                })
            });
            dynamic(move || {
                let (snippets, project_names) = saved_snippets.get();
            if snippets.is_empty() {
                return settings_group()
                    .title("SAVED SNIPPETS")
                    .row(view().py_3().child(muted("No snippets").text_size(px(13.))))
                    .into_element();
            }
            let mut group = settings_group().title("SAVED SNIPPETS");
            for snippet in snippets {
                let scope_label = match snippet.scope {
                    canban_types::PromptSnippetScope::Global => "Global".to_owned(),
                    canban_types::PromptSnippetScope::Project => snippet
                        .project_id
                        .as_deref()
                        .and_then(|pid| project_names.get(pid))
                        .cloned()
                        .unwrap_or_else(|| "Project".to_owned()),
                };
                let preview = crate::snippets::snippet_preview(&snippet.body, 140);
                let s_pin = snippet.clone();
                let s_edit = snippet.clone();
                let id_del = snippet.id.clone();
                let is_pinned = snippet.pinned;
                let row = view()
                    .py_2p5()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        label(snippet.title.clone())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .truncate(),
                                    )
                                    .child(
                                        label(scope_label)
                                            .text_xs()
                                            .text_color(MUTED),
                                    ),
                            )
                            .child(muted(preview).text_xs().truncate()),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                press_target()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(px(RADIUS_SM))
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(INSET))
                                    .accessibility_label(if is_pinned {
                                        "Unpin snippet"
                                    } else {
                                        "Pin snippet"
                                    })
                                    .on_press(move || {
                                        crate::snippets::toggle_pin_snippet(ui, &s_pin);
                                    })
                                    .child(
                                        icon_tinted(
                                            Icon::Pin,
                                            if is_pinned { ACCENT } else { MUTED },
                                        )
                                        .w(px(13.))
                                        .h(px(13.)),
                                    ),
                            )
                            .child(compact_action("Edit", Variant::Quiet, move |_| {
                                editing_id.set(Some(s_edit.id.clone()));
                                editing_rev.set(s_edit.revision);
                                form_title.set(s_edit.title.clone());
                                form_body.set(s_edit.body.clone());
                                form_scope.set(s_edit.scope);
                                form_project_id.set(
                                    s_edit.project_id.clone().unwrap_or_default(),
                                );
                                form_pinned.set(s_edit.pinned);
                                form_error.set(String::new());
                                form_open.set(true);
                            }))
                            .child(compact_action("Delete", Variant::Danger, move |_| {
                                crate::snippets::delete_snippet(ui, id_del.clone());
                            })),
                    );
                group = group.row(row);
            }
            group.into_element()
            })
        })
}
