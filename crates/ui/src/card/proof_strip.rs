//! Machine-verified Verification Proof Strip & inline bounded PTY log drawer for Task Review.
use super::*;
use canban_types::{WorkflowRun, WorkflowStep};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const RESERVED_OUTPUT_KEYS: &[&str] = &[
    "path",
    "summary",
    "exit_code",
    "timed_out",
    "outcome",
    "duration_ms",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ProofState {
    Failed,
    Running,
    Passed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScriptProof {
    pub run_id: String,
    pub step_id: String,
    pub label: String,
    pub state: ProofState,
    pub can_replay: bool,
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    pub duration_ms: Option<u64>,
    pub log_path: Option<String>,
    pub inline_proof: Option<String>,
    pub outputs: Vec<(String, String)>,
}

impl ScriptProof {
    pub fn duration_display(&self) -> String {
        let Some(ms) = self.duration_ms else {
            return String::new();
        };
        if ms < 1_000 {
            format!("{ms}ms")
        } else if ms < 60_000 {
            format!("{:.1}s", ms as f64 / 1_000.0)
        } else {
            let secs = ms / 1_000;
            format!("{}m {}s", secs / 60, secs % 60)
        }
    }
}

pub(crate) fn extract_script_proofs(runs: &[WorkflowRun], card_id: &str) -> Vec<ScriptProof> {
    let mut by_step: BTreeMap<String, (u64, ScriptProof)> = BTreeMap::new();
    for run in runs
        .iter()
        .filter(|r| r.card_id.as_deref() == Some(card_id))
    {
        for (step_id, step) in &run.definition.steps {
            if !matches!(step, WorkflowStep::Script { .. }) {
                continue;
            }
            let short = step_id
                .strip_prefix("script:")
                .unwrap_or(step_id)
                .to_owned();
            let can_replay = matches!(
                run.state.as_str(),
                "failed" | "blocked" | "waiting_approval" | "stale" | "cancelled"
            );
            if run.state == "waiting_script" && run.step.as_deref() == Some(step_id.as_str()) {
                let proof = ScriptProof {
                    run_id: run.id.clone(),
                    step_id: step_id.clone(),
                    label: short,
                    state: ProofState::Running,
                    can_replay: false,
                    exit_code: None,
                    timed_out: false,
                    duration_ms: None,
                    log_path: None,
                    inline_proof: None,
                    outputs: Vec::new(),
                };
                by_step.insert(step_id.clone(), (run.updated_at, proof));
                continue;
            }
            let Some(out) = run.outputs.get(step_id).and_then(Value::as_object) else {
                continue;
            };
            let exit_code = out.get("exit_code").and_then(Value::as_i64);
            let timed_out = out
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let outcome = out.get("outcome").and_then(Value::as_str).unwrap_or("");
            let passed = outcome == "success" || (!timed_out && exit_code == Some(0));
            let duration_ms = out.get("duration_ms").and_then(Value::as_u64);
            let log_path = out
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut outputs = Vec::new();
            let mut inline_proof = None;
            for (k, v) in out {
                if RESERVED_OUTPUT_KEYS.contains(&k.as_str()) {
                    continue;
                }
                let val_str = v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string());
                if k == "proof" && val_str.chars().count() <= 24 {
                    inline_proof = Some(val_str.clone());
                }
                outputs.push((k.clone(), val_str));
            }
            let proof = ScriptProof {
                run_id: run.id.clone(),
                step_id: step_id.clone(),
                label: short,
                state: if passed {
                    ProofState::Passed
                } else {
                    ProofState::Failed
                },
                can_replay,
                exit_code,
                timed_out,
                duration_ms,
                log_path,
                inline_proof,
                outputs,
            };
            let replace = by_step
                .get(step_id)
                .is_none_or(|(prev_at, _)| run.updated_at >= *prev_at);
            if replace {
                by_step.insert(step_id.clone(), (run.updated_at, proof));
            }
        }
    }
    let mut list: Vec<ScriptProof> = by_step.into_values().map(|(_, p)| p).collect();
    list.sort_by(|a, b| a.state.cmp(&b.state).then_with(|| a.label.cmp(&b.label)));
    list
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProofStripModel {
    card_id: String,
    scripts: Vec<ScriptProof>,
    draft_included: usize,
    draft_blockers: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LogFetchState {
    Idle,
    Unavailable,
    Loading(String),
    Ready {
        path: String,
        body: String,
        truncated: bool,
    },
    Error {
        path: String,
        message: String,
    },
}

pub(super) fn render(
    ui: Ui,
    disclosure: DisclosureState<super::TaskDisclosureKey>,
) -> impl IntoElement {
    let passing_expanded = signal(false);
    let log_state: Signal<LogFetchState> = signal(LogFetchState::Idle);
    let fetch_epoch = stored(0u64);
    let last_loaded_key: Stored<Option<(String, String, Option<String>)>> = stored(None);
    let replay_confirm_step: Signal<Option<String>> = signal(None);

    let model = computed(move || {
        let card = ui.current_card()?;
        let scripts = ui
            .snapshot
            .with(|s| extract_script_proofs(&s.workflow_runs, &card.id));
        let (draft_included, draft_blockers) = ui.index.with(|idx| {
            idx.review_draft(&card.id)
                .map(|d| {
                    let included = d.comments.iter().filter(|c| c.status.is_included()).count();
                    let blockers = d
                        .comments
                        .iter()
                        .filter(|c| {
                            c.status.is_included()
                                && c.severity == Some(canban_types::ReviewSeverity::Blocker)
                        })
                        .count();
                    let effective = if included == 0 && !d.summary.trim().is_empty() {
                        1
                    } else {
                        included
                    };
                    (effective, blockers)
                })
                .unwrap_or((0, 0))
        });
        if scripts.is_empty() && draft_included == 0 {
            return None;
        }
        Some(ProofStripModel {
            card_id: card.id,
            scripts,
            draft_included,
            draft_blockers,
        })
    });

    let load_log = move |card_id: String, path: String| {
        let next = fetch_epoch.with(|n| {
            *n += 1;
            *n
        });
        log_state.set(LogFetchState::Loading(path.clone()));
        if !ui.has_rpc_dispatcher() {
            log_state.set(LogFetchState::Ready {
                path,
                body: "Gallery preview · script log tail".into(),
                truncated: false,
            });
            return;
        }
        ui.spawn(async move {
            let res = crate::backend::call_routed_async(
                "resource.read",
                json!({
                    "card_id": card_id,
                    "path": path,
                    "tail_bytes": 16_384,
                    "tail_lines": 80,
                }),
                None,
            )
            .await;
            if fetch_epoch.with(|n| *n) != next {
                return;
            }
            match res {
                Ok(v) => {
                    let body = v["body"].as_str().unwrap_or("").to_owned();
                    let truncated = v["truncated"].as_bool().unwrap_or(false);
                    log_state.set(LogFetchState::Ready {
                        path,
                        body,
                        truncated,
                    });
                }
                Err(e) => {
                    log_state.set(LogFetchState::Error {
                        path,
                        message: e.to_string(),
                    });
                }
            }
        });
    };

    effect(move || {
        let active = disclosure.active();
        let m = model.get();
        let next_key = match (active, m) {
            (Some(super::TaskDisclosureKey::ProofScript(sid)), Some(m)) => m
                .scripts
                .iter()
                .find(|p| p.step_id == sid)
                .map(|p| (m.card_id.clone(), p.step_id.clone(), p.log_path.clone())),
            _ => None,
        };
        if last_loaded_key.get() == next_key {
            return;
        }
        last_loaded_key.replace(next_key.clone());
        replay_confirm_step.set(None);
        match next_key {
            Some((cid, _, Some(lp))) => load_log(cid, lp),
            Some((_, _, None)) => {
                fetch_epoch.with(|n| *n += 1);
                log_state.set(LogFetchState::Unavailable);
            }
            None => {
                fetch_epoch.with(|n| *n += 1);
                log_state.set(LogFetchState::Idle);
            }
        }
    });

    dynamic(move || {
        let Some(m) = model.get() else {
            return view().into_element();
        };
        let active_step = match disclosure.active() {
            Some(super::TaskDisclosureKey::ProofScript(s)) => Some(s),
            _ => None,
        };
        let show_all_passing = passing_expanded.get();

        let (urgent, passing): (Vec<ScriptProof>, Vec<ScriptProof>) = m
            .scripts
            .iter()
            .cloned()
            .partition(|p| p.state != ProofState::Passed);
        let collapse_passing = passing.len() > 3 && !show_all_passing;

        let mut strip_row = view()
            .w_full()
            .min_w(px(0.))
            .min_h(px(32.))
            .py_1()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1p5();

        let render_pill = |proof: ScriptProof| -> AnyElement {
            let is_selected = active_step.as_deref() == Some(proof.step_id.as_str());
            let (glyph, tone_color) = match proof.state {
                ProofState::Failed => ("×", DANGER),
                ProofState::Running => ("●", ACCENT),
                ProofState::Passed => ("✓", SUCCESS),
            };
            let dur = proof.duration_display();
            let mut label_parts = vec![proof.label.clone()];
            if !dur.is_empty() {
                label_parts.push(dur);
            }
            if proof.state == ProofState::Failed {
                if proof.timed_out {
                    label_parts.push("timeout".into());
                } else if let Some(code) = proof.exit_code {
                    label_parts.push(format!("exit {code}"));
                }
            } else if let Some(ref inline) = proof.inline_proof {
                label_parts.push(inline.clone());
            }
            let text_str = label_parts.join(" · ");
            let sid = proof.step_id.clone();

            press_target()
                .h(px(24.))
                .px_2()
                .rounded(px(RADIUS_SM))
                .flex_row()
                .items_center()
                .gap_1()
                .bg(if is_selected { SELECTED } else { CLEAR })
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(format!("Inspect {}", proof.label))
                .on_press(move || {
                    let key = super::TaskDisclosureKey::ProofScript(sid.clone());
                    disclosure.toggle(key);
                })
                .child(
                    text(glyph)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tone_color),
                )
                .child(
                    text(text_str)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if proof.state == ProofState::Failed {
                            DANGER
                        } else {
                            TEXT
                        })
                        .tabular_nums(),
                )
                .into_element()
        };

        for p in urgent {
            strip_row = strip_row.child(render_pill(p));
        }
        if collapse_passing {
            let count = passing.len();
            strip_row = strip_row.child(
                press_target()
                    .h(px(24.))
                    .px_2()
                    .rounded(px(RADIUS_SM))
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .bg(CLEAR)
                    .hover(|s| s.bg(INSET))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .accessibility_label(format!("Show {count} passing checks"))
                    .on_press(move || passing_expanded.set(true))
                    .child(
                        text("✓")
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(SUCCESS),
                    )
                    .child(
                        text(format!("{count} checks ▾"))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(TEXT)
                            .tabular_nums(),
                    ),
            );
        } else {
            for p in passing {
                strip_row = strip_row.child(render_pill(p));
            }
        }

        if m.draft_included > 0 {
            if !m.scripts.is_empty() {
                strip_row = strip_row.child(view().w(px(1.)).h(px(14.)).bg(BORDER_SUBTLE));
            }
            let has_blocker = m.draft_blockers > 0;
            let notes_label = format!(
                "{} note{}",
                m.draft_included,
                if m.draft_included == 1 { "" } else { "s" }
            );
            let cid_open = m.card_id.clone();
            strip_row = strip_row.child(
                press_target()
                    .h(px(24.))
                    .px_2()
                    .rounded(px(RADIUS_SM))
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .bg(CLEAR)
                    .hover(|s| s.bg(INSET))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .accessibility_label("Open review notes")
                    .on_press(move || {
                        let _ = ui.files.workbench_notes_drawer_open.try_set(true);
                        crate::review::open_card(ui, &cid_open);
                    })
                    .children(has_blocker.then(|| {
                        view()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(DANGER)
                            .flex_shrink_0()
                    }))
                    .child(
                        text(notes_label)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if has_blocker { DANGER } else { ACCENT })
                            .tabular_nums(),
                    ),
            );
        }

        let drawer = active_step
            .as_deref()
            .and_then(|sid| m.scripts.iter().find(|p| p.step_id == sid))
            .map(|proof| {
                let dur = proof.duration_display();
                let meta_title = if proof.state == ProofState::Failed {
                    if proof.timed_out {
                        format!("{} · timeout · {dur}", proof.label)
                    } else if let Some(code) = proof.exit_code {
                        format!("{} · exit {code} · {dur}", proof.label)
                    } else {
                        format!("{} · {dur}", proof.label)
                    }
                } else {
                    format!("{} · exit 0 · {dur}", proof.label)
                };
                let outputs = proof.outputs.clone();
                let cid_retry = m.card_id.clone();
                let path_retry = proof.log_path.clone();

                let copy_body = match log_state.get() {
                    LogFetchState::Ready { body, .. } => body,
                    _ => String::new(),
                };

                let body_el = match log_state.get() {
                    LogFetchState::Idle | LogFetchState::Loading(_) => view()
                        .px_2p5()
                        .py_2()
                        .child(muted("Loading…").text_size(px(11.5)))
                        .into_element(),
                    LogFetchState::Unavailable => view()
                        .px_2p5()
                        .py_2()
                        .child(muted("No log output available").text_size(px(11.5)))
                        .into_element(),
                    LogFetchState::Ready { body, .. } => scroll()
                        .w_full()
                        .max_h(px(220.))
                        .bg(CODE_BG)
                        .child(
                            view().px_2p5().py_2().child(
                                text(if body.trim().is_empty() {
                                    "(no output)".to_owned()
                                } else {
                                    body
                                })
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .line_height(px(17.))
                                .text_color(TEXT),
                            ),
                        )
                        .into_element(),
                    LogFetchState::Error { message, .. } => view()
                        .px_2p5()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            text(format!("Log unavailable: {message}"))
                                .text_size(px(11.5))
                                .text_color(DANGER)
                                .truncate(),
                        )
                        .children(path_retry.map(|lp| {
                            compact_action("Retry", Variant::Quiet, move |_| {
                                load_log(cid_retry.clone(), lp.clone());
                            })
                        }))
                        .into_element(),
                };

                let pending_action = move || {
                    ui.is_method_pending("workflow.replay")
                        || ui.is_method_pending("workflow.decide")
                        || ui.is_method_pending("workflow.stop")
                };
                let confirming = proof.can_replay
                    && replay_confirm_step.get().as_deref() == Some(proof.step_id.as_str());

                let mut drawer_el = disclosure_drawer(meta_title)
                    .title_tone(if proof.state == ProofState::Failed {
                        Tone::Danger
                    } else {
                        Tone::Neutral
                    })
                    .on_close(move |_| {
                        replay_confirm_step.set(None);
                        disclosure.close();
                    })
                    .body_bg(CODE_BG)
                    .body_flush();
                if proof.can_replay && !confirming {
                    let r_sid = proof.step_id.clone();
                    drawer_el = drawer_el.action(
                        compact_action(
                            move || {
                                if ui.is_method_pending("workflow.replay") {
                                    "Replaying…"
                                } else {
                                    "Replay"
                                }
                            },
                            Variant::Quiet,
                            move |_| replay_confirm_step.set(Some(r_sid.clone())),
                        )
                        .disabled(pending_action),
                    );
                }
                drawer_el = drawer_el.action(copy_icon_button(
                    "Copy log tail",
                    "Copy log tail",
                    22.0,
                    12.0,
                    INSET,
                    Placement::Top,
                    move || {
                        if !copy_body.is_empty() {
                            copy_text(ui, copy_body.clone());
                        }
                    },
                ));
                if confirming {
                    let c_rid = proof.run_id.clone();
                    let c_sid = proof.step_id.clone();
                    drawer_el = drawer_el.child(
                        view()
                            .w_full()
                            .px_2p5()
                            .py_2()
                            .bg(SURFACE)
                            .border_b_1()
                            .border_color(BORDER_SUBTLE)
                            .child(inline_confirm(
                                format!("Replay {}?", proof.label),
                                "Confirm replay",
                                Tone::Attention,
                                move |_| {
                                    replay_confirm_step.set(None);
                                    if let Some(card) = ui.current_card() {
                                        dispatch(
                                            ui,
                                            "workflow.replay",
                                            json!({
                                                "run_id": c_rid,
                                                "step_id": c_sid,
                                                "revision": card.revision,
                                            }),
                                        );
                                    }
                                },
                                move |_| replay_confirm_step.set(None),
                            )),
                    );
                }
                drawer_el = drawer_el.child(body_el);
                for (k, v) in outputs.into_iter().take(4) {
                    drawer_el = drawer_el.header_meta(
                        text(format!("{k}={v}"))
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .text_color(MUTED),
                    );
                }
                drawer_el
            });

        view()
            .w_full()
            .min_w(px(0.))
            .flex_col()
            .border_b_1()
            .border_color(BORDER_SUBTLE)
            .child(strip_row)
            .children(drawer)
            .into_element()
    })
}
