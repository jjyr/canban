//! Shared image dimension sniffing, aspect-preserving sizing, and lightbox preview modal
//! used across Desktop Chat, Mobile WebUI Chat, and the Workspace File Browser.

use base64::Engine as _;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::{Icon, chrome_button, label, muted};
use canban_ui_kit::{Variant, compact_action, press_target, tokens::*};
use nsh_core::prelude::*;

/// Maximum file size (10 MiB) loaded for workspace image file previews.
pub const MAX_PREVIEW_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Active full-screen image preview payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePreview {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl ImagePreview {
    pub fn display_name(&self) -> String {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            "Image".to_owned()
        } else {
            trimmed.to_owned()
        }
    }

    pub fn resolved_dimensions(&self) -> Option<(u32, u32)> {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => infer_dimensions_from_base64(&self.mime_type, &self.data_base64),
        }
    }

    pub fn approx_size_label(&self) -> String {
        let approx_bytes = self.data_base64.len() * 3 / 4;
        if approx_bytes >= 1024 * 1024 {
            format!("{:.1} MB", approx_bytes as f64 / (1024.0 * 1024.0))
        } else {
            let kb = approx_bytes.div_ceil(1024).max(1);
            format!("{kb} KB")
        }
    }
}

/// Returns the image MIME type when `path` has a supported image file extension.
pub fn image_mime_for_path(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// Constructs a clean `data:<mime>;base64,<data>` URI.
pub fn data_uri(mime_type: &str, data_base64: &str) -> String {
    let clean_mime = if mime_type.trim().is_empty() {
        "image/png"
    } else {
        mime_type.trim()
    };
    let clean_b64 = data_base64.trim();
    format!("data:{clean_mime};base64,{clean_b64}")
}

/// Infers `(width, height)` in pixels from common image headers (PNG, GIF, WebP, JPEG, BMP)
/// without decoding the full bitmap. Works identically on Desktop and WASM.
pub fn infer_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + 4-byte length + "IHDR" + u32 width + u32 height.
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }
    // GIF: "GIF87a" / "GIF89a" + u16 LE width + u16 LE height.
    if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }
    // WebP: "RIFF" + size + "WEBP" + chunk ("VP8X" | "VP8 " | "VP8L").
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8X" {
            let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            return (w > 0 && h > 0).then_some((w, h));
        }
        if chunk == b"VP8 " && bytes.len() >= 30 && &bytes[23..26] == b"\x9d\x01\x2a" {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2f {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            return (w > 0 && h > 0).then_some((w, h));
        }
    }
    // BMP: "BM" + ... + i32 LE width @ 18 + i32 LE height @ 22.
    if bytes.len() >= 26 && &bytes[0..2] == b"BM" {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        return (w > 0 && h > 0).then_some((w, h));
    }
    // JPEG: scan markers for SOF0..SOF3 / SOF5..SOF7 / SOF9..SOF11 / SOF13..SOF15.
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 3 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if matches!(marker, 0x01 | 0xD0..=0xD8) {
                continue;
            }
            if i + 1 >= bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += seg_len;
        }
    }
    // SVG: parse `<svg ... width="..." height="..." viewBox="...">`.
    if let Some(dims) = canban_ui_kit::mermaid::parse_svg_dimensions(bytes) {
        return Some(dims);
    }
    None
}

/// Decodes a bounded base64 prefix and extracts `(width, height)` when possible.
pub fn infer_dimensions_from_base64(mime_type: &str, data_base64: &str) -> Option<(u32, u32)> {
    let trimmed = data_base64.trim();
    if trimmed.is_empty() {
        return None;
    }
    // JPEG EXIF headers can precede SOF by several KiB; SVG prologs/attributes may also exceed 512 bytes.
    let prefix_chars = if mime_type.contains("jpeg") || mime_type.contains("jpg") {
        (trimmed.len().min(64 * 1024) / 4) * 4
    } else if mime_type.contains("svg") {
        (trimmed.len().min(8 * 1024) / 4) * 4
    } else {
        (trimmed.len().min(512) / 4) * 4
    };
    if prefix_chars < 4 {
        return None;
    }
    let prefix = trimmed.get(..prefix_chars)?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(prefix)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(prefix))
        .ok()?;
    infer_dimensions_from_bytes(&decoded)
}

/// Fits a natural `(width, height)` proportionally within `(max_w, max_h)` without upscaling
/// small images beyond their natural size, returning `(fallback_w, fallback_h)` when unknown.
pub fn fit_image_box(
    natural: Option<(u32, u32)>,
    max_w: f32,
    max_h: f32,
    fallback_w: f32,
    fallback_h: f32,
) -> (f32, f32) {
    let Some((nw, nh)) = natural.filter(|&(w, h)| w > 0 && h > 0) else {
        return (fallback_w.min(max_w), fallback_h.min(max_h));
    };
    let w = nw as f32;
    let h = nh as f32;
    let scale = (max_w / w).min(max_h / h).min(1.0);
    let fitted_w = (w * scale).clamp(48.0_f32.min(max_w), max_w);
    let fitted_h = (h * scale).clamp(48.0_f32.min(max_h), max_h);
    (fitted_w.round(), fitted_h.round())
}

/// Computes zoomed image dimensions for lightbox toggle (`Fit` vs `100%` / `2×`).
pub fn zoomed_image_box(natural: Option<(u32, u32)>, fitted: (f32, f32)) -> (f32, f32) {
    if let Some((nw, nh)) = natural.filter(|&(w, h)| w > 0 && h > 0) {
        let w = nw as f32;
        let h = nh as f32;
        if w > fitted.0 * 1.15 || h > fitted.1 * 1.15 {
            return (w.min(4096.0).round(), h.min(4096.0).round());
        }
    }
    (
        (fitted.0 * 2.0).min(4096.0).round(),
        (fitted.1 * 2.0).min(4096.0).round(),
    )
}

/// Suggests a clean filename with extension for saving/downloading an image preview.
pub fn download_filename(img: &ImagePreview) -> String {
    let name = img.display_name();
    if std::path::Path::new(&name).extension().is_some() {
        return name;
    }
    let ext = match img.mime_type.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "image/x-icon" => "ico",
        _ => "png",
    };
    format!("{name}.{ext}")
}

#[cfg(not(target_arch = "wasm32"))]
fn save_image_to_disk(
    ui: crate::presenter::Ui,
    filename: String,
    data_base64: String,
    status: Signal<String>,
) {
    ui.spawn(async move {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data_base64.trim())
            .or_else(|_| {
                base64::engine::general_purpose::STANDARD_NO_PAD.decode(data_base64.trim())
            });
        let Ok(bytes) = decoded else {
            let _ = status.try_set("Invalid image data".to_owned());
            return;
        };
        let result = file_dialog()
            .title("Save Image")
            .button_label("Save")
            .file_name(filename)
            .save_file()
            .await;
        match result {
            Ok(Some(path)) => match std::fs::write(&path, bytes) {
                Ok(()) => {
                    let _ = status.try_set("Saved".to_owned());
                }
                Err(err) => {
                    let _ = status.try_set(format!("Save failed: {err}"));
                }
            },
            Ok(None) => {}
            Err(err) => {
                let _ = status.try_set(format!("Save failed: {err}"));
            }
        }
    });
}

/// Mobile viewport-responsive image viewer with zoom toggle and Copy / Download controls.
pub fn mobile_image_preview_body(
    ui: crate::presenter::Ui,
    preview: ImagePreview,
) -> impl IntoElement {
    let uri = data_uri(&preview.mime_type, &preview.data_base64);
    let dims = preview.resolved_dimensions();
    let meta = match dims {
        Some((w, h)) => format!("{w}×{h} · {}", preview.approx_size_label()),
        None => format!("{} · {}", preview.mime_type, preview.approx_size_label()),
    };
    let zoomed = signal(false);
    let feedback = signal(String::new());
    let copy_uri = uri.clone();
    #[cfg(not(target_arch = "wasm32"))]
    let dl_name = download_filename(&preview);
    #[cfg(not(target_arch = "wasm32"))]
    let dl_b64 = preview.data_base64.clone();
    #[cfg(target_arch = "wasm32")]
    let dl_uri = uri.clone();

    view()
        .w_full()
        .min_w(px(0.))
        .items_center()
        .gap_3()
        .py_2()
        .child(dynamic(move || {
            let (raw_vw, raw_vh) = ui.window_size.get();
            let vw = if raw_vw > 100.0 { raw_vw } else { 375.0 };
            let vh = if raw_vh > 100.0 { raw_vh } else { 667.0 };
            // Sheet uses p_4 (32px) + image container p_2 (16px) = 48px horizontal padding.
            let max_w = (vw - 48.0).clamp(220.0, 960.0);
            let max_h = (vh * 0.56).clamp(200.0, 720.0);
            let fitted = fit_image_box(dims, max_w, max_h, max_w, max_h * 0.75);
            let is_zoomed = zoomed.get();
            let (img_w, img_h) = if is_zoomed {
                zoomed_image_box(dims, fitted)
            } else {
                fitted
            };

            let img_el = press_target()
                .accessibility_label(Some(SharedString::from("Toggle zoom")))
                .on_press(move |_: &()| zoomed.update(|z| *z = !*z))
                .child(
                    image(uri.clone())
                        .w(px(img_w))
                        .h(px(img_h))
                        .object_fit(nsh_core::ResizeMode::Contain),
                );

            let stage = if is_zoomed {
                scroll()
                    .w_full()
                    .max_h(px(max_h))
                    .child(
                        view()
                            .min_w(px(img_w))
                            .items_center()
                            .justify_center()
                            .child(img_el),
                    )
                    .into_element()
            } else {
                img_el.into_element()
            };

            view()
                .w_full()
                .min_w(px(0.))
                .items_center()
                .justify_center()
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(INSET)
                .p_2()
                .child(stage)
                .into_element()
        }))
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(meta)
                        .text_size(px(12.))
                        .text_color(MUTED)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(dynamic(move || {
                            let label_txt = if zoomed.get() { "Fit" } else { "100%" };
                            compact_action(label_txt, Variant::Quiet, move |_| {
                                zoomed.update(|z| *z = !*z);
                            })
                            .into_element()
                        }))
                        .child(compact_action("Copy", Variant::Quiet, move |_| {
                            drop(set_clipboard_text(&copy_uri));
                            feedback.set("Copied".to_owned());
                        }))
                        .child(compact_action("Download", Variant::Quiet, move |_| {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                save_image_to_disk(ui, dl_name.clone(), dl_b64.clone(), feedback);
                            }
                            #[cfg(target_arch = "wasm32")]
                            {
                                drop(open_url(&dl_uri));
                                feedback.set("Opened".to_owned());
                            }
                        })),
                ),
        )
        .child(when(
            move || !feedback.with(String::is_empty),
            move || {
                text(move || feedback.get())
                    .text_size(px(11.5))
                    .text_color(ACCENT)
            },
        ))
}

/// Desktop full-screen lightbox dialog for previewing chat or workspace images.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_lightbox_dialog(
    ui: crate::presenter::Ui,
    preview_sig: Signal<Option<ImagePreview>>,
) -> impl IntoElement {
    let close = move || {
        let _ = preview_sig.try_set(None);
    };
    let Some(img) = preview_sig.get_untracked() else {
        return view().into_element();
    };
    let uri = data_uri(&img.mime_type, &img.data_base64);
    let title = img.display_name();
    let dims = img.resolved_dimensions();
    let meta = match dims {
        Some((w, h)) => format!("{w}×{h} · {}", img.approx_size_label()),
        None => img.approx_size_label(),
    };
    let zoomed = signal(false);
    let feedback = signal(String::new());
    let copy_uri = uri.clone();
    let dl_name = download_filename(&img);
    let dl_b64 = img.data_base64.clone();

    nsh_base::dialog()
        .animation(canban_ui_kit::motion::modal)
        .close_on_escape(true)
        .close_on_backdrop_press(true)
        .on_cancel(close)
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .p_6()
                .bg(rgba(0x000000cc))
                .items_center()
                .justify_center()
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .on_press(close)
                        .label("Dismiss image preview"),
                )
                .child(
                    view()
                        .relative()
                        .max_w(Percentage(0.92))
                        .max_h(Percentage(0.9))
                        .bg(SURFACE)
                        .border_1()
                        .border_color(BORDER)
                        .rounded(px(RADIUS))
                        .overflow_hidden()
                        .flex_col()
                        .child(
                            view()
                                .h(px(42.))
                                .px_4()
                                .flex_shrink_0()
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
                                            label(title)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_size(px(13.))
                                                .truncate(),
                                        )
                                        .child(muted(meta).text_size(px(11.5)).flex_shrink_0())
                                        .child(when(
                                            move || !feedback.with(String::is_empty),
                                            move || {
                                                text(move || feedback.get())
                                                    .text_size(px(11.5))
                                                    .text_color(ACCENT)
                                                    .flex_shrink_0()
                                            },
                                        )),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .flex_shrink_0()
                                        .child(dynamic(move || {
                                            let is_z = zoomed.get();
                                            compact_action(
                                                if is_z { "Fit" } else { "100%" },
                                                Variant::Quiet,
                                                move |_| zoomed.update(|z| *z = !*z),
                                            )
                                            .into_element()
                                        }))
                                        .child(chrome_button(Icon::Copy, "Copy", move |_| {
                                            drop(set_clipboard_text(&copy_uri));
                                            feedback.set("Copied".to_owned());
                                        }))
                                        .child(compact_action(
                                            "Download",
                                            Variant::Quiet,
                                            move |_| {
                                                save_image_to_disk(
                                                    ui,
                                                    dl_name.clone(),
                                                    dl_b64.clone(),
                                                    feedback,
                                                );
                                            },
                                        ))
                                        .child(chrome_button(Icon::Close, "Close", move |_| {
                                            close()
                                        })),
                                ),
                        )
                        .child(dynamic(move || {
                            let (raw_vw, raw_vh) = ui.window_size.get();
                            let vw = if raw_vw > 100.0 { raw_vw } else { 1280.0 };
                            let vh = if raw_vh > 100.0 { raw_vh } else { 800.0 };
                            let max_w = (vw * 0.88 - 32.0).max(240.0);
                            let max_h = (vh * 0.80 - 74.0).max(200.0);
                            let fitted =
                                fit_image_box(dims, max_w, max_h, max_w * 0.65, max_h * 0.65);
                            let is_zoomed = zoomed.get();
                            let (img_w, img_h) = if is_zoomed {
                                zoomed_image_box(dims, fitted)
                            } else {
                                fitted
                            };

                            let img_btn = press_target()
                                .accessibility_label("Toggle zoom")
                                .on_press(move |_: &()| zoomed.update(|z| *z = !*z))
                                .child(
                                    image(uri.clone())
                                        .w(px(img_w))
                                        .h(px(img_h))
                                        .object_fit(nsh_core::ResizeMode::Contain)
                                        .rounded(px(RADIUS_SM)),
                                );

                            if is_zoomed {
                                scroll()
                                    .w(px(max_w.min(img_w + 32.0)))
                                    .h(px(max_h.min(img_h + 32.0)))
                                    .bg(BACKGROUND)
                                    .child(
                                        view()
                                            .p_4()
                                            .min_w(px(img_w))
                                            .items_center()
                                            .justify_center()
                                            .child(img_btn),
                                    )
                                    .into_element()
                            } else {
                                view()
                                    .p_4()
                                    .items_center()
                                    .justify_center()
                                    .bg(BACKGROUND)
                                    .child(img_btn)
                                    .into_element()
                            }
                        })),
                ),
        )
        .into_element()
}
