use super::inline::{desktop_elapsed_el, hairline_sep, inset_chip};
use super::inspector_board::feed_pill_status_dot;
use super::model::*;
use super::rpc::*;
use super::{render_worker_worktree_actions, resolve_worker_worktree};
use crate::chats::state;
use crate::presenter::Ui;
use canban_types::{AgentRunControlAction, AgentRunRecord, AgentRunStatus, ChildTranscriptItem};
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;

pub(super) fn render_inspector_transcript_tab(ui: Ui, thread_id: &str, is_swarm: bool) -> View {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let tid_footer = thread_id.to_owned();
    let scroll_ref = element_ref();
    let last_layout_height = stored(0.0_f32);
    let show_latest = signal(false);

    let tid_sel = thread_id.to_owned();
    let selector_bar = view()
        .w_full()
        .px_2p5()
        .py_1p5()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_shrink_0()
        .child(dynamic(move || {
            let td = orch.transcript_data.get();
            let sw = orch.swarm_data.get();
            let mut col = view().w_full().min_w(px(0.)).gap_1();

            // Worker selector pills for Swarm mode.
            if is_swarm && !sw.roster.is_empty() {
                let mut pills = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1();
                for w in &sw.roster {
                    let selected = w.id == td.selected_run_id;
                    let wid = w.id.clone();
                    let w_state = classify_agent_run_enum(w.status);
                    pills = pills.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .bg(if selected { SELECTED } else { INSET })
                            .hover(|s| s.bg(SELECTED))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move || select_transcript_worker(ui, wid.clone()))
                            .child(feed_pill_status_dot(w_state))
                            .child(
                                text(run_display_label(w))
                                    .text_size(px(11.))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { TEXT } else { MUTED }),
                            ),
                    );
                }
                col = col.child(pills);
            }

            // Nested depth >= 2 breadcrumb + switcher when nested runs exist (standalone AND Swarm).
            let trail = build_nested_run_trail(&td.nested_runs, &td.selected_run_id);
            let children: Vec<&AgentRunRecord> = td
                .nested_runs
                .iter()
                .filter(|r| r.parent_run_id.as_deref() == Some(td.selected_run_id.as_str()))
                .collect();
            let show_nested_bar =
                (!is_swarm && td.nested_runs.len() > 1) || trail.len() > 1 || !children.is_empty();
            if show_nested_bar {
                let mut crumb = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1();
                for (i, r) in trail.iter().enumerate() {
                    if i > 0 {
                        crumb = crumb.child(muted("›").text_size(px(11.)));
                    }
                    let rid = r.id.clone();
                    let active = r.id == td.selected_run_id;
                    crumb = crumb.child(
                        press_target()
                            .px_1()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(if active { SELECTED } else { CLEAR })
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .on_press(move || select_transcript_worker(ui, rid.clone()))
                            .child(
                                text(run_display_label(r))
                                    .text_size(px(11.5))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if active { TEXT } else { MUTED }),
                            ),
                    );
                }
                col = col.child(crumb);

                if !children.is_empty() {
                    let mut child_bar = view()
                        .w_full()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1();
                    for ch in children {
                        let cid = ch.id.clone();
                        let (glyph, color) = agent_run_glyph(classify_agent_run_enum(ch.status));
                        child_bar = child_bar.child(
                            press_target()
                                .px_1p5()
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(INSET)
                                .hover(|s| s.bg(SELECTED))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .on_press(move || select_transcript_worker(ui, cid.clone()))
                                .child(text(glyph).text_size(px(10.5)).text_color(color))
                                .child(
                                    text(format!("Nested · {}", run_display_label(ch)))
                                        .text_size(px(11.))
                                        .text_color(TEXT),
                                ),
                        );
                    }
                    col = col.child(child_bar);
                }
            }

            if let Some(ref run) = td.run {
                let st = classify_agent_run_enum(run.status);
                let mut left_meta = view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_1p5()
                    .flex_1()
                    .min_w(px(0.));
                if let Some(ref m) = run.model
                    && !m.trim().is_empty()
                {
                    left_meta = left_meta.child(inset_chip(m.trim().to_owned(), MUTED));
                }
                if let Some(ref mode) = run.workspace_mode
                    && !mode.trim().is_empty()
                    && !mode.eq_ignore_ascii_case("inherit")
                {
                    left_meta = left_meta.child(inset_chip(mode.trim().to_owned(), ACCENT));
                }
                left_meta = left_meta.child(
                    muted(agent_run_status_label(st))
                        .text_size(px(11.))
                        .flex_shrink_0(),
                );
                if let Some(el) = desktop_elapsed_el(
                    ui,
                    (run.started_at > 0).then_some(run.started_at),
                    run.finished_at,
                    st == AgentRunVisualState::Running,
                ) {
                    left_meta = left_meta.child(el);
                }
                if run.step_count > 0 {
                    let steps_txt = if run.step_count == 1 {
                        "1 tool".to_owned()
                    } else {
                        format!("{} tools", run.step_count)
                    };
                    left_meta = left_meta.child(
                        muted(steps_txt)
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }

                let mut meta_row = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(left_meta);

                if let Some(wt) = resolve_worker_worktree(ui, &tid_sel, run) {
                    meta_row = meta_row.child(render_worker_worktree_actions(ui, wt));
                }
                col = col.child(meta_row);
            }

            col.into_element()
        }));

    let items_scroll = scroll()
        .element_ref(&scroll_ref)
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .on_scroll(move |ev: &ScrollEvent| {
            let dist = ev.content_size.height.0 - ev.offset.y.0 - ev.size.height.0;
            let cur_follow = orch.transcript_follow.with(|f| *f);
            let near_bottom = canban_types::next_chat_follow_state(cur_follow, dist, 48.0);
            if near_bottom != cur_follow {
                orch.transcript_follow.replace(near_bottom);
            }
            let want_pill = !near_bottom && ev.content_size.height.0 > ev.size.height.0 + 48.0;
            if show_latest.get_untracked() != want_pill {
                show_latest.set(want_pill);
            }
        })
        .child(
            view()
                .w_full()
                .on_layout(move |bounds: &Bounds<Points>| {
                    let next_h = bounds.size.height.0;
                    let prev_h = last_layout_height.with(|h| *h);
                    if (next_h - prev_h).abs() > 0.5 {
                        last_layout_height.replace(next_h);
                        if orch.transcript_follow.with(|f| *f) {
                            scroll_ref.scroll_to_end(false);
                        }
                    }
                })
                .child(dynamic(move || {
                    let data = orch.transcript_data.get();
                    let mut col = view().w_full().min_w(px(0.)).px_3().py_2().gap_1p5();

                    if data.loading && data.items.is_empty() {
                        return col
                            .child(muted("Loading…").text_size(px(12.)))
                            .into_element();
                    }
                    if !data.error.is_empty() {
                        col = col.child(
                            label(data.error.clone())
                                .text_size(px(12.))
                                .text_color(ATTENTION),
                        );
                    }
                    if let Some(ref target_tid) = data.target_thread_id {
                        let open_tid = qualify_thread_id_for_parent(ui, &tid, target_tid);
                        col = col.child(compact_action(
                            "Open Bot Thread →",
                            Variant::Secondary,
                            move |_| {
                                state::open_thread(ui, open_tid.clone());
                            },
                        ));
                    }
                    if data.has_more {
                        let label_text = if data.loading_older {
                            "Loading…"
                        } else {
                            "↑ Load older"
                        };
                        col = col
                            .child(
                                compact_action(label_text, Variant::Quiet, move |_| {
                                    load_older_transcript_items(ui);
                                })
                                .disabled(data.loading_older),
                            )
                            .child(hairline_sep());
                    }

                    for item in &data.items {
                        col = col.child(render_transcript_item_row(
                            ui,
                            &tid,
                            &data.selected_run_id,
                            item,
                        ));
                    }

                    // Show nested child run links inline inside Swarm Transcript tab too.
                    if is_swarm {
                        let children: Vec<&AgentRunRecord> = data
                            .nested_runs
                            .iter()
                            .filter(|r| {
                                r.parent_run_id.as_deref() == Some(data.selected_run_id.as_str())
                            })
                            .collect();
                        for ch in children {
                            let cid = ch.id.clone();
                            let (glyph, color) =
                                agent_run_glyph(classify_agent_run_enum(ch.status));
                            col = col.child(
                                press_target()
                                    .self_start()
                                    .pl_3()
                                    .py_0p5()
                                    .px_1p5()
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(INSET))
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .on_press(move || select_transcript_worker(ui, cid.clone()))
                                    .child(muted("└─").text_size(px(11.)))
                                    .child(text(glyph).text_size(px(11.)).text_color(color))
                                    .child(
                                        label(format!("Nested · {}", run_display_label(ch)))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(muted("▸").text_size(px(10.5))),
                            );
                        }
                    }

                    col.into_element()
                })),
        );

    // Capability-gated Steer / Interrupt / Stop footer gated on narrow Memo so scroll & delta
    // updates NEVER remount the Steer input or drop keyboard focus.
    let footer_key: Memo<Option<(String, AgentRunStatus, bool)>> = computed(move || {
        orch.transcript_data.with(|td| {
            td.run.as_ref().map(|run| {
                (
                    run.id.clone(),
                    run.status,
                    run.provider_session_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                )
            })
        })
    });
    let control_footer = dynamic(move || {
        let Some((run_id, run_status, has_child_session)) = footer_key.get() else {
            return view().into_element();
        };
        let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_footer);
        let caps = control_caps_for_run(runtime_caps, run_status, has_child_session);
        if !caps.any() {
            return view().into_element();
        }
        let rid_busy = run_id.clone();
        let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));

        let footer = view()
            .w_full()
            .px_2p5()
            .py_1p5()
            .bg(BACKGROUND)
            .border_t_1()
            .border_color(BORDER)
            .gap_1p5()
            .flex_shrink_0()
            .child(when(
                move || !orch.control_error.with(String::is_empty),
                move || {
                    label(move || orch.control_error.get())
                        .text_size(px(11.5))
                        .text_color(ATTENTION)
                },
            ));
        let mut row = view().w_full().flex_row().items_center().gap_1p5();
        if caps.steer {
            let tid_enter = tid_footer.clone();
            let rid_enter = run_id.clone();
            let tid_s = tid_footer.clone();
            let rid_s = run_id.clone();
            row = row
                .child(
                    nsh_base::input()
                        .value(move || orch.steer_draft.get())
                        .on_change(move |v: &str| orch.steer_draft.set(v.to_owned()))
                        .on_submit(move |_: &str| {
                            let text = orch.steer_draft.get_untracked();
                            if !busy.get_untracked() && !text.trim().is_empty() {
                                send_run_control(
                                    ui,
                                    tid_enter.clone(),
                                    rid_enter.clone(),
                                    AgentRunControlAction::Steer { text },
                                );
                            }
                        })
                        .placeholder("Steer worker…")
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(26.))
                        .px_2()
                        .rounded(px(5.))
                        .bg(INSET)
                        .text_size(px(11.5))
                        .text_color(TEXT),
                )
                .child(
                    compact_action("Send", Variant::Primary, move |_| {
                        let text = orch.steer_draft.get_untracked();
                        if !text.trim().is_empty() {
                            send_run_control(
                                ui,
                                tid_s.clone(),
                                rid_s.clone(),
                                AgentRunControlAction::Steer { text },
                            );
                        }
                    })
                    .disabled(move || busy.get() || orch.steer_draft.with(|s| s.trim().is_empty())),
                );
        } else {
            row = row.child(view().flex_1().min_w(px(0.)));
        }
        if caps.interrupt {
            let tid_i = tid_footer.clone();
            let rid_i = run_id.clone();
            row = row.child(
                compact_action("Interrupt", Variant::Quiet, move |_| {
                    send_run_control(
                        ui,
                        tid_i.clone(),
                        rid_i.clone(),
                        AgentRunControlAction::Interrupt,
                    );
                })
                .disabled(move || busy.get()),
            );
        }
        if caps.kill {
            let tid_k = tid_footer.clone();
            let rid_k = run_id.clone();
            row = row.child(
                compact_action("Stop", Variant::Quiet, move |_| {
                    send_run_control(
                        ui,
                        tid_k.clone(),
                        rid_k.clone(),
                        AgentRunControlAction::Cancel,
                    );
                })
                .disabled(move || busy.get()),
            );
        }
        if caps.resume {
            let tid_r = tid_footer.clone();
            let rid_r = run_id.clone();
            row = row.child(
                compact_action("Resume", Variant::Secondary, move |_| {
                    send_run_control(
                        ui,
                        tid_r.clone(),
                        rid_r.clone(),
                        AgentRunControlAction::Resume { text: None },
                    );
                })
                .disabled(move || busy.get()),
            );
        }
        footer.child(row).into_element()
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(selector_bar)
        .child(items_scroll)
        .child(when(
            move || show_latest.get(),
            move || {
                view()
                    .absolute()
                    .bottom(px(52.))
                    .right(px(12.))
                    .child(compact_action(
                        "↓ Latest",
                        Variant::Secondary,
                        move |_| {
                            show_latest.set(false);
                            orch.transcript_follow.replace(true);
                            scroll_ref.scroll_to_end(false);
                        },
                    ))
            },
        ))
        .child(control_footer)
}

fn render_transcript_item_row(
    ui: Ui,
    thread_id: &str,
    run_id: &str,
    item: &ChildTranscriptItem,
) -> View {
    let orch = ui.chats.orchestration;
    let kind = item.kind.trim().to_ascii_lowercase();
    if kind == "tool_call" || kind == "step" || item.name.is_some() {
        let (glyph, color) = match item
            .status
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "completed" | "done" | "ok" => ("✓", SUCCESS),
            "failed" | "error" => ("!", DANGER),
            "running" | "in_progress" | "pending" | "" => ("●", ACCENT),
            _ => ("○", MUTED),
        };
        let tool_name = item
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(item.kind.as_str())
            .to_owned();
        let detail_full = item
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let text_full = item
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|t| detail_full.as_deref() != Some(*t))
            .map(str::to_owned);
        let payload_full = if !item.payload.is_null() {
            serde_json::to_string_pretty(&item.payload)
                .ok()
                .filter(|s| !s.trim().is_empty() && s.trim() != "{}" && s.trim() != "null")
        } else {
            None
        };

        let preview_source = detail_full
            .as_deref()
            .or(text_full.as_deref())
            .or(payload_full.as_deref());
        let preview_inline = preview_source.map(|s| truncate_inline(s, 120));
        let expandable = preview_source.is_some_and(|s| s.chars().count() > 80 || s.contains('\n'))
            || (detail_full.is_some() && text_full.is_some())
            || payload_full.is_some();

        let item_key = format!("{run_id}:{}", item.sequence);
        let key_check = item_key.clone();
        let key_toggle = item_key;
        let is_expanded = computed(move || {
            orch.expanded_trace_items
                .with(|set| set.contains(&key_check))
        });

        let mut header_row = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(
                text(glyph)
                    .text_size(px(11.))
                    .text_color(color)
                    .flex_shrink_0(),
            )
            .child(
                label(tool_name)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .flex_shrink_0(),
            );
        if let Some(preview) = preview_inline {
            header_row = header_row.child(
                muted(preview)
                    .text_size(px(11.5))
                    .truncate()
                    .min_w(px(0.))
                    .flex_1(),
            );
        } else {
            header_row = header_row.child(view().flex_1().min_w(px(0.)));
        }

        if !expandable {
            return header_row.px_1().py_0p5();
        }

        header_row = header_row.child(
            muted(move || if is_expanded.get() { "▾" } else { "▸" })
                .text_size(px(10.5))
                .flex_shrink_0(),
        );

        let toggle_row = press_target()
            .w_full()
            .min_w(px(0.))
            .px_1()
            .py_0p5()
            .rounded(px(4.))
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .on_press(move || {
                orch.expanded_trace_items.update(|set| {
                    if !set.remove(&key_toggle) {
                        set.insert(key_toggle.clone());
                        while set.len() > 256 {
                            if let Some(first) = set.iter().next().cloned() {
                                set.remove(&first);
                            } else {
                                break;
                            }
                        }
                    }
                });
            })
            .child(header_row);

        return view()
            .w_full()
            .min_w(px(0.))
            .gap_1()
            .child(toggle_row)
            .child(when(
                move || is_expanded.get(),
                move || {
                    let mut body = view()
                        .w_full()
                        .min_w(px(0.))
                        .ml_1p5()
                        .pl_2p5()
                        .py_1()
                        .border_l(px(2.))
                        .border_color(BORDER)
                        .gap_1();
                    if let Some(ref d) = detail_full {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .child(
                                    label(d.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .text_color(TEXT)
                                        .select_text(),
                                ),
                        );
                    }
                    if let Some(ref t) = text_full {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .child(
                                    label(t.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .text_color(TEXT)
                                        .select_text(),
                                ),
                        );
                    }
                    if let Some(ref p) = payload_full {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .child(
                                    label(p.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(10.5))
                                        .text_color(MUTED)
                                        .select_text(),
                                ),
                        );
                    }
                    body
                },
            ));
    }

    let body = item
        .text
        .as_deref()
        .or(item.detail.as_deref())
        .map(str::trim)
        .unwrap_or("");
    if body.is_empty() {
        return view();
    }
    view()
        .w_full()
        .min_w(px(0.))
        .py_0p5()
        .child(crate::chats::view::chat_rich_reader_pub(
            ui, thread_id, body,
        ))
}
