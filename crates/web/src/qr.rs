//! Compact Unicode half-block QR code renderer for terminal output.

use anyhow::{Context, Result};
use qrcode::{Color, QrCode};

/// Renders `data` as a compact terminal QR code using Unicode half-block characters (`▀`, `▄`, `█`, ` `).
pub fn render_unicode_qr(data: &str) -> Result<String> {
    let code = QrCode::new(data.as_bytes()).context("Failed to encode QR code")?;
    let width = code.width();
    let quiet = 1usize;
    let total = width + quiet * 2;
    let is_dark = |x: usize, y: usize| -> bool {
        if x < quiet || y < quiet || x >= width + quiet || y >= width + quiet {
            return false;
        }
        code[(x - quiet, y - quiet)] == Color::Dark
    };

    let mut out = String::new();
    let mut y = 0usize;
    while y < total {
        for x in 0..total {
            let top = is_dark(x, y);
            let bottom = if y + 1 < total {
                is_dark(x, y + 1)
            } else {
                false
            };
            // Light background (white) = full block on dark terminals; invert if needed,
            // standard dark-module representation uses `█` for dark modules.
            let ch = match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        if y + 2 < total {
            out.push('\n');
        }
        y += 2;
    }
    Ok(out)
}
