//! Pure, deterministic Mermaid-to-SVG renderer mapped 1:1 to `canban_themes::Theme`.
//!
//! Powered by pure-Rust `mermaid-svg` (MIT, zero native/OS dependencies, zero `<foreignObject>`).
//! Outputs pure SVG `<text>` encoded as `data:image/svg+xml;base64,...` so Desktop NSH (`resvg`)
//! and Mobile WebUI (`<img>`) render identical diagrams.
use base64::Engine as _;
use std::borrow::Cow;

/// Maximum Mermaid diagram source length accepted for rendering (64 KiB).
pub const MAX_MERMAID_SOURCE_BYTES: usize = 64 * 1024;

/// Rendered Mermaid diagram payload with intrinsic pixel dimensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedMermaid {
    pub svg: String,
    pub data_base64: String,
    pub data_uri: String,
    pub width: u32,
    pub height: u32,
}

fn hex_rgb(color: u32) -> Cow<'static, str> {
    Cow::Owned(format!("#{:06x}", color & 0x00ff_ffff))
}

/// Maps a Canban theme 1:1 onto a high-contrast `mermaid_svg::Theme` with a
/// transparent canvas so diagrams sit cleanly on `CODE_BG`, Lightbox `BACKGROUND`,
/// and Mobile `INSET` surfaces without mismatched sticker boxes.
pub fn mermaid_theme_for(theme: &canban_themes::Theme) -> mermaid_svg::Theme {
    let chrome = theme.chrome();
    let surface = hex_rgb(chrome[1]);
    let inset = hex_rgb(chrome[2]);
    let text = hex_rgb(chrome[3]);
    let muted = hex_rgb(chrome[4]);
    let border = hex_rgb(chrome[5]);
    let accent = hex_rgb(chrome[6]);
    let accent_soft = hex_rgb(chrome[11]);
    let attention_soft = hex_rgb(chrome[13]);
    let code_bg = hex_rgb(theme.code_bg());

    let palette: Vec<Cow<'static, str>> = vec![
        hex_rgb(theme.syntax_color(4)),
        hex_rgb(theme.syntax_color(2)),
        hex_rgb(theme.syntax_color(5)),
        hex_rgb(theme.syntax_color(3)),
        hex_rgb(theme.syntax_color(6)),
        hex_rgb(theme.syntax_color(1)),
        hex_rgb(chrome[6]),
        hex_rgb(chrome[10]),
        hex_rgb(chrome[12]),
        hex_rgb(chrome[9]),
        hex_rgb(chrome[4]),
        hex_rgb(chrome[5]),
    ];

    let mut out = if theme.is_light() {
        mermaid_svg::Theme::base()
    } else {
        mermaid_svg::Theme::dark()
    };
    out.fg = text.clone();
    out.fg_muted = muted.clone();
    out.bg = Cow::Borrowed("none");
    out.actor_fill = surface.clone();
    out.actor_stroke = border.clone();
    out.actor_text_color = Some(text.clone());
    out.lifeline = muted.clone();
    out.arrow_stroke = muted.clone();
    out.signal_text_color = Some(text.clone());
    out.note_fill = attention_soft;
    out.note_stroke = accent.clone();
    out.activation_fill = accent_soft.clone();
    out.activation_stroke = accent.clone();
    out.frame_label_fill = inset.clone();
    out.title_color = Some(text.clone());
    out.flow_node_fill = surface.clone();
    out.flow_node_stroke = border.clone();
    out.flow_edge_stroke = muted;
    out.flow_label_bg = code_bg;
    out.flow_cluster_fill = inset;
    out.flow_cluster_stroke = border;
    out.cscale_palette = Cow::Owned(palette.clone());
    out.pie_palette = Cow::Owned(palette.clone());
    out.git_palette = Cow::Owned(palette.clone());
    out.xychart_palette = Cow::Owned(palette);
    out.pie_stroke = Some(surface);
    out.commit_label_color = Some(text.clone());
    out.tag_label_color = Some(text);
    out.font_family = Cow::Borrowed(
        "Inter, -apple-system, BlinkMacSystemFont, \"Segoe UI\", \"DejaVu Sans\", sans-serif",
    );
    out.font_size = 14.0;
    out.responsive = false;
    out
}

/// Ensures `gantt` diagrams never read wall-clock `SystemTime::now()` (deterministic in DST
/// and safe on `wasm32-unknown-unknown` where `SystemTime::now()` panics).
///
/// Detects `gantt` even after leading blank lines, `%%` comments/directives, or `---` YAML
/// frontmatter, and appends `todayMarker off` so it overrides both an omitted marker and any
/// user-specified CSS `todayMarker <css>`.
fn sanitize_gantt_today_marker(trimmed: &str) -> Cow<'_, str> {
    let mut lines = trimmed.lines().peekable();
    // Skip optional YAML frontmatter (`---\n...\n---`).
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    }
    let is_gantt = lines
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("%%"))
        .is_some_and(|header| {
            header.eq_ignore_ascii_case("gantt")
                || header
                    .split_whitespace()
                    .next()
                    .is_some_and(|tok| tok.eq_ignore_ascii_case("gantt"))
        });
    if is_gantt {
        return Cow::Owned(format!("{trimmed}\n    todayMarker off"));
    }
    Cow::Borrowed(trimmed)
}

/// Renders a Mermaid diagram to a theme-adapted SVG and `data:image/svg+xml;base64,...` URI.
/// Returns `None` when the input is empty, exceeds [`MAX_MERMAID_SOURCE_BYTES`], or fails
/// to parse/render so callers can silently fall back to a plain code block.
pub fn render_mermaid_svg(source: &str, theme: &canban_themes::Theme) -> Option<RenderedMermaid> {
    let trimmed = source.trim();
    if trimmed.is_empty() || source.len() > MAX_MERMAID_SOURCE_BYTES {
        return None;
    }
    let normalized = sanitize_gantt_today_marker(trimmed);
    let mtheme = mermaid_theme_for(theme);
    let svg = mermaid_svg::render_with(&normalized, &mtheme).ok()?;
    if !svg.contains("<svg") {
        return None;
    }
    let (width, height) = parse_svg_dimensions(svg.as_bytes()).unwrap_or((640, 320));
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(svg.as_bytes());
    let data_uri = format!("data:image/svg+xml;base64,{data_base64}");
    Some(RenderedMermaid {
        svg,
        data_base64,
        data_uri,
        width,
        height,
    })
}

/// Parses intrinsic `(width, height)` in pixels from an `<svg ...>` header using `width`/`height`
/// attributes (ignoring percentage values) or falling back to `viewBox="minX minY w h"`.
pub fn parse_svg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let svg_start = text.find("<svg")?;
    let rest = &text[svg_start..];
    let tag_end = rest.find('>')?;
    let tag = &rest[..tag_end];

    let parse_len = |raw: &str| -> Option<u32> {
        let s = raw.trim();
        if s.is_empty() || s.ends_with('%') {
            return None;
        }
        let numeric = s
            .strip_suffix("px")
            .or_else(|| s.strip_suffix("pt"))
            .unwrap_or(s)
            .trim();
        let val: f32 = numeric.parse().ok()?;
        if !val.is_finite() || val <= 0.0 {
            return None;
        }
        Some((val.ceil() as u32).clamp(1, 16_384))
    };

    let attr = |name: &str| -> Option<&str> {
        let mut search = tag;
        while let Some(idx) = search.find(name) {
            let before_ok = idx == 0
                || search.as_bytes()[idx - 1].is_ascii_whitespace()
                || search.as_bytes()[idx - 1] == b'<';
            let after = &search[idx + name.len()..];
            if before_ok {
                let after = after.trim_start();
                if let Some(after_eq) = after.strip_prefix('=') {
                    let after_eq = after_eq.trim_start();
                    let quote = after_eq.as_bytes().first().copied()?;
                    if quote == b'"' || quote == b'\'' {
                        let rest = &after_eq[1..];
                        if let Some(end) = rest.find(quote as char) {
                            return Some(&rest[..end]);
                        }
                    }
                }
            }
            search = &search[idx + name.len()..];
        }
        None
    };

    if let (Some(w), Some(h)) = (
        attr("width").and_then(parse_len),
        attr("height").and_then(parse_len),
    ) {
        return Some((w, h));
    }

    let vb = attr("viewBox").or_else(|| attr("viewbox"))?;
    let nums: Vec<f32> = vb
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<f32>().ok())
        .collect();
    if nums.len() == 4
        && nums[2].is_finite()
        && nums[3].is_finite()
        && nums[2] > 0.0
        && nums[3] > 0.0
    {
        return Some((
            (nums[2].ceil() as u32).clamp(1, 16_384),
            (nums[3].ceil() as u32).clamp(1, 16_384),
        ));
    }
    None
}

/// Fits a diagram's intrinsic `(width, height)` proportionally within `(max_w, max_h)`
/// without upscaling small diagrams beyond 1:1.
pub fn fit_diagram_box(width: u32, height: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (max_w.min(360.0), max_h.min(200.0));
    }
    let w = width as f32;
    let h = height as f32;
    let scale = (max_w / w).min(max_h / h).min(1.0);
    (
        (w * scale).clamp(48.0_f32.min(max_w), max_w).round(),
        (h * scale).clamp(48.0_f32.min(max_h), max_h).round(),
    )
}
