//! Generic error text sanitization (ANSI stripping and tail-preserving bounding) shared across
//! backend subprocesses, JSON-RPC error envelopes, and UI error banners.

/// Default maximum size (in UTF-8 bytes) for surfaced error messages across RPC and UI boundaries.
pub const MAX_ERROR_MESSAGE_BYTES: usize = 8 * 1024;

const HEAD_MAX_BYTES: usize = 240;

/// Strips ANSI CSI/OSC/escape sequences and control characters (keeping `\n` and `\t`).
pub fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\r' {
            continue;
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Sanitizes an error string for RPC transport and UI display:
/// - strips ANSI escape sequences and control characters,
/// - trims surrounding whitespace,
/// - if longer than `max_bytes`, preserves the opening context line (head) plus the trailing
///   failure lines (tail) with an explicit byte/KB omission notice in between.
pub fn sanitize_error_message(raw: &str, max_bytes: usize) -> String {
    let cleaned = strip_ansi_sequences(raw);
    let detail = cleaned.trim();
    if detail.len() <= max_bytes {
        return detail.to_owned();
    }
    if max_bytes < 128 {
        let end = floor_char_boundary(detail, max_bytes);
        return detail[..end].to_owned();
    }

    // Preserve the opening line (capped at HEAD_MAX_BYTES) so operation prefixes such as
    // `Git sync (main): git push: ...` stay visible above the omitted middle.
    let head_cap = HEAD_MAX_BYTES.min(max_bytes / 4);
    let first_line_end = detail.find('\n').unwrap_or(detail.len());
    let head_end = floor_char_boundary(detail, first_line_end.min(head_cap));
    let head = detail[..head_end].trim_end();

    let tail_budget = max_bytes.saturating_sub(head.len() + 64).max(64);
    let mut tail_start = ceil_char_boundary(detail, detail.len().saturating_sub(tail_budget));
    if tail_start < head_end {
        tail_start = head_end;
    }
    let snap_end = ceil_char_boundary(detail, (tail_start + 256).min(detail.len()));
    if let Some(rel_nl) = detail[tail_start..snap_end].find('\n') {
        let candidate = tail_start + rel_nl + 1;
        if candidate < detail.len() {
            tail_start = candidate;
        }
    }

    let omitted = tail_start.saturating_sub(head_end);
    if omitted == 0 {
        return detail.to_owned();
    }
    let omitted_label = if omitted >= 1024 {
        format!("{} KB", omitted / 1024)
    } else {
        format!("{omitted} bytes")
    };
    let tail = detail[tail_start..].trim_start_matches('\n');
    if head.is_empty() {
        format!("... ({omitted_label} earlier output omitted) ...\n{tail}")
    } else {
        format!("{head}\n... ({omitted_label} earlier output omitted) ...\n{tail}")
    }
}
