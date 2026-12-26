//! Offline mutation sync queue and conflict-resolution modal (`sync_modal`).

use super::close_overlays;
use crate::presenter::*;
use canban_types::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::tokens::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::keymap::When;
use nsh_core::prelude::*;

/// Sync queue & conflict resolution modal (`popup == "sync"`).
#[cfg(not(target_arch = "wasm32"))]
pub fn sync_modal(ui: Ui) -> impl IntoElement {
    let refresh = signal(0u64);
    let items = signal(if ui.is_backend_connected() {
        ui.sync_items()
    } else {
        ui.host_previews.sync.get_untracked()
    });
    let busy_id = signal(None::<String>);
    let feedback = signal(None::<(String, Tone)>);
    let editing_id = signal(None::<String>);
    let edit_title = signal(String::new());
    let edit_body = signal(String::new());

    effect(move || {
        let _ = refresh.get();
        let _ = ui.hosts.get();
        let _ = ui.snapshot_epoch.get();
        if ui.is_backend_connected() {
            let backend = ui.backend();
            ui.spawn(async move {
                if let Ok(loaded) = blocking(move || match backend {
                    Some(b) => b.sync_items(),
                    None => crate::backend::sync_items(),
                })
                .await
                {
                    let _ = items.try_set(loaded);
                }
            });
        } else {
            items.set(ui.host_previews.sync.get());
        }
    });

    let dispatch_sync_action =
        move |host_id: String, mutation_id: String, sync_action: SyncAction| {
            if busy_id.get_untracked().is_some() {
                return;
            }
            feedback.set(None);
            if !ui.is_backend_connected() {
                ui.host_previews.sync.update(|list| {
                    list.retain(|entry| {
                        !(entry.host_id == host_id && entry.mutation_id == mutation_id)
                    });
                });
                if editing_id.get_untracked().as_deref() == Some(mutation_id.as_str()) {
                    editing_id.set(None);
                }
                return;
            }
            busy_id.set(Some(mutation_id.clone()));
            let backend = ui.backend();
            ui.spawn(async move {
                let res = blocking(move || match backend {
                    Some(b) => b.sync_action(&host_id, &mutation_id, sync_action),
                    None => crate::backend::sync_action(&host_id, &mutation_id, sync_action),
                })
                .await;
                let _ = busy_id.try_set(None);
                match res {
                    Ok(Ok(())) => {
                        let _ = editing_id.try_set(None);
                        refresh.update(|v| *v += 1);
                        crate::presenter::refresh(ui);
                    }
                    Ok(Err(e)) => {
                        let msg = format!("Sync action failed: {e}");
                        let _ = feedback.try_set(Some((msg.clone(), Tone::Danger)));
                        ui.notify(msg);
                    }
                    Err(e) => {
                        let msg = format!("Sync action failed: {e}");
                        let _ = feedback.try_set(Some((msg.clone(), Tone::Danger)));
                        ui.notify(msg);
                    }
                }
            });
        };

    on_key_with(
        "escape",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| close_overlays(ui),
    );
    nsh_base::dialog()
        .animation(canban_ui_kit::motion::modal)
        .close_on_escape(true)
        .close_on_backdrop_press(true)
        .on_cancel(move || close_overlays(ui))
        .child(
            view()
                .flex_1()
                .items_center()
                .justify_center()
                .p_6()
                .bg(rgba(0x00000055))
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .label("Close Sync")
                        .on_press(move || close_overlays(ui)),
                )
                .child(
                    panel()
                        .w(px(560.))
                        .max_w(Percentage(0.95))
                        .max_h(Percentage(0.88))
                        .p_0()
                        .gap_0()
                        .overflow_hidden()
                        .border_1()
                        .border_color(BORDER)
                        .bg(SURFACE)
                        .child(
                            view()
                                .px_4()
                                .py_3()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    label("Sync")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(15.)),
                                )
                                .child(chrome_button(Icon::Close, "Close", move |_| {
                                    close_overlays(ui)
                                })),
                        )
                        .child(scroll().p_4().max_h(px(480.)).child(dynamic(move || {
                            let list = items.get();
                            let fb = feedback.get();
                            let mut body = view().gap_2p5().min_w(px(0.));
                            if let Some((msg, tone)) = fb {
                                body = body.child(notice(msg, tone));
                            }
                            if list.is_empty() {
                                return body.child(muted("Everything is synced"));
                            }
                            for (idx, item) in list.into_iter().enumerate() {
                                let state_chip = match item.state {
                                    SyncItemState::Queued => {
                                        status("Pending", Tone::Neutral).into_element()
                                    }
                                    SyncItemState::InFlight => {
                                        live_status("Syncing", Tone::Info).into_element()
                                    }
                                    SyncItemState::Conflict => {
                                        status("Conflict", Tone::Attention).into_element()
                                    }
                                    SyncItemState::Failed => {
                                        status("Failed", Tone::Danger).into_element()
                                    }
                                };
                                let title_text = if item.card_title.is_empty() {
                                    item.card_id.clone()
                                } else {
                                    item.card_title.clone()
                                };
                                let mut row = view().py_3().gap_2().min_w(px(0.));
                                if idx > 0 {
                                    row = row.border_t_1().border_color(BORDER);
                                }
                                row = row.child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex_wrap()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    label(title_text)
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .truncate()
                                                        .min_w(px(0.)),
                                                )
                                                .child(badge(item.host_name.clone()))
                                                .child(badge(item.kind.clone())),
                                        )
                                        .child(view().flex_shrink_0().child(state_chip)),
                                );
                                if !item.message.is_empty() {
                                    row = row.child(
                                        muted(item.message.clone()).text_size(px(12.)).text_color(
                                            if item.state == SyncItemState::Failed {
                                                DANGER
                                            } else {
                                                MUTED
                                            },
                                        ),
                                    );
                                }
                                if item.state == SyncItemState::Conflict
                                    && !item.conflict_fields.is_empty()
                                {
                                    let mut diffs = view()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(BORDER)
                                        .gap_1p5()
                                        .min_w(px(0.));
                                    for field_name in &item.conflict_fields {
                                        let mine_val =
                                            item.mine.get(field_name).cloned().unwrap_or_default();
                                        let srv_val = item
                                            .server
                                            .get(field_name)
                                            .cloned()
                                            .unwrap_or_default();
                                        diffs = diffs
                                            .child(
                                                muted(format!("{field_name} · Mine: {mine_val}"))
                                                    .text_size(px(11.5))
                                                    .truncate(),
                                            )
                                            .child(
                                                muted(format!("{field_name} · Server: {srv_val}"))
                                                    .text_size(px(11.5))
                                                    .truncate(),
                                            );
                                    }
                                    row = row.child(diffs);
                                }

                                let mut actions =
                                    view().flex_row().flex_wrap().items_center().gap_1p5();
                                match item.state {
                                    SyncItemState::Queued => {
                                        let hid = item.host_id.clone();
                                        let mid = item.mutation_id.clone();
                                        let mid_dis = mid.clone();
                                        actions = actions.child(
                                            compact_action("Discard", Variant::Quiet, move |_| {
                                                dispatch_sync_action(
                                                    hid.clone(),
                                                    mid.clone(),
                                                    SyncAction::Discard,
                                                );
                                            })
                                            .disabled(move || {
                                                busy_id.get().as_deref() == Some(mid_dis.as_str())
                                            }),
                                        );
                                    }
                                    SyncItemState::InFlight => {}
                                    SyncItemState::Failed => {
                                        let hid_r = item.host_id.clone();
                                        let mid_r = item.mutation_id.clone();
                                        let mid_r_dis = mid_r.clone();
                                        let hid_d = item.host_id.clone();
                                        let mid_d = item.mutation_id.clone();
                                        let mid_d_dis = mid_d.clone();
                                        actions = actions
                                            .child(
                                                compact_action(
                                                    "Retry",
                                                    Variant::Primary,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_r.clone(),
                                                            mid_r.clone(),
                                                            SyncAction::Retry,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_r_dis.as_str())
                                                }),
                                            )
                                            .child(
                                                compact_action(
                                                    "Discard",
                                                    Variant::Quiet,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_d.clone(),
                                                            mid_d.clone(),
                                                            SyncAction::Discard,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_d_dis.as_str())
                                                }),
                                            );
                                    }
                                    SyncItemState::Conflict => {
                                        let hid_m = item.host_id.clone();
                                        let mid_m = item.mutation_id.clone();
                                        let mid_m_dis = mid_m.clone();
                                        let hid_s = item.host_id.clone();
                                        let mid_s = item.mutation_id.clone();
                                        let mid_s_dis = mid_s.clone();
                                        let mid_e = item.mutation_id.clone();
                                        let mine_title = item
                                            .mine
                                            .get("title")
                                            .or_else(|| item.server.get("title"))
                                            .cloned()
                                            .unwrap_or_default();
                                        let mine_body = item
                                            .mine
                                            .get("body")
                                            .or_else(|| item.server.get("body"))
                                            .cloned()
                                            .unwrap_or_default();
                                        actions = actions
                                            .child(
                                                compact_action(
                                                    "Use mine",
                                                    Variant::Primary,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_m.clone(),
                                                            mid_m.clone(),
                                                            SyncAction::UseMine,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_m_dis.as_str())
                                                }),
                                            )
                                            .child(
                                                compact_action(
                                                    "Use server",
                                                    Variant::Secondary,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_s.clone(),
                                                            mid_s.clone(),
                                                            SyncAction::Discard,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_s_dis.as_str())
                                                }),
                                            )
                                            .child(compact_action(
                                                "Edit merged",
                                                Variant::Secondary,
                                                move |_| {
                                                    if editing_id.get_untracked().as_deref()
                                                        == Some(mid_e.as_str())
                                                    {
                                                        editing_id.set(None);
                                                    } else {
                                                        edit_title.set(mine_title.clone());
                                                        edit_body.set(mine_body.clone());
                                                        editing_id.set(Some(mid_e.clone()));
                                                    }
                                                },
                                            ));
                                    }
                                }
                                row = row.child(actions);

                                if item.state == SyncItemState::Conflict {
                                    let mid_edit = item.mutation_id.clone();
                                    let hid_save = item.host_id.clone();
                                    let mid_save = item.mutation_id.clone();
                                    let mid_save_dis = mid_save.clone();
                                    let conflict_fields = item.conflict_fields.clone();
                                    row = row.child(when(
                                        move || {
                                            editing_id.get().as_deref() == Some(mid_edit.as_str())
                                        },
                                        move || {
                                            let mut form = view()
                                                .p_2p5()
                                                .rounded(px(RADIUS))
                                                .bg(SURFACE)
                                                .border_1()
                                                .border_color(BORDER)
                                                .gap_2()
                                                .min_w(px(0.));
                                            let has_title =
                                                conflict_fields.iter().any(|f| f == "title");
                                            let has_body =
                                                conflict_fields.iter().any(|f| f == "body");
                                            if has_title {
                                                form = form.child(muted("Title")).child(
                                                    field(edit_title, "Merged title")
                                                        .label("Merged title"),
                                                );
                                            }
                                            if has_body {
                                                form = form.child(muted("Body")).child(
                                                    field(edit_body, "Merged body")
                                                        .label("Merged body"),
                                                );
                                            }
                                            let save_fields = conflict_fields.clone();
                                            let hid_apply = hid_save.clone();
                                            let mid_apply = mid_save.clone();
                                            let mid_apply_dis = mid_save_dis.clone();
                                            form.child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        compact_action(
                                                            "Save merged",
                                                            Variant::Primary,
                                                            move |_| {
                                                                let mut fields =
                                                                    std::collections::BTreeMap::new(
                                                                    );
                                                                for f in &save_fields {
                                                                    match f.as_str() {
                                                                        "title" => {
                                                                            fields.insert(
                                                                                "title".into(),
                                                                                edit_title
                                                                                    .get_untracked(
                                                                                    ),
                                                                            );
                                                                        }
                                                                        "body" => {
                                                                            fields.insert(
                                                                                "body".into(),
                                                                                edit_body
                                                                                    .get_untracked(
                                                                                    ),
                                                                            );
                                                                        }
                                                                        _ => {}
                                                                    }
                                                                }
                                                                dispatch_sync_action(
                                                                    hid_apply.clone(),
                                                                    mid_apply.clone(),
                                                                    SyncAction::UseEdited {
                                                                        fields,
                                                                    },
                                                                );
                                                            },
                                                        )
                                                        .disabled(move || {
                                                            busy_id.get().as_deref()
                                                                == Some(mid_apply_dis.as_str())
                                                        }),
                                                    )
                                                    .child(compact_action(
                                                        "Cancel",
                                                        Variant::Quiet,
                                                        move |_| editing_id.set(None),
                                                    )),
                                            )
                                        },
                                    ));
                                }
                                body = body.child(row);
                            }
                            body
                        }))),
                ),
        )
}
