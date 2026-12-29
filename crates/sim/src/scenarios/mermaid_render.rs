//! Named DST scenario: `mermaid_render`.
//!
//! Verifies deterministic Mermaid SVG rendering, zero `<foreignObject>` output,
//! transparent Light/Dark/named theme adaptation, streaming unclosed vs closed
//! Markdown fence segmentation, syntax-error and 64 KiB silent fallback, SVG
//! `viewBox`/`width`/`height` dimension parsing, and bounded `LruCache` eviction.

use anyhow::{Result, ensure};
use base64::Engine as _;
use canban_ui_kit::{
    cache::LruCache,
    markdown::{MarkdownSegment, split_markdown_segments},
    mermaid::{
        MAX_MERMAID_SOURCE_BYTES, RenderedMermaid, fit_diagram_box, parse_svg_dimensions,
        render_mermaid_svg,
    },
};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

pub const MERMAID_RENDER_REQUIRED_COVERAGE: &[&str] = &[
    "mermaid_render.deterministic_svg_and_no_foreign_object",
    "mermaid_render.theme_adaptation_light_dark_named",
    "mermaid_render.streaming_unclosed_vs_closed_fence",
    "mermaid_render.syntax_error_and_size_cap_silent_fallback",
    "mermaid_render.svg_viewbox_dimensions_and_fit",
    "mermaid_render.lru_cache_bounded_eviction",
];

pub fn run(seed: u64) -> Result<u64> {
    let cfg = SimWorldConfig::desktop_default(seed, "mermaid_render");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let flowchart = "flowchart LR\n  A[Request] --> B{Validate}\n  B -->|OK| C[Persist]\n  B -->|Err| D[Fallback]\n";
        let sequence = "sequenceDiagram\n  User->>AppServer: workflow.trigger\n  AppServer-->>User: write receipt\n";

        // 1. Deterministic SVG output with pure `<text>` and zero `<foreignObject>`.
        let dark = canban_themes::resolve("canban");
        let r1 = render_mermaid_svg(flowchart, dark)
            .ok_or_else(|| anyhow::anyhow!("flowchart must render under dark theme"))?;
        let r2 = render_mermaid_svg(flowchart, dark)
            .ok_or_else(|| anyhow::anyhow!("flowchart second render must succeed"))?;
        ensure!(
            r1 == r2,
            "render_mermaid_svg must be byte-for-byte deterministic"
        );
        ensure!(
            r1.svg.contains("<text") && !r1.svg.contains("<foreignObject"),
            "Mermaid SVG must use pure <text> without <foreignObject>"
        );
        ensure!(
            r1.data_uri.starts_with("data:image/svg+xml;base64,"),
            "Mermaid data URI must use image/svg+xml;base64"
        );
        ensure!(
            r1.width > 0 && r1.height > 0,
            "rendered Mermaid diagram must have positive intrinsic dimensions"
        );
        let seq = render_mermaid_svg(sequence, dark)
            .ok_or_else(|| anyhow::anyhow!("sequenceDiagram must render under dark theme"))?;
        ensure!(
            seq.svg.contains("<text") && !seq.svg.contains("<foreignObject"),
            "sequenceDiagram SVG must use pure <text> without <foreignObject>"
        );
        // Gantt with leading comment + explicit CSS todayMarker must still disable wall-clock todayMarker.
        let gantt = "%% comment\ngantt\n  title Release\n  dateFormat YYYY-MM-DD\n  todayMarker stroke-width:5px\n  section Core\n  Ship :a1, 2026-01-01, 3d\n";
        let g1 = render_mermaid_svg(gantt, dark)
            .ok_or_else(|| anyhow::anyhow!("gantt diagram must render deterministically"))?;
        let g2 = render_mermaid_svg(gantt, dark)
            .ok_or_else(|| anyhow::anyhow!("gantt second render must succeed"))?;
        ensure!(
            g1 == g2 && !g1.svg.contains("class=\"today\""),
            "gantt diagram must suppress wall-clock todayMarker even with leading comment and explicit CSS todayMarker"
        );
        world.hit("mermaid_render.deterministic_svg_and_no_foreign_object");

        // 2. Light / Dark / Named theme adaptation produces distinct readable SVGs with transparent canvas.
        let light = canban_themes::resolve("paper");
        let dracula = canban_themes::resolve("dracula");
        let r_light = render_mermaid_svg(flowchart, light)
            .ok_or_else(|| anyhow::anyhow!("flowchart must render under paper light theme"))?;
        let r_dracula = render_mermaid_svg(flowchart, dracula)
            .ok_or_else(|| anyhow::anyhow!("flowchart must render under dracula theme"))?;
        ensure!(
            r1.svg != r_light.svg && r1.svg != r_dracula.svg,
            "distinct themes must produce distinct themed SVG palettes"
        );
        ensure!(
            r1.svg.contains("#e7ecf4") && r_light.svg.contains("#0f172a"),
            "dark and light themes must apply their respective high-contrast foreground text colors"
        );
        world.hit("mermaid_render.theme_adaptation_light_dark_named");

        // 3. Unified Markdown fence splitter distinguishes streaming unclosed vs closed fences.
        let streaming = "Intro\n```mermaid\nflowchart LR\n  A --> B\n";
        let streaming_segs = split_markdown_segments(streaming);
        ensure!(streaming_segs.len() == 2);
        ensure!(matches!(
            &streaming_segs[1],
            MarkdownSegment::CodeBlock {
                language,
                closed: false,
                ..
            } if language == "mermaid"
        ));

        let closed_md = "Intro\n```mermaid\nflowchart LR\n  A --> B\n```\nOutro\n";
        let closed_segs = split_markdown_segments(closed_md);
        ensure!(closed_segs.len() == 3);
        ensure!(matches!(
            &closed_segs[1],
            MarkdownSegment::CodeBlock {
                language,
                closed: true,
                ..
            } if language == "mermaid"
        ));
        world.hit("mermaid_render.streaming_unclosed_vs_closed_fence");

        // 4. Empty, syntax-error, and >64 KiB sources silently return None without panicking.
        ensure!(render_mermaid_svg("", dark).is_none());
        ensure!(render_mermaid_svg("   \n\t ", dark).is_none());
        ensure!(render_mermaid_svg("not_a_valid_diagram_kind ??? %%%", dark).is_none());
        let oversized = format!(
            "flowchart LR\n  A --> B\n{}",
            " ".repeat(MAX_MERMAID_SOURCE_BYTES + 16)
        );
        ensure!(render_mermaid_svg(&oversized, dark).is_none());
        world.hit("mermaid_render.syntax_error_and_size_cap_silent_fallback");

        // 5. SVG viewBox / width / height dimension parsing & proportional fitting.
        let vb_svg = br#"<?xml version="1.0" encoding="UTF-8"?><!-- comment --><svg xmlns="http://www.w3.org/2000/svg" width="100%" height="100%" viewBox="-10 -5 420.4 180.2"></svg>"#;
        ensure!(parse_svg_dimensions(vb_svg) == Some((421, 181)));
        let px_svg =
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="300px" height="150px"></svg>"#;
        ensure!(parse_svg_dimensions(px_svg) == Some((300, 150)));
        let vb_b64 = base64::engine::general_purpose::STANDARD.encode(vb_svg);
        ensure!(
            canban_ui::image_preview::infer_dimensions_from_base64("image/svg+xml", &vb_b64)
                == Some((421, 181)),
            "image_preview must infer SVG dimensions from base64 with XML prolog"
        );
        let (fw, fh) = fit_diagram_box(1280, 640, 640.0, 420.0);
        ensure!((fw - 640.0).abs() < 0.5 && (fh - 320.0).abs() < 0.5);
        world.hit("mermaid_render.svg_viewbox_dimensions_and_fit");

        // 6. Bounded deterministic LruCache eviction keyed by (source, theme_id).
        let mut cache: LruCache<(String, &'static str), Option<RenderedMermaid>> = LruCache::new(2);
        cache.insert((flowchart.to_owned(), dark.id), Some(r1.clone()));
        cache.insert((flowchart.to_owned(), light.id), Some(r_light.clone()));
        // Touch dark entry so light becomes oldest.
        ensure!(cache.get(&(flowchart.to_owned(), dark.id)).is_some());
        cache.insert((sequence.to_owned(), dark.id), Some(seq.clone()));
        ensure!(cache.len() == 2);
        ensure!(cache.peek(&(flowchart.to_owned(), light.id)).is_none());
        ensure!(cache.peek(&(flowchart.to_owned(), dark.id)).is_some());
        ensure!(cache.peek(&(sequence.to_owned(), dark.id)).is_some());
        world.hit("mermaid_render.lru_cache_bounded_eviction");

        world.advance(std::time::Duration::from_millis(200))?;
        oracle.check_final_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
