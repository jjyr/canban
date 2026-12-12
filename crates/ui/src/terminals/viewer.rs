//! Selected conversation controls, retained context and one native attachment.
use super::*;
use crate::presenter::{SavedOutput, load_saved_output};
#[derive(Clone, PartialEq, Eq)]
struct ViewerContextModel {
    id: String,
    reasons: Vec<String>,
    archived: bool,
    instruction: String,
    run_number: u32,
    state: String,
    terminal: Option<String>,
    host_id: String,
    host_name: String,
    cwd: String,
    outcome: Option<(String, String)>,
}

fn context(ui: Ui) -> impl IntoElement {
    let model = computed(move || {
        let row = selected(ui)?;
        let att = row.agent()?;
        let host_id = current(ui)?.host_id;
        let outcome = ui.snapshot.with(|snapshot| {
            snapshot
                .reports
                .iter()
                .rev()
                .find(|r| r.terminal_id.as_deref() == row.outcome_terminal_id())
                .map(|report| (report.state.clone(), report.message.clone()))
        });
        Some(ViewerContextModel {
            id: row.id.clone(),
            reasons: row.reasons.iter().map(|r| r.message.clone()).collect(),
            archived: row.card.archived_at.is_some(),
            instruction: att.instruction.clone(),
            run_number: att.number,
            state: att.state.clone(),
            terminal: att.terminal.clone(),
            host_name: crate::hosts::host_name(ui, &host_id),
            host_id,
            cwd: att.cwd.clone(),
            outcome,
        })
    });
    dynamic(move || {
        let Some(m) = model.get() else {
            return view();
        };
        let mut body = view().gap_3();
        for reason in m.reasons {
            body = body.child(notice(reason, Tone::Attention));
        }
        if m.archived {
            body = body.child(notice(
                "Archived Card · restore it before starting or resuming an Agent.",
                Tone::Info,
            ));
        }
        let output_key = (m.host_id, m.id);
        let load_key = output_key.clone();
        body = body
            .child(label("Assignment"))
            .child(read_text(m.instruction))
            .child(label(format!(
                "Run {} · {} · {}",
                m.run_number,
                m.state,
                m.terminal.as_deref().unwrap_or("No terminal")
            )))
            .child(muted(format!("{} · {}", m.host_name, m.cwd)))
            .child(action("Read saved output", Variant::Quiet, move |_| {
                load_saved_output(ui, load_key.clone())
            }));
        if let Some((state, message)) = m.outcome {
            body = body
                .child(label("Saved outcome"))
                .child(read_text(format!("{state} · {message}")));
        }
        let output = computed(move || {
            ui.saved_outputs
                .with(|outputs| outputs.get(&output_key).map(|(_, output)| output.clone()))
        });
        body.child(dynamic(move || match output.get() {
            Some(SavedOutput::Loading) => view().child(muted("Loading…")),
            Some(SavedOutput::Ready(text)) => view().child(read_text(text)),
            Some(SavedOutput::Error(error)) => view().child(muted(error)),
            None => view(),
        }))
    })
}
pub fn embedded(ui: Ui, selected_id: Memo<String>) -> impl IntoElement {
    let in_terminals = computed(move || matches!(ui.page.get().as_str(), "terminals" | "terminal"));
    let active_entry = computed(move || {
        // Keep the retained Terminals shell free of an active native PTY viewer when off-page
        // so the Card split can own the sole active viewer without double-attaching.
        if !in_terminals.get() || !ui.is_pane_visible() {
            return None;
        }
        let id = selected_id.get();
        if id.is_empty() || ui.closing_terminals.with(|c| c.contains(&id)) {
            return None;
        }
        ui.terminal_entries
            .with(|rows| rows.iter().find(|e| e.saved.id == id).cloned())
    });
    let target = computed(move || {
        active_entry.get().and_then(|e| {
            if ui.terminal_in_other_pane(&e.saved.id) {
                return None;
            }
            e.live_binding_target()
        })
    });
    let binding_key = computed(move || {
        target.with(|t| {
            t.as_ref()
                .map(|t| (t.host_id.clone(), t.core_id.clone(), t.terminal.clone()))
        })
    });
    let has_live_target = computed(move || binding_key.with(Option::is_some));
    dynamic(move || {
        if !in_terminals.get() {
            return view()
                .flex_1()
                .min_h(px(0.))
                .bg(crate::utilities::terminal_bg_color)
                .into_element();
        }
        let placeholder = move || {
            let sel = selected_id.get();
            let has_entry = !sel.is_empty()
                && !ui.closing_terminals.with(|c| c.contains(&sel))
                && ui
                    .terminal_entries
                    .with(|rows| rows.iter().any(|e| e.saved.id == sel));
            view()
                .absolute()
                .inset_0()
                .bg(crate::utilities::terminal_bg_color)
                .p_5()
                .gap_3()
                .child(if has_entry {
                    view().gap_2().child(muted(move || {
                        let sel = selected_id.get();
                        ui.snapshot.with(|s| {
                            s.configuration_sessions
                                .iter()
                                .find(|c| c.id == sel)
                                .map(|c| c.error.clone().unwrap_or_else(|| format!("{}…", c.state)))
                                .or_else(|| {
                                    s.merge_batches.iter().find(|b| b.id == sel).map(|b| {
                                        b.error.clone().unwrap_or_else(|| format!("{}…", b.state))
                                    })
                                })
                                .or_else(|| {
                                    s.scheduled_runs.iter().find(|r| r.id == sel).map(|r| {
                                        r.error.clone().unwrap_or_else(|| format!("{}…", r.state))
                                    })
                                })
                                .or_else(|| {
                                    s.terminals.iter().find(|t| t.id == sel).and_then(|t| {
                                        t.runtime.as_ref().and_then(|r| r.error.clone()).or_else(
                                            || t.agent.as_ref().and_then(|a| a.error.clone()),
                                        )
                                    })
                                })
                                .unwrap_or_else(|| "Connecting…".into())
                        })
                    }))
                } else if !ui.snapshot_ready.get() {
                    view().child(muted("Connecting…"))
                } else {
                    let has_remote = ui.snapshot.with(|s| s.has_remote_hosts());
                    let mut row = view().flex_row().items_center().gap_2().child(
                        action("New terminal", Variant::Secondary, move |_| new_tab(ui))
                            .disabled(move || ui.pending.get()),
                    );
                    if has_remote {
                        row = row.child(
                            action("New on Machine ▾", Variant::Quiet, move |_| {
                                super::machine_menu(ui)
                            })
                            .disabled(move || ui.pending.get()),
                        );
                    }
                    row
                })
        };
        #[cfg(not(feature = "native-client"))]
        let terminal_el = {
            let _ = (&binding_key, &active_entry, &has_live_target, &target);
            view().size_full()
        };
        #[cfg(feature = "native-client")]
        let terminal_el = {
            let focus_req = move || canban_terminal::FocusRequest {
                ticket: ui.terminal_focus.get(),
                enabled: ui.pane_is_active()
                    && has_live_target.get()
                    && !ui.quick_open.get()
                    && ui.utility_popup.get().is_empty()
                    && !ui.native_modal.get()
                    && ui.terminal_rename.get().is_none()
                    && ui.terminal_close_confirm.get().is_none()
                    && ui.worktree_modal.get().is_none()
                    && ui.worktree_promote.get().is_none()
                    && ui.worktree_remove_confirm.get().is_none()
                    && ui.project_archive_confirm.get().is_none()
                    && ui.project_restore_modal.get().is_none(),
            };
            let status_fn = move || {
                target.with(|t| {
                    t.as_ref()
                        .map(|t| t.input_status.clone())
                        .unwrap_or_default()
                })
            };
            let notice_fn = move || {
                target.with(|t| {
                    t.as_ref()
                        .map(|t| t.notice_status.clone())
                        .unwrap_or_default()
                })
            };
            if !crate::backend::is_connected() {
                let is_showcase =
                    std::env::var("CANBAN_GALLERY_TERMINAL_PREVIEW").as_deref() == Ok("showcase");
                let preview_content = if is_showcase {
                    concat!(
                    "\x1b[38;2;226;154;59m╭────────────────────────────────────────────────────────────────────╮\x1b[0m\r\n",
                    "\x1b[38;2;226;154;59m│\x1b[0m \x1b[1;38;2;242;240;233mClaude Code\x1b[0m \x1b[38;2;140;138;130mv2.1.42 · opus-4-6\x1b[0m   \x1b[38;2;152;195;121m●\x1b[0m \x1b[38;2;166;164;155mbranch: feat/search-context\x1b[0m   \x1b[38;2;226;154;59m│\x1b[0m\r\n",
                    "\x1b[38;2;226;154;59m╰────────────────────────────────────────────────────────────────────╯\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;166;164;155m> Card #1: Improve search and preserve the user's context when jumping across\x1b[0m\r\n",
                    "\x1b[38;2;166;164;155m  projects and live terminals via Quick Open (⌘O).\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;152;195;121m●\x1b[0m \x1b[1;38;2;242;240;233mRead\x1b[0m(\x1b[38;2;166;164;155mcrates/ui/src/quick_open/model.rs\x1b[0m)\r\n",
                    "  \x1b[38;2;116;114;107m⎿  Read 184 lines · ranked() + recent_destinations scoring\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;152;195;121m●\x1b[0m \x1b[1;38;2;242;240;233mEdit\x1b[0m(\x1b[38;2;166;164;155mcrates/ui/src/quick_open/model.rs\x1b[0m)\r\n",
                    "  \x1b[38;2;116;114;107m⎿  Updated rank_candidate() to boost current project & preserve scroll anchor\x1b[0m\r\n",
                    "     \x1b[38;2;224;108;117m- let score = fuzzy_score(&candidate.fields, query)?;\x1b[0m\r\n",
                    "     \x1b[38;2;152;195;121m+ let base = fuzzy_score(&candidate.fields, query)?;\x1b[0m\r\n",
                    "     \x1b[38;2;152;195;121m+ let boost = context_boost(&candidate, active_project, recent);\x1b[0m\r\n",
                    "     \x1b[38;2;152;195;121m+ let score = base.saturating_sub(boost);\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;152;195;121m●\x1b[0m \x1b[1;38;2;242;240;233mEdit\x1b[0m(\x1b[38;2;166;164;155mcrates/ui/src/presenter.rs\x1b[0m)\r\n",
                    "  \x1b[38;2;116;114;107m⎿  Push previous destination into navigation stack before Quick Open jump\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;152;195;121m●\x1b[0m \x1b[1;38;2;242;240;233mBash\x1b[0m(\x1b[38;2;166;164;155mcargo run -p canban-sim -- corpus && mise run check\x1b[0m)\r\n",
                    "  \x1b[38;2;152;195;121m✓\x1b[0m \x1b[38;2;242;240;233mDST corpus:\x1b[0m \x1b[38;2;152;195;121m14/14 scenarios passed\x1b[0m \x1b[38;2;116;114;107m(0 invariant violations, 412ms)\x1b[0m\r\n",
                    "  \x1b[38;2;152;195;121m✓\x1b[0m \x1b[38;2;242;240;233mWorkspace check:\x1b[0m \x1b[38;2;152;195;121mfmt + compile clean\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;226;154;59m●\x1b[0m \x1b[1;38;2;242;240;233mBash\x1b[0m(\x1b[38;2;166;164;155mgit diff --stat && canban report --state completed --card #1\x1b[0m)\r\n",
                    "  \x1b[38;2;166;164;155mcrates/ui/src/quick_open/model.rs | 94 +++++++++++++++++++++++---\x1b[0m\r\n",
                    "  \x1b[38;2;166;164;155mcrates/ui/src/presenter.rs        | 42 +++++++++++-\x1b[0m\r\n",
                    "  \x1b[38;2;166;164;155mcrates/ui/src/quick_open.rs       | 39 ++++++++--\x1b[0m\r\n",
                    "  \x1b[38;2;116;114;107m3 files changed, \x1b[38;2;152;195;121m148 insertions(+)\x1b[38;2;116;114;107m, \x1b[38;2;224;108;117m27 deletions(-)\x1b[0m\r\n",
                    "\r\n",
                    "\x1b[38;2;226;154;59m❯\x1b[0m \x1b[38;2;166;164;155mRunning final check before posting PR #148 summary…\x1b[0m\r\n",
                )
                .to_owned()
                } else {
                    concat!(
                    "\x1b[1;36mCanban native Terminal\x1b[0m · Gallery preview (no Core connection)\r\n",
                    "Styles: \x1b[1mBold\x1b[0m · \x1b[3mItalic\x1b[0m · \x1b[4:3;58;2;255;105;97mCurly underline\x1b[0m · 世界 · ░▒▓█\r\n",
                    "Links : https://canban.dev · \x1b]8;;https://ghostty.org\x07libghostty-vt\x1b]8;;\x07\r\n",
                )
                .to_owned()
                };
                canban_terminal::TerminalView::preview(
                    preview_content,
                    crate::utilities::terminal_theme,
                    move || crate::utilities::terminal_font(ui),
                    focus_req,
                )
                .ui_command_keys(["k", "o", "n", "/", "i", "j", "t", "w", "[", "]", "{", "}"])
                .read_only(move || !is_showcase)
                .input_status(move || {
                    if is_showcase {
                        String::new()
                    } else {
                        status_fn()
                    }
                })
                .notice_status(notice_fn)
                .hidden(move || !has_live_target.get())
            } else {
                canban_terminal::TerminalView::live(
                    move || {
                        binding_key.with(|t| {
                            t.as_ref().map(|(host_id, core_id, terminal)| {
                                canban_terminal::LiveBinding {
                                    session_epoch: crate::terminals::host_connect_epoch(
                                        ui, host_id,
                                    ),
                                    host_id: host_id.clone(),
                                    config: crate::config_for_host(host_id),
                                    core_id: core_id.clone(),
                                    terminal: terminal.clone(),
                                    transport: crate::backend::terminal_transport(host_id),
                                }
                            })
                        })
                    },
                    crate::utilities::terminal_theme,
                    move || crate::utilities::terminal_font(ui),
                    focus_req,
                )
                .ui_command_keys(["k", "o", "n", "/", "i", "j", "t", "w", "[", "]", "{", "}"])
                .on_focus(move || ui.focus_pane())
                .on_file_link(move |link| {
                    if let Some(entry) = active_entry.get_untracked() {
                        crate::files::open_terminal_link(
                            ui,
                            crate::files::entry_scope(&entry, true),
                            link,
                        );
                    }
                })
                .read_only(move || target.with(|t| t.as_ref().is_none_or(|t| t.read_only)))
                .input_status(status_fn)
                .notice_status(notice_fn)
                .hidden(move || !has_live_target.get())
            }
        };
        view()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .bg(crate::utilities::terminal_bg_color)
            .child(terminal_el)
            .child(when(move || !has_live_target.get(), placeholder))
            .into_element()
    })
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let selected_id = computed(move || {
        if ui.narrow.get() && ui.terminal_sidebar.get() {
            String::new()
        } else {
            ui.terminal_selection.get()
        }
    });
    let has_target = computed(move || {
        let id = selected_id.get();
        !id.is_empty()
            && !ui.closing_terminals.with(|c| c.contains(&id))
            && ui.terminal_entries.with(|rows| {
                rows.iter()
                    .any(|e| e.saved.id == id && e.binding().is_some())
            })
    });
    view()
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .bg(crate::utilities::terminal_bg_color)
        .gap_0()
        .child(when(
            move || {
                let sel = ui.terminal_selection.get();
                ui.snapshot
                    .with(|s| s.configuration_sessions.iter().any(|c| c.id == sel))
            },
            move || {
                action("← Back to Workflows", Variant::Quiet, move |_| {
                    let sel = ui.terminal_selection.get_untracked();
                    if let Some(project) = ui.snapshot.with_untracked(|s| {
                        s.configuration_sessions
                            .iter()
                            .find(|c| c.id == sel)
                            .map(|c| c.project_id.clone())
                    }) {
                        ui.project.set(project);
                        ui.navigate("workflows");
                    }
                })
            },
        ))
        .child(when(
            move || {
                let sel = ui.terminal_selection.get();
                ui.snapshot
                    .with(|s| s.scheduled_runs.iter().any(|r| r.id == sel))
            },
            move || {
                action("← Back to Schedules", Variant::Quiet, move |_| {
                    let sel = ui.terminal_selection.get_untracked();
                    if let Some((project, sid)) = ui.snapshot.with_untracked(|s| {
                        s.scheduled_runs
                            .iter()
                            .find(|r| r.id == sel)
                            .map(|r| (r.project_id.clone(), r.schedule_id.clone()))
                    }) {
                        crate::schedules::open(ui, Some(project), Some(sid));
                    }
                })
            },
        ))
        .child(embedded(ui, selected_id))
        .child(when(
            move || ui.terminal_details.get() && has_target.get(),
            move || {
                scroll()
                    .h(px(220.))
                    .border_t_1()
                    .border_color(BORDER)
                    .child(
                        view()
                            .p_4()
                            .gap_2()
                            .child(action("Hide details", Variant::Quiet, move |_| {
                                ui.terminal_details.set(false);
                                ui.terminal_focus.update(|v| *v += 1);
                            }))
                            .child(context(ui)),
                    )
            },
        ))
}
