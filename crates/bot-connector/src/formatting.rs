//! UTF-16-exact message length counting, Markdown-to-Telegram-HTML conversion,
//! and code-fence-preserving chunking.

/// Exact UTF-16 code-unit length (matching Telegram's 4,096 UTF-16 unit limit).
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Escape `&`, `<`, and `>` for safe inclusion inside Telegram HTML text nodes.
pub fn escape_telegram_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn is_safe_link_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("tg://")
        || trimmed.starts_with("mailto:")
}

/// Convert common Markdown formatting (fenced code blocks, inline code, bold, italic, links)
/// into Telegram-compatible HTML while escaping all raw `&`, `<`, and `>` outside tags.
pub fn markdown_to_telegram_html(md: &str) -> String {
    let mut out = String::with_capacity(md.len().saturating_add(32));
    let mut in_fence = false;
    let mut fence_lang = String::new();
    let mut fence_buf = String::new();
    let mut first_line = true;

    for line in md.split('\n') {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                if !first_line {
                    out.push('\n');
                }
                first_line = false;
                in_fence = true;
                fence_lang = rest
                    .trim()
                    .chars()
                    .take_while(|c| {
                        c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '+'
                    })
                    .collect();
                fence_buf.clear();
            } else {
                in_fence = false;
                if fence_lang.is_empty() {
                    out.push_str("<pre>");
                    out.push_str(&escape_telegram_html(&fence_buf));
                    out.push_str("</pre>");
                } else {
                    out.push_str("<pre><code class=\"language-");
                    out.push_str(&escape_html_attr(&fence_lang));
                    out.push_str("\">");
                    out.push_str(&escape_telegram_html(&fence_buf));
                    out.push_str("</code></pre>");
                }
                fence_lang.clear();
                fence_buf.clear();
            }
            continue;
        }

        if in_fence {
            if !fence_buf.is_empty() {
                fence_buf.push('\n');
            }
            fence_buf.push_str(line);
        } else {
            if !first_line {
                out.push('\n');
            }
            first_line = false;
            render_inline_markdown(line, &mut out);
        }
    }

    // Flush unclosed fence cleanly so output HTML is always well-formed.
    if in_fence {
        if fence_lang.is_empty() {
            out.push_str("<pre>");
            out.push_str(&escape_telegram_html(&fence_buf));
            out.push_str("</pre>");
        } else {
            out.push_str("<pre><code class=\"language-");
            out.push_str(&escape_html_attr(&fence_lang));
            out.push_str("\">");
            out.push_str(&escape_telegram_html(&fence_buf));
            out.push_str("</code></pre>");
        }
    }

    out
}

fn render_inline_markdown(line: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end_rel) = line[i + 1..].find('`')
        {
            let code_content = &line[i + 1..i + 1 + end_rel];
            out.push_str("<code>");
            out.push_str(&escape_telegram_html(code_content));
            out.push_str("</code>");
            i += end_rel + 2;
            continue;
        }

        // Markdown link: [label](url)
        if bytes[i] == b'['
            && let Some(close_bracket) = line[i + 1..].find(']')
        {
            let after_bracket = i + 1 + close_bracket + 1;
            if after_bracket < len
                && bytes[after_bracket] == b'('
                && let Some(close_paren) = line[after_bracket + 1..].find(')')
            {
                let label = &line[i + 1..i + 1 + close_bracket];
                let url = &line[after_bracket + 1..after_bracket + 1 + close_paren];
                if !label.is_empty() && is_safe_link_url(url) {
                    out.push_str("<a href=\"");
                    out.push_str(&escape_html_attr(url.trim()));
                    out.push_str("\">");
                    out.push_str(&escape_telegram_html(label));
                    out.push_str("</a>");
                    i = after_bracket + 1 + close_paren + 1;
                    continue;
                }
            }
        }

        // Bold: **...**
        if i + 1 < len
            && bytes[i] == b'*'
            && bytes[i + 1] == b'*'
            && let Some(end_rel) = line[i + 2..].find("**")
            && end_rel > 0
        {
            let inner = &line[i + 2..i + 2 + end_rel];
            out.push_str("<b>");
            render_inline_markdown(inner, out);
            out.push_str("</b>");
            i += end_rel + 4;
            continue;
        }

        // Italic: *...*
        if bytes[i] == b'*'
            && (i + 1 < len && bytes[i + 1] != b' ' && bytes[i + 1] != b'*')
            && let Some(end_rel) = line[i + 1..].find('*')
            && end_rel > 0
            && !line[i + 1..i + 1 + end_rel].ends_with(' ')
        {
            let inner = &line[i + 1..i + 1 + end_rel];
            out.push_str("<i>");
            render_inline_markdown(inner, out);
            out.push_str("</i>");
            i += end_rel + 2;
            continue;
        }

        // Italic: _..._ (word-boundary guarded so snake_case identifiers are never mangled)
        if bytes[i] == b'_' {
            let prev_is_word = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
            if !prev_is_word
                && i + 1 < len
                && bytes[i + 1] != b' '
                && bytes[i + 1] != b'_'
                && let Some(end_rel) = line[i + 1..].find('_')
                && end_rel > 0
            {
                let after = i + 1 + end_rel + 1;
                let next_is_word = after < len && bytes[after].is_ascii_alphanumeric();
                let inner = &line[i + 1..i + 1 + end_rel];
                if !next_is_word && !inner.ends_with(' ') {
                    out.push_str("<i>");
                    render_inline_markdown(inner, out);
                    out.push_str("</i>");
                    i = after;
                    continue;
                }
            }
        }

        // Plain character (UTF-8 safe).
        let ch = line[i..].chars().next().unwrap();
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        i += ch.len_utf8();
    }
}

/// Update fence tracking across a slice of text, returning the active opening fence
/// header (e.g. `"```rust"`) if a code fence remains open at the end of `s`.
fn track_open_fence(initial: Option<String>, s: &str) -> Option<String> {
    let mut active = initial;
    for line in s.split('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if active.is_some() {
                active = None;
            } else {
                active = Some(trimmed.trim_end().to_owned());
            }
        }
    }
    active
}

/// Find the largest valid UTF-8 byte index `<= s.len()` whose prefix has `utf16_len <= budget`.
fn utf16_prefix_byte_end(s: &str, budget: usize) -> usize {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let w = ch.len_utf16();
        if units + w > budget {
            break;
        }
        units += w;
        end = idx + ch.len_utf8();
    }
    end
}

/// Choose a clean split point within `s[..hard_end]`, preferring paragraph (`\n\n`),
/// line (`\n`), then whitespace boundaries.
fn choose_split_point(s: &str, hard_end: usize) -> usize {
    if hard_end >= s.len() {
        return s.len();
    }
    let window = &s[..hard_end];
    let min_preferred = hard_end / 4;

    if let Some(pos) = window.rfind("\n\n")
        && pos >= min_preferred
    {
        return pos + 2;
    }
    if let Some(pos) = window.rfind('\n')
        && pos >= min_preferred
    {
        return pos + 1;
    }
    if let Some(pos) = window.rfind([' ', '\t'])
        && pos >= min_preferred
    {
        return pos + 1;
    }
    hard_end
}

/// Split `text` into chunks where EVERY chunk is guaranteed to have `utf16_len(&chunk) <= max_units`.
///
/// Prefers paragraph, line, and word boundaries, never splits a UTF-8 codepoint or UTF-16 surrogate
/// pair, and cleanly closes/reopens Markdown fenced code blocks across chunk boundaries.
pub fn chunk_utf16(text: &str, max_units: usize) -> Vec<String> {
    if text.is_empty() || max_units == 0 {
        return Vec::new();
    }
    if utf16_len(text) <= max_units {
        return vec![text.to_owned()];
    }

    const FENCE_CLOSE: &str = "\n```";
    let close_units = utf16_len(FENCE_CLOSE);

    let mut chunks = Vec::new();
    let mut remaining = text;
    let mut open_fence: Option<String> = None;

    while !remaining.is_empty() {
        let prefix = match &open_fence {
            Some(fence) => format!("{fence}\n"),
            None => String::new(),
        };
        let prefix_units = utf16_len(&prefix);

        // If the remaining text (plus any reopened fence prefix) already fits, emit final chunk.
        if prefix_units + utf16_len(remaining) <= max_units {
            let mut chunk = prefix;
            chunk.push_str(remaining);
            chunks.push(chunk);
            break;
        }

        // Reserve room for reopening prefix and a potential closing fence `\n````.
        let can_manage_fences = max_units > prefix_units + close_units + 1;
        let content_budget = if can_manage_fences {
            max_units - prefix_units - close_units
        } else {
            max_units.saturating_sub(prefix_units).max(1)
        };

        let hard_end = utf16_prefix_byte_end(remaining, content_budget);
        if hard_end == 0 {
            // Single char exceeds remaining budget (e.g. max_units == 1 with a 2-unit emoji);
            // advance by one char to guarantee forward progress.
            let ch = remaining.chars().next().unwrap();
            let ch_len = ch.len_utf8();
            chunks.push(remaining[..ch_len].to_owned());
            remaining = &remaining[ch_len..];
            open_fence = None;
            continue;
        }

        let split_at = choose_split_point(remaining, hard_end);
        let piece = &remaining[..split_at];
        let next_open_fence = if can_manage_fences {
            track_open_fence(open_fence.clone(), piece)
        } else {
            None
        };

        let mut chunk = String::with_capacity(prefix.len() + piece.len() + FENCE_CLOSE.len());
        chunk.push_str(&prefix);
        chunk.push_str(piece);
        if next_open_fence.is_some() {
            if chunk.ends_with('\n') {
                chunk.push_str("```");
            } else {
                chunk.push_str(FENCE_CLOSE);
            }
        }
        chunks.push(chunk);

        remaining = &remaining[split_at..];
        open_fence = next_open_fence;
    }

    chunks
}
