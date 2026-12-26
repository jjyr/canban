//! Shared image dimension sniffing, aspect-preserving sizing, and lightbox preview modal
//! used across Desktop Chat, Mobile WebUI Chat, and the Workspace File Browser.

use base64::Engine as _;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::{Icon, chrome_button, label, muted, tokens::*};
#[cfg(not(target_arch = "wasm32"))]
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
    None
}

/// Decodes a bounded base64 prefix and extracts `(width, height)` when possible.
pub fn infer_dimensions_from_base64(mime_type: &str, data_base64: &str) -> Option<(u32, u32)> {
    let trimmed = data_base64.trim();
    if trimmed.is_empty() {
        return None;
    }
    // JPEG EXIF headers can precede SOF by several KiB; decode up to 48 KiB of base64.
    let prefix_chars = if mime_type.contains("jpeg") || mime_type.contains("jpg") {
        (trimmed.len().min(64 * 1024) / 4) * 4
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

/// Desktop full-screen lightbox dialog for previewing chat or workspace images.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_lightbox_dialog(preview_sig: Signal<Option<ImagePreview>>) -> impl IntoElement {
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
    let (box_w, box_h) = fit_image_box(dims, 860.0, 620.0, 640.0, 440.0);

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
                                        .child(muted(meta).text_size(px(11.5)).flex_shrink_0()),
                                )
                                .child(chrome_button(Icon::Close, "Close", move |_| close())),
                        )
                        .child(
                            view()
                                .p_4()
                                .items_center()
                                .justify_center()
                                .bg(BACKGROUND)
                                .child(
                                    image(uri)
                                        .w(px(box_w))
                                        .h(px(box_h))
                                        .object_fit(nsh_core::ResizeMode::Contain)
                                        .rounded(px(RADIUS_SM)),
                                ),
                        ),
                ),
        )
        .into_element()
}
