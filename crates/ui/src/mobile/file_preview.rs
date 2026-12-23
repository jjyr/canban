//! Mobile & WebUI file and workspace image preview sheet.
//!
//! Works identically on `wasm32` (WebUI) and native targets (iOS / Gallery / DST)
//! by fetching read-only text via `workspace.file.read` and workspace images via
//! chunked `workspace.file.read_chunk`.

use super::{MobileSheet, MobileState, chrome::mobile_footnote};
use crate::{
    image_preview::{
        ImagePreview, MAX_PREVIEW_IMAGE_BYTES, data_uri, fit_image_box, image_mime_for_path,
    },
    links::{ChatLinkTarget, parse_chat_link},
    presenter::Ui,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use canban_types::{WorkspaceFile, WorkspaceFileChunk};
use canban_ui_kit::tokens::*;
use nsh_core::prelude::*;
use serde_json::json;

const READ_CHUNK_SIZE: u64 = 512 * 1024;
const MAX_DISPLAY_LINES: usize = 2000;

/// Request payload for [`MobileSheet::FilePreview`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileFilePreview {
    pub host_id: String,
    pub directory: String,
    pub path: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

impl MobileFilePreview {
    /// Short display title for the sheet header (file basename, with optional `:line`).
    pub fn header_title(&self) -> String {
        let base = std::path::Path::new(&self.path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.path.as_str());
        match self.line {
            Some(line) if line > 0 => format!("{base}:{line}"),
            _ => base.to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FilePreviewLoadState {
    Loading,
    Text { resolved_path: String, text: String },
    Image(ImagePreview),
    Error(String),
}

/// Resolves `(host_id, directory)` for a chat thread so relative workspace file links
/// target the thread's host and working directory on both WebUI and native mobile.
pub(crate) fn resolve_chat_thread_file_scope(ui: Ui, thread_id: &str) -> (String, String) {
    let hosts = ui.hosts.with_untracked(Clone::clone);
    ui.snapshot.with_untracked(|snap| {
        let host = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                snap.entity_hosts
                    .get(thread_id)
                    .filter(|h| !h.is_empty())
                    .cloned()
            })
            .or_else(|| {
                crate::chats::state::card_for_thread(snap, thread_id)
                    .map(|c| snap.card_host(&c.id).to_owned())
            })
            .or_else(|| {
                crate::chats::state::thread_scope_project_id(snap, thread_id)
                    .map(|pid| snap.project_host(&pid).to_owned())
            })
            .or_else(|| {
                snap.acp_sessions
                    .iter()
                    .find(|s| s.thread_id == thread_id)
                    .and_then(|s| {
                        let h = snap.host_of(&s.id);
                        (!h.is_empty()).then(|| h.to_owned())
                    })
            })
            .or_else(|| {
                crate::chats::state::bot_for_thread(snap, thread_id).and_then(|b| {
                    let h = snap.host_of(&b.id);
                    (!h.is_empty()).then(|| h.to_owned())
                })
            })
            .unwrap_or_else(|| crate::chats::state::operating_host_id(&hosts, snap));

        let card = crate::chats::state::card_for_thread(snap, thread_id);
        let project_id = crate::chats::state::thread_scope_project_id(snap, thread_id);
        let project = project_id
            .as_deref()
            .and_then(|pid| snap.projects.iter().find(|p| p.id == pid));

        let acp_cwd = snap
            .acp_sessions
            .iter()
            .filter(|s| s.thread_id == thread_id && !s.cwd.trim().is_empty())
            .max_by_key(|s| (s.state.is_active(), s.updated_at))
            .map(|s| s.cwd.trim().to_owned());

        let card_dir = card.and_then(|c| {
            c.worktree
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    c.workspace
                        .as_ref()
                        .map(|w| w.path.trim())
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_owned)
        });
        let directory = acp_cwd
            .or(card_dir)
            .or_else(|| {
                project
                    .map(|p| p.directory.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                snap.projects
                    .iter()
                    .find(|p| snap.project_host(&p.id) == host && !p.directory.trim().is_empty())
                    .map(|p| p.directory.trim().to_owned())
            })
            .or_else(|| {
                snap.projects
                    .iter()
                    .find(|p| !p.directory.trim().is_empty())
                    .map(|p| p.directory.trim().to_owned())
            })
            .unwrap_or_default();

        (host, directory)
    })
}

/// Resolves `(host_id, directory)` for a card context.
pub(crate) fn resolve_card_file_scope(ui: Ui, card_id: &str) -> (String, String) {
    let hosts = ui.hosts.with_untracked(Clone::clone);
    ui.snapshot.with_untracked(|snap| {
        let card = snap.cards.iter().find(|c| c.id == card_id);
        let host = card
            .map(|c| snap.card_host(&c.id).to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| crate::chats::state::operating_host_id(&hosts, snap));
        let directory = card
            .and_then(|c| {
                c.worktree
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        c.workspace
                            .as_ref()
                            .map(|w| w.path.trim())
                            .filter(|s| !s.is_empty())
                    })
                    .map(str::to_owned)
            })
            .or_else(|| {
                card.and_then(|c| snap.projects.iter().find(|p| p.id == c.project_id))
                    .map(|p| p.directory.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        (host, directory)
    })
}

fn resolve_scope(
    ui: Ui,
    thread_id: Option<&str>,
    card_id: Option<&str>,
    authority: Option<&str>,
) -> (String, String) {
    let (mut host_id, directory) = if let Some(tid) = thread_id.filter(|s| !s.trim().is_empty()) {
        resolve_chat_thread_file_scope(ui, tid)
    } else if let Some(cid) = card_id.filter(|s| !s.trim().is_empty()) {
        resolve_card_file_scope(ui, cid)
    } else {
        let hosts = ui.hosts.with_untracked(Clone::clone);
        ui.snapshot.with_untracked(|snap| {
            let host = crate::chats::state::operating_host_id(&hosts, snap);
            let dir = snap
                .projects
                .iter()
                .find(|p| !p.directory.trim().is_empty())
                .map(|p| p.directory.trim().to_owned())
                .unwrap_or_default();
            (host, dir)
        })
    };

    if let Some(auth) = authority.map(str::trim).filter(|s| !s.is_empty()) {
        let matched = ui.hosts.with_untracked(|hosts| {
            hosts
                .iter()
                .find(|h| h.id.eq_ignore_ascii_case(auth) || h.name.eq_ignore_ascii_case(auth))
                .map(|h| h.id.clone())
        });
        if let Some(h) = matched {
            host_id = h;
        }
    }

    (host_id, directory)
}

/// Opens a clicked Markdown link in Mobile/WebUI chat:
/// - `http://` / `https://` -> external browser
/// - workspace/file paths (`file://`, relative, or absolute) -> [`MobileSheet::FilePreview`]
pub(crate) fn open_mobile_file_link(
    ui: Ui,
    state: MobileState,
    thread_id: Option<&str>,
    card_id: Option<&str>,
    raw: &str,
) -> bool {
    match parse_chat_link(raw) {
        ChatLinkTarget::Web(url) => {
            ui.open_external_url(url);
            true
        }
        ChatLinkTarget::File {
            authority,
            path,
            jump,
        } => {
            let (host_id, directory) = resolve_scope(ui, thread_id, card_id, authority.as_deref());
            state.open_sheet(MobileSheet::FilePreview(MobileFilePreview {
                host_id,
                directory,
                path,
                line: jump.map(|(l, _)| l as usize),
                column: jump.map(|(_, c)| c as usize),
            }));
            true
        }
        ChatLinkTarget::Ignore => false,
    }
}

/// Opens a direct workspace path (such as a Diff Summary row) in [`MobileSheet::FilePreview`].
pub(crate) fn open_mobile_workspace_path(
    ui: Ui,
    state: MobileState,
    thread_id: Option<&str>,
    card_id: Option<&str>,
    path: &str,
) {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return;
    }
    let (host_id, directory) = resolve_scope(ui, thread_id, card_id, None);
    state.open_sheet(MobileSheet::FilePreview(MobileFilePreview {
        host_id,
        directory,
        path: trimmed.to_owned(),
        line: None,
        column: None,
    }));
}

fn spawn_file_preview_load(
    ui: Ui,
    req: MobileFilePreview,
    load_state: Signal<FilePreviewLoadState>,
) {
    let host_opt = (!req.host_id.trim().is_empty()).then(|| req.host_id.clone());
    let directory = req.directory.clone();
    let path = req.path.clone();

    ui.spawn(async move {
        if let Some(mime) = image_mime_for_path(&path) {
            let mut offset = 0u64;
            let mut bytes = Vec::new();
            let mut expected_version: Option<String> = None;
            loop {
                if load_state.try_get().is_none() {
                    return;
                }
                let mut params = json!({
                    "directory": directory,
                    "path": path,
                    "offset": offset,
                    "max_bytes": READ_CHUNK_SIZE,
                });
                if let Some(ref h) = host_opt {
                    params["host_id"] = json!(h);
                }
                let res = ui
                    .call_routed_async("workspace.file.read_chunk", params, host_opt.as_deref())
                    .await;
                if load_state.try_get().is_none() {
                    return;
                }
                let value = match res {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = load_state.try_set(FilePreviewLoadState::Error(e.to_string()));
                        return;
                    }
                };
                let chunk: WorkspaceFileChunk = match serde_json::from_value(value) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = load_state.try_set(FilePreviewLoadState::Error(e.to_string()));
                        return;
                    }
                };
                if chunk.total_size > MAX_PREVIEW_IMAGE_BYTES {
                    let _ = load_state.try_set(FilePreviewLoadState::Error(
                        "Image exceeds 10 MB preview limit".to_owned(),
                    ));
                    return;
                }
                if let Some(ref prev_ver) = expected_version {
                    if *prev_ver != chunk.version {
                        let _ = load_state.try_set(FilePreviewLoadState::Error(
                            "Image changed while loading".to_owned(),
                        ));
                        return;
                    }
                } else {
                    expected_version = Some(chunk.version.clone());
                }
                let decoded = match STANDARD.decode(chunk.data_base64.trim()) {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = load_state.try_set(FilePreviewLoadState::Error(format!(
                            "Invalid image data: {e}"
                        )));
                        return;
                    }
                };
                bytes.extend_from_slice(&decoded);
                if bytes.len() as u64 > MAX_PREVIEW_IMAGE_BYTES {
                    let _ = load_state.try_set(FilePreviewLoadState::Error(
                        "Image exceeds 10 MB preview limit".to_owned(),
                    ));
                    return;
                }
                if chunk.eof || chunk.next_offset <= offset {
                    let display_name = std::path::Path::new(&chunk.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(path.as_str())
                        .to_owned();
                    let dims = crate::image_preview::infer_dimensions_from_bytes(&bytes);
                    let encoded = STANDARD.encode(&bytes);
                    let _ = load_state.try_set(FilePreviewLoadState::Image(ImagePreview {
                        name: display_name,
                        mime_type: mime.to_owned(),
                        data_base64: encoded,
                        width: dims.map(|(w, _)| w),
                        height: dims.map(|(_, h)| h),
                    }));
                    return;
                }
                offset = chunk.next_offset;
            }
        } else {
            let mut params = json!({
                "directory": directory,
                "path": path,
            });
            if let Some(ref h) = host_opt {
                params["host_id"] = json!(h);
            }
            match ui
                .call_routed_async("workspace.file.read", params, host_opt.as_deref())
                .await
            {
                Ok(val) => match serde_json::from_value::<WorkspaceFile>(val) {
                    Ok(file) => {
                        let _ = load_state.try_set(FilePreviewLoadState::Text {
                            resolved_path: file.path,
                            text: file.text,
                        });
                    }
                    Err(e) => {
                        let _ = load_state.try_set(FilePreviewLoadState::Error(e.to_string()));
                    }
                },
                Err(e) => {
                    let _ = load_state.try_set(FilePreviewLoadState::Error(e.to_string()));
                }
            }
        }
    });
}

/// Body view for [`MobileSheet::FilePreview`].
pub(crate) fn file_preview_sheet_body(ui: Ui, req: MobileFilePreview) -> View {
    let load_state: Signal<FilePreviewLoadState> = signal(FilePreviewLoadState::Loading);
    let target_line = req.line;
    let fallback_path = req.path.clone();
    spawn_file_preview_load(ui, req, load_state);

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3()
        .child(dynamic(move || match load_state.get() {
            FilePreviewLoadState::Loading => view()
                .w_full()
                .py_6()
                .items_center()
                .justify_center()
                .child(mobile_footnote("Loading preview..."))
                .into_element(),
            FilePreviewLoadState::Error(err) => view()
                .w_full()
                .gap_2()
                .py_3()
                .child(
                    text(fallback_path.clone())
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .selectable(true),
                )
                .child(
                    text(err)
                        .text_size(px(13.))
                        .text_color(DANGER)
                        .selectable(true),
                )
                .into_element(),
            FilePreviewLoadState::Image(preview) => {
                let uri = data_uri(&preview.mime_type, &preview.data_base64);
                let dims = preview.resolved_dimensions();
                let meta = match dims {
                    Some((w, h)) => format!("{w}×{h} · {}", preview.approx_size_label()),
                    None => format!("{} · {}", preview.mime_type, preview.approx_size_label()),
                };
                let (box_w, box_h) = fit_image_box(dims, 340.0, 480.0, 320.0, 240.0);
                view()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .py_2()
                    .child(
                        view()
                            .w_full()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.))
                            .overflow_hidden()
                            .bg(INSET)
                            .p_2()
                            .child(
                                image(uri)
                                    .w(px(box_w))
                                    .h(px(box_h))
                                    .object_fit(nsh_core::ResizeMode::Contain),
                            ),
                    )
                    .child(mobile_footnote(meta))
                    .into_element()
            }
            FilePreviewLoadState::Text {
                resolved_path,
                text: body,
            } => {
                let display_path = if resolved_path.trim().is_empty() {
                    fallback_path.clone()
                } else {
                    resolved_path
                };
                let all_lines: Vec<&str> = body.lines().collect();
                let total_lines = all_lines.len();
                let truncated = total_lines > MAX_DISPLAY_LINES;
                let mut code_col = view()
                    .w_full()
                    .min_w(px(0.))
                    .rounded(px(8.))
                    .bg(INSET)
                    .py_2();
                for (idx, line_text) in all_lines.into_iter().take(MAX_DISPLAY_LINES).enumerate() {
                    let line_no = idx + 1;
                    let is_target = target_line == Some(line_no);
                    let mut row = view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_start()
                        .gap_2p5()
                        .px_3()
                        .py_0p5();
                    if is_target {
                        row = row.bg(ACCENT_FILL);
                    }
                    code_col = code_col.child(
                        row.child(
                            text(format!("{line_no:>4}"))
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .text_color(if is_target { ACCENT } else { MUTED })
                                .tabular_nums()
                                .flex_shrink_0(),
                        )
                        .child(
                            text(line_text.to_owned())
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .text_color(TEXT)
                                .flex_1()
                                .min_w(px(0.))
                                .selectable(true),
                        ),
                    );
                }
                let mut out = view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_2()
                    .child(
                        text(display_path)
                            .font_family(MONO_FONT)
                            .text_size(px(11.5))
                            .text_color(MUTED)
                            .selectable(true),
                    )
                    .child(code_col);
                if truncated {
                    out = out.child(mobile_footnote(format!(
                        "{MAX_DISPLAY_LINES} of {total_lines} lines"
                    )));
                }
                out.into_element()
            }
        }))
}
