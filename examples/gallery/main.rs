//! Standalone native component gallery. Never opens a Canban home or runtime.
mod fixtures;
mod mobile;
use canban_ui::{presenter::Ui, profiles, review};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use serde_json::json;

fn gallery_startup_post_fixture(mode: &str) -> impl IntoElement {
    let make_migrating = || {
        let mut p = canban_ui::startup::BootProgress::initial("/Users/preview/.canban".into());
        p.apply_connect_progress(
            &canban_app_server::ConnectProgress {
                phase: "spawn".into(),
                tag: "DAEMON".into(),
                detail: "app.sock offline → spawning `canban serve`".into(),
            },
            80,
        );
        p.apply_connect_progress(
            &canban_app_server::ConnectProgress {
                phase: "lock".into(),
                tag: "LOCK".into(),
                detail: "service.lock acquired (pid 48291)".into(),
            },
            210,
        );
        p.apply_connect_progress(
            &canban_app_server::ConnectProgress {
                phase: "storage".into(),
                tag: "STORAGE".into(),
                detail: "Opening canban.sqlite (WAL mode)…".into(),
            },
            350,
        );
        p.apply_connect_progress(
            &canban_app_server::ConnectProgress {
                phase: "migrate".into(),
                tag: "MIGRATE".into(),
                detail: "Migrating SQLite schema (v18 → v20)…".into(),
            },
            420,
        );
        p
    };

    let static_mode = mode == "startup-migrating";
    let boot = signal(if static_mode {
        make_migrating()
    } else {
        canban_ui::startup::BootProgress::initial("/Users/preview/.canban".into())
    });
    let elapsed_ms = signal(if static_mode { 1400_u64 } else { 0_u64 });
    let tick = stored(0_u64);

    set_interval(std::time::Duration::from_millis(100), move || {
        if static_mode {
            elapsed_ms.update(|ms| *ms += 100);
            return;
        }
        let step = tick.get() + 1;
        tick.replace(step);
        let cycle = step % 52;
        let ms = cycle * 100;
        if cycle == 0 {
            elapsed_ms.set(0);
            boot.set(canban_ui::startup::BootProgress::initial(
                "/Users/preview/.canban".into(),
            ));
        } else if cycle <= 34 {
            elapsed_ms.set(ms);
        }
        match cycle {
            2 => boot.update(|b| {
                b.apply_connect_progress(
                    &canban_app_server::ConnectProgress {
                        phase: "spawn".into(),
                        tag: "DAEMON".into(),
                        detail: "app.sock offline → spawning `canban serve`".into(),
                    },
                    ms,
                );
            }),
            5 => boot.update(|b| {
                b.apply_connect_progress(
                    &canban_app_server::ConnectProgress {
                        phase: "lock".into(),
                        tag: "LOCK".into(),
                        detail: "service.lock acquired (pid 48291)".into(),
                    },
                    ms,
                );
            }),
            8 => boot.update(|b| {
                b.apply_connect_progress(
                    &canban_app_server::ConnectProgress {
                        phase: "storage".into(),
                        tag: "STORAGE".into(),
                        detail: "Opening canban.sqlite (WAL mode)…".into(),
                    },
                    ms,
                );
            }),
            11 => boot.update(|b| {
                b.apply_connect_progress(
                    &canban_app_server::ConnectProgress {
                        phase: "migrate".into(),
                        tag: "MIGRATE".into(),
                        detail: "Migrating SQLite schema (v18 → v20)…".into(),
                    },
                    ms,
                );
            }),
            18 => boot.update(|b| {
                b.apply_connect_progress(
                    &canban_app_server::ConnectProgress {
                        phase: "workflow".into(),
                        tag: "WORKFLOW".into(),
                        detail: "Validated 14 project workflows & schedules".into(),
                    },
                    ms,
                );
            }),
            22 => boot.update(|b| {
                b.apply_connect_progress(
                    &canban_app_server::ConnectProgress {
                        phase: "rpc".into(),
                        tag: "RPC".into(),
                        detail: format!(
                            "app.ping OK (API v{}, 2ms)",
                            canban_app_server::API_VERSION
                        ),
                    },
                    ms,
                );
                b.mark_app_ready(canban_app_server::API_VERSION, Some("9f3a1c02abcd"), ms);
            }),
            30 => boot.update(|b| {
                b.mark_herdr_ready(Some("0.4.2"), Some("/Users/preview/.local/bin/hc"), ms);
                b.mark_snapshot_loading(ms);
            }),
            34 => boot.update(|b| {
                b.mark_boot_complete(Some(14), Some(128), ms);
            }),
            _ => {}
        }
    });

    canban_ui::startup::checking_screen(boot, elapsed_ms)
}

fn gallery_herdr_setup_fixture(ui: Ui, mode: &str) -> impl IntoElement {
    let detected_platform = format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH);
    #[cfg(target_os = "macos")]
    let missing_hint = "Herdr Core (`hc`) was not found in ~/.local/bin, /opt/homebrew/bin, /usr/local/bin, or PATH.";
    #[cfg(not(target_os = "macos"))]
    let missing_hint =
        "Herdr Core (`hc`) was not found in ~/.local/bin, /usr/local/bin, /usr/bin, or PATH.";
    let initial = match mode {
        "herdr-installing" => canban_ui::startup::HerdrSetupView {
            home: "/preview/.canban".into(),
            installing: true,
            logs: vec![
                "Downloading installer from https://releases.herdr.dev/core/install.sh".into(),
                format!("detected {detected_platform}"),
                "downloading herdr-core 0.1.18…".into(),
            ],
            ..Default::default()
        },
        "herdr-error" => canban_ui::startup::HerdrSetupView {
            home: "/preview/.canban".into(),
            error: Some(
                "Herdr Core installer failed (exit code 22): curl: (6) Could not resolve host: releases.herdr.dev".into(),
            ),
            logs: vec![
                "Downloading installer from https://releases.herdr.dev/core/install.sh".into(),
                "curl: (6) Could not resolve host: releases.herdr.dev".into(),
            ],
            ..Default::default()
        },
        _ => canban_ui::startup::HerdrSetupView {
            home: "/preview/.canban".into(),
            error: Some(missing_hint.into()),
            ..Default::default()
        },
    };
    let fixture_owner = Owner::current();
    let state = signal(initial);
    let installed_in_fixture = signal(false);
    let entered_workspace = signal(false);
    let copy_status = signal(String::new());
    view()
        .flex_1()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(dynamic(move || {
            if entered_workspace.get() {
                return canban_ui::frame::screen(ui).into_element();
            }
            let current = state.get();
            let detected_platform = detected_platform.clone();
            canban_ui::startup::herdr_setup_screen(
                current,
                copy_status,
                move || {
                    copy_status.set(String::new());
                    state.update(|s| {
                        s.installing = true;
                        s.error = None;
                        s.logs = vec![
                            "Starting Herdr Core installer…".into(),
                            format!("detected {detected_platform}"),
                            "installed ~/.local/bin/hc (0.1.18)".into(),
                        ];
                    });
                    installed_in_fixture.set(true);
                    fixture_owner.run(move || {
                        set_timeout(std::time::Duration::from_millis(350), move || {
                            entered_workspace.set(true);
                        });
                    });
                },
                move || {
                    copy_status.set(String::new());
                    if installed_in_fixture.get_untracked() {
                        entered_workspace.set(true);
                    } else {
                        state.update(|s| {
                            s.error = Some(
                                "Herdr Core (`hc`) is still missing in this fixture. Click Install Herdr Core to simulate installation and enter the workspace.".into(),
                            );
                        });
                    }
                },
                move || {
                    copy_status.set("Copied".into());
                },
            )
            .into_element()
        }))
}

fn controls() -> impl IntoElement {
    let ui = Ui::new();
    ui.apply_config(&fixtures::agent_config());
    let input = signal("Card 现在编辑用中文时 mixed English @developer 与 `code` 对齐测试".into());
    let profile_fixture = signal(canban_types::Config::default().profiles);
    let count = signal(0_u32);
    let directory = signal("~/Workspace/".to_owned());
    let directory_listing = signal(PathListing {
        base_dir: "/Users/demo/Workspace".into(),
        home: "/Users/demo".into(),
        exists: true,
        entries: vec![
            PathEntry::new("Machines", "/Users/demo/Workspace/Machines"),
            PathEntry::new("canban", "/Users/demo/Workspace/canban"),
            PathEntry::new("canban-site", "/Users/demo/Workspace/canban-site"),
            PathEntry::new("herdr", "/Users/demo/Workspace/herdr"),
            PathEntry::new("sheprd", "/Users/demo/Workspace/sheprd"),
        ],
        loading: false,
        error: String::new(),
    });
    let markdown = canban_ui_kit::markdown::MarkdownInput::new();
    let pull_refreshing = signal(false);
    let pull_count = signal(0_u32);
    let pull_scroll = element_ref();
    let trigger_demo_pull = move || {
        if pull_refreshing.get_untracked() {
            return;
        }
        pull_refreshing.set(true);
        set_timeout(std::time::Duration::from_millis(500), move || {
            pull_count.update(|n| *n += 1);
            pull_refreshing.set(false);
        });
    };
    let title_line = canban_ui_kit::markdown::MarkdownInput::new();
    let title_text = signal(String::from("@developer Fix #ui-kit title completion"));
    let group_open = signal(true);
    let nav_selected = signal(0_usize);
    let gutter_scroll = element_ref();
    let split_width = signal(240.0_f32);
    let chosen_ref = signal("feat/git-client".to_string());
    let env_secret_val = signal("sk-gallery-demo-secret".to_owned());
    let env_secret_revealed = signal(false);
    let env_fixture_meta = signal(fixtures::env_meta_map());
    let env_host = signal("local".to_owned());
    let env_scope = computed(|| "gallery-env".to_owned());
    let env_meta_memo = computed(move || env_fixture_meta.get());
    let env_on_save: canban_ui::components::env_table::SaveCallback =
        std::rc::Rc::new(move |entries, done| {
            let mut next = std::collections::BTreeMap::new();
            for (k, entry) in entries {
                match entry {
                    canban_types::EnvWriteEntry::Plain { value } => {
                        next.insert(k, canban_types::EnvEntryMeta::Plain { value });
                    }
                    canban_types::EnvWriteEntry::Unset => {
                        next.insert(k, canban_types::EnvEntryMeta::Unset);
                    }
                    canban_types::EnvWriteEntry::Secret { value, .. } => {
                        next.insert(
                            k,
                            canban_types::EnvEntryMeta::Secret {
                                configured: true,
                                hint: value
                                    .as_deref()
                                    .map(canban_types::secret_hint)
                                    .unwrap_or_else(|| "••••9a2f".into()),
                            },
                        );
                    }
                }
            }
            env_fixture_meta.set(next);
            done(Ok(()));
        });
    view().flex_1().min_h(px(0.0)).p_5().gap_4().bg(BACKGROUND)
    .child(heading("Component Gallery"))
    .child(muted("Production components · local fixtures · no AppServer or Agent required"))
    .child(
        scroll().flex_1().child(
            view()
                .gap_4()
                .child(
                    panel()
                        .child(label("Selectable Markdown · Card #109"))
                        .child(muted("Drag within a paragraph, list item or code block and copy with Command+C. Text stays read-only."))
                        .child(canban_ui_kit::markdown::reader(|| {
                            "Selection fixture: English and 中文 text.\n\nSecond paragraph with **bold** and `inline code`.\n\n- List item can be copied.\n\n```text\ncopy this code\n```".into()
                        })),
                )
                .child(
                    section_group("Borderless Section Group")
                        .description("Reusable header + 1px bottom divider without an enclosing card border, shared across Overview, GitHub, and Settings.")
                        .count(2)
                        .tone(Tone::Info)
                        .child(entry_card(Icon::Plus, "Create a Project", "One accessible clickable surface.", move |_| {
                            count.set(count.get_untracked() + 1);
                        }))
                        .child(path_combobox(
                            directory,
                            move || directory_listing.get(),
                            move |base_dir| {
                                let home = "/Users/demo".to_owned();
                                let resolved = if base_dir.is_empty() {
                                    home.clone()
                                } else {
                                    expand_tilde(&base_dir, &home)
                                };
                                let clean = if resolved.len() > 1 {
                                    resolved.trim_end_matches('/').to_owned()
                                } else {
                                    resolved
                                };
                                let names: &[&str] = match clean.as_str() {
                                    "/" => &["Applications", "Users", "opt", "tmp"],
                                    "/Users" => &["Shared", "demo"],
                                    "/Users/demo" => &[".canban", "Desktop", "Documents", "Workspace"],
                                    "/Users/demo/Workspace" => &[
                                        ".git",
                                        "Machines",
                                        "canban",
                                        "canban-site",
                                        "herdr",
                                        "sheprd",
                                    ],
                                    _ => &[],
                                };
                                let exists = !names.is_empty()
                                    || clean.starts_with("/Users/demo/Workspace/canban");
                                directory_listing.set(PathListing {
                                    base_dir: clean.clone(),
                                    home,
                                    exists,
                                    entries: names
                                        .iter()
                                        .map(|n| {
                                            let p = if clean == "/" {
                                                format!("/{n}")
                                            } else {
                                                format!("{clean}/{n}")
                                            };
                                            PathEntry::new(*n, p)
                                        })
                                        .collect(),
                                    loading: false,
                                    error: String::new(),
                                });
                            },
                            |_| {},
                        )),
                )
                .child(dynamic(move || {
                    let is_open = group_open.get();
                    collapsible_section_group(
                        "Collapsible Section Group",
                        Some(1),
                        is_open,
                        move |_| group_open.update(|v| *v = !*v),
                        muted("Collapsed/expanded disclosure shares the same borderless divider header."),
                    )
                    .into_element()
                }))
                .child(
                    panel()
                        .child(label("Shared Lucide icons · muted / selected / attention"))
                        .child(view().flex_row().flex_wrap().gap_2().children(
                            [Icon::Search, Icon::Terminal, Icon::Compare, Icon::Board, Icon::Insights, Icon::Overview,
                             Icon::Archive, Icon::Settings, Icon::Projects, Icon::Agent, Icon::GitHub,
                             Icon::ChevronDown, Icon::Plus, Icon::Check]
                            .into_iter().enumerate().map(|(i, kind)|
                                icon_action(kind, format!("{kind:?}"), move || i == 1,
                                    move || if i == 2 { 3 } else { 0 }, |_| {}).into_element()
                            ).collect::<Vec<_>>())),
                )
                .child(
                    panel()
                        .child(label("Colored Agent comment avatars · brand & multi-color provider marks"))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .gap_2()
                                .children(
                                    [
                                        ("@codex", Icon::Codex),
                                        ("@claude", Icon::Claude),
                                        ("@agy", Icon::Agy),
                                        ("@gemini", Icon::Gemini),
                                        ("@copilot", Icon::Copilot),
                                        ("@devin", Icon::Devin),
                                        ("@cursor", Icon::Cursor),
                                        ("@opencode", Icon::OpenCode),
                                        ("@amp", Icon::Amp),
                                        ("@kimi", Icon::Kimi),
                                        ("@kiro", Icon::Kiro),
                                        ("@qwen", Icon::Qwen),
                                        ("@qoder", Icon::Qoder),
                                        ("@muse", Icon::Muse),
                                        ("@cline", Icon::Cline),
                                        ("@grok", Icon::Grok),
                                        ("@hermes", Icon::Hermes),
                                        ("@kilo", Icon::Kilo),
                                        ("@pi", Icon::Pi),
                                        ("@omp", Icon::Omp),
                                        ("@droid", Icon::Droid),
                                        ("@letta", Icon::Letta),
                                        ("@mastra", Icon::Mastra),
                                        ("@maki", Icon::Maki),
                                        ("@agent", Icon::Agent),
                                    ]
                                    .into_iter()
                                    .map(|(handle, mark)| {
                                        view()
                                            .w(px(28.))
                                            .h(px(28.))
                                            .rounded(px(14.))
                                            .bg(INSET)
                                            .border_1()
                                            .border_color(BORDER)
                                            .items_center()
                                            .justify_center()
                                            .tooltip(hint_tooltip(handle))
                                            .child(icon_colored(mark, 16.))
                                            .into_element()
                                    })
                                    .collect::<Vec<_>>(),
                                ),
                        ),
                )
                .child(
                    panel()
                        .child(heading("Typography and surfaces"))
                        .child(label("Body · a reusable semantic text style"))
                        .child(muted(
                            "Secondary text · long text and narrow windows should remain readable",
                        ))
                        .child(badge("Needs attention"))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .gap_2()
                                .child(live_status("Merging", Tone::Info))
                                .child(status("Merged", Tone::Success))
                                .child(status("Needs review", Tone::Attention))
                                .child(status("Merge held", Tone::Neutral)),
                        )
                        .child(
                            view()
                                .gap_1p5()
                                .child(muted("PR & CI status pills (Running / Passed / Failed)"))
                                .child({
                                    let mk = |num: u64, state: &str, passed: u32, failed: u32, running: u32| {
                                        canban_ui::components::pr_status::CardPrView {
                                            card_id: format!("gallery-{num}"),
                                            repository: "jjyr/canban".into(),
                                            number: num,
                                            pr_url: format!("https://github.com/jjyr/canban/pull/{num}"),
                                            head_sha: "abcdef12".into(),
                                            merged: false,
                                            pr_state: "open".into(),
                                            ci_state: state.into(),
                                            checks: Some(canban_types::GitHubPrChecks {
                                                state: state.into(),
                                                head_sha: "abcdef12".into(),
                                                url: Some(format!("https://github.com/jjyr/canban/pull/{num}/checks")),
                                                total: 4,
                                                passed,
                                                failed,
                                                running,
                                                failed_checks: if failed > 0 {
                                                    vec![canban_types::GitHubPrCheck {
                                                        name: "clippy".into(),
                                                        status: "completed".into(),
                                                        conclusion: Some("failure".into()),
                                                        url: Some("https://github.com/jjyr/canban/actions/runs/1/job/2".into()),
                                                    }]
                                                } else {
                                                    vec![]
                                                },
                                            }),
                                            show_pr_chip: true,
                                        }
                                    };
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .gap_2()
                                        .children(canban_ui::components::pr_status::pill(ui, &mk(148, "running", 2, 0, 2), true))
                                        .children(canban_ui::components::pr_status::pill(ui, &mk(146, "success", 4, 0, 0), true))
                                        .children(canban_ui::components::pr_status::pill(ui, &mk(147, "failure", 3, 1, 0), false))
                                }),
                        )
                        .child(loading_indicator(
                            "Scanning installed monospaced font families…",
                        ))
                        .child(loading_panel(
                            "Loading Settings…",
                            "Preparing preferences, connected hosts, and agent configuration.",
                        ))
                        .child(
                            view()
                                .gap_1p5()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(muted(move || {
                                            format!(
                                                "Pull-to-refresh (trackpad / wheel) · refreshed {}×",
                                                pull_count.get()
                                            )
                                        }))
                                        .child(compact_action(
                                            "Simulate Refresh",
                                            Variant::Secondary,
                                            move |_| trigger_demo_pull(),
                                        )),
                                )
                                .child(
                                    view()
                                        .h(px(136.))
                                        .rounded(px(RADIUS))
                                        .border_1()
                                        .border_color(BORDER)
                                        .bg(INSET)
                                        .overflow_hidden()
                                        .child(pull_refresh_scroll(
                                            scroll().child(
                                                view().p_2().gap_1().children((1..=8).map(|i| {
                                                    view()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded(px(5.))
                                                        .bg(SURFACE)
                                                        .child(label(move || {
                                                            format!(
                                                                "Commit item #{i} · rev {}",
                                                                pull_count.get()
                                                            )
                                                        }))
                                                })),
                                            ),
                                            pull_scroll,
                                            move || pull_refreshing.get(),
                                            trigger_demo_pull,
                                        )),
                                ),
                        )
                        .child(
                            action("Disabled action", Variant::Secondary, |_| {}).disabled(true),
                        ),
                )
                .child(
                    panel()
                        .child(label("Buttons & shared tooltips · hover / press / keyboard focus"))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_3()
                                .child(action("Primary", Variant::Primary, move |_| {
                                    count.set(count.get_untracked() + 1)
                                }))
                                .child(action("Secondary", Variant::Secondary, move |_| {
                                    count.set(count.get_untracked() + 1)
                                }))
                                .child(action("Danger", Variant::Danger, move |_| {
                                    count.set(count.get_untracked() + 1)
                                }))
                                .child(
                                    view()
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(5.))
                                        .bg(INSET)
                                        .hover(|s| s.bg(CARD_HOVER))
                                        .tooltip(hint_tooltip(
                                            "Styled tooltip surface · readable over dense Card text",
                                        ))
                                        .child(muted("Hover for shared tooltip")),
                                ),
                        )
                        .child(muted(move || format!("Press count: {}", count.get()))),
                )
                .child(
                    panel()
                        .child(label("Custom scrollbars · built-in overlay & outer-gutter rail"))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .gap_5()
                                .child(
                                    view()
                                        .w(px(260.))
                                        .gap_1p5()
                                        .child(muted("Built-in scroll() indicator"))
                                        .child(
                                            scroll()
                                                .h(px(136.))
                                                .rounded(px(RADIUS))
                                                .border_1()
                                                .border_color(BORDER)
                                                .bg(INSET)
                                                .p_2p5()
                                                .child(view().gap_1p5().children((1..=10).map(
                                                    |i| {
                                                        muted(format!(
                                                            "Row #{i} · theme-reactive subtle pill"
                                                        ))
                                                    },
                                                ))),
                                        ),
                                )
                                .child(
                                    view()
                                        .w(px(260.))
                                        .gap_1p5()
                                        .child(muted("Board outer-gutter vertical_scrollbar"))
                                        .child(
                                            view()
                                                .relative()
                                                .h(px(136.))
                                                .child(
                                                    scroll()
                                                        .element_ref(&gutter_scroll)
                                                        .scrollbar(false)
                                                        .flex_1()
                                                        .child(view().gap_2().children(
                                                            (1..=8).map(|i| {
                                                                panel()
                                                                    .py_2()
                                                                    .px_3()
                                                                    .border_1()
                                                                    .border_color(BORDER)
                                                                    .child(label(format!(
                                                                        "Card #{i} · crisp border"
                                                                    )))
                                                            }),
                                                        )),
                                                )
                                                .child(
                                                    vertical_scrollbar(gutter_scroll)
                                                        .absolute()
                                                        .top_0()
                                                        .bottom_0()
                                                        .right(px(-8.)),
                                                ),
                                        ),
                                ),
                        ),
                )
                .child(
                    panel()
                        .child(label("Markdown editor / shared reading styles"))
                        .child(title_line.render_line(
                            title_line.line_source(
                                title_text,
                                "Gallery single-line title",
                                "Card title · @Agent, #Card or #tag",
                                || false,
                            ),
                            || false,
                        ))
                        .child(markdown.render(input, markdown.source(input, "Gallery Markdown", "Write Markdown…"), false, signal(220.)))
                        .child(canban_ui_kit::markdown::reader(move || input.get())),
                )
                .child({
                    let tl_expanded = signal(false);
                    panel()
                        .child(label("Connected Card Timeline · vertical spine & milestone folding"))
                        .child(dynamic(move || {
                            use canban_ui::components::timeline_item::{
                                MilestoneFold, Spine, render_connected,
                            };
                            let [e1, e2, e3, e4, e5] = fixtures::timeline_connected();
                            let open = tl_expanded.get();
                            let fold = MilestoneFold {
                                hidden_count: 1,
                                expanded: open,
                                hidden_alert: false,
                                toggle: std::rc::Rc::new(move || tl_expanded.update(|v| *v = !*v)),
                            };
                            let mut stack = view().gap_0().child(render_connected(
                                ui,
                                e1,
                                true,
                                Spine {
                                    first: true,
                                    last: false,
                                },
                                None,
                                None,
                            ));
                            if open {
                                stack = stack.child(render_connected(
                                    ui,
                                    e2,
                                    false,
                                    Spine {
                                        first: false,
                                        last: false,
                                    },
                                    None,
                                    None,
                                ));
                            }
                            stack
                                .child(render_connected(
                                    ui,
                                    e3,
                                    false,
                                    Spine {
                                        first: false,
                                        last: false,
                                    },
                                    Some(fold),
                                    None,
                                ))
                                .child(render_connected(
                                    ui,
                                    e4,
                                    true,
                                    Spine {
                                        first: false,
                                        last: false,
                                    },
                                    None,
                                    None,
                                ))
                                .child(render_connected(
                                    ui,
                                    e5,
                                    true,
                                    Spine {
                                        first: false,
                                        last: true,
                                    },
                                    None,
                                    None,
                                ))
                                .into_element()
                        }))
                })
                .child(canban_ui::components::scheduling::settings(ui))
                .child(canban_ui::agents_setup::canban_skill_onboarding_section(ui))
                .child(profiles::registry(profile_fixture))
                .child(canban_ui::components::workflow::run_view(fixtures::workflow()))
                .child(review::diff_panel(fixtures::review()))
                .child(canban_ui::utilities::terminal_settings(ui))
                .child(
                    panel()
                        .gap_3()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(label("Environment Variables & Secrets"))
                                .child(badge("Synced to 2/2 hosts")),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(view().w(px(280.)).child(
                                    secret_field(env_secret_val, env_secret_revealed, "Secret value")
                                        .font_family(MONO_FONT)
                                        .label("Gallery secret field"),
                                ))
                                .child(compact_action_with_icon(
                                    Icon::Eye,
                                    move || {
                                        if env_secret_revealed.get() {
                                            "Hide secret"
                                        } else {
                                            "Show secret"
                                        }
                                    },
                                    Variant::Secondary,
                                    move |_| env_secret_revealed.update(|v| *v = !*v),
                                )),
                        )
                        .child(canban_ui::components::env_table::env_table(
                            ui,
                            canban_ui::components::env_table::EnvTableConfig {
                                host_id: env_host,
                                project_id: None,
                                scope_key: env_scope,
                                source_meta: env_meta_memo,
                                save_label: "Save Env",
                                on_save: env_on_save,
                                dirty_out: None,
                            },
                        ))
                        .child(label("Global env cross-host sync bar states (Settings -> Environment & Secrets)"))
                        .child(canban_ui::settings::global_env_sync_bar(
                            canban_types::GlobalEnvSyncStatus::default(),
                            true,
                            None,
                            || {},
                        ))
                        .child(canban_ui::settings::global_env_sync_bar(
                            canban_types::GlobalEnvSyncStatus {
                                total_remote_hosts: 2,
                                synced_hosts: vec!["Studio Mac".into()],
                                unsynced_hosts: vec!["Home Linux".into()],
                                ..Default::default()
                            },
                            false,
                            None,
                            || {},
                        ))
                        .child(canban_ui::settings::global_env_sync_bar(
                            canban_types::GlobalEnvSyncStatus {
                                total_remote_hosts: 2,
                                synced_hosts: vec!["Studio Mac".into()],
                                syncing_hosts: vec!["Home Linux".into()],
                                ..Default::default()
                            },
                            false,
                            None,
                            || {},
                        ))
                        .child(canban_ui::settings::global_env_sync_bar(
                            canban_types::GlobalEnvSyncStatus {
                                total_remote_hosts: 2,
                                synced_hosts: vec!["Studio Mac".into()],
                                queued_hosts: vec!["Offline Linux".into()],
                                ..Default::default()
                            },
                            false,
                            None,
                            || {},
                        ))
                        .child(canban_ui::settings::global_env_sync_bar(
                            canban_types::GlobalEnvSyncStatus {
                                total_remote_hosts: 2,
                                synced_hosts: vec!["Studio Mac".into()],
                                failed_hosts: vec![canban_types::GlobalEnvSyncHostFailure {
                                    host_id: "home-linux".into(),
                                    host_name: "Home Linux".into(),
                                    message: "device token rejected (401)".into(),
                                }],
                                ..Default::default()
                            },
                            false,
                            None,
                            || {},
                        ))
                        .child(canban_ui::settings::global_env_sync_bar(
                            canban_types::GlobalEnvSyncStatus {
                                total_remote_hosts: 2,
                                synced_hosts: vec!["Home Linux".into(), "Studio Mac".into()],
                                ..Default::default()
                            },
                            false,
                            None,
                            || {},
                        )),
                )
                .child(
                    panel()
                        .child(label("Searchable + typeable popover picker (canban-ui-kit)"))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(
                                    search_popover(
                                        press_target()
                                            .h(px(28.))
                                            .px_2p5()
                                            .rounded(px(RADIUS))
                                            .border_1()
                                            .border_color(BORDER)
                                            .bg(INSET)
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(icon(Icon::Branch).w(px(12.)).h(px(12.)))
                                            .child(
                                                label(move || chosen_ref.get())
                                                    .font_family(MONO_FONT)
                                                    .text_size(px(11.5)),
                                            )
                                            .child(icon(Icon::ChevronDown).w(px(11.)).h(px(11.))),
                                        move || {
                                            let cur = chosen_ref.get();
                                            vec![
                                                PickerOption::new("main", "main")
                                                    .group("Branches")
                                                    .detail("default")
                                                    .icon(Icon::Branch)
                                                    .mono(true)
                                                    .selected(cur == "main"),
                                                PickerOption::new("feat/git-client", "feat/git-client")
                                                    .group("Branches")
                                                    .detail("↑2")
                                                    .icon(Icon::Branch)
                                                    .mono(true)
                                                    .selected(cur == "feat/git-client"),
                                                PickerOption::new("origin/release", "origin/release")
                                                    .group("Remote Branches")
                                                    .icon(Icon::Branch)
                                                    .mono(true)
                                                    .selected(cur == "origin/release"),
                                            ]
                                        },
                                        move |val| chosen_ref.set(val),
                                    )
                                    .placeholder("Search or type custom ref…")
                                    .custom_option(|q| {
                                        Some(
                                            PickerOption::new(q.to_owned(), format!("Use ref \"{q}\""))
                                                .detail("custom")
                                                .icon(Icon::Branch)
                                                .mono(true),
                                        )
                                    }),
                                )
                                .child(muted(move || format!("Selected: {}", chosen_ref.get()))),
                        ),
                )
                .child(
                    panel()
                        .child(label("Settings jump column controls"))
                        .child(
                            view()
                                .w(px(208.))
                                .p_2()
                                .rounded(px(RADIUS))
                                .border_1()
                                .border_color(BORDER)
                                .bg(SURFACE)
                                .gap_0p5()
                                .child(settings_nav_heading("GENERAL"))
                                .child(settings_nav_item(
                                    "Appearance",
                                    move || nav_selected.get() == 0,
                                    move |_| nav_selected.set(0),
                                ))
                                .child(settings_nav_item(
                                    "Terminal",
                                    move || nav_selected.get() == 1,
                                    move |_| nav_selected.set(1),
                                ))
                                .child(view().my_1p5().mx_2().h(px(1.)).bg(BORDER))
                                .child(settings_nav_item(
                                    "About & Licenses",
                                    move || nav_selected.get() == 2,
                                    move |_| nav_selected.set(2),
                                )),
                        ),
                )
                .child(
                    panel()
                        .child(label("Resizable horizontal split · 1pt BORDER hairline + 3pt ACCENT hover/drag"))
                        .child(
                            view()
                                .h(px(120.))
                                .rounded(px(RADIUS))
                                .border_1()
                                .border_color(BORDER)
                                .overflow_hidden()
                                .child(split(
                                    view()
                                        .flex_1()
                                        .p_3()
                                        .bg(SURFACE)
                                        .child(label("Left pane"))
                                        .child(muted("Drag the boundary to resize"))
                                        .into_element(),
                                    view()
                                        .flex_1()
                                        .p_3()
                                        .bg(BACKGROUND)
                                        .child(label("Right pane"))
                                        .child(muted("Full-height 1pt BORDER divider"))
                                        .into_element(),
                                    split_width,
                                    160.0,
                                    160.0,
                                )),
                        ),
                )
                .child(canban_ui::settings::acknowledgements_section(ui))
                .child(
                    panel().child(label("Native libghostty terminal")).child(
                        canban_terminal::TerminalView::preview(
                            fixtures::TERMINAL,
                            canban_ui::utilities::terminal_theme,
                            move || canban_ui::utilities::terminal_font(ui),
                            canban_terminal::FocusRequest::default,
                        )
                        .height(px(320.0)),
                    ),
                ),
        ),
    )
}

fn assignee_picker_scene() -> impl IntoElement {
    let cfg = fixtures::agent_config();
    let snap = fixtures::assignee_picker_workspace();

    let draft_ui = Ui::new();
    draft_ui.apply_config(&cfg);
    draft_ui.snapshot.set(snap.clone());
    draft_ui.project.set("gallery-project".into());
    let draft_unassigned = signal(Option::<String>::None);
    let draft_assigned = signal(Some("codex".to_owned()));

    let make_card_ui = |card_id: &str| {
        let cu = Ui::new();
        cu.apply_config(&cfg);
        cu.snapshot.set(snap.clone());
        cu.project.set("gallery-project".into());
        cu.card.set(card_id.into());
        cu.page.set("card".into());
        cu
    };
    let card_assigned_ui = make_card_ui("picker-agy-3");
    let card_unassigned_ui = make_card_ui("picker-unassigned");
    let card_archived_ui = make_card_ui("picker-archived");

    let mut small_cfg = cfg.clone();
    small_cfg
        .profiles
        .retain(|p| matches!(p.id.as_str(), "codex" | "agy" | "developer" | "reviewer"));
    let small_ui = Ui::new();
    small_ui.apply_config(&small_cfg);
    small_ui.snapshot.set(snap);
    small_ui.project.set("gallery-project".into());
    let small_draft = signal(Option::<String>::None);

    let pid_memo = computed(|| "gallery-project".to_owned());

    scroll().flex_1().min_h(px(0.)).child(
        view()
            .flex_1()
            .p_6()
            .gap_4()
            .max_w(px(900.))
            .child(heading("Assignee Combobox & Compact Recommendations"))
            .child(muted(
                "Searchable SearchPopover triggers for New Card & Card Detail with Top-2 recent recommendations and header Open action.",
            ))
            .child(
                panel()
                    .gap_3()
                    .child(label("1. New Card · Unassigned (6 enabled profiles → Frequent + All Agents, Top 2 pills)"))
                    .child(
                        canban_ui::components::assignee_picker::draft_assignee_picker(
                            draft_ui,
                            pid_memo,
                            computed(move || draft_unassigned.get()),
                            move |next| draft_unassigned.set(next),
                        ),
                    )
                    .child(muted(move || {
                        format!(
                            "Selected draft assignee: {}",
                            draft_unassigned.get().unwrap_or_else(|| "Unassigned".into())
                        )
                    }))
                    .child(view().h(px(1.)).bg(BORDER))
                    .child(label("2. New Card · Assigned to @codex (shows clear × button and deduplicated Top 2 pills)"))
                    .child(
                        canban_ui::components::assignee_picker::draft_assignee_picker(
                            draft_ui,
                            pid_memo,
                            computed(move || draft_assigned.get()),
                            move |next| draft_assigned.set(next),
                        ),
                    )
                    .child(muted(move || {
                        format!(
                            "Selected draft assignee: {}",
                            draft_assigned.get().unwrap_or_else(|| "Unassigned".into())
                        )
                    })),
            )
            .child(
                panel()
                    .gap_3()
                    .child(label("3. Card Detail Header · Assigned (@agy with [ Open ↗ ] header button), Unassigned, and Archived"))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_3()
                            .child(muted("Assigned Card:"))
                            .child(
                                canban_ui::components::assignee_picker::card_header_assignee_picker(
                                    card_assigned_ui,
                                ),
                            )
                            .child(muted(move || {
                                let aid = card_assigned_ui
                                    .current_card()
                                    .and_then(|c| c.assignee)
                                    .unwrap_or_else(|| "Unassigned".into());
                                if card_assigned_ui.card_terminal_open.get() {
                                    format!("@{aid} · session opened")
                                } else {
                                    format!("@{aid}")
                                }
                            }))
                            .child(muted("· Unassigned Card:"))
                            .child(
                                canban_ui::components::assignee_picker::card_header_assignee_picker(
                                    card_unassigned_ui,
                                ),
                            )
                            .child(muted("· Archived Card (disabled):"))
                            .child(
                                canban_ui::components::assignee_picker::card_header_assignee_picker(
                                    card_archived_ui,
                                ),
                            ),
                    ),
            )
            .child(
                panel()
                    .gap_3()
                    .child(label("4. Small Profile Set (4 enabled profiles → flat list without group headers)"))
                    .child(
                        canban_ui::components::assignee_picker::draft_assignee_picker(
                            small_ui,
                            pid_memo,
                            computed(move || small_draft.get()),
                            move |next| small_draft.set(next),
                        ),
                    )
                    .child(muted(move || {
                        format!(
                            "Selected small-set assignee: {}",
                            small_draft.get().unwrap_or_else(|| "Unassigned".into())
                        )
                    })),
            ),
    )
}

fn board_transitions_bar(
    ui: Ui,
    reduced_motion: Signal<bool>,
    reject_drop: Signal<bool>,
) -> impl IntoElement {
    let next_id = signal(100_u64);
    let stages = ["backlog", "develop", "review"];
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .bg(SURFACE)
        .border_b_1()
        .border_color(BORDER)
        .child(label("Board Transitions"))
        .child(action("Move next stage", Variant::Primary, move |_| {
            ui.snapshot.update(|s| {
                if let Some(c) = s.cards.iter_mut().find(|c| c.active()) {
                    let pos = stages.iter().position(|st| *st == c.stage).unwrap_or(0);
                    c.stage = stages[(pos + 1) % stages.len()].into();
                    c.revision += 1;
                }
            });
        }))
        .child(action("Batch move (2)", Variant::Secondary, move |_| {
            ui.snapshot.update(|s| {
                for c in s.cards.iter_mut().filter(|c| c.active()).take(2) {
                    let pos = stages.iter().position(|st| *st == c.stage).unwrap_or(0);
                    c.stage = stages[(pos + 1) % stages.len()].into();
                    c.revision += 1;
                }
            });
        }))
        .child(action("Rapid redirect", Variant::Secondary, move |_| {
            let target_id = ui
                .snapshot
                .with_untracked(|s| s.cards.iter().find(|c| c.active()).map(|c| c.id.clone()));
            let Some(cid) = target_id else {
                return;
            };
            let first = cid.clone();
            ui.snapshot.update(|s| {
                if let Some(c) = s.cards.iter_mut().find(|c| c.id == first) {
                    c.stage = "develop".into();
                    c.revision += 1;
                }
            });
            set_timeout(std::time::Duration::from_millis(80), move || {
                ui.snapshot.update(|s| {
                    if let Some(c) = s.cards.iter_mut().find(|c| c.id == cid) {
                        c.stage = "review".into();
                        c.revision += 1;
                    }
                });
            });
        }))
        .child(action("New card (duang)", Variant::Secondary, move |_| {
            let n = next_id.get_untracked();
            next_id.set(n + 1);
            ui.snapshot.update(|s| {
                let mut template = fixtures::workspace().cards.remove(2);
                template.id = format!("gallery-new-{n}");
                template.number = n;
                template.title = format!("Freshly popped Card #{n}");
                template.stage = "backlog".into();
                template.board_order = Some(-(n as i64) * 1024);
                template.archived_at = None;
                template.removed_at = None;
                template.revision = 1;
                template.created_at = canban_types::now();
                s.cards.push(template);
            });
        }))
        .child(action("Archive card (fade)", Variant::Quiet, move |_| {
            ui.snapshot.update(|s| {
                if let Some(c) = s.cards.iter_mut().find(|c| c.active()) {
                    c.archived_at = Some(canban_types::now());
                    c.revision += 1;
                }
            });
        }))
        .child(action(
            move || {
                if reject_drop.get() {
                    SharedString::from("Drop rollback: On")
                } else {
                    SharedString::from("Drop rollback: Off")
                }
            },
            Variant::Quiet,
            move |_| reject_drop.set(!reject_drop.get_untracked()),
        ))
        .child(action("Reset", Variant::Quiet, move |_| {
            ui.snapshot.set(fixtures::board_cards());
            ui.card.set(String::new());
            ui.page.set("board".into());
        }))
        .child(action(
            move || {
                if reduced_motion.get() {
                    SharedString::from("Reduced motion: On")
                } else {
                    SharedString::from("Reduced motion: Off")
                }
            },
            Variant::Quiet,
            move |_| reduced_motion.set(!reduced_motion.get_untracked()),
        ))
}

#[component]
pub fn Gallery() -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let scene = signal("workspace".to_string());
    let mobile_state = canban_ui::mobile::MobileState::new();
    let mobile_viewport = signal((390.0_f32, 844.0_f32));
    let constrained = signal(false);
    let ui = Ui::new();
    canban_ui::links::install(ui);
    let reduced_motion = signal(false);
    let reject_drop = signal(false);
    provide_context(canban_ui_kit::motion::ReducedMotion(reduced_motion));
    ui.board_move.replace(Some(std::rc::Rc::new(move |drop| {
        let previous = ui.snapshot.get_untracked();
        ui.snapshot.update(|s| {
            let Some(index) = s.cards.iter().position(|c| c.id == drop.card_id) else {
                return;
            };
            let mut peers = s
                .cards
                .iter()
                .filter(|c| {
                    c.project_id == s.cards[index].project_id
                        && c.stage == drop.stage
                        && c.id != drop.card_id
                        && c.active()
                })
                .cloned()
                .collect::<Vec<_>>();
            peers.sort_by(canban_types::Card::board_cmp);
            let position = drop
                .before_card_id
                .as_ref()
                .and_then(|id| peers.iter().position(|c| &c.id == id))
                .unwrap_or(peers.len());
            let mut ids = peers.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
            ids.insert(position, drop.card_id.clone());
            s.cards[index].stage = drop.stage;
            s.cards[index].revision += 1;
            for (i, id) in ids.iter().enumerate() {
                if let Some(c) = s.cards.iter_mut().find(|c| &c.id == id) {
                    c.board_order = Some(i as i64 * 1024);
                }
            }
        });
        if reject_drop.get_untracked() {
            set_timeout(std::time::Duration::from_millis(240), move || {
                ui.operation_error
                    .set("Simulated RPC rejection: rolling Card back to previous slot".into());
                ui.snapshot.set(previous);
            });
        }
    })));
    canban_ui::commands::bindings(ui);
    canban_ui::utilities::init(ui);
    canban_ui::terminals::bindings(ui);
    set_interval(std::time::Duration::from_secs(5), move || {
        ui.runtime_clock.set(canban_types::now());
        ui.snapshot.update(|s| {
            for a in s.terminals.iter_mut().filter_map(|t| t.agent.as_mut()) {
                if a.connection_state == "connected" && !a.finished() {
                    a.lifecycle.observed_at = Some(canban_types::now());
                }
            }
        });
    });
    ui.snapshot.set(fixtures::workspace());
    ui.project.set("gallery-project".into());
    ui.card.set("card-1".into());
    ui.page.set("card".into());
    ui.apply_config(&fixtures::agent_config());
    ui.agent_catalog.set(fixtures::agent_catalog());
    ui.review_state.refs_data.set(fixtures::git_refs());
    ui.review_state.compare_data.set(fixtures::git_compare());
    ui.review_state.base_ref.set("main".into());
    ui.review_state
        .compare_ref
        .set("feat/diff-workbench".into());
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("board-drafts" | "board-drafts-empty")
    ) {
        ui.card.set(String::new());
        ui.page.set("board".into());
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("board-drafts") {
            let mut snapshot = fixtures::workspace();
            let mut project = snapshot.projects[0].clone();
            project.id = "draft-other-project".into();
            project.name = "Other Project".into();
            snapshot.projects.push(project);
            for number in 4..=30 {
                let mut card = snapshot.cards[0].clone();
                card.id = format!("draft-navigation-card-{number}");
                card.number = number;
                card.title = format!("Draft navigation scroll fixture {number}");
                card.stage = "backlog".into();
                snapshot.cards.push(card);
            }
            ui.snapshot.set(snapshot);
            for (key, project, title) in [
                (
                    "new-card:gallery-draft",
                    "gallery-project",
                    "Unfinished local Card",
                ),
                (
                    "new-card:other-draft",
                    "draft-other-project",
                    "Cross-Project draft",
                ),
            ] {
                canban_ui::drafts::put(
                    ui,
                    key.into(),
                    canban_ui::drafts::Draft {
                        project_id: project.into(),
                        title: title.into(),
                        body: "Retain content when navigating between Board, Drafts and Settings."
                            .into(),
                        ..Default::default()
                    },
                );
            }
            ui.update.set(json!({"state":{"phase":"available","available":{"manifest":{"version":"20261111-99"}}}}));
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if let Ok(scene @ ("startup-checking" | "startup-migrating")) =
        std::env::var("CANBAN_GALLERY_SCENE").as_deref()
    {
        canban_ui::frame::configure_window_chrome();
        return gallery_startup_post_fixture(scene).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("startup-error") {
        canban_ui::frame::configure_window_chrome();
        return canban_ui::startup::error_screen("/preview/development-home".into(), "AppServer API 4 is incompatible with this UI (API 8). Start the matching instance or update the service on its owning host.".into()).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("backend-older") {
        canban_ui::frame::configure_window_chrome();
        return canban_ui::startup::backend_update_screen(
            "/preview/.canban".into(),
            "The backend is older than this App (backend API 4, App API 8).".into(),
            || async { anyhow::bail!("Fixture: the real action uses the installed backend") },
        )
        .into_element();
    }
    if let Ok(scene @ ("herdr-missing" | "herdr-installing" | "herdr-error")) =
        std::env::var("CANBAN_GALLERY_SCENE").as_deref()
    {
        canban_ui::frame::configure_window_chrome();
        return gallery_herdr_setup_fixture(ui, scene).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("backend-newer") {
        ui.backend_notice
            .set("The backend is newer than this App. Please use a newer Canban App.".into());
        ui.page.set("board".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("update-recovery") {
        return canban_ui::updates::recovery_screen(
            "/preview/.canban".into(),
            "Down migration 10 → 9 failed. Current schema remains 10.".into(),
        )
        .into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("updates" | "updates-disabled" | "updates-failed" | "updates-downloading")
    ) {
        ui.card.set(String::new());
        ui.page.set("board".into());
        ui.update_busy.set(false);
        let scene_name = std::env::var("CANBAN_GALLERY_SCENE").unwrap_or_default();
        match scene_name.as_str() {
            "updates-disabled" => {
                ui.update.set(json!({"build":canban_updater::Build::current(),"disabled":true,"state":{"phase":"available","available":{"manifest":{"version":"20261110-3"}}}}));
                ui.open_settings_section("updates");
            }
            "updates-failed" => {
                ui.update.set(json!({"build":canban_updater::Build::current(),"state":{"phase":"error","error":"Previous update download was interrupted.","available":{"manifest":{"version":"20261110-3"}}}}));
                ui.open_settings_section("updates");
            }
            "updates-downloading" => {
                ui.update.set(json!({"build":canban_updater::Build::current(),"state":{"phase":"downloading","progress":42,"available":{"manifest":{"version":"20261110-3"}}}}));
                ui.open_settings_section("updates");
            }
            _ => {
                ui.update.set(json!({"build":canban_updater::Build::current(),"disabled":false,"state":{"phase":"available","available":{"manifest":{"version":"20261110-3"}}}}));
            }
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("agent-setup" | "settings-agents" | "settings-environment" | "project-agents")
    ) {
        ui.card.set(String::new());
        match std::env::var("CANBAN_GALLERY_SCENE").as_deref() {
            Ok("agent-setup") => ui.page.set("agent-setup".into()),
            Ok("settings-environment") => {
                ui.snapshot.update(|snap| {
                    snap.global_env = fixtures::env_meta_map()
                        .into_iter()
                        .filter(|(_, m)| !m.is_unset())
                        .collect();
                });
                ui.open_settings_section("environment");
            }
            Ok("project-agents") => {
                ui.snapshot.update(|snap| {
                    snap.global_env = fixtures::env_meta_map()
                        .into_iter()
                        .filter(|(_, m)| !m.is_unset())
                        .collect();
                    if let Some(pid) = snap.projects.first().map(|p| p.id.clone()) {
                        snap.scoped_env.insert(
                            canban_types::Snapshot::project_env_key(&pid),
                            fixtures::env_meta_map(),
                        );
                    }
                });
                ui.page.set("project-agents".into());
            }
            _ => {
                let mut cfg = fixtures::agent_config();
                let custom_argv = vec![
                    "/bin/agy-modified".into(),
                    "--add-dir".into(),
                    "{home}".into(),
                    "--add-dir".into(),
                    "{cwd}".into(),
                    "--add-dir".into(),
                    "{project_dir}".into(),
                    "--settings".into(),
                    "{agy_trusted_settings}".into(),
                    "-i".into(),
                    "{prompt}".into(),
                ];
                if let Some(agy) = cfg.profiles.iter_mut().find(|p| p.id == "agy") {
                    agy.argv = Some(custom_argv.clone());
                }
                ui.apply_config(&cfg);
                ui.agent_catalog.update(|cat| {
                    if let Some(arr) = cat["raw_profiles"].as_array_mut()
                        && let Some(item) = arr.iter_mut().find(|v| v["id"].as_str() == Some("agy"))
                    {
                        item["argv"] = json!(custom_argv);
                    }
                });
                ui.open_settings_section("agents");
            }
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("card-local" | "card-local-delete-confirm" | "card-issue" | "card-pr")
    ) {
        let mut snapshot = fixtures::workspace();
        let scene = std::env::var("CANBAN_GALLERY_SCENE").unwrap();
        snapshot.cards[0].body = "## Conversation layout\n\nKeep the task and discussion readable. Reference [Issue #42](https://github.com/acme/app/issues/42) or paste https://github.com/acme/app/pull/57.\n\n- [ ] Verify narrow layout\n- [ ] Keep draft on blur".into();
        snapshot.cards[0].title = "Improve Card discussion and content references".into();
        if !matches!(scene.as_str(), "card-local" | "card-local-delete-confirm") {
            let pr = scene == "card-pr";
            let source = canban_types::GitHubIssueRef {
                repository: "acme/app".into(),
                repository_id: 1,
                issue_id: if pr { 57 } else { 42 },
                number: if pr { 57 } else { 42 },
                url: format!(
                    "https://github.com/acme/app/{}/{}",
                    if pr { "pull" } else { "issues" },
                    if pr { 57 } else { 42 }
                ),
            };
            snapshot.cards[0].content = if pr {
                canban_types::CardContent::GitHubPr {
                    source: source.clone(),
                }
            } else {
                canban_types::CardContent::GitHubIssue {
                    source: source.clone(),
                }
            };
            snapshot.github_issues.push(canban_types::GitHubIssueSnapshot { id:"source".into(),project_id:snapshot.cards[0].project_id.clone(),source,title:snapshot.cards[0].title.clone(),body:"## GitHub description\n\nThis is the remote source. Local context remains separate.".into(),state:if pr {"draft".into()} else {"open".into()},author_id:1,author_login:"octocat".into(),labels:vec![],assignees:vec![],updated_at:String::new(),synced_at:canban_types::now(),pr_head_sha:None,pr_checks:None });
        }
        let prof = canban_types::Config::default().profiles[0].clone();
        let fixture_tid = canban_types::Conversation::key("card-1", &prof.id);
        let mut attempt = canban_scheduler::agent_run(
            &snapshot.cards[0].project_id,
            "card-1",
            1,
            "develop",
            "stage_entry",
            prof,
            "Card conversation fixture".into(),
            None,
        );
        attempt.state = "completed".into();
        snapshot.terminals.push(canban_types::TerminalEntry {
            id: fixture_tid.clone(),
            conversation_id: Some(fixture_tid.clone()),
            number: 1,
            name: None,
            origin_card_id: Some("card-1".into()),
            agent_engine: None,
            runtime: None,
            agent: Some(attempt),
            created_at: 1,
        });
        let mut card_events = Vec::new();
        for (index, kind) in [
            "comment.created",
            "execution.queued",
            "execution.started",
            "comment.replied",
            "execution.failed",
            // Bookkeeping that Card Activity hides (Card #16 regression).
            "card.updated",
        ]
        .iter()
        .enumerate()
        {
            let mut event = fixtures::timeline();
            event.id = format!("card-conversation-{index}");
            event.card_id = "card-1".into();
            event.sequence = index as u64 + 1;
            event.kind = (*kind).into();
            event.actor = if index == 0 || index == 5 {
                "user".into()
            } else {
                "agent:developer".into()
            };
            if index != 0 && index != 5 {
                event.data = json!({"terminal_id": fixture_tid});
            }
            event.message = match index { 0 => "Please preserve the review decision and local discussion scope.".into(), 3 => "## Implementation report\n\n".to_owned() + &"A readable paragraph with **Markdown** and a stable reference [Issue #42](https://github.com/acme/app/issues/42).\n\n".repeat(18), 4 => "Execution failed: check the terminal before continuing.".into(), _ => kind.replace('.', " ") };
            card_events.push(event);
        }
        fixtures::apply_fixture_events(&mut snapshot, &card_events);
        ui.snapshot.set(snapshot);
        fixtures::seed_ui_timelines(ui, &card_events);
        ui.card.set("card-1".into());
        ui.page.set("card".into());
        ui.card_standalone.set(true);
        if scene == "card-local-delete-confirm" {
            ui.deleting_comment.set(Some("card-conversation-0".into()));
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("references") {
        let mut snapshot = fixtures::workspace();
        for number in 4..=65 {
            let mut card = snapshot.cards[2].clone();
            card.id = format!("reference-card-{number}");
            card.number = number;
            card.title = if number == 65 {
                "Beyond fifty unique needle".into()
            } else {
                format!("Completion fixture {number}")
            };
            card.stage = "backlog".into();
            snapshot.cards.push(card);
        }
        snapshot.cards[0].body = "## Body Markdown\n\n**Bold body** and *italic body*.\n\nLocal: [Related Card](card:card-2) · Tag: #search\n\nProfile: @developer\n\n[Example website](https://example.com/) and [GitHub Issue](https://github.com/jjyr/canban/issues/1)\n\nLiteral: `@developer #2 #search`".into();
        let mut comment = fixtures::timeline();
        comment.id = "reference-comment".into();
        comment.card_id = "card-1".into();
        comment.kind = "comment.created".into();
        comment.actor = "user".into();
        comment.message = "### Comment Markdown\n\n**Bold comment** and *italic comment*.\n\n[Comment local](card:card-2) · @developer · #ux · [Comment website](https://example.com/)".into();
        comment.data = json!({"body":comment.message});
        fixtures::apply_fixture_events(&mut snapshot, std::slice::from_ref(&comment));
        ui.snapshot.set(snapshot);
        fixtures::seed_ui_timelines(ui, &[comment]);
        ui.card.set("card-1".into());
        ui.page.set("card".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("editor") {
        let mut snapshot = fixtures::workspace();
        snapshot.projects[0].github = Some(canban_types::GitHubSource {
            pr_intake: Default::default(),
            authors: vec![],
            labels: vec![],
            include_drafts: false,
            paused: false,
            repository: "jjyr/canban".into(),
            repository_id: 1,
            generation: "gallery".into(),
            intake: canban_types::GitHubIntake::All,
            synced_at: None,
            error: None,
        });
        ui.snapshot.set(snapshot);
        ui.new_card();
        let key = ui.new_draft.get_untracked();
        canban_ui::drafts::put(ui,key,canban_ui::drafts::Draft {
            project_id:"gallery-project".into(), title:"Markdown editor regression".into(),
            body:"## Editing\n\n- [ ] Keep selection and undo while expanding\n- [ ] Enter and Shift+Enter insert newlines\n\n```rust\nlet value = 42;\n```\n\nType @ or # for references.\n".into(), ..Default::default()
        });
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("overview") {
        ui.snapshot.set(fixtures::overview());
        ui.page.set("overview".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("archive") {
        ui.snapshot.set(fixtures::archive());
        ui.project.set("gallery-project".into());
        ui.card.set(String::new());
        ui.page.set("archive".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("insights"
            | "insights-weekly"
            | "insights-agents-model"
            | "insights-empty"
            | "insights-short-history"
            | "insights-loading")
    ) {
        canban_ui::frame::configure_window_chrome();
        let scene_name = std::env::var("CANBAN_GALLERY_SCENE").unwrap_or_default();
        ui.insights.preview_loading.set(false);
        ui.insights.loading.set(false);
        if scene_name == "insights-loading" {
            let (snap, _events) = fixtures::insights();
            ui.snapshot.set(snap);
            ui.insights.events.set(std::rc::Rc::new(Vec::new()));
            ui.insights.activity.set(std::rc::Rc::new(
                canban_ui::insights::model::ActivityInput::default(),
            ));
            ui.insights.preview_loading.set(true);
            ui.insights.loading.set(true);
        } else if scene_name == "insights-empty" {
            let mut empty = canban_types::Snapshot::default();
            empty
                .projects
                .push(fixtures::workspace().projects.remove(0));
            ui.snapshot.set(empty);
            ui.insights.events.set(std::rc::Rc::new(Vec::new()));
            ui.insights.activity.set(std::rc::Rc::new(
                canban_ui::insights::model::ActivityInput {
                    loaded: true,
                    ..Default::default()
                },
            ));
        } else {
            let (snap, events) = fixtures::insights();
            ui.snapshot.set(snap);
            ui.insights.events.set(std::rc::Rc::new(events));
            ui.insights
                .activity
                .set(std::rc::Rc::new(fixtures::insights_activity()));
        }
        ui.insights.anchor_ms.set(Some(fixtures::INSIGHTS_NOW));
        match scene_name.as_str() {
            "insights-weekly" => {
                ui.insights
                    .range
                    .set(canban_ui::insights::model::RangeWindow::Days14);
            }
            "insights-agents-model" => {
                ui.insights
                    .agent_group
                    .set(canban_ui::insights::model::AgentGroup::Model);
            }
            _ => {}
        }
        ui.all_profiles.set(vec![
            canban_types::Profile {
                id: "developer".into(),
                preset: Some("codex".into()),
                model: Some("gpt-5.4".into()),
                ..Default::default()
            },
            canban_types::Profile {
                id: "reviewer".into(),
                preset: Some("claude".into()),
                model: Some("claude-sonnet-4-6".into()),
                ..Default::default()
            },
            canban_types::Profile {
                id: "planner".into(),
                preset: Some("codex".into()),
                model: Some("gpt-5.4".into()),
                ..Default::default()
            },
        ]);
        if scene_name == "insights-short-history" {
            let cutoff = fixtures::INSIGHTS_NOW - 3_600_000;
            ui.snapshot.update(|s| {
                s.cards.retain(|c| c.created_at >= cutoff);
                for p in &mut s.projects {
                    p.created_at = cutoff;
                }
            });
            ui.insights.events.update(|evs| {
                let filtered: Vec<_> = evs
                    .iter()
                    .filter(|e| e.created_at >= cutoff)
                    .cloned()
                    .collect();
                *evs = std::rc::Rc::new(filtered);
            });
            ui.insights.activity.update(|act| {
                let mut next = (**act).clone();
                next.period_segments.retain(|s| s.end_ms >= cutoff);
                for seg in &mut next.period_segments {
                    seg.start_ms = seg.start_ms.max(cutoff);
                }
                next.baseline_segments.clear();
                next.range_buckets.retain(|b| b.end_ms >= cutoff);
                next.baseline_buckets.clear();
                next.annual_buckets.retain(|b| b.end_ms >= cutoff);
                *act = std::rc::Rc::new(next);
            });
        }
        ui.project.set("gallery-project".into());
        ui.card.set(String::new());
        ui.page.set("insights".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("reminders") {
        let window = nsh_core::element::desktop::current_window();
        let mut snapshot = fixtures::workspace();
        snapshot.cards[2].body = (0..30)
            .map(|i| {
                format!(
                    "### Context {}\n\nLong context keeps the unread reply below the fold.\n\n",
                    i + 1
                )
            })
            .collect();
        let mut project = snapshot.projects[0].clone();
        project.id = "gallery-other".into();
        project.name = "Another Project".into();
        snapshot.projects.push(project);
        let mut card = snapshot.cards[2].clone();
        card.id = "card-other".into();
        card.project_id = "gallery-other".into();
        card.body = "Another Project reply".into();
        snapshot.cards.push(card);
        let mut initial_events = Vec::new();
        for (id, project) in [
            ("card-3", "gallery-project"),
            ("card-other", "gallery-other"),
        ] {
            let mut event = fixtures::timeline();
            event.id = format!("unread-{id}");
            event.kind = "comment.replied".into();
            event.actor = "agent:developer".into();
            event.card_id = id.into();
            event.project_id = project.into();
            event.sequence = 2;
            event.message = "**Agent reply:** ready for you to read.".into();
            initial_events.push(event);
        }
        fixtures::apply_fixture_events(&mut snapshot, &initial_events);
        ui.snapshot.set(snapshot);
        fixtures::seed_ui_timelines(ui, &initial_events);
        ui.page.set("board".into());
        ui.card.set(String::new());
        canban_ui::reminders::init(ui);
        let push_event = move |card: &str, make: Box<dyn FnOnce(u64) -> canban_types::Event>| {
            let mut all_events = Vec::new();
            ui.card_timelines.update(|timelines| {
                let entry = timelines.entry(card.to_owned()).or_default();
                let seq = entry.events.iter().map(|e| e.sequence).max().unwrap_or(0) + 1;
                entry.events.push(make(seq));
                entry.highwater = entry.highwater.max(seq);
                entry.oldest_seq.get_or_insert(seq);
                entry.initialized = true;
                for st in timelines.values() {
                    all_events.extend(st.events.iter().cloned());
                }
            });
            ui.snapshot.update(|s| {
                fixtures::apply_fixture_events(s, &all_events);
            });
        };
        let append = move |card: &str, count: usize| {
            for _ in 0..count {
                let card_owned = card.to_owned();
                push_event(
                    card,
                    Box::new(move |seq| {
                        let mut e = fixtures::timeline();
                        e.id = format!("reply-{card_owned}-{seq}");
                        e.card_id = card_owned;
                        e.sequence = seq;
                        e.actor = "agent:developer".into();
                        e.kind = "comment.replied".into();
                        e.message = format!("Agent reply **{seq}**: notification acceptance.");
                        e
                    }),
                );
            }
        };
        return view()
            .flex_1()
            .min_h(px(0.))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .p_2()
                    .gap_2()
                    .child(action("Reply to #1", Variant::Quiet, move |_| {
                        append("card-1", 1)
                    }))
                    .child(action("Burst replies to #3", Variant::Quiet, move |_| {
                        append("card-3", 2)
                    }))
                    .child(action("Reply in 3s", Variant::Quiet, move |_| {
                        set_timeout(std::time::Duration::from_secs(3), move || {
                            append("card-1", 1)
                        });
                    }))
                    .child(action("Silent stage done #1", Variant::Quiet, move |_| {
                        push_event(
                            "card-1",
                            Box::new(|seq| {
                                let mut e = fixtures::timeline();
                                e.id = format!("auto-completed-{seq}");
                                e.card_id = "card-1".into();
                                e.sequence = seq;
                                e.actor = "agent:developer".into();
                                e.kind = "execution.reported".into();
                                e.message = "completed: Stage completed automatically".into();
                                e.data = json!({"report_id": format!("auto-{seq}"), "state": "completed"});
                                e
                            }),
                        );
                    }))
                    .child(action("Silent idle #1", Variant::Quiet, move |_| {
                        ui.snapshot.update(|s| {
                            let prof = canban_types::Config::default().profiles[0].clone();
                            let idle_tid = canban_types::Conversation::key("card-1", &prof.id);
                            let turn = s
                                .terminals
                                .iter()
                                .find(|t| t.id == idle_tid)
                                .and_then(|t| t.agent.as_ref())
                                .and_then(|a| a.observed.as_ref())
                                .and_then(|v| v["turn"].as_u64())
                                .unwrap_or(0)
                                + 1;
                            s.terminals.retain(|t| t.id != idle_tid);
                            let attempt: canban_types::AgentRun = serde_json::from_value(json!({
                                "project_id": "gallery-project",
                                "card_id": "card-1",
                                "number": 1,
                                "stage": "develop",
                                "trigger": "interactive",
                                "profile": prof,
                                "instruction": "Interactive check",
                                "state": "running",
                                "terminal": "pty-idle-1",
                                "cwd": "/tmp",
                                "input_path": "in",
                                "connection_state": "connected",
                                "observed": {"state": "live", "turn": turn, "status": {"state": "idle"}},
                                "lifecycle": {"observed_at": canban_types::now(), "idle_since": canban_types::now()},
                                "updated_at": 1
                            }))
                            .unwrap();
                            let num = s.terminals.iter().map(|t| t.number).max().unwrap_or(0) + 1;
                            s.terminals.push(canban_types::TerminalEntry {
                                id: idle_tid.clone(),
                                conversation_id: Some(idle_tid),
                                number: num,
                                name: None,
                                origin_card_id: Some("card-1".into()),
                                agent_engine: None,
                                runtime: None,
                                agent: Some(attempt),
                                created_at: 1,
                            });
                        });
                    }))
                    .child(action("Return #1 to Backlog", Variant::Quiet, move |_| {
                        push_event(
                            "card-1",
                            Box::new(|seq| {
                                let mut e = fixtures::timeline();
                                e.id = format!("backlog-{seq}");
                                e.card_id = "card-1".into();
                                e.sequence = seq;
                                e.actor = "agent:developer".into();
                                e.kind = "execution.reported".into();
                                e.message = "Returned to Backlog: Already implemented".into();
                                e.data = json!({"report_id": format!("backlog-{seq}"), "state": "backlog"});
                                e
                            }),
                        );
                    }))
                    .child(action("Auto-merge #1", Variant::Quiet, move |_| {
                        push_event(
                            "card-1",
                            Box::new(|seq| {
                                let mut e = fixtures::timeline();
                                e.id = format!("merged-{seq}");
                                e.card_id = "card-1".into();
                                e.sequence = seq;
                                e.actor = "system".into();
                                e.kind = "review.merged".into();
                                e.message = "Auto-merged into main".into();
                                e.data = json!({"target_branch": "main", "request_key": format!("auto-merge-{seq}")});
                                e
                            }),
                        );
                    }))
                    .child(action("Merge failed #1", Variant::Quiet, move |_| {
                        push_event(
                            "card-1",
                            Box::new(|seq| {
                                let mut e = fixtures::timeline();
                                e.id = format!("merge-failed-{seq}");
                                e.card_id = "card-1".into();
                                e.sequence = seq;
                                e.actor = "system".into();
                                e.kind = "review.merge_failed".into();
                                e.message = "Auto-merge failed: dirty target branch".into();
                                e.data = json!({"target_branch": "main"});
                                e
                            }),
                        );
                    }))
                    .child(action("Board", Variant::Quiet, move |_| {
                        ui.navigate("board")
                    }))
                    .child(action("Overview", Variant::Quiet, move |_| {
                        ui.navigate("overview")
                    }))
                    .child(action("Focus window", Variant::Quiet, move |_| {
                        window.focus()
                    })),
            )
            .child(canban_ui::frame::screen(ui))
            .into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("column-automations") {
        ui.snapshot.set(fixtures::automation_board());
        ui.page.set("board".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("workflows") | Ok("workflows-yaml") | Ok("workflow-agent") | Ok("workflows-conflict")
    ) {
        let default_raw = canban_workflow_engine::source::encode(
            &canban_workflow_engine::source::default_document(
                "delivery:gallery-project",
                canban_types::WorkspaceSettings::default(),
            ),
        )
        .unwrap();
        let plan_raw = include_str!("../workflows/plan-and-develop.yaml").to_string();
        let mut draft = canban_ui::workflows::Draft {
            base: json!({"revision":"gallery","sources":[
                {"filename":"development.yaml","source":default_raw,"active":{"revision":1,"workflow_id":"delivery:gallery-project"}},
                {"filename":"issue-planning.yaml","source":plan_raw,"active":{"revision":1,"workflow_id":"gallery-workflow"}}
            ]}),
            ..Default::default()
        };
        draft.sources.insert("development.yaml".into(), default_raw);
        draft.sources.insert("issue-planning.yaml".into(), plan_raw);
        draft.selected =
            if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("workflows-conflict") {
                "issue-planning.yaml".into()
            } else {
                "development.yaml".into()
            };
        ui.workflows.drafts.update(|d| {
            d.insert(ui.project.get_untracked(), draft);
        });
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("workflows-yaml") {
            ui.workflows.mode.set("yaml".into());
        }
        ui.workflows.prompt.set("You are the Workflow Configuration Assistant for the current Canban Project.\nYour scope covers all Workflows in this Project, not just a single file.\n\nFirst, perform a read-only analysis of all Workflow YAML sources, present an ASCII overview of triggers, Agents, approvals, and Board columns, and wait for the user's specific modification instructions before validating and publishing.\n".repeat(4));
        ui.workflows.profile.set(ui.default_agent.get_untracked());
        ui.page.set("workflows".into());
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("workflows-conflict") {
            ui.workflows.drafts.update(|drafts| {
                let draft = drafts.get_mut(&ui.project.get_untracked()).unwrap();
                draft.sources.insert(
                    "issue-planning.yaml".into(),
                    "# Keep this unsaved editor draft\n".to_owned()
                        + &draft.sources["issue-planning.yaml"],
                );
                draft.sources.insert(
                    "a-workflow-source-with-a-long-descriptive-filename.yaml".into(),
                    "schema: 1\nname: Long source fixture\n".into(),
                );
            });
            ui.workflows.latest.set(json!({"revision":"newer-gallery","sources":[{"filename":"issue-planning.yaml","source":"# Saved elsewhere; local draft must survive.\nschema: 1\nname: Latest saved source\n"}]}));
        }
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("workflow-agent") {
            ui.workflows.agent.set(true);
            return canban_ui::workflows::agent_panel(ui).into_element();
        }
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("workflows-conflict") {
            return view()
                .w(px(800.))
                .flex_1()
                .child(canban_ui::frame::screen(ui))
                .into_element();
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("project-activity") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::project_activity());
        if let Ok(project) = std::env::var("CANBAN_GALLERY_PROJECT") {
            ui.select_project(project);
        } else {
            ui.page.set("board".into());
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("board-large") {
        let s = fixtures::large_board();
        let pid = s.projects[0].id.clone();
        ui.snapshot.set(s);
        ui.project.set(pid);
        ui.page.set("board".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("board-bottom-drag") {
        ui.snapshot.set(fixtures::bottom_card_drag());
        ui.page.set("board".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if let Ok(
        scene @ ("board-filters"
        | "board-filters-mine"
        | "board-filters-empty"
        | "board-filters-local"),
    ) = std::env::var("CANBAN_GALLERY_SCENE").as_deref()
    {
        let mut s = fixtures::board_filters();
        if scene == "board-filters-local" {
            s.cards.retain(|c| c.github_issue().is_none());
        }
        ui.snapshot.set(s);
        ui.project.set("gallery-project".into());
        ui.card.set(String::new());
        ui.page.set("board".into());
        if scene == "board-filters-mine" {
            canban_ui::github::filters::mine(ui);
        }
        if scene == "board-filters-empty" {
            canban_ui::github::filters::edit(ui, "gallery-project", |f| {
                f.set_author("mine", "");
                f.tags = vec!["missing-tag".into()];
            });
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    // Card tile states (running Agent pulse, gates, branch); `-open` keeps a
    // Card pane open so a narrow Board switches to one stage with stage tabs.
    if let Ok(
        scene @ ("board-cards"
        | "board-cards-open"
        | "board-cards-conflict"
        | "board-cards-merger-failed"),
    ) = std::env::var("CANBAN_GALLERY_SCENE").as_deref()
    {
        let mut snap = fixtures::board_cards();
        if scene == "board-cards-merger-failed" {
            if let Some(run) = snap
                .workflow_runs
                .iter_mut()
                .find(|r| r.id == "gallery-conflict-run")
            {
                run.state = "failed".into();
                run.error = Some("Execution failed: inspect or explicitly retry".into());
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("queued_at");
                }
            }
            for term in &mut snap.terminals {
                if let Some(a) = term.agent.as_mut()
                    && a.card_id == "conflict-card"
                    && a.profile.id == "merger"
                {
                    a.state = "failed".into();
                    a.terminal = None;
                    a.error = Some("Conflict resolution process exited non-zero".into());
                }
            }
        }
        ui.snapshot.set(snap);
        if scene == "board-cards-open" {
            ui.card.set("card-2".into());
            ui.page.set("card".into());
        } else if matches!(scene, "board-cards-conflict" | "board-cards-merger-failed") {
            ui.card.set("conflict-card".into());
            ui.page.set("card".into());
        } else {
            ui.card.set(String::new());
            ui.page.set("board".into());
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("board-overflow") {
        ui.snapshot.set(fixtures::overflowing_board());
        ui.page.set("board".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("board-deep-review") {
        ui.snapshot.set(fixtures::deep_review_board());
        ui.page.set("board".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("board-transitions") {
        ui.snapshot.set(fixtures::board_cards());
        ui.project.set("gallery-project".into());
        ui.card.set(String::new());
        ui.page.set("board".into());
        return view()
            .flex_1()
            .min_h(px(0.0))
            .child(board_transitions_bar(ui, reduced_motion, reject_drop))
            .child(canban_ui::frame::screen(ui))
            .into_element();
    }
    // Card header quick merge: `card-quick-merge` shows the header Merge action;
    // `card-quick-merge-warning` opens the running-Agent confirmation it raises.
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("card-quick-merge" | "card-quick-merge-warning")
    ) {
        ui.card_standalone.set(true);
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("card-quick-merge-warning") {
            let mut preview = fixtures::review();
            preview.warning = Some(
                "Card Agent is still running; merging now only includes current worktree changes"
                    .into(),
            );
            ui.quick_merge.set(Some(preview));
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    // Card header stage advance: covers Backlog -> Develop (Primary + ⚡),
    // Develop -> Review (Secondary while WorkflowRun active vs Primary when idle),
    // and final Review stage (advance button hidden).
    if let Ok(
        scene @ ("card-advance-backlog"
        | "card-advance-develop-running"
        | "card-advance-develop-idle"
        | "card-advance-review"),
    ) = std::env::var("CANBAN_GALLERY_SCENE").as_deref()
    {
        let mut snap = fixtures::automation_board();
        if scene != "card-advance-develop-running" {
            snap.workflow_runs.clear();
            snap.terminals.clear();
        } else {
            snap.workflow_runs.push(
                serde_json::from_value(json!({
                    "id": "gallery-run-develop",
                    "project_id": "gallery-project",
                    "card_id": "card-1",
                    "workflow_id": "delivery:gallery-project",
                    "definition_revision": 1,
                    "definition": snap.workflow_revisions[0].definition,
                    "state": "waiting_agent",
                    "step": "implement",
                    "visit": 1,
                    "input_digest": "gallery",
                    "inputs": {},
                    "outputs": {},
                    "history": [],
                    "created_at": 1,
                    "updated_at": 1
                }))
                .unwrap(),
            );
        }
        if let Some(card) = snap.cards.iter_mut().find(|c| c.id == "card-1") {
            card.stage = match scene {
                "card-advance-backlog" => "backlog",
                "card-advance-develop-running" | "card-advance-develop-idle" => "develop",
                _ => "review",
            }
            .into();
        }
        ui.snapshot.set(snap);
        ui.card.set("card-1".into());
        ui.page.set("card".into());
        ui.card_standalone.set(true);
        return canban_ui::frame::screen(ui).into_element();
    }
    if let Ok(
        scene @ ("card-changes"
        | "card-changes-loading"
        | "card-changes-error"
        | "card-changes-empty"
        | "card-changes-missing"),
    ) = std::env::var("CANBAN_GALLERY_SCENE").as_deref()
    {
        ui.card_standalone.set(true);
        ui.snapshot.update(|s| {
            let card = s.cards.iter_mut().find(|c| c.id == "card-1").unwrap();
            card.stage = "develop".into();
            card.branch = Some("canban/104-long-branch-name-with-中文".into());
            if scene == "card-changes-missing" {
                card.worktree = None;
                card.branch = None;
            }
        });
        let data = match scene {
            "card-changes-loading" => json!({"summary_loading":true}),
            "card-changes-error" => json!({"summary_error":"Host offline"}),
            "card-changes-empty" => json!({"files":[],"total_additions":0,"total_deletions":0}),
            _ => fixtures::git_compare(),
        };
        ui.review_state.compare_data.set(data);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminal-directory") {
        canban_ui::frame::configure_window_chrome();
        let mut initial = fixtures::terminal_workspace();
        for ctx in &mut initial.terminal_contexts {
            ctx.directory_root = ctx.cwd.clone();
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let home_scratch = format!("{}/Workspace/scratch", home.trim_end_matches('/'));
        ui.snapshot.set(initial.clone());
        ui.open_terminal("gallery-project-root-shell".into());
        let reset = initial.clone();
        return view()
            .flex_1()
            .min_h(px(0.))
            .child(
                view()
                    .flex_row()
                    .gap_2()
                    .child(action("External cd", Variant::Secondary, move |_| {
                        let root = home_scratch.clone();
                        ui.snapshot.update(|s| {
                            if let Some(c) = s
                                .terminal_contexts
                                .iter_mut()
                                .find(|c| c.terminal_id == "gallery-project-root-shell")
                            {
                                c.cwd = Some(format!("{root}/src"));
                                c.directory_root = Some(root);
                                c.project_id = None;
                                c.card_id = None;
                                c.worktree_id = None;
                                c.branch = Some("feature".into());
                            }
                        })
                    }))
                    .child(action("Status only", Variant::Secondary, move |_| {
                        ui.snapshot.update(|s| {
                            for c in &mut s.terminal_contexts {
                                c.dirty = !c.dirty;
                                c.additions += 1;
                            }
                        })
                    }))
                    .child(action("New in current", Variant::Secondary, move |_| {
                        canban_ui::terminals::new_tab(ui);
                    }))
                    .child(action("New unknown", Variant::Secondary, move |_| {
                        ui.terminal_selection.set(String::new());
                        ui.project.set(String::new());
                        canban_ui::terminals::new_tab(ui);
                    }))
                    .child(action("Restore", Variant::Secondary, move |_| {
                        ui.snapshot.set(reset.clone())
                    }))
                    .child(action("Empty", Variant::Secondary, move |_| {
                        ui.snapshot.update(|s| {
                            s.terminals.clear();
                            s.terminal_contexts.clear();
                        })
                    })),
            )
            .child(canban_ui::frame::screen(ui))
            .into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminal-merged") {
        canban_ui::frame::configure_window_chrome();
        let mut initial = fixtures::terminal_workspace();
        let cid = initial
            .terminal_contexts
            .iter()
            .find(|c| c.terminal_id == "gallery-linked-shell")
            .unwrap()
            .card_id
            .clone()
            .unwrap();
        initial
            .cards
            .iter_mut()
            .find(|c| c.id == cid)
            .unwrap()
            .delivery = Some(canban_types::Delivery {
            target_branch: "main".into(),
            commit: "gallery-merge".into(),
            request_key: "gallery-merge".into(),
            merged_at: 1,
        });
        ui.snapshot.set(initial.clone());
        ui.open_terminal("gallery-linked-shell".into());
        let reset = initial;
        let unmerged_id = cid.clone();
        let archived_id = cid;
        return view()
            .flex_1()
            .min_h(px(0.))
            .child(
                view()
                    .flex_row()
                    .gap_2()
                    .child(action("Unmerged", Variant::Secondary, move |_| {
                        ui.snapshot.update(|s| {
                            s.cards
                                .iter_mut()
                                .find(|c| c.id == unmerged_id)
                                .unwrap()
                                .delivery = None;
                        });
                    }))
                    .child(action("Merged into main", Variant::Secondary, move |_| {
                        ui.snapshot.set(reset.clone());
                    }))
                    .child(action("Archive Card", Variant::Secondary, move |_| {
                        ui.snapshot.update(|s| {
                            s.cards
                                .iter_mut()
                                .find(|c| c.id == archived_id)
                                .unwrap()
                                .archived_at = Some(2);
                        });
                    })),
            )
            .child(canban_ui::frame::screen(ui))
            .into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminals") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::terminal_workspace());
        ui.open_terminal("gallery-project-root-shell".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminal-many-tabs") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::terminal_many_tabs());
        ui.open_terminal("gallery-overflow-shell-12".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("workspace-panes") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::terminal_many_tabs());
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(42),
            |method, params, _| async move {
                use serde_json::json;
                let file = |path: &str| json!({
                    "path": path, "text": "fn main() {\n    println!(\"Canban\");\n}\n", "revision": "gallery-1"
                });
                match method {
                    "directory.list" => Ok(json!({"path": "/tmp/gallery"})),
                    "workspace.file.search" => {
                        let path = params["directory"].as_str().unwrap_or("/tmp/gallery");
                        let query = params["query"].as_str().unwrap_or_default();
                        let files = ["src/main.rs", "src/config.rs"]
                            .into_iter()
                            .filter(|name| name.contains(query))
                            .map(|name| json!({"path": format!("{path}/{name}"), "label": name}))
                            .collect::<Vec<_>>();
                        Ok(json!(files))
                    }
                    "workspace.file.read" => Ok(file(params["path"].as_str().unwrap_or_default())),
                    "workspace.file.save" => Ok(json!({"state": "saved", "revision": "gallery-2"})),
                    _ => Ok(json!({})),
                }
            },
        );
        ui.open_terminal("gallery-overflow-shell-12".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminal-folds") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::terminal_workspace());
        ui.open_terminal("gallery-project-root-shell".into());
        ui.terminal_folds.update(|folds| {
            folds.insert(
                "scope:location:local:local:/tmp/gallery/worktrees/standalone-spike".into(),
            );
        });
        return view()
            .flex_1()
            .min_h(px(0.))
            .child(
                view()
                    .flex_row()
                    .gap_2()
                    .child(action("Collapse others", Variant::Secondary, move |_| {
                        canban_ui::commands::execute(ui, "terminals-collapse-others");
                    }))
                    .child(action("Expand all", Variant::Secondary, move |_| {
                        canban_ui::commands::execute(ui, "terminals-expand-all");
                    }))
                    .child(action("Narrow 210px", Variant::Secondary, move |_| {
                        ui.terminal_width.set(210.);
                    }))
                    .child(action("Default 260px", Variant::Secondary, move |_| {
                        ui.terminal_width.set(260.);
                    })),
            )
            .child(canban_ui::frame::screen(ui))
            .into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminal-close-confirm") {
        canban_ui::frame::configure_window_chrome();
        let mut s = fixtures::terminal_workspace();
        for a in s.terminals.iter_mut().filter_map(|t| t.agent.as_mut()) {
            if a.card_id == "overview-card-2" {
                a.observed = Some(json!({"state":"live","status":{"state":"working"}}));
                a.connection_state = "connected".into();
                a.lifecycle.observed_at = Some(canban_types::now());
            }
        }
        ui.snapshot.set(s);
        let id = canban_types::Conversation::key(
            "overview-card-2",
            &canban_types::Config::default().profiles[0].id,
        );
        ui.open_terminal(id.clone());
        canban_ui::terminals::close_tab(ui, &id);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("card-terminals") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::workspace_with_card_terminals());
        ui.open_card_with_terminal("card-2".into(), None);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("terminal-managed") {
        canban_ui::frame::configure_window_chrome();
        let snapshot = fixtures::terminal_managed_reclaim();
        let soon_id = snapshot
            .reclaim_status
            .iter()
            .find(|r| r.reclaiming_soon)
            .map(|r| r.terminal_id.clone())
            .unwrap_or_default();
        ui.snapshot.set(snapshot);
        ui.open_terminal(soon_id);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("agent-setup") {
        ui.onboarded.set(false);
        ui.page.set("agent-setup".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("project-agents") {
        let mut snapshot = fixtures::workspace();
        snapshot.projects[0].agent_overrides.insert(
            "developer".into(),
            canban_types::ProjectAgentOverride {
                agent: Some("agy".into()),
                model: Some("orchestrator".into()),
                effort: None,
                orchestrator: Some(canban_types::OrchestratorConfig {
                    planner_model: Some("gemini-4-neon".into()),
                    planner_effort: Some("xhigh".into()),
                    worker_model: Some("gemini-4-hydrogen".into()),
                    worker_effort: Some("medium".into()),
                }),
            },
        );
        snapshot.projects[0].agent_overrides.insert(
            "merger".into(),
            canban_types::ProjectAgentOverride {
                agent: None,
                model: Some("gpt-5.4".into()),
                effort: Some("low".into()),
                orchestrator: None,
            },
        );
        ui.snapshot.set(snapshot);
        ui.page.set("project-agents".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("new-project" | "new-project-custom-default")
    ) {
        if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("new-project-custom-default") {
            let mut snapshot = fixtures::workspace();
            let default_raw = canban_workflow_engine::source::encode(
                &canban_workflow_engine::source::default_document(
                    "delivery:gallery-project",
                    canban_types::WorkspaceSettings::default(),
                ),
            )
            .unwrap();
            let plan_raw = include_str!("../workflows/plan-and-develop.yaml").to_string();
            snapshot
                .workflow_templates
                .push(canban_types::WorkflowTemplate {
                    id: canban_types::DEFAULT_WORKFLOW_TEMPLATE_ID.into(),
                    name: "Default".into(),
                    source_project_name: Some("Canban".into()),
                    sources: vec![
                        canban_types::WorkflowTemplateFile {
                            filename: "development.yaml".into(),
                            source: default_raw,
                        },
                        canban_types::WorkflowTemplateFile {
                            filename: "issue-planning.yaml".into(),
                            source: plan_raw,
                        },
                    ],
                    updated_at: canban_types::now(),
                });
            ui.snapshot.set(snapshot);
        }
        ui.card.set(String::new());
        ui.page.set("new-project".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("project-location") {
        ui.card.set(String::new());
        ui.page.set("project-location".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("settings") {
        ui.page.set("settings".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("settings-terminal") {
        ui.open_settings_section("terminal");
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("settings-scheduling") {
        ui.open_settings_section("scheduling");
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("settings-hosts") {
        let (snap, hosts) = fixtures::multi_host_workspace(false);
        ui.discovery.set(fixtures::discovery_catalog());
        ui.hosts.set(hosts);
        ui.snapshot.set(snap);
        ui.paired_devices_preview
            .set(Some(fixtures::paired_devices_preview()));
        canban_ui::hosts::open_host_settings(ui, "local".into(), "hosts");
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("settings-diagnostics") {
        let (snap, hosts) = fixtures::multi_host_workspace(false);
        ui.discovery.set(fixtures::discovery_catalog());
        ui.hosts.set(hosts);
        ui.snapshot.set(snap);
        canban_ui::hosts::open_host_settings(ui, "home-linux".into(), "diagnostics");
        canban_ui::diagnostics::refresh_diagnostics(ui);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("settings-storage") {
        ui.open_settings_section("storage");
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("acknowledgements") {
        ui.open_settings_section("acknowledgements");
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("notifications") {
        ui.snapshot.set(fixtures::overview());
        ui.page.set("board".into());
        canban_ui::overview::toggle(ui);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("card-terminal") {
        let (snap, events) = fixtures::conversation();
        ui.snapshot.set(snap);
        fixtures::seed_ui_timelines(ui, &events);
        ui.open_card_with_terminal("card-1".into(), None);
        return canban_ui::frame::screen(ui).into_element();
    }
    let scene_env = std::env::var("CANBAN_GALLERY_SCENE").unwrap_or_default();
    if let Some(phase) = scene_env.strip_prefix("github-sync-") {
        let mut snapshot = fixtures::workspace();
        let project = &mut snapshot.projects[0];
        project.github = Some(canban_types::GitHubSource {
            repository: "nervosnetwork/fiber".into(),
            repository_id: 1,
            generation: "gallery".into(),
            intake: canban_types::GitHubIntake::All,
            pr_intake: canban_types::GitHubPrIntake::All,
            authors: vec![],
            labels: vec![],
            include_drafts: false,
            paused: phase == "paused",
            synced_at: Some(canban_types::now()),
            error: None,
        });
        let id = project.id.clone();
        snapshot.github_sync.insert(
            id.clone(),
            canban_types::GitHubSyncStatus {
                generation: "gallery".into(),
                phase: phase.into(),
                issues_added: 3,
                prs_added: 2,
                error: (phase == "failed").then(|| "PRs: repository access denied".into()),
            },
        );
        ui.snapshot.set(snapshot);
        ui.select_project(id);
        if phase == "settings" {
            ui.navigate("github-repository");
        }
        return canban_ui::frame::screen(ui).into_element();
    }

    if matches!(
        scene_env.as_str(),
        "chats"
            | "chats-needs-you"
            | "chats-conflict"
            | "chats-workbench"
            | "chats-streaming"
            | "chats-onboarding"
            | "chats-bot-settings"
    ) {
        match scene_env.as_str() {
            "chats-streaming" => fixtures::option_c_chats_streaming(ui),
            "chats-onboarding" => fixtures::option_c_chats_onboarding(ui),
            "chats-bot-settings" => fixtures::option_c_chats_bot_settings(ui),
            _ => fixtures::option_c_chats(ui, scene_env == "chats-conflict"),
        }
        ui.chats
            .chief_filter
            .set(if scene_env == "chats-needs-you" {
                canban_ui::chats::state::ChiefFilter::NeedsYou
            } else {
                canban_ui::chats::state::ChiefFilter::All
            });
        if scene_env == "chats-workbench" {
            canban_ui::files::sidebar::open_tab(ui, canban_ui::files::sidebar::WorkbenchTab::Board);
        } else {
            canban_ui::files::sidebar::close(ui);
        }
        ui.page.set("chats".into());
        return canban_ui::frame::screen(ui).into_element();
    }

    if matches!(
        scene_env.as_str(),
        "website-mobile-chats"
            | "website-mobile-inbox"
            | "website-mobile-board"
            | "website-mobile-terminal"
    ) {
        mobile::apply_website_showcase(ui, mobile_state, &scene_env);
        return view()
            .flex_1()
            .w_full()
            .min_h(px(0.))
            .bg(BACKGROUND)
            .child(canban_ui::mobile::screen(ui, mobile_state))
            .into_element();
    }
    if matches!(
        scene_env.as_str(),
        "website-inbox"
            | "website-board"
            | "website-terminals"
            | "website-review"
            | "website-workflows"
            | "website-quick-open"
    ) {
        canban_ui::frame::configure_window_chrome();
        fixtures::website_showcase(ui, &scene_env);
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        scene_env.as_str(),
        "daily-inbox" | "daily-inbox-expanded" | "daily-inbox-active-work"
    ) {
        fixtures::daily_inbox(ui, scene_env == "daily-inbox-expanded");
        if scene_env == "daily-inbox-active-work" {
            ui.snapshot.update(|s| {
                s.scheduled_runs.retain(|r| r.state != "failed");
                s.terminals.retain(|t| t.id != "inbox-agent-term");
                for c in &mut s.cards {
                    c.attention = None;
                    c.human_gate = None;
                }
            });
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        scene_env.as_str(),
        "github-pr-review" | "github-pr-review-delete-confirm" | "pr-agent-review-draft"
    ) {
        fixtures::daily_inbox(ui, false);
        let mut compare = fixtures::git_compare();
        compare["compare_sha"] = json!("8f3a1c2");
        compare["threads"] = json!([
            {
                "id": 801,
                "html_url": "https://github.com/fixture/repo/pull/2#discussion_r801",
                "path": "crates/ui/src/rail.rs",
                "line": 56,
                "side": "RIGHT",
                "user": {"login": "octocat"},
                "created_at": "2026-11-12T08:05:00Z",
                "updated_at": "2026-11-12T08:05:00Z",
                "body": "Please verify the pending comment badge count."
            },
            {
                "id": 802,
                "html_url": "https://github.com/fixture/repo/pull/2#discussion_r802",
                "path": "crates/ui/src/rail.rs",
                "line": 56,
                "side": "RIGHT",
                "user": {"login": "jjy"},
                "created_at": "2026-11-12T08:12:00Z",
                "updated_at": "2026-11-12T08:14:00Z",
                "body": "Verified — `GitHub ↗` stays outside and own-comment Edit/Delete live inside `⋯`."
            }
        ]);
        ui.review_state.mode.set("github_pr".into());
        ui.review_state.pr_target.set(Some(json!({
            "repository": "fixture/repo",
            "number": 2,
            "url": "https://github.com/fixture/repo/pull/2"
        })));
        ui.review_state.compare_data.set(compare);
        if scene_env == "pr-agent-review-draft" {
            ui.snapshot.update(|s| {
                let cid = s.cards[0].id.clone();
                s.review_drafts.push(canban_types::ReviewDraft {
                    card_id: cid,
                    repository: Some("fixture/repo".into()),
                    pr_number: Some(2),
                    compare_sha: Some("8f3a1c2".into()),
                    summary: "Reviewed diff: ensure rail navigation clears stale selection.".into(),
                    verdict: "request_changes".into(),
                    comments: vec![canban_types::ReviewDraftComment {
                        id: "agent-draft-1".into(),
                        path: "crates/ui/src/rail.rs".into(),
                        section: String::new(),
                        line: 56,
                        side: "RIGHT".into(),
                        snippet: "move |_| crate::review::open_compare(ui)".into(),
                        body: "Consider validating active project before opening Diff.".into(),
                        author: Some("@reviewer".into()),
                        edited_by_user: false,
                    }],
                    author: Some("@reviewer".into()),
                    updated_at: 1_763_000_000_000,
                });
            });
            let cid = ui.snapshot.with_untracked(|s| s.cards[0].id.clone());
            ui.card.set(cid.clone());
            canban_ui::review::hydrate_card_review_draft(ui, &cid, true);
            ui.review_state.submit_open.set(true);
            ui.review_state.submit_action.set("github_review".into());
        }
        ui.page.set("review".into());
        if scene_env == "github-pr-review-delete-confirm" {
            ui.review_state.deleting_remote_comment.set(Some(802));
        }
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("review-commits") {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::workspace());
        ui.select_project("gallery-project".into());
        ui.card.set(String::new());
        ui.review.set(None);
        let mut refs = fixtures::git_refs();
        refs["commits"] = json!(
            (0..95)
                .map(|i| json!({
                    "sha": format!("c207c08a91fe{:028x}", i + 1),
                    "short_sha": format!("c207{:03x}", i + 1),
                    "subject": format!("feat(git): commit history pagination item #{}", i + 1),
                    "author": "JJy",
                    "relative_time": format!("{}h ago", i + 1),
                }))
                .collect::<Vec<_>>()
        );
        ui.review_state.mode.set("git".into());
        ui.review_state.refs_data.set(refs.clone());
        ui.review_state.log_branch.set("feat/diff-workbench".into());
        ui.review_state.log_commits.set(
            refs["commits"]
                .as_array()
                .map(|arr| arr.iter().take(40).cloned().collect())
                .unwrap_or_default(),
        );
        ui.review_state.log_has_more.set(true);
        ui.review_state
            .compare_data
            .set(fixtures::git_commit_compare());
        ui.review_state.base_ref.set("c207c08~1".into());
        ui.review_state
            .compare_ref
            .set("c207c08a91fe001234567890abcdef0123456789".into());
        ui.review_state.range_backup.set(Some((
            "git".into(),
            "main".into(),
            "feat/diff-workbench".into(),
        )));
        ui.page.set("review".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if matches!(
        std::env::var("CANBAN_GALLERY_SCENE").as_deref(),
        Ok("review-working-tree"
            | "review-uncommitted"
            | "review-file-list"
            | "review-copy-error"
            | "review-async"
            | "review-large-diff"
            | "review-context-expand"
            | "review-refresh")
    ) {
        canban_ui::frame::configure_window_chrome();
        ui.snapshot.set(fixtures::workspace());
        ui.select_project("gallery-project".into());
        ui.card.set(String::new());
        ui.review.set(None);
        let mut refs = fixtures::git_refs();
        refs["commits"] = json!(
            (0..95)
                .map(|i| json!({
                    "sha": format!("c207c08a91fe{:028x}", i + 1),
                    "short_sha": format!("c207{:03x}", i + 1),
                    "subject": format!("feat(git): commit history pagination item #{}", i + 1),
                    "author": "JJy",
                    "relative_time": format!("{}h ago", i + 1),
                }))
                .collect::<Vec<_>>()
        );
        ui.review_state.mode.set("git".into());
        ui.review_state.refs_data.set(refs.clone());
        ui.review_state.log_branch.set("feat/diff-workbench".into());
        ui.review_state.log_commits.set(
            refs["commits"]
                .as_array()
                .map(|arr| arr.iter().take(40).cloned().collect())
                .unwrap_or_default(),
        );
        ui.review_state.log_has_more.set(true);
        ui.review_state
            .compare_data
            .set(fixtures::git_workdir_compare());
        ui.review_state.base_ref.set("HEAD".into());
        ui.review_state.compare_ref.set("UNCOMMITTED".into());
        ui.review_state
            .commit_summary
            .set("feat(review): add working tree stage & commit controls".into());
        let scene = std::env::var("CANBAN_GALLERY_SCENE").unwrap_or_default();
        if scene == "review-uncommitted" {
            let st = ui.review_state;
            st.checkout_cwd.set("/preview/worktrees/card-1".into());
            st.refs_data.update(|v| {
                v["cwd"] = json!("/preview/worktrees/card-1");
                v["related_card_id"] = json!("card-1");
            });
            let mut data = fixtures::git_workdir_compare();
            let mut extra = data["files"][0].clone();
            extra["section"] = json!("unstaged");
            extra["patch"] = json!("@@ -1 +1 @@\n-index version\n+working directory version");
            data["files"].as_array_mut().unwrap().push(extra);
            data["status_files"][0]["unstaged"] = json!(true);
            data["status_files"][0]["worktree_code"] = json!("M");
            st.refs_data.update(|v| {
                v["status_files"] = data["status_files"].clone();
                v["unstaged_count"] = json!(3);
            });
            let prepared = review::cache::ReadValue::new(data.clone());
            st.prepared_lines.set(prepared.lines);
            st.prepared_hunks.set(prepared.hunks);
            st.compare_data.set(data);
        }
        if matches!(scene.as_str(), "review-file-list" | "review-copy-error") {
            let st = ui.review_state;
            let (mut refs, compare) = fixtures::git_file_list_showcase();
            refs["commits"] = ui
                .review_state
                .refs_data
                .with_untracked(|v| v["commits"].clone());
            st.refs_data.set(refs);
            let prepared = review::cache::ReadValue::new(compare);
            review::apply_compare(ui, &prepared);
            if scene == "review-copy-error" {
                ui.operation_error.set(
                    "Push rejected: remote contains work that you do not have locally (run git pull --rebase before pushing)"
                        .into(),
                );
            }
        }
        if scene == "review-async" {
            let st = ui.review_state;
            set_interval(std::time::Duration::from_millis(800), move || {
                let loading = !st.refs_loading.get_untracked();
                st.refs_loading.set(loading);
                st.log_loading.set(loading);
                st.refs_data
                    .update(|v| v["ahead"] = json!(if loading { 2 } else { 1 }));
                st.log_commits.update(|v| {
                    if v.len() > 1 {
                        v.rotate_left(1);
                    }
                });
            });
        }
        if scene == "review-refresh" {
            let st = ui.review_state;
            set_interval(std::time::Duration::from_millis(800), move || {
                batch(|| {
                    let loading = !st.compare_loading.get_untracked();
                    st.refs_loading.set(loading);
                    st.compare_loading.set(loading);
                    // Unrelated snapshot changes must not remount the code view.
                    ui.snapshot.update(|s| {
                        s.projects[0].name = if loading {
                            "Refresh fixture"
                        } else {
                            "Gallery"
                        }
                        .into()
                    });
                });
            });
        }
        if scene == "review-large-diff" {
            let mut data = fixtures::git_workdir_compare();
            let patch = "@@ -1,200 +1,200 @@\n".to_owned() + &"-old line\n+new line\n".repeat(200);
            let long_patch =
                "@@ -1,1200 +1,1200 @@\n".to_owned() + &"+new line in large file\n".repeat(1200);
            let mut files: Vec<serde_json::Value> = vec![
                json!({
                    "filename": "src/new_feature.rs",
                    "status": "added",
                    "additions": 1200,
                    "deletions": 0,
                    "patch": long_patch,
                }),
                json!({
                    "filename": "Cargo.lock",
                    "status": "modified",
                    "additions": 120,
                    "deletions": 80,
                    "patch": patch,
                }),
            ];
            files.extend((2..60).map(|i| {
                json!({
                    "filename": format!("src/module-{i}.rs"),
                    "status": "modified",
                    "additions": 200,
                    "deletions": 200,
                    "patch": patch,
                })
            }));
            data["files"] = json!(files);
            let prepared = review::cache::ReadValue::new(data.clone());
            review::apply_compare(ui, &prepared);
            ui.review_state
                .compare_ref
                .set("feat/diff-workbench".into());
        }
        if scene == "review-context-expand" {
            let data = fixtures::git_context_expand_compare();
            let prepared = review::cache::ReadValue::new(data.clone());
            ui.review_state.prepared_lines.set(prepared.lines);
            ui.review_state.prepared_hunks.set(prepared.hunks);
            ui.review_state.compare_data.set(data);
            ui.review_state.base_ref.set("main".into());
            ui.review_state
                .compare_ref
                .set("feat/diff-context-expand".into());
        }
        ui.page.set("review".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("schedules") {
        canban_ui::frame::configure_window_chrome();
        let (snapshot, draft) = fixtures::schedules();
        ui.snapshot.set(snapshot);
        ui.select_project("gallery-project".into());
        ui.workflows.drafts.update(|d| {
            d.insert("gallery-project".into(), draft);
        });
        canban_ui::schedules::open(ui, None, None);
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("card-scheduled") {
        canban_ui::frame::configure_window_chrome();
        let (snapshot, draft) = fixtures::schedules();
        ui.snapshot.set(snapshot);
        ui.select_project("gallery-project".into());
        ui.workflows.drafts.update(|d| {
            d.insert("gallery-project".into(), draft);
        });
        ui.open_card("card-5".into());
        return canban_ui::frame::screen(ui).into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("assignee-picker") {
        return assignee_picker_scene().into_element();
    }
    if std::env::var("CANBAN_GALLERY_SCENE").as_deref() == Ok("motion") {
        ui.page.set("board".into());
        return view()
            .flex_1()
            .min_h(px(0.))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .p_2()
                    .child(action("Open first", Variant::Quiet, move |_| {
                        ui.open_card("card-1".into())
                    }))
                    .child(action("Open second", Variant::Quiet, move |_| {
                        ui.open_card("card-2".into())
                    }))
                    .child(action("Close Card", Variant::Quiet, move |_| {
                        ui.close_card()
                    }))
                    .child(action("Terminals", Variant::Quiet, move |_| {
                        ui.navigate("terminals")
                    }))
                    .child(action("Board", Variant::Quiet, move |_| {
                        ui.navigate("board")
                    }))
                    .child(action("Reverse in 80ms", Variant::Quiet, move |_| {
                        let was_open = ui.page.get_untracked() == "card";
                        ui.page.set(if was_open { "board" } else { "card" }.into());
                        ui.card.set("card-1".into());
                        set_timeout(std::time::Duration::from_millis(80), move || {
                            ui.page.set(if was_open { "card" } else { "board" }.into());
                        });
                    }))
                    .child(action("Reduce motion", Variant::Quiet, move |_| {
                        reduced_motion.set(!reduced_motion.get_untracked())
                    }))
                    .child(action("Quick Open", Variant::Quiet, move |_| {
                        ui.quick_open.set(true)
                    }))
                    .child(action("Narrow / wide", Variant::Quiet, move |_| {
                        constrained.set(!constrained.get_untracked())
                    })),
            )
            .child(
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .max_w(move || px(if constrained.get() { 720. } else { 10000. }))
                    .child(canban_ui::frame::screen(ui)),
            )
            .into_element();
    }
    if let Ok(env_scene) = std::env::var("CANBAN_GALLERY_SCENE")
        && mobile::SCENES.iter().any(|&(slug, _)| slug == env_scene)
    {
        mobile::apply_scene(ui, mobile_state, &env_scene);
        return mobile::viewport_wrapper(ui, mobile_state, mobile_viewport).into_element();
    }

    view()
        .flex_1()
        .min_h(px(0.0))
        .bg(BACKGROUND)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .p_3()
                .gap_2()
                .bg(SURFACE)
                .child(label("Canban Gallery"))
                .child(action("Chats (* Chief)", Variant::Primary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats(ui, false);
                    ui.chats
                        .chief_filter
                        .set(canban_ui::chats::state::ChiefFilter::All);
                    canban_ui::files::sidebar::close(ui);
                    ui.page.set("chats".into());
                }))
                .child(action("Chats · Needs You", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats(ui, false);
                    ui.chats
                        .chief_filter
                        .set(canban_ui::chats::state::ChiefFilter::NeedsYou);
                    canban_ui::files::sidebar::close(ui);
                    ui.page.set("chats".into());
                }))
                .child(action("Chats · Workbench", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats(ui, false);
                    canban_ui::files::sidebar::open_tab(
                        ui,
                        canban_ui::files::sidebar::WorkbenchTab::Board,
                    );
                    ui.page.set("chats".into());
                }))
                .child(action("Chats · Conflict", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats(ui, true);
                    canban_ui::files::sidebar::close(ui);
                    ui.page.set("chats".into());
                }))
                .child(action("Chats · Streaming", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats_streaming(ui);
                    ui.chats
                        .chief_filter
                        .set(canban_ui::chats::state::ChiefFilter::All);
                    canban_ui::files::sidebar::close(ui);
                    ui.page.set("chats".into());
                }))
                .child(action("Chats · Onboarding", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats_onboarding(ui);
                    ui.chats
                        .chief_filter
                        .set(canban_ui::chats::state::ChiefFilter::All);
                    canban_ui::files::sidebar::close(ui);
                    ui.page.set("chats".into());
                }))
                .child(action("Chats · Bot Settings", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    fixtures::option_c_chats_bot_settings(ui);
                    ui.chats
                        .chief_filter
                        .set(canban_ui::chats::state::ChiefFilter::All);
                    canban_ui::files::sidebar::close(ui);
                    ui.page.set("chats".into());
                }))
                .child(action("Board workspace", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.card.set("card-1".into());
                    ui.page.set("card".into());
                }))
                .child(action("Board transitions", Variant::Secondary, move |_| {
                    scene.set("board-transitions".into());
                    ui.snapshot.set(fixtures::board_cards());
                    ui.select_project("gallery-project".into());
                    ui.card.set(String::new());
                    ui.page.set("board".into());
                }))
                .child(action("Overflowing Board", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::overflowing_board());
                    ui.select_project("gallery-project".into());
                    ui.page.set("board".into());
                }))
                .child(action("Deep Review (36)", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::deep_review_board());
                    ui.select_project("gallery-project".into());
                    ui.page.set("board".into());
                }))
                .child(action("Project activity", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::project_activity());
                    ui.select_project("gallery-project".into());
                }))
                .child(action("Card conversation", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    let (snap, events) = fixtures::conversation();
                    ui.snapshot.set(snap);
                    fixtures::seed_ui_timelines(ui, &events);
                    fixtures::seed_card_chat(ui, "card-1");
                    ui.open_card("card-1".into());
                }))
                .child(action("Card Terminals", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace_with_card_terminals());
                    ui.open_card_with_terminal("card-2".into(), None);
                }))
                .child(action("Card + Live Terminal", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    let (snap, events) = fixtures::conversation();
                    ui.snapshot.set(snap);
                    fixtures::seed_ui_timelines(ui, &events);
                    ui.open_card_with_terminal("card-1".into(), None);
                }))
                .child(action("Activity Popover", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::overview());
                    ui.page.set("board".into());
                    canban_ui::overview::toggle(ui);
                }))
                .child(action("Git Compare", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.card.set(String::new());
                    ui.review.set(None);
                    let refs = fixtures::git_refs();
                    ui.review_state.mode.set("git".into());
                    ui.review_state.refs_data.set(refs.clone());
                    ui.review_state.log_branch.set("feat/diff-workbench".into());
                    ui.review_state.log_commits.set(
                        refs["commits"].as_array().cloned().unwrap_or_default(),
                    );
                    ui.review_state.compare_data.set(fixtures::git_compare());
                    ui.review_state.base_ref.set("main".into());
                    ui.review_state.compare_ref.set("feat/diff-workbench".into());
                    ui.page.set("review".into());
                }))
                .child(action("Diff Context Expand", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.card.set(String::new());
                    ui.review.set(None);
                    let refs = fixtures::git_refs();
                    let data = fixtures::git_context_expand_compare();
                    let prepared = review::cache::ReadValue::new(data.clone());
                    ui.review_state.mode.set("git".into());
                    ui.review_state.refs_data.set(refs.clone());
                    ui.review_state.log_branch.set("feat/diff-workbench".into());
                    ui.review_state.log_commits.set(
                        refs["commits"].as_array().cloned().unwrap_or_default(),
                    );
                    ui.review_state.prepared_lines.set(prepared.lines);
                    ui.review_state.prepared_hunks.set(prepared.hunks);
                    ui.review_state.compare_data.set(data);
                    ui.review_state.base_ref.set("main".into());
                    ui.review_state.compare_ref.set("feat/diff-context-expand".into());
                    ui.page.set("review".into());
                }))
                .child(action("Git Commit Detail", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.card.set(String::new());
                    ui.review.set(None);
                    let refs = fixtures::git_refs();
                    ui.review_state.mode.set("git".into());
                    ui.review_state.refs_data.set(refs.clone());
                    ui.review_state.log_branch.set("feat/diff-workbench".into());
                    ui.review_state.log_commits.set(
                        refs["commits"].as_array().cloned().unwrap_or_default(),
                    );
                    ui.review_state.compare_data.set(fixtures::git_commit_compare());
                    ui.review_state.base_ref.set("c207c08~1".into());
                    ui.review_state
                        .compare_ref
                        .set("c207c08a91fe001234567890abcdef0123456789".into());
                    ui.review_state.range_backup.set(Some((
                        "git".into(),
                        "main".into(),
                        "feat/diff-workbench".into(),
                    )));
                    ui.page.set("review".into());
                }))
                .child(action("Git Working Tree", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.card.set(String::new());
                    ui.review.set(None);
                    let refs = fixtures::git_refs();
                    ui.review_state.mode.set("git".into());
                    ui.review_state.refs_data.set(refs.clone());
                    ui.review_state.log_branch.set("feat/diff-workbench".into());
                    ui.review_state.log_commits.set(
                        refs["commits"].as_array().cloned().unwrap_or_default(),
                    );
                    ui.review_state.compare_data.set(fixtures::git_workdir_compare());
                    ui.review_state.base_ref.set("HEAD".into());
                    ui.review_state.compare_ref.set("UNCOMMITTED".into());
                    ui.page.set("review".into());
                }))
                .child(action("Git File List & Tooltips", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.card.set(String::new());
                    ui.review.set(None);
                    let (refs, compare) = fixtures::git_file_list_showcase();
                    ui.review_state.mode.set("git".into());
                    ui.review_state.refs_data.set(refs.clone());
                    ui.review_state.log_branch.set("feat/diff-workbench".into());
                    ui.review_state.log_commits.set(
                        refs["commits"].as_array().cloned().unwrap_or_default(),
                    );
                    let prepared = review::cache::ReadValue::new(compare);
                    review::apply_compare(ui, &prepared);
                    ui.review_state.base_ref.set("HEAD".into());
                    ui.review_state.compare_ref.set("UNCOMMITTED".into());
                    ui.page.set("review".into());
                }))
                .child(action("Review delivery", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.card.set("card-1".into());
                    ui.review_state.mode.set("card_local".into());
                    ui.review_state.base_ref.set("main".into());
                    ui.review_state.compare_ref.set("canban/gallery/1".into());
                    ui.review.set(Some(fixtures::review()));
                    ui.page.set("review".into());
                }))
                .child(action("Delivered receipt", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let mut snapshot = fixtures::workspace();
                    snapshot.cards[0].delivery = Some(canban_types::Delivery {
                        target_branch: "main".into(),
                        commit: "91ab162fe5e5b9".into(),
                        merged_at: canban_types::now(),
                        request_key: "gallery-delivery".into(),
                    });
                    ui.snapshot.set(snapshot);
                    ui.card.set("card-1".into());
                    ui.review_state.mode.set("card_local".into());
                    ui.review.set(None);
                    ui.page.set("review".into());
                }))
                .child(action("Append reply", Variant::Quiet, move |_| {
                    ui.card_timelines.update(|timelines| {
                        let entry = timelines.entry("card-1".into()).or_default();
                        let mut event = fixtures::timeline();
                        event.sequence = entry.events.iter().map(|e| e.sequence).max().unwrap_or(0) + 1;
                        event.id = format!("new-{}", event.sequence);
                        event.card_id = "card-1".into();
                        event.kind = "comment.replied".into();
                        event.actor = "agent:developer".into();
                        event.message = "New reply arrived while you were reading.\n\nContinue from your current position, or jump to latest.".into();
                        entry.highwater = entry.highwater.max(event.sequence);
                        entry.oldest_seq.get_or_insert(event.sequence);
                        entry.initialized = true;
                        entry.events.push(event);
                    });
                }))
                .child(action("Reply in 5s", Variant::Quiet, move |_| {
                    set_timeout(std::time::Duration::from_secs(5), move || {
                        ui.card_timelines.update(|timelines| {
                            let entry = timelines.entry("card-1".into()).or_default();
                            let mut event = fixtures::timeline();
                            event.sequence = entry.events.iter().map(|e| e.sequence).max().unwrap_or(0) + 1;
                            event.id = format!("delayed-{}", event.sequence);
                            event.card_id = "card-1".into();
                            event.kind = "comment.replied".into();
                            event.message = "**Background reply**: editor focus, selection and undo should survive.".into();
                            entry.highwater = entry.highwater.max(event.sequence);
                            entry.oldest_seq.get_or_insert(event.sequence);
                            entry.initialized = true;
                            entry.events.push(event);
                        });
                    });
                }))
                .child(action("Overview", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::overview());
                    ui.page.set("overview".into());
                }))
                .child(action("Terminals", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::terminal_workspace());
                    let mut profiles=canban_types::Config::default().profiles;
                    for p in &mut profiles {p.argv=Some(vec!["fixture-agent".into()]);p.resume_argv=Some(vec!["fixture-agent".into(),"--resume".into(),"{session_id}".into()]);}
                    ui.profiles.set(profiles);
                    ui.navigate("terminals");
                    ui.terminal_sidebar.set(true);
                    ui.open_terminal(canban_types::Conversation::key(
                        "overview-card-2",
                        &canban_types::Config::default().profiles[0].id,
                    ));
                }))
                .child(action("Many Terminal Tabs", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::terminal_many_tabs());
                    ui.navigate("terminals");
                    ui.terminal_sidebar.set(true);
                    ui.open_terminal("gallery-overflow-shell-12".into());
                }))
                .child(action("Close Running Agent?", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let mut s = fixtures::terminal_workspace();
                    for a in s.terminals.iter_mut().filter_map(|t| t.agent.as_mut()) {
                        if a.card_id == "overview-card-2" {
                            a.observed = Some(json!({"state":"live","status":{"state":"working"}}));
                            a.connection_state = "connected".into();
                            a.lifecycle.observed_at = Some(canban_types::now());
                        }
                    }
                    ui.snapshot.set(s);
                    ui.navigate("terminals");
                    ui.terminal_sidebar.set(true);
                    let id = canban_types::Conversation::key(
                        "overview-card-2",
                        &canban_types::Config::default().profiles[0].id,
                    );
                    ui.open_terminal(id.clone());
                    canban_ui::terminals::close_tab(ui, &id);
                }))
                .child(action("Idle & Attention Terminals",Variant::Secondary,move |_|{
                    let mut snapshot=fixtures::terminal_workspace();
                    for card in &mut snapshot.cards {card.human_gate=None;card.attention=None;}
                    for (idx, a) in snapshot.terminals.iter_mut().filter_map(|t| t.agent.as_mut()).enumerate() {
                        if a.terminal.is_some() && !a.finished() {
                            a.state = if idx == 0 { "running".into() } else { "completed".into() };
                            let status = if idx == 0 { "idle" } else { "done" };
                            a.observed=Some(json!({"state":"live","turn":1,"status":{"state":status}}));
                            a.connection_state="connected".into();
                            a.lifecycle.observed_at=Some(canban_types::now());
                            a.lifecycle.last_interaction_at=None;
                        }
                    }
                    ui.snapshot.set(snapshot);ui.terminal_tabs.set(Vec::new());ui.terminal_selection.set(String::new());
                    ui.navigate("terminals");scene.set("workspace".into());
                }))
                .child(action("Managed & Reclaim", Variant::Secondary, move |_| {
                    let snapshot = fixtures::terminal_managed_reclaim();
                    let soon_id = snapshot
                        .reclaim_status
                        .iter()
                        .find(|r| r.reclaiming_soon)
                        .map(|r| r.terminal_id.clone())
                        .unwrap_or_default();
                    ui.snapshot.set(snapshot);
                    ui.open_terminal(soon_id);
                    scene.set("workspace".into());
                }))
                .child(action("Quick Open", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::search());
                    ui.card.set(String::new());
                    ui.page.set("board".into());
                    ui.show_search(false);
                }))
                .child(action("Empty Board", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(Default::default());
                    ui.select_project(String::new());
                }))
                .child(action("Long Project", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let mut snapshot = fixtures::workspace();
                    snapshot.projects[0].name = "Canban · 中文架构与一个足够长的项目名称 · Context and workflow decisions across the workspace".into();
                    ui.snapshot.set(snapshot);
                    ui.select_project("gallery-project".into());
                }))
                .child(action("Scheduling", Variant::Quiet, move |_| {
                    scene.set("scheduling".into());
                }))
                .child(action("Update available",Variant::Quiet,move |_|{scene.set("workspace".into());ui.update_busy.set(false);ui.update.set(json!({"build":canban_updater::Build::current(),"state":{"phase":"available","available":{"manifest":{"version":"20261110-3"}}}}));}))
                .child(action("Update downloading",Variant::Quiet,move |_|{scene.set("workspace".into());ui.update_busy.set(false);ui.update.set(json!({"build":canban_updater::Build::current(),"state":{"phase":"downloading","progress":42,"available":{"manifest":{"version":"20261110-3"}}}}));ui.open_settings_section("updates");}))
                .child(action("Update failed",Variant::Quiet,move |_|{scene.set("workspace".into());ui.update_busy.set(false);ui.update.set(json!({"build":canban_updater::Build::current(),"state":{"phase":"error","error":"Update download timed out after 30s without data","available":{"manifest":{"version":"20261110-3"}}}}));ui.open_settings_section("updates");}))
                .child(action("Archived Cards", Variant::Quiet, move |_| {
                    ui.snapshot.set(fixtures::archive());ui.project.set("gallery-project".into());ui.card.set(String::new());ui.page.set("archive".into());scene.set("workspace".into());
                }))
                .child(action("Card states", Variant::Quiet, move |_| {
                    scene.set("workspace".into());ui.snapshot.set(fixtures::board_cards());ui.card.set(String::new());ui.page.set("board".into());
                }))
                .child(action("Card states · Card open", Variant::Quiet, move |_| {
                    scene.set("workspace".into());ui.snapshot.set(fixtures::board_cards());ui.card.set("card-2".into());ui.page.set("card".into());
                }))
                .child(action("Column automations", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::automation_board());
                    ui.card.set(String::new());
                    ui.page.set("board".into());
                }))
                .child(action("Card advance", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let mut snap = fixtures::automation_board();
                    snap.workflow_runs.clear();
                    snap.terminals.clear();
                    if let Some(card) = snap.cards.iter_mut().find(|c| c.id == "card-1") {
                        card.stage = "backlog".into();
                    }
                    ui.snapshot.set(snap);
                    ui.card.set("card-1".into());
                    ui.page.set("card".into());
                }))
                .child(action("Usage fixtures", Variant::Quiet, move |_| {
                    ui.usage.set(json!({"updated_at":canban_types::now(),"readings":[{"provider":"codex","auth":"present","account":"demo@example.invalid","windows":[{"name":"Session","used":22,"resets_at":chrono::DateTime::from_timestamp((canban_types::now()/1000+5*86400) as i64,0).unwrap().to_rfc3339()}]},{"provider":"claude","auth":"present","account":"other@example.invalid","stale":true,"error":"HTTP 429","windows":[{"name":"Weekly","used":68,"resets_at":chrono::DateTime::from_timestamp((canban_types::now()/1000+7*86400) as i64,0).unwrap().to_rfc3339()}]}]}));
                }))
                .child(action("No signed-in providers", Variant::Quiet, move |_| {ui.usage.set(json!({"readings":[]}));}))
                .child(action("New Project", Variant::Quiet, move |_| {
                    let mut snapshot = fixtures::workspace();
                    let default_raw = canban_workflow_engine::source::encode(
                        &canban_workflow_engine::source::default_document(
                            "delivery:gallery-project",
                            canban_types::WorkspaceSettings::default(),
                        ),
                    )
                    .unwrap();
                    snapshot
                        .workflow_templates
                        .push(canban_types::WorkflowTemplate {
                            id: canban_types::DEFAULT_WORKFLOW_TEMPLATE_ID.into(),
                            name: "Default".into(),
                            source_project_name: Some("Canban".into()),
                            sources: vec![canban_types::WorkflowTemplateFile {
                                filename: "development.yaml".into(),
                                source: default_raw,
                            }],
                            updated_at: canban_types::now(),
                        });
                    ui.snapshot.set(snapshot);
                    scene.set("new-project-detected".into());
                }))
                .child(action("GitHub Repo · Auto-linked", Variant::Quiet, move |_| {
                    let mut snapshot = fixtures::workspace();
                    snapshot.projects[0].github = Some(canban_types::GitHubSource {
                        pr_intake: canban_types::GitHubPrIntake::Off,
                        authors: vec![],
                        labels: vec![],
                        include_drafts: false,
                        paused: false,
                        repository: "jjyr/canban".into(),
                        repository_id: 1,
                        generation: "gallery".into(),
                        intake: canban_types::GitHubIntake::Off,
                        synced_at: Some(canban_types::now()),
                        error: None,
                    });
                    snapshot.projects[0].detected_github = Some(canban_types::DetectedGitHub {
                        repository: "jjyr/canban".into(),
                        remote: "origin".into(),
                    });
                    scene.set("workspace".into());
                    ui.snapshot.set(snapshot);
                    ui.select_project("gallery-project".into());
                    ui.navigate("github-repository");
                }))
                .child(action("GitHub Repo · Disconnected", Variant::Quiet, move |_| {
                    let mut snapshot = fixtures::workspace();
                    snapshot.projects[0].github = None;
                    snapshot.projects[0].github_disconnected = true;
                    snapshot.projects[0].detected_github = Some(canban_types::DetectedGitHub {
                        repository: "jjyr/canban".into(),
                        remote: "origin".into(),
                    });
                    scene.set("workspace".into());
                    ui.snapshot.set(snapshot);
                    ui.select_project("gallery-project".into());
                    ui.navigate("github-repository");
                }))
                .child(action("New Card", Variant::Quiet, move |_| {
                    let mut snapshot=fixtures::workspace();
                    snapshot.projects[0].github=Some(canban_types::GitHubSource { pr_intake:Default::default(),authors:vec![],labels:vec![],include_drafts:false,paused:false,repository:"jjyr/canban".into(),repository_id:1,generation:"gallery".into(),intake:canban_types::GitHubIntake::All,synced_at:None,error:None });
                    scene.set("workspace".into());ui.snapshot.set(snapshot);ui.new_card();
                }))
                .child(action("Today Inbox", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    fixtures::daily_inbox(ui, false);
                }))
                .child(action("Inbox · GitHub Stack", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    fixtures::daily_inbox(ui, true);
                }))
                .child(action("GitHub Account", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    fixtures::daily_inbox(ui, false);
                    ui.navigate("github-account");
                }))
                .child(action("GitHub Card",Variant::Quiet,move |_|{
                    let mut snapshot=fixtures::workspace();
                    let source=canban_types::GitHubIssueRef{repository:"jjyr/canban".into(),repository_id:1,issue_id:186,number:186,url:"https://github.com/jjyr/canban/issues/186".into()};
                    snapshot.cards[0].id="github-card".into();
                    snapshot.cards[0].content=canban_types::CardContent::GitHubIssue{source:source.clone()};
                    snapshot.github_issues.push(canban_types::GitHubIssueSnapshot{assignees:vec![],id:"gallery-issue".into(),project_id:"gallery-project".into(),source,title:"Improve search".into(),body:"## Remote issue\nPreserve context when searching.".into(),state:"open".into(),author_id:1,author_login:"jjyr".into(),labels:vec![],updated_at:"2026-11-09".into(),synced_at:0,pr_head_sha:None,pr_checks:None});
                    ui.snapshot.set(snapshot);scene.set("workspace".into());ui.open_card("github-card".into());
                }))
                .child(action("Settings", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.navigate("settings");
                }))
                .child(action("Settings · Agents", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.open_settings_section("agents");
                }))
                .child(action("Settings · Storage", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.open_settings_section("storage");
                }))
                .child(action("Archive Project", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.set(fixtures::workspace());
                    ui.select_project("gallery-project".into());
                    ui.page.set("board".into());
                    ui.project_archive_confirm.set(Some("gallery-project".into()));
                }))
                .child(action("Env & Secrets", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.snapshot.update(|snap| {
                        snap.global_env = fixtures::env_meta_map()
                            .into_iter()
                            .filter(|(_, m)| !m.is_unset())
                            .collect();
                    });
                    ui.open_settings_section("environment");
                }))
                .child(action("Multi-host · Online", Variant::Quiet, move |_| {
                    let (snap, hosts) = fixtures::multi_host_workspace(false);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.select_project("remote-linux-core".into());
                    scene.set("workspace".into());
                    ui.navigate("board");
                    canban_ui::hosts::toggle_popover(ui);
                }))
                .child(action("Multi-host · Offline Cache", Variant::Quiet, move |_| {
                    let (snap, hosts) = fixtures::multi_host_workspace(true);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.select_project("remote-linux-core".into());
                    scene.set("workspace".into());
                    canban_ui::hosts::close_overlays(ui);
                    ui.navigate("board");
                }))
                .child(action("Multi-host · Offline Edits", Variant::Quiet, move |_| {
                    let (mut snap, mut hosts) = fixtures::multi_host_workspace(true);
                    if let Some(h) = hosts.iter_mut().find(|h| h.id == "home-linux") {
                        h.pending_mutations = 2;
                        h.sync_conflicts = 1;
                        snap.host_summaries.insert(h.id.clone(), h.clone());
                    }
                    let mut draft_card = snap
                        .cards
                        .iter()
                        .find(|c| c.project_id == "remote-linux-core")
                        .expect("remote card")
                        .clone();
                    draft_card.id = "local-draft-card".into();
                    draft_card.number = 0;
                    draft_card.title = "Drafted offline".into();
                    draft_card.body = "Created while Home Linux was unreachable.".into();
                    snap.entity_hosts
                        .insert(draft_card.id.clone(), "home-linux".into());
                    snap.pending_sync
                        .insert(draft_card.id.clone(), canban_types::SyncMark::Pending);
                    snap.pending_sync
                        .insert("remote-card-1".into(), canban_types::SyncMark::Conflict);
                    snap.cards.push(draft_card);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.select_project("remote-linux-core".into());
                    scene.set("workspace".into());
                    canban_ui::hosts::close_overlays(ui);
                    ui.navigate("board");
                }))
                .child(action("Multi-host · Sync Issues", Variant::Quiet, move |_| {
                    let (mut snap, mut hosts) = fixtures::multi_host_workspace(true);
                    if let Some(h) = hosts.iter_mut().find(|h| h.id == "home-linux") {
                        h.pending_mutations = 2;
                        h.sync_conflicts = 1;
                        snap.host_summaries.insert(h.id.clone(), h.clone());
                    }
                    snap.pending_sync
                        .insert("remote-card-1".into(), canban_types::SyncMark::Conflict);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.sync_preview.set(fixtures::sync_preview_items());
                    ui.select_project("remote-linux-core".into());
                    scene.set("workspace".into());
                    ui.navigate("board");
                    canban_ui::hosts::open_sync_modal(ui);
                }))
                .child(action("Multi-host · API Mismatch", Variant::Quiet, move |_| {
                    let (mut snap, mut hosts) = fixtures::multi_host_workspace(false);
                    if let Some(h) = hosts.iter_mut().find(|h| h.id == "home-linux") {
                        h.connection = canban_types::HostConnectionState::ApiMismatch {
                            server_api: canban_updater::DESKTOP_API.saturating_sub(2),
                            app_api: canban_updater::DESKTOP_API,
                            version: "20261115-2".into(),
                        };
                        snap.host_summaries.insert(h.id.clone(), h.clone());
                    }
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.select_project("remote-linux-core".into());
                    scene.set("workspace".into());
                    ui.navigate("board");
                    canban_ui::hosts::toggle_popover(ui);
                }))
                .child(action("Multi-host · Updating", Variant::Quiet, move |_| {
                    let (mut snap, mut hosts) = fixtures::multi_host_workspace(false);
                    if let Some(h) = hosts.iter_mut().find(|h| h.id == "home-linux") {
                        h.connection = canban_types::HostConnectionState::Updating {
                            version: "20261116-1".into(),
                        };
                        snap.host_summaries.insert(h.id.clone(), h.clone());
                    }
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.select_project("remote-linux-core".into());
                    scene.set("workspace".into());
                    ui.navigate("board");
                    canban_ui::hosts::toggle_popover(ui);
                }))
                .child(action("Connect Machine", Variant::Quiet, move |_| {
                    let (snap, hosts) = fixtures::multi_host_workspace(false);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    scene.set("workspace".into());
                    ui.navigate("board");
                    canban_ui::hosts::open_connect_modal(ui);
                }))
                .child(action("Multi-host · Paired Devices", Variant::Quiet, move |_| {
                    let (snap, hosts) = fixtures::multi_host_workspace(false);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.paired_devices_preview.set(Some(fixtures::paired_devices_preview()));
                    scene.set("workspace".into());
                    canban_ui::hosts::open_host_settings(ui, "local".into(), "hosts");
                }))
                .child(action("Diagnostics", Variant::Quiet, move |_| {
                    let (snap, hosts) = fixtures::multi_host_workspace(false);
                    ui.discovery.set(fixtures::discovery_catalog());
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    scene.set("workspace".into());
                    canban_ui::hosts::open_host_settings(ui, "home-linux".into(), "diagnostics");
                    canban_ui::diagnostics::refresh_diagnostics(ui);
                }))
                .child(action("Insights", Variant::Quiet, move |_| {
                    let (snap, events) = fixtures::insights();
                    ui.snapshot.set(snap);
                    ui.insights.preview_loading.set(false);
                    ui.insights.loading.set(false);
                    ui.insights.events.set(std::rc::Rc::new(events));
                    ui.insights
                        .activity
                        .set(std::rc::Rc::new(fixtures::insights_activity()));
                    ui.insights.anchor_ms.set(Some(fixtures::INSIGHTS_NOW));
                    ui.all_profiles.set(vec![
                        canban_types::Profile {
                            id: "developer".into(),
                            preset: Some("codex".into()),
                            model: Some("gpt-5.4".into()),
                            ..Default::default()
                        },
                        canban_types::Profile {
                            id: "reviewer".into(),
                            preset: Some("claude".into()),
                            model: Some("claude-sonnet-4-6".into()),
                            ..Default::default()
                        },
                        canban_types::Profile {
                            id: "planner".into(),
                            preset: Some("codex".into()),
                            model: Some("gpt-5.4".into()),
                            ..Default::default()
                        },
                    ]);
                    ui.project.set("gallery-project".into());
                    ui.insights.scope_project.set(String::new());
                    scene.set("workspace".into());
                    ui.navigate("insights");
                }))
                .child(action("Insights · Loading", Variant::Quiet, move |_| {
                    let (snap, _) = fixtures::insights();
                    ui.snapshot.set(snap);
                    ui.insights.events.set(std::rc::Rc::new(Vec::new()));
                    ui.insights.activity.set(std::rc::Rc::new(
                        canban_ui::insights::model::ActivityInput::default(),
                    ));
                    ui.insights.anchor_ms.set(Some(fixtures::INSIGHTS_NOW));
                    ui.insights.preview_loading.set(true);
                    ui.insights.loading.set(true);
                    ui.project.set("gallery-project".into());
                    ui.insights.scope_project.set(String::new());
                    scene.set("workspace".into());
                    ui.navigate("insights");
                }))
                .child(action("Insights · Multi-host Offline", Variant::Quiet, move |_| {
                    let (mut snap, hosts) = fixtures::multi_host_workspace(true);
                    let (_, events) = fixtures::insights();
                    let mut activity = fixtures::insights_activity();
                    activity.host_totals.insert("local".into(), (1_800_000, 3_600_000));
                    snap.projects[0].id = "gallery-project".into();
                    ui.hosts.set(hosts);
                    ui.snapshot.set(snap);
                    ui.insights.preview_loading.set(false);
                    ui.insights.loading.set(false);
                    ui.insights.events.set(std::rc::Rc::new(events));
                    ui.insights.activity.set(std::rc::Rc::new(activity));
                    ui.insights.anchor_ms.set(Some(fixtures::INSIGHTS_NOW));
                    ui.project.set("gallery-project".into());
                    ui.insights.scope_project.set(String::new());
                    ui.insights.scope_host.set(String::new());
                    ui.insights
                        .unavailable_hosts
                        .set(vec![("Home Linux".into(), "Offline".into())]);
                    scene.set("workspace".into());
                    ui.navigate("insights");
                }))
                .child(action("Acknowledgements", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.open_settings_section("acknowledgements");
                }))
                .child(action("Agent Setup", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.navigate("agent-setup");
                }))
                .child(action("Project Agents", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let mut snapshot = fixtures::workspace();
                    snapshot.projects[0].agent_overrides.insert(
                        "developer".into(),
                        canban_types::ProjectAgentOverride {
                            agent: Some("agy".into()),
                            model: Some("orchestrator".into()),
                            effort: None,
                            orchestrator: Some(canban_types::OrchestratorConfig {
                                planner_model: Some("gemini-4-neon".into()),
                                planner_effort: Some("xhigh".into()),
                                worker_model: Some("gemini-4-hydrogen".into()),
                                worker_effort: Some("medium".into()),
                            }),
                        },
                    );
                    snapshot.projects[0].agent_overrides.insert(
                        "merger".into(),
                        canban_types::ProjectAgentOverride {
                            agent: None,
                            model: Some("gpt-5.4".into()),
                            effort: Some("low".into()),
                            orchestrator: None,
                        },
                    );
                    ui.snapshot.set(snapshot);
                    ui.select_project("gallery-project".into());
                    ui.navigate("project-agents");
                }))
                .child(action("Workflows", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let default_raw = canban_workflow_engine::source::encode(
                        &canban_workflow_engine::source::default_document(
                            "delivery:gallery-project",
                            canban_types::WorkspaceSettings::default(),
                        ),
                    )
                    .unwrap();
                    let plan_raw = include_str!("../workflows/plan-and-develop.yaml").to_string();
                    let mut draft = canban_ui::workflows::Draft {
                        base: json!({"revision":"gallery","sources":[
                            {"filename":"development.yaml","source":default_raw,"active":{"revision":1,"workflow_id":"delivery:gallery-project"}},
                            {"filename":"issue-planning.yaml","source":plan_raw,"active":{"revision":1,"workflow_id":"gallery-workflow"}}
                        ]}),
                        ..Default::default()
                    };
                    draft.sources.insert("development.yaml".into(), default_raw);
                    draft
                        .sources
                        .insert("issue-planning.yaml".into(), plan_raw);
                    draft.selected = "development.yaml".into();
                    ui.workflows.drafts.update(|d| {
                        d.insert(ui.project.get_untracked(), draft);
                    });
                    ui.workflows.section.set("workflows".into());
                    ui.navigate("workflows");
                }))
                .child(action("Schedules", Variant::Secondary, move |_| {
                    scene.set("workspace".into());
                    let (snapshot, draft) = fixtures::schedules();
                    ui.snapshot.set(snapshot);
                    ui.select_project("gallery-project".into());
                    ui.workflows.drafts.update(|d| {
                        d.insert("gallery-project".into(), draft);
                    });
                    canban_ui::schedules::open(ui, None, None);
                }))
                .child(action("Toast preview", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    ui.notify("Copied to clipboard");
                }))
                .child(action("Work location",Variant::Quiet,move |_|{scene.set("workspace".into());ui.navigate("project-location");}))
                .child(action("Worktree modal", Variant::Quiet, move |_| {
                    scene.set("workspace".into());
                    let mut preview_refs = fixtures::git_refs();
                    preview_refs["default_branch"] = serde_json::json!("develop");
                    preview_refs["sync_remote"] = serde_json::json!("upstream");
                    preview_refs["has_sync_remote"] = serde_json::json!(true);
                    preview_refs["branches"] = serde_json::json!([
                        {"name": "develop", "kind": "local", "short_sha": "c207c08", "is_current": false, "is_default": true},
                        {"name": "lsp-support", "kind": "local", "short_sha": "88aa112", "is_current": true, "is_default": false},
                        {"name": "upstream/develop", "kind": "remote", "short_sha": "c207c08", "is_current": false, "is_default": false},
                        {"name": "origin/develop", "kind": "remote", "short_sha": "9911ff0", "is_current": false, "is_default": false},
                    ]);
                    ui.review_state.refs_data.set(preview_refs);
                    let pid = ui.project.get_untracked();
                    ui.worktree_modal.set(Some(pid));
                }))
                .child(action("Controls", Variant::Quiet, move |_| {
                    scene.set("controls".into())
                }))
                .child(action("Assignee Picker", Variant::Quiet, move |_| {
                    scene.set("assignee-picker".into())
                }))
                .child(action("Startup POST", Variant::Quiet, move |_| {
                    scene.set("startup-checking".into())
                }))
                .child(action("Herdr setup", Variant::Quiet, move |_| {
                    scene.set("herdr-missing".into())
                }))
                .child(action("Narrow viewport", Variant::Quiet, move |_| {
                    constrained.set(true)
                }))
                .child(action("Full viewport", Variant::Quiet, move |_| {
                    constrained.set(false)
                }))
                .children(mobile::SCENES.iter().map(|&(slug, label_text)| {
                    action(label_text, Variant::Quiet, move |_| {
                        mobile::apply_scene(ui, mobile_state, slug);
                        scene.set(slug.into());
                    })
                })),
        )
        .child(dynamic(move || {
            if scene.get() == "scheduling" {
                return view()
                    .flex_1()
                    .p_5()
                    .child(canban_ui::components::scheduling::settings(ui))
                    .into_element();
            }
            if scene.get() == "controls" {
                return controls().into_element();
            }
            if scene.get() == "assignee-picker" {
                return assignee_picker_scene().into_element();
            }
            if scene.get() == "startup-checking" {
                return gallery_startup_post_fixture("startup-checking").into_element();
            }
            if scene.get() == "herdr-missing" {
                return gallery_herdr_setup_fixture(ui, "herdr-missing").into_element();
            }
            if scene.get() == "new-project-detected" {
                return canban_ui::projects::new_project_form(
                    ui,
                    "/Users/jjy/Workspace/canban".into(),
                    Some(canban_types::DetectedGitHub {
                        repository: "jjyr/canban".into(),
                        remote: "origin".into(),
                    }),
                )
                .into_element();
            }
            if scene.get().starts_with("mobile-") {
                return mobile::viewport_wrapper(ui, mobile_state, mobile_viewport).into_element();
            }
            let narrow_preview = constrained.get();
            let current_scene = scene.get();
            view()
                .flex_1()
                .w_full()
                .max_w(px(if narrow_preview { 720.0 } else { 10000.0 }))
                .min_h(px(0.0))
                .children(
                    (current_scene == "board-transitions")
                        .then(|| board_transitions_bar(ui, reduced_motion, reject_drop)),
                )
                .child(canban_ui::frame::screen(ui))
                .into_element()
        })).into_element()
}

fn main() {
    let app_id =
        std::env::var("CANBAN_GALLERY_APP_ID").unwrap_or_else(|_| "com.canban.gallery".into());
    canban_ui::platform::init_host(vec![nsh_base::registry()]);
    let size = (
        std::env::var("CANBAN_GALLERY_WIDTH")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1440),
        std::env::var("CANBAN_GALLERY_HEIGHT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(960),
    );
    let ok = canban_ui::platform::run_root::<Gallery>(app_id, "Canban Gallery", size);
    std::process::exit(if ok { 0 } else { 1 });
}
