//! Shared Markdown reading and source editing. NSH owns the rope, selections,
//! undo stack and caret completion; changing height/preview never remounts it.
use super::tokens::*;
use nsh_base::TextViewElement;
#[cfg(not(target_arch = "wasm32"))]
use nsh_base::{Editor, EditorApi, EditorElement, editor::EditorLanguage};
use nsh_core::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
static PROSE_MARKDOWN: EditorLanguage = EditorLanguage::new("canban-markdown")
    .word_chars("-")
    .auto_close(&[('(', ')'), ('[', ']'), ('{', '}'), ('"', '"'), ('`', '`')])
    .string_quotes("")
    .tab_size(2);

#[cfg(not(target_arch = "wasm32"))]
pub fn install_editor_language() {
    nsh_base::editor::register_language(&PROSE_MARKDOWN);
}

/// Read-only Markdown with native text selection and clipboard shortcuts.
pub fn reader(body: impl Fn() -> String + 'static) -> TextViewElement {
    nsh_base::text_view()
        .markdown(move || Some(body().into()))
        .selectable(true)
        .text_size(px(PROSE_SIZE))
        .line_height(px(PROSE_LINE_HEIGHT))
        .text_color(TEXT)
        .min_w(px(0.))
}

/// Read-only Markdown rendered from a pre-parsed [`nsh_base::text_view::Document`].
pub fn reader_doc(doc: nsh_base::text_view::Document) -> TextViewElement {
    nsh_base::text_view()
        .document(move || Some(doc.clone()))
        .selectable(true)
        .text_size(px(PROSE_SIZE))
        .line_height(px(PROSE_LINE_HEIGHT))
        .text_color(TEXT)
        .min_w(px(0.))
}

#[derive(Debug, PartialEq, Eq)]
pub enum MarkdownSegment {
    Prose(String),
    CodeBlock {
        language: String,
        code: String,
        closed: bool,
    },
}

fn parse_fence_open(line: &str) -> Option<(char, usize, String)> {
    let stripped = line.trim_end_matches(['\r', '\n']);
    let leading_spaces = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &stripped[leading_spaces..];
    let fence_char = rest.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let fence_len = rest.chars().take_while(|&c| c == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let info = rest[fence_len..].trim();
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    let language = info
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    Some((fence_char, fence_len, language))
}

fn is_fence_close(line: &str, fence_char: char, fence_len: usize) -> bool {
    let stripped = line.trim_end_matches(['\r', '\n']);
    let leading_spaces = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &stripped[leading_spaces..];
    let count = rest.chars().take_while(|&c| c == fence_char).count();
    count >= fence_len && rest[count..].trim().is_empty()
}

pub fn split_markdown_segments(source: &str) -> Vec<MarkdownSegment> {
    let mut segments = Vec::new();
    let mut prose = String::new();
    let mut active_fence: Option<(char, usize, String, String)> = None;

    for line in source.split_inclusive('\n') {
        if let Some((fc, flen, lang, mut code)) = active_fence.take() {
            if is_fence_close(line, fc, flen) {
                if code.ends_with('\n') {
                    code.pop();
                    if code.ends_with('\r') {
                        code.pop();
                    }
                }
                segments.push(MarkdownSegment::CodeBlock {
                    language: lang,
                    code,
                    closed: true,
                });
            } else {
                code.push_str(line);
                active_fence = Some((fc, flen, lang, code));
            }
        } else if let Some((fc, flen, lang)) = parse_fence_open(line) {
            let trimmed = prose.trim();
            if !trimmed.is_empty() {
                segments.push(MarkdownSegment::Prose(
                    prose.trim_end_matches(['\r', '\n']).to_owned(),
                ));
            }
            prose.clear();
            active_fence = Some((fc, flen, lang, String::new()));
        } else {
            prose.push_str(line);
        }
    }

    if let Some((_, _, lang, mut code)) = active_fence {
        if code.ends_with('\n') {
            code.pop();
            if code.ends_with('\r') {
                code.pop();
            }
        }
        segments.push(MarkdownSegment::CodeBlock {
            language: lang,
            code,
            closed: false,
        });
    } else if !prose.trim().is_empty() {
        segments.push(MarkdownSegment::Prose(
            prose.trim_end_matches(['\r', '\n']).to_owned(),
        ));
    }

    segments
}

const CODE_COLLAPSE_LINE_LIMIT: usize = 25;
const MAX_SYNTAX_HIGHLIGHT_BYTES: usize = 32_768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyntaxLang {
    Rust,
    JsTs,
    Python,
    Shell,
    Json,
    Yaml,
    Diff,
    Sql,
    Toml,
    Plain,
}

impl SyntaxLang {
    fn from_fence(lang: &str) -> Self {
        match lang.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Self::Rust,
            "ts" | "tsx" | "js" | "jsx" | "typescript" | "javascript" => Self::JsTs,
            "py" | "python" => Self::Python,
            "sh" | "bash" | "zsh" | "shell" => Self::Shell,
            "json" | "jsonc" => Self::Json,
            "yaml" | "yml" => Self::Yaml,
            "diff" | "patch" => Self::Diff,
            "sql" => Self::Sql,
            "toml" => Self::Toml,
            _ => Self::Plain,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyntaxKind {
    Plain,
    Keyword,
    String,
    TypeOrMacro,
    Number,
    Comment,
    DiffAdd,
    DiffDel,
}

fn ansi_adaptive(slot: usize) -> nsh_core::element::AdaptiveColor {
    let color = nsh_core::element::rgb(current_theme().syntax_color(slot)).to_hsla();
    nsh_core::element::AdaptiveColor {
        light: color,
        dark: color,
    }
}

fn syntax_color(kind: SyntaxKind) -> nsh_core::element::AdaptiveColor {
    match kind {
        SyntaxKind::Plain => TEXT.resolve(),
        SyntaxKind::Keyword => ansi_adaptive(4),
        SyntaxKind::String => ansi_adaptive(2),
        SyntaxKind::TypeOrMacro => ansi_adaptive(5),
        SyntaxKind::Number => ansi_adaptive(3),
        SyntaxKind::Comment => MUTED.resolve(),
        SyntaxKind::DiffAdd => SUCCESS.resolve(),
        SyntaxKind::DiffDel => DANGER.resolve(),
    }
}

fn is_keyword(lang: SyntaxLang, word: &str) -> bool {
    match lang {
        SyntaxLang::Rust => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        SyntaxLang::JsTs => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "new"
                | "null"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "static"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "type"
                | "typeof"
                | "undefined"
                | "var"
                | "void"
                | "while"
                | "yield"
        ),
        SyntaxLang::Python => matches!(
            word,
            "False"
                | "None"
                | "True"
                | "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "match"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        SyntaxLang::Shell => matches!(
            word,
            "case"
                | "do"
                | "done"
                | "elif"
                | "else"
                | "esac"
                | "export"
                | "fi"
                | "for"
                | "function"
                | "if"
                | "in"
                | "local"
                | "readonly"
                | "return"
                | "set"
                | "shift"
                | "then"
                | "unset"
                | "until"
                | "while"
        ),
        SyntaxLang::Json | SyntaxLang::Yaml | SyntaxLang::Toml => {
            matches!(word, "true" | "false" | "null" | "yes" | "no")
        }
        SyntaxLang::Sql => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "ALTER"
                | "DROP"
                | "TABLE"
                | "INDEX"
                | "VIEW"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "OUTER"
                | "ON"
                | "AS"
                | "AND"
                | "OR"
                | "NOT"
                | "IN"
                | "IS"
                | "NULL"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "HAVING"
                | "LIMIT"
                | "OFFSET"
                | "DISTINCT"
                | "UNION"
                | "CASE"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "END"
                | "PRIMARY"
                | "KEY"
                | "FOREIGN"
                | "REFERENCES"
                | "DEFAULT"
                | "UNIQUE"
                | "BEGIN"
                | "COMMIT"
                | "ROLLBACK"
                | "WITH"
                | "RETURNING"
        ),
        SyntaxLang::Diff | SyntaxLang::Plain => false,
    }
}

fn push_span(
    out: &mut Vec<(SyntaxKind, usize, usize)>,
    kind: SyntaxKind,
    start: usize,
    end: usize,
) {
    if start >= end {
        return;
    }
    if let Some((last_kind, _, last_end)) = out.last_mut()
        && *last_kind == kind
        && *last_end == start
    {
        *last_end = end;
        return;
    }
    out.push((kind, start, end));
}

fn scan_quoted(s: &str, quote: u8) -> usize {
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == quote {
            return i + 1;
        }
        if b == b'\n' && quote != b'`' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_number(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0;
    if bytes.starts_with(b"0x")
        || bytes.starts_with(b"0X")
        || bytes.starts_with(b"0b")
        || bytes.starts_with(b"0B")
        || bytes.starts_with(b"0o")
        || bytes.starts_with(b"0O")
    {
        i = 2;
    }
    while i < bytes.len()
        && (bytes[i].is_ascii_hexdigit()
            || bytes[i] == b'_'
            || (bytes[i] == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()))
    {
        i += 1;
    }
    i
}

fn tokenize_code(lang: SyntaxLang, source: &str) -> Vec<(SyntaxKind, usize, usize)> {
    let mut out = Vec::new();
    if lang == SyntaxLang::Plain {
        push_span(&mut out, SyntaxKind::Plain, 0, source.len());
        return out;
    }
    if lang == SyntaxLang::Diff {
        let mut offset = 0;
        for line in source.split_inclusive('\n') {
            let kind = if line.starts_with("+++") || line.starts_with("---") {
                SyntaxKind::Comment
            } else if line.starts_with("@@") {
                SyntaxKind::TypeOrMacro
            } else if line.starts_with('+') {
                SyntaxKind::DiffAdd
            } else if line.starts_with('-') {
                SyntaxKind::DiffDel
            } else {
                SyntaxKind::Plain
            };
            let end = offset + line.len();
            push_span(&mut out, kind, offset, end);
            offset = end;
        }
        return out;
    }

    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line_start = true;

    while i < len {
        let rest = &source[i..];
        let b = bytes[i];

        if b == b'\n' {
            push_span(&mut out, SyntaxKind::Plain, i, i + 1);
            i += 1;
            line_start = true;
            continue;
        }

        // Line comments
        let is_slash_comment =
            matches!(lang, SyntaxLang::Rust | SyntaxLang::JsTs | SyntaxLang::Json)
                && rest.starts_with("//");
        let is_hash_comment = matches!(
            lang,
            SyntaxLang::Python | SyntaxLang::Shell | SyntaxLang::Yaml | SyntaxLang::Toml
        ) && b == b'#';
        let is_sql_comment = lang == SyntaxLang::Sql && rest.starts_with("--");
        if is_slash_comment || is_hash_comment || is_sql_comment {
            let end = rest.find('\n').map_or(len, |off| i + off);
            push_span(&mut out, SyntaxKind::Comment, i, end);
            i = end;
            line_start = false;
            continue;
        }

        // Block comments `/* ... */`
        if matches!(
            lang,
            SyntaxLang::Rust | SyntaxLang::JsTs | SyntaxLang::Sql | SyntaxLang::Json
        ) && rest.starts_with("/*")
        {
            let end = rest[2..].find("*/").map_or(len, |off| i + 2 + off + 2);
            push_span(&mut out, SyntaxKind::Comment, i, end);
            i = end;
            line_start = false;
            continue;
        }

        // Rust attributes `#[...]` / `#![...]`
        if lang == SyntaxLang::Rust && (rest.starts_with("#[") || rest.starts_with("#![")) {
            let end = rest.find(']').map_or(len, |off| i + off + 1);
            push_span(&mut out, SyntaxKind::TypeOrMacro, i, end);
            i = end;
            line_start = false;
            continue;
        }

        // TOML section headers `[table]`
        if lang == SyntaxLang::Toml && line_start && b == b'[' {
            let end = rest.find(['\n', ']']).map_or(len, |off| {
                if bytes[i + off] == b']' {
                    i + off + 1
                } else {
                    i + off
                }
            });
            push_span(&mut out, SyntaxKind::TypeOrMacro, i, end);
            i = end;
            line_start = false;
            continue;
        }

        // Strings
        if b == b'"'
            || (b == b'`' && matches!(lang, SyntaxLang::JsTs | SyntaxLang::Shell))
            || (b == b'\''
                && matches!(
                    lang,
                    SyntaxLang::JsTs
                        | SyntaxLang::Python
                        | SyntaxLang::Shell
                        | SyntaxLang::Yaml
                        | SyntaxLang::Sql
                        | SyntaxLang::Toml
                ))
        {
            let advance = scan_quoted(rest, b);
            // In JSON, object keys (`"key":`) use Keyword slot for quick visual scanning.
            let kind = if lang == SyntaxLang::Json && b == b'"' {
                let after = source[i + advance..].trim_start_matches([' ', '\t']);
                if after.starts_with(':') {
                    SyntaxKind::Keyword
                } else {
                    SyntaxKind::String
                }
            } else {
                SyntaxKind::String
            };
            push_span(&mut out, kind, i, i + advance);
            i += advance;
            line_start = false;
            continue;
        }

        // Shell variables `$VAR` / `${VAR}`
        if lang == SyntaxLang::Shell && b == b'$' {
            let mut end = i + 1;
            if end < len && bytes[end] == b'{' {
                end = rest.find('}').map_or(len, |off| i + off + 1);
            } else {
                while end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                    end += 1;
                }
            }
            push_span(&mut out, SyntaxKind::TypeOrMacro, i, end);
            i = end;
            line_start = false;
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let advance = scan_number(rest);
            push_span(&mut out, SyntaxKind::Number, i, i + advance);
            i += advance;
            line_start = false;
            continue;
        }

        // Identifiers, keywords, types, macros, YAML/TOML keys
        if b.is_ascii_alphabetic() || b == b'_' {
            let mut end = i + 1;
            while end < len
                && (bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'_'
                    || (matches!(lang, SyntaxLang::Yaml | SyntaxLang::Toml) && bytes[end] == b'-'))
            {
                end += 1;
            }
            let word = &source[i..end];
            let kind = if lang == SyntaxLang::Rust && end < len && bytes[end] == b'!' {
                end += 1;
                SyntaxKind::TypeOrMacro
            } else if matches!(lang, SyntaxLang::Yaml | SyntaxLang::Toml) && line_start {
                let after = source[end..].trim_start_matches([' ', '\t']);
                if (lang == SyntaxLang::Yaml && after.starts_with(':'))
                    || (lang == SyntaxLang::Toml && after.starts_with('='))
                    || is_keyword(lang, word)
                {
                    SyntaxKind::Keyword
                } else {
                    SyntaxKind::Plain
                }
            } else if is_keyword(lang, word) {
                SyntaxKind::Keyword
            } else if matches!(
                lang,
                SyntaxLang::Rust | SyntaxLang::JsTs | SyntaxLang::Python
            ) && word.as_bytes()[0].is_ascii_uppercase()
                && word.bytes().any(|c| c.is_ascii_lowercase())
            {
                SyntaxKind::TypeOrMacro
            } else {
                SyntaxKind::Plain
            };
            push_span(&mut out, kind, i, end);
            i = end;
            line_start = false;
            continue;
        }

        // Single UTF-8 character fallback
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        if b != b' ' && b != b'\t' && b != b'\r' {
            line_start = false;
        }
        push_span(&mut out, SyntaxKind::Plain, i, i + ch_len);
        i += ch_len;
    }

    out
}

fn render_highlighted_code(lang: SyntaxLang, source: &str) -> Text {
    if lang == SyntaxLang::Plain || source.len() > MAX_SYNTAX_HIGHLIGHT_BYTES {
        return text(source.to_owned())
            .font_family(MONO_FONT)
            .text_size(px(12.5))
            .line_height(px(19.5))
            .text_color(TEXT)
            .select_text();
    }
    let mut root = text("")
        .font_family(MONO_FONT)
        .text_size(px(12.5))
        .line_height(px(19.5))
        .text_color(TEXT)
        .select_text();
    for (kind, start, end) in tokenize_code(lang, source) {
        let span = &source[start..end];
        if kind == SyntaxKind::Plain {
            root = root.child(text(span.to_owned()));
        } else {
            root = root.child(text(span.to_owned()).text_color(move || syntax_color(kind)));
        }
    }
    root
}

pub fn render_code_block(language: String, code: String, on_copy: impl Fn() + 'static) -> View {
    let syntax_lang = SyntaxLang::from_fence(&language);
    let lines: Vec<&str> = code.lines().collect();
    let total_lines = lines.len();
    let collapsible = total_lines > CODE_COLLAPSE_LINE_LIMIT;
    let remaining_lines = total_lines.saturating_sub(CODE_COLLAPSE_LINE_LIMIT);
    let header_label = match (language.is_empty(), collapsible) {
        (true, false) => String::new(),
        (true, true) => format!("{total_lines} lines"),
        (false, false) => language,
        (false, true) => format!("{language} · {total_lines} lines"),
    };
    let collapsed_preview = if collapsible {
        lines[..CODE_COLLAPSE_LINE_LIMIT].join("\n")
    } else {
        String::new()
    };
    let expanded = signal(false);

    let code_copy = code.clone();
    let copied = signal(false);
    let epoch = signal(0_u64);

    let copy_btn = crate::press_target()
        .h(px(22.))
        .px_2()
        .rounded(px(RADIUS_SM))
        .flex_row()
        .items_center()
        .gap_1()
        .bg(CLEAR)
        .hover(|s| s.bg(CARD_HOVER))
        .accessibility_label("Copy code")
        .on_press(move |_: &()| {
            drop(set_clipboard_text(&code_copy));
            on_copy();
            let next = epoch.get_untracked().wrapping_add(1);
            epoch.set(next);
            copied.set(true);
            set_timeout(std::time::Duration::from_millis(1500), move || {
                if epoch.try_get() == Some(next) {
                    let _ = copied.try_set(false);
                }
            });
        })
        .child(dynamic(move || {
            if copied.get() {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pointer_events(PointerEvents::None)
                    .child(
                        super::icon_tinted(super::Icon::Check, SUCCESS)
                            .w(px(12.))
                            .h(px(12.)),
                    )
                    .child(
                        text("Copied")
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(SUCCESS),
                    )
            } else {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pointer_events(PointerEvents::None)
                    .child(
                        super::icon_tinted(super::Icon::Copy, MUTED)
                            .w(px(12.))
                            .h(px(12.)),
                    )
                    .child(
                        text("Copy")
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                    )
            }
        }));

    let code_body = if collapsible {
        let full_code = code;
        let preview_code = collapsed_preview;
        dynamic(move || {
            if expanded.get() {
                render_highlighted_code(syntax_lang, &full_code)
            } else {
                render_highlighted_code(syntax_lang, &preview_code)
            }
        })
        .into_element()
    } else {
        render_highlighted_code(syntax_lang, &code).into_element()
    };

    let expand_label = if remaining_lines == 1 {
        "Expand 1 line".to_owned()
    } else {
        format!("Expand {remaining_lines} lines")
    };

    view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(BORDER_SUBTLE)
        .bg(CODE_BG)
        .overflow_hidden()
        .child(
            view()
                .w_full()
                .h(px(30.))
                .px_3()
                .bg(CODE_BG)
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(header_label)
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .tabular_nums()
                        .text_color(MUTED),
                )
                .child(copy_btn),
        )
        .child(
            scroll()
                .horizontal()
                .w_full()
                .min_w(px(0.))
                .child(view().px_3p5().py_3().child(code_body)),
        )
        .children(collapsible.then(move || {
            let expand_text = expand_label.clone();
            let a11y_expand = expand_label;
            crate::press_target()
                .w_full()
                .h(px(28.))
                .px_3()
                .bg(CODE_BG)
                .border_t_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1()
                .hover(|s| s.bg(CARD_HOVER))
                .accessibility_label(move || {
                    Some(if expanded.get() {
                        "Collapse code block".into()
                    } else {
                        a11y_expand.clone().into()
                    })
                })
                .on_press(move |_: &()| {
                    expanded.update(|e| *e = !*e);
                })
                .child(dynamic(move || {
                    let is_expanded = expanded.get();
                    let chevron = super::icon_tinted(super::Icon::ChevronDown, MUTED)
                        .w(px(12.))
                        .h(px(12.));
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .pointer_events(PointerEvents::None)
                        .child(if is_expanded {
                            chevron.rotate(Radians(std::f32::consts::PI))
                        } else {
                            chevron
                        })
                        .child(
                            text(if is_expanded {
                                SharedString::from("Collapse")
                            } else {
                                SharedString::from(expand_text.clone())
                            })
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                        )
                }))
        }))
}

/// Payload forwarded to a host Lightbox preview when a rendered Mermaid diagram is expanded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MermaidPreviewPayload {
    pub data_base64: String,
    pub width: u32,
    pub height: u32,
}

/// Renders a closed `mermaid` fenced block with a 1px hairline header (`Source`/`Diagram`,
/// `Copy`, and optional `Expand` lightbox trigger). Silently falls back to [`render_code_block`]
/// if the source cannot be parsed or exceeds the size cap.
pub fn render_mermaid_block(
    code: String,
    render_fn: impl Fn(&str, &canban_themes::Theme) -> Option<crate::mermaid::RenderedMermaid>
    + Clone
    + 'static,
    on_copy: impl Fn() + Clone + 'static,
    on_expand: Option<std::rc::Rc<dyn Fn(MermaidPreviewPayload)>>,
) -> View {
    let initial = render_fn(&code, current_theme());
    if initial.is_none() {
        return render_code_block("mermaid".to_owned(), code, on_copy);
    }

    let show_source = signal(false);
    let copied = signal(false);
    let epoch = signal(0_u64);
    let code_for_copy = code.clone();
    let on_copy_btn = on_copy;

    let toggle_btn = crate::press_target()
        .h(px(22.))
        .px_2()
        .rounded(px(RADIUS_SM))
        .flex_row()
        .items_center()
        .bg(CLEAR)
        .hover(|s| s.bg(CARD_HOVER))
        .accessibility_label(move || {
            Some(if show_source.get() {
                "Show Mermaid diagram".into()
            } else {
                "Show Mermaid source".into()
            })
        })
        .on_press(move |_: &()| {
            show_source.update(|v| *v = !*v);
        })
        .child(dynamic(move || {
            text(if show_source.get() {
                "Diagram"
            } else {
                "Source"
            })
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(MUTED)
            .pointer_events(PointerEvents::None)
        }));

    let copy_btn = crate::press_target()
        .h(px(22.))
        .px_2()
        .rounded(px(RADIUS_SM))
        .flex_row()
        .items_center()
        .gap_1()
        .bg(CLEAR)
        .hover(|s| s.bg(CARD_HOVER))
        .accessibility_label("Copy Mermaid source")
        .on_press(move |_: &()| {
            drop(set_clipboard_text(&code_for_copy));
            on_copy_btn();
            let next = epoch.get_untracked().wrapping_add(1);
            epoch.set(next);
            copied.set(true);
            set_timeout(std::time::Duration::from_millis(1500), move || {
                if epoch.try_get() == Some(next) {
                    let _ = copied.try_set(false);
                }
            });
        })
        .child(dynamic(move || {
            if copied.get() {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pointer_events(PointerEvents::None)
                    .child(
                        super::icon_tinted(super::Icon::Check, SUCCESS)
                            .w(px(12.))
                            .h(px(12.)),
                    )
                    .child(
                        text("Copied")
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(SUCCESS),
                    )
            } else {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pointer_events(PointerEvents::None)
                    .child(
                        super::icon_tinted(super::Icon::Copy, MUTED)
                            .w(px(12.))
                            .h(px(12.)),
                    )
                    .child(
                        text("Copy")
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                    )
            }
        }));

    let code_for_expand = code.clone();
    let render_for_expand = render_fn.clone();
    let expand_btn = on_expand.clone().map(|cb| {
        crate::press_target()
            .h(px(22.))
            .w(px(24.))
            .rounded(px(RADIUS_SM))
            .flex_row()
            .items_center()
            .justify_center()
            .bg(CLEAR)
            .hover(|s| s.bg(CARD_HOVER))
            .accessibility_label("Expand diagram")
            .on_press(move |_: &()| {
                if let Some(rendered) = render_for_expand(&code_for_expand, current_theme()) {
                    cb(MermaidPreviewPayload {
                        data_base64: rendered.data_base64,
                        width: rendered.width,
                        height: rendered.height,
                    });
                }
            })
            .child(
                super::icon_tinted(super::Icon::Expand, MUTED)
                    .w(px(12.))
                    .h(px(12.))
                    .pointer_events(PointerEvents::None),
            )
    });

    let body = dynamic(move || {
        if show_source.get() {
            return scroll()
                .horizontal()
                .w_full()
                .min_w(px(0.))
                .child(
                    view()
                        .px_3p5()
                        .py_3()
                        .child(render_highlighted_code(SyntaxLang::Plain, &code)),
                )
                .into_element();
        }
        let theme = current_theme();
        let Some(rendered) = render_fn(&code, theme) else {
            return scroll()
                .horizontal()
                .w_full()
                .min_w(px(0.))
                .child(
                    view()
                        .px_3p5()
                        .py_3()
                        .child(render_highlighted_code(SyntaxLang::Plain, &code)),
                )
                .into_element();
        };
        let (box_w, box_h) =
            crate::mermaid::fit_diagram_box(rendered.width, rendered.height, 640.0, 420.0);
        let img = image(rendered.data_uri)
            .w(px(box_w))
            .h(px(box_h))
            .object_fit(nsh_core::ResizeMode::Contain);
        if let Some(cb) = on_expand.clone() {
            let payload = MermaidPreviewPayload {
                data_base64: rendered.data_base64,
                width: rendered.width,
                height: rendered.height,
            };
            view()
                .w_full()
                .min_w(px(0.))
                .p_3()
                .items_center()
                .justify_center()
                .child(
                    crate::press_target()
                        .cursor_pointer()
                        .rounded(px(RADIUS_SM))
                        .hover(|s| s.opacity(0.92))
                        .accessibility_label("Open diagram preview")
                        .on_press(move |_: &()| cb(payload.clone()))
                        .child(img),
                )
                .into_element()
        } else {
            view()
                .w_full()
                .min_w(px(0.))
                .p_3()
                .items_center()
                .justify_center()
                .child(img)
                .into_element()
        }
    });

    view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(BORDER_SUBTLE)
        .bg(CODE_BG)
        .overflow_hidden()
        .child(
            view()
                .w_full()
                .h(px(30.))
                .px_3()
                .bg(CODE_BG)
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text("mermaid")
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(MUTED),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(toggle_btn)
                        .child(copy_btn)
                        .children(expand_btn),
                ),
        )
        .child(body)
}

/// Rich read-only Markdown with link, copy, cached Mermaid rendering, and diagram lightbox hooks.
pub fn rich_reader_with_handlers(
    body: &str,
    on_copy: impl Fn() + Clone + 'static,
    on_link: impl Fn(&str) + Clone + 'static,
    render_mermaid: impl Fn(&str, &canban_themes::Theme) -> Option<crate::mermaid::RenderedMermaid>
    + Clone
    + 'static,
    on_mermaid_expand: Option<std::rc::Rc<dyn Fn(MermaidPreviewPayload)>>,
) -> View {
    let segments = split_markdown_segments(body);
    let mut container = view().w_full().min_w(px(0.)).gap_3();
    if segments.is_empty() && !body.is_empty() {
        let content = body.to_owned();
        return container.child(
            reader(move || content.clone())
                .on_link_press(move |e: &nsh_base::TextViewLinkPressEvent| on_link(&e.url)),
        );
    }
    for segment in segments {
        match segment {
            MarkdownSegment::Prose(prose) => {
                let on_link = on_link.clone();
                container = container
                    .child(reader(move || prose.clone()).on_link_press(
                        move |e: &nsh_base::TextViewLinkPressEvent| on_link(&e.url),
                    ));
            }
            MarkdownSegment::CodeBlock {
                language,
                code,
                closed,
            } => {
                if closed && language.eq_ignore_ascii_case("mermaid") {
                    container = container.child(render_mermaid_block(
                        code,
                        render_mermaid.clone(),
                        on_copy.clone(),
                        on_mermaid_expand.clone(),
                    ));
                } else {
                    container = container.child(render_code_block(language, code, on_copy.clone()));
                }
            }
        }
    }
    container
}

/// Rich read-only Markdown with a link-press callback wired onto every rendered prose segment.
pub fn rich_reader_with_links(
    body: &str,
    on_copy: impl Fn() + Clone + 'static,
    on_link: impl Fn(&str) + Clone + 'static,
) -> View {
    rich_reader_with_handlers(
        body,
        on_copy,
        on_link,
        crate::mermaid::render_mermaid_svg,
        None,
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
pub struct MarkdownInput {
    pub editor: ComponentRef<Editor>,
    pub active: Signal<bool>,
    pub focused: Signal<bool>,
    pub held: Signal<bool>,
    pub focus_epoch: Signal<u64>,
    preview: Signal<bool>,
}
#[cfg(not(target_arch = "wasm32"))]
impl Default for MarkdownInput {
    fn default() -> Self {
        Self::new()
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl MarkdownInput {
    pub fn new() -> Self {
        Self {
            editor: component_ref(),
            active: signal(false),
            focused: signal(false),
            held: signal(false),
            focus_epoch: signal(0),
            preview: signal(false),
        }
    }
    /// Expansion changes space without switching the user's Write/Preview mode.
    pub fn restore_focus(self) {
        if !self.preview.get_untracked() {
            self.focus();
        }
    }
    pub fn focus(self) {
        self.active.set(true);
        self.preview.set(false);
        if let Some(api) = self.editor.api::<EditorApi>() {
            api.focus();
        }
    }
    /// Restore a focused editor after a host overlay closes. NSH's editor sink
    /// rejects pointer targeting, so in-tree popover/overlay dismissal can skip it.
    /// Navigating away or selecting another document must never reclaim focus.
    pub fn restore_after(self, covered: Memo<bool>, current: Memo<bool>) {
        let was_covered = stored(false);
        let restore = stored(false);
        effect(move || {
            let covered_now = covered.get();
            if covered_now {
                if !was_covered.replace(true) {
                    restore.replace(self.focused.get_untracked());
                }
            } else if was_covered.replace(false) && restore.replace(false) {
                spawn(async move {
                    next_frame().await;
                    if covered.try_get() == Some(false) && current.try_get() == Some(true) {
                        self.focus();
                    }
                });
            }
        });
    }
    /// Reclaims plain `Enter` and `Cmd+Enter` / `Ctrl+Enter` (`mod+enter`) over the focused
    /// editor for chat & comment submit intent while preserving `Shift+Enter` newlines,
    /// NSH's Enter/Tab completion acceptance (which binds after focus when completions open),
    /// and native IME composition guards. The bindings belong to this effect and disappear on
    /// blur, hold, or disposal.
    pub fn on_submit(self, allowed: impl Fn() -> bool + 'static, submit: impl Fn() + 'static) {
        let submit = std::rc::Rc::new(submit);
        effect(move || {
            let _ = self.focus_epoch.get();
            if !self.active.get() || self.held.get() || !allowed() {
                return;
            }
            let bind_submit = {
                let submit = submit.clone();
                move || {
                    for (key, over_focused) in [
                        ("enter", nsh_core::keymap::OverFocused::Never),
                        ("mod+enter", nsh_core::keymap::OverFocused::Always),
                    ] {
                        let submit = submit.clone();
                        on_key_with(
                            key,
                            KeyOptions {
                                when: nsh_core::keymap::When::Always,
                                over_focused,
                                ..Default::default()
                            },
                            move |_| {
                                if let Some(api) = self.editor.api::<EditorApi>() {
                                    api.hide_completions();
                                }
                                submit();
                            },
                        );
                    }
                }
            };
            // Bind synchronously for immediate availability, and re-bind on the next
            // microtask so our Enter / mod+enter handlers always win over Editor's
            // internal bind_keys() effect registered on focus (while still yielding to
            // Editor's completion popup Enter binding when completions open later).
            bind_submit();
            set_timeout(std::time::Duration::ZERO, bind_submit);
        });
    }
    /// Reclaims `Cmd+Enter` / `Ctrl+Enter` (`mod+enter`) only, leaving plain `Enter` as a
    /// newline for multi-paragraph markdown documents (e.g. Task descriptions).
    pub fn on_mod_submit(self, allowed: impl Fn() -> bool + 'static, submit: impl Fn() + 'static) {
        let submit = std::rc::Rc::new(submit);
        effect(move || {
            let _ = self.focus_epoch.get();
            if !self.active.get() || self.held.get() || !allowed() {
                return;
            }
            let bind_submit = {
                let submit = submit.clone();
                move || {
                    let submit = submit.clone();
                    on_key_with(
                        "mod+enter",
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            over_focused: nsh_core::keymap::OverFocused::Always,
                            ..Default::default()
                        },
                        move |_| {
                            if let Some(api) = self.editor.api::<EditorApi>() {
                                api.hide_completions();
                            }
                            submit();
                        },
                    );
                }
            };
            bind_submit();
            set_timeout(std::time::Duration::ZERO, bind_submit);
        });
    }
    /// Answers retain NSH's caret filtering, Enter/Tab/click acceptance and stale-request checks.
    pub fn completions(
        self,
        id: u32,
        items: Vec<nsh_base::editor::EditorCompletionItem>,
        incomplete: bool,
    ) {
        if let Some(api) = self.editor.api::<EditorApi>() {
            api.present_completions(id, items, Some(incomplete));
        }
    }
    /// NSH Editor's native sink currently consumes text only. Read file/image
    /// payloads on the explicit Paste shortcut through NSH's clipboard service;
    /// leave plain text as one normal editor insertion/undo step.
    pub fn on_paste_files(
        self,
        receive: impl Fn(Vec<nsh_core::PastedFile>, Vec<String>) + 'static,
    ) {
        let receive = std::rc::Rc::new(receive);
        effect(move || {
            if !self.active.get() || self.held.get() || self.preview.get() {
                return;
            }
            let receive = receive.clone();
            on_key_with(
                "mod+v",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| {
                    let receive = receive.clone();
                    let files = clipboard_files();
                    let image = clipboard_image();
                    let text = clipboard_text();
                    let api = self.editor.api::<EditorApi>();
                    let original = api.as_ref().map(|a| (a.value(), a.selections()));
                    spawn(async move {
                        let files = files.await;
                        let image = image.await;
                        let text = text.await;
                        if self.active.try_get() != Some(true) {
                            return;
                        }
                        let Some(api) = self.editor.api::<EditorApi>() else {
                            return;
                        };
                        if original
                            .as_ref()
                            .is_none_or(|(v, s)| *v != api.value() || *s != api.selections())
                        {
                            return;
                        }
                        if !files.is_empty() {
                            receive(Vec::new(), files);
                        } else if let Some(image) = image {
                            if let Some((mime, data)) =
                                nsh_core::platform::clipboard::decode_data_uri(&image.url)
                            {
                                let mut file = nsh_core::PastedFile::image(data);
                                file.mime = mime.into();
                                receive(vec![file], Vec::new());
                            }
                        } else {
                            api.insert(text);
                        }
                    });
                },
            );
        });
    }
    pub fn blur(self) {
        self.active.set(false);
        if self.focused.get_untracked()
            && let Some(api) = self.editor.api::<EditorApi>()
        {
            api.blur();
        }
    }
    fn base_editor(self, name: &str, placeholder: &str) -> EditorElement {
        nsh_base::editor()
            .language("canban-markdown")
            .on_focus(move |_: &()| {
                self.active.set(true);
                self.focused.set(true);
                self.focus_epoch.update(|n| *n += 1);
            })
            .on_blur(move |_: &()| self.focused.set(false))
            .accessibility_label(name.to_owned())
            .placeholder(placeholder.to_owned())
            .line_numbers(false)
            .folding(false)
            .active_line(false)
            .indent_guides(false)
            .auto_close(false)
            .auto_indent(false)
            .highlighting(false)
            .font_family(MONO_FONT)
            .font_size(px(13.))
            .line_height(px(20.))
            .px_2()
            .component_ref(&self.editor)
    }
    pub fn source(self, value: Signal<String>, name: &str, placeholder: &str) -> EditorElement {
        self.base_editor(name, placeholder)
            .value(move || Some(value.get().into()))
            .on_change(move |v: &SharedString| value.set(v.to_string()))
            .soft_wrap(true)
            .scroll_beyond_last_line(false)
            .read_only(move || self.preview.get())
            .text_color(TEXT)
            .py_1()
            .size_full()
    }
    /// Auto-growing multiline rope editor source for embedding inside a unified composer card.
    /// Uses native `min_rows`/`max_rows` sizing so inserting newlines grows synchronously
    /// without pushing line 1 above the viewport.
    pub fn embedded_source(
        self,
        value: Signal<String>,
        name: &str,
        placeholder: &str,
        max_rows: u32,
    ) -> EditorElement {
        self.base_editor(name, placeholder)
            .value(move || Some(value.get().into()))
            .on_change(move |v: &SharedString| value.set(v.to_string()))
            .soft_wrap(true)
            .min_rows(Some(1))
            .max_rows(Some(max_rows.max(1)))
            .scroll_beyond_last_line(false)
            .read_only(move || self.preview.get())
            .text_color(TEXT)
            .w_full()
    }
    /// Single-line rope editor source supporting caret completion (`@` / `#`)
    /// without newlines or Tab indentation.
    pub fn line_source(
        self,
        value: Signal<String>,
        name: &str,
        placeholder: &str,
        disabled: impl Fn() -> bool + 'static,
    ) -> EditorElement {
        let disabled = std::rc::Rc::new(disabled);
        let disabled_ro = disabled.clone();
        let disabled_color = disabled.clone();
        let disabled_keys = disabled;
        effect(move || {
            let _ = self.focus_epoch.get();
            if !self.active.get() || self.held.get() || disabled_keys() {
                return;
            }
            set_timeout(std::time::Duration::ZERO, move || {
                for key in ["enter", "shift+enter", "mod+shift+enter", "tab"] {
                    on_key_with(
                        key,
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            ..Default::default()
                        },
                        |_| {},
                    );
                }
            });
        });
        self.base_editor(name, placeholder)
            .value(move || Some(value.get().into()))
            .on_change(move |v: &SharedString| {
                let raw = v.as_str();
                let clean = if raw.contains(['\r', '\n']) {
                    raw.replace("\r\n", " ").replace(['\r', '\n'], " ")
                } else {
                    raw.to_owned()
                };
                if value.get_untracked() != clean {
                    value.set(clean);
                }
            })
            .soft_wrap(false)
            .min_rows(Some(1))
            .max_rows(Some(1))
            .scroll_beyond_last_line(false)
            .read_only(move || disabled_ro())
            .text_color(move || {
                if disabled_color() {
                    MUTED.resolve()
                } else {
                    TEXT.resolve()
                }
            })
            .py_1p5()
            .w_full()
    }
    /// Styled single-line container matching `bound_field` chrome for a `line_source`.
    pub fn render_line(
        self,
        source: impl IntoElement,
        disabled: impl Fn() -> bool + 'static,
    ) -> View {
        let disabled = std::rc::Rc::new(disabled);
        let disabled_bg = disabled.clone();
        let disabled_touch = disabled;
        let root = element_ref();
        root.on_focus_in(move || self.active.set(true));
        root.on_focus_out(move || {
            if !self.held.get_untracked() {
                self.active.set(false);
            }
        });
        view()
            .element_ref(&root)
            .on_touch(move |e: &nsh_core::TouchEvent| {
                if e.phase == nsh_core::TouchPhase::Start
                    && !disabled_touch()
                    && !self.focused.get_untracked()
                {
                    self.focus();
                }
            })
            .min_w(px(0.))
            .min_h(px(CONTROL_HEIGHT))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(move || if self.focused.get() { ACCENT } else { BORDER })
            .bg(move || if disabled_bg() { INSET } else { SURFACE })
            .overflow_hidden()
            .justify_center()
            .child(source)
    }
    /// Borderless write-only editor for embedding inside a unified outer composer container.
    /// Relies on the editor's native `min_rows`/`max_rows` layout so newlines never race a
    /// lagging wrapper height animation and push line 1 out of view.
    pub fn render_embedded(
        self,
        _value: Signal<String>,
        source: impl IntoElement,
        _compact: bool,
        _max_height: Signal<f32>,
    ) -> View {
        let root = element_ref();
        root.on_focus_in(move || self.active.set(true));
        root.on_focus_out(move || {
            if !self.held.get_untracked() {
                self.active.set(false);
            }
        });
        view()
            .element_ref(&root)
            .w_full()
            .min_w(px(0.))
            .on_press_down(move || {
                if !self.focused.get_untracked() && !self.held.get_untracked() {
                    self.focus();
                }
            })
            .child(source)
    }
    pub fn render(
        self,
        value: Signal<String>,
        source: impl IntoElement,
        compact: bool,
        max_height: Signal<f32>,
    ) -> View {
        self.render_with_preview(value, source, compact, max_height, move || {
            reader(move || value.get()).into_element()
        })
    }
    pub fn render_with_preview(
        self,
        value: Signal<String>,
        source: impl IntoElement,
        compact: bool,
        max_height: Signal<f32>,
        preview: impl Fn() -> AnyElement + 'static,
    ) -> View {
        let preview = std::rc::Rc::new(preview);
        let root = element_ref();
        root.on_focus_in(move || self.active.set(true));
        root.on_focus_out(move || {
            if !self.held.get_untracked() {
                self.active.set(false);
            }
        });
        let expanded = computed(move || {
            !compact || self.active.get() || self.held.get() || value.with(|v| !v.is_empty())
        });
        let height = computed(move || {
            if !expanded.get() {
                return 48.;
            }
            if !compact {
                return max_height.get().max(120.);
            }
            let lines = value.with(|v| v.lines().count());
            (76. + lines.saturating_sub(2) as f32 * 20.).min(max_height.get().max(76.))
        });
        let previous_size = stored(None::<(bool, f32)>);
        effect(move || {
            let next = (expanded.get(), height.get());
            if let Some(before) = previous_size.replace(Some(next))
                && (before.0 != next.0 || (before.1 - next.1).abs() > 0.5)
            {
                super::motion::layout(root, super::motion::COMPOSER);
            }
        });
        view()
            .element_ref(&root)
            .min_w(px(0.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(move || if self.focused.get() { ACCENT } else { BORDER })
            .bg(INSET)
            .overflow_hidden()
            .child(
                view()
                    .h(move || px(if expanded.get() { 32. } else { 0. }))
                    .style_when(move || !expanded.get(), |s| s.hidden())
                    .px_2()
                    .pt_1()
                    .flex_row()
                    .items_end()
                    .gap_1()
                    .bg(SURFACE)
                    .border_b_1()
                    .border_color(BORDER)
                    .overflow_hidden()
                    .child(self.tab("Write", false))
                    .child(self.tab("Preview", true)),
            )
            .child(
                view()
                    .h(move || {
                        px(if self.preview.get() && expanded.get() {
                            0.
                        } else {
                            height.get()
                        })
                    })
                    .overflow_hidden()
                    .child(source),
            )
            .child(when(
                move || self.preview.get() && expanded.get(),
                move || {
                    scroll()
                        .h(move || px(height.get()))
                        .child(view().p_3().child(preview()))
                },
            ))
    }
    fn tab(self, title: &'static str, is_preview: bool) -> impl IntoElement {
        crate::press_target()
            .h(px(27.))
            .px(px(10.))
            .items_center()
            .justify_center()
            .rounded_t(px(6.))
            .border_t_1()
            .border_l_1()
            .border_r_1()
            .border_color(move || {
                if self.preview.get() == is_preview {
                    BORDER
                } else {
                    CLEAR
                }
            })
            .bg(move || {
                if self.preview.get() == is_preview {
                    INSET
                } else {
                    CLEAR
                }
            })
            .hover(move |s| {
                if self.preview.get() == is_preview {
                    s
                } else {
                    s.text_color(TEXT)
                }
            })
            .selected(move || self.preview.get() == is_preview)
            .accessibility_label(title)
            .child(
                text(title)
                    .text_size(px(CAPTION_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || {
                        if self.preview.get() == is_preview {
                            TEXT
                        } else {
                            MUTED
                        }
                    })
                    .pointer_events(PointerEvents::None),
            )
            .on_press(move |_: &()| {
                if is_preview {
                    self.preview.set(true);
                    self.active.set(true);
                } else {
                    self.focus();
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::{ApproxTextEngine, Core, MountItem, geometry::size};

    #[test]
    fn auto_focus_binds_directly_on_editor_caret_sink() {
        #[component]
        fn Host() -> impl IntoElement {
            crate::tokens::install_theme();
            let auto_text = signal(String::new());
            let idle_text = signal(String::new());

            let auto = MarkdownInput::new();
            let idle = MarkdownInput::new();

            view()
                .w(px(400.0))
                .h(px(300.0))
                .child(
                    auto.render_line(
                        auto.line_source(auto_text, "Auto", "Auto", || false)
                            .auto_focus(true),
                        || false,
                    ),
                )
                .child(
                    idle.render_line(
                        idle.line_source(idle_text, "Idle", "Idle", || false)
                            .auto_focus(false),
                        || false,
                    ),
                )
        }

        let mut core = Core::new(ApproxTextEngine, size(px(400.0), px(300.0)));
        core.set_components(nsh_base::registry());
        core.mount_root(&nsh_core::element::Root::of::<Host>());
        let batch = core.commit().expect("initial mount batch");

        let auto_focused_sinks = batch
            .items
            .iter()
            .filter(|item| matches!(item, MountItem::Input { config, .. } if config.auto_focus))
            .count();
        assert_eq!(auto_focused_sinks, 1);
    }

    #[test]
    fn on_submit_binds_mod_enter_over_focused_synchronously() {
        #[component]
        fn Host() -> impl IntoElement {
            crate::tokens::install_theme();
            let value = signal(String::new());
            let editor = MarkdownInput::new();
            editor.active.set(true);
            editor.on_submit(|| true, || {});
            view().w(px(400.0)).h(px(200.0)).child(editor.render_line(
                editor.line_source(value, "Title", "Title", || false),
                || false,
            ))
        }

        let mut core = Core::new(ApproxTextEngine, size(px(400.0), px(200.0)));
        core.set_environment(nsh_core::element::Environment {
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        });
        core.set_components(nsh_base::registry());
        core.mount_root(&nsh_core::element::Root::of::<Host>());
        let batch = core.commit().expect("initial mount batch");

        let expected =
            nsh_core::keymap::Keystroke::parse("mod+enter", nsh_core::platform::Os::MacOs)
                .expect("valid keystroke");
        let has_over_focused_submit = batch.items.iter().any(|item| {
            matches!(
                item,
                MountItem::Keymap(keymap)
                    if keymap.bindings().iter().any(|b| {
                        b.over_focused == nsh_core::keymap::OverFocused::Always
                            && b.keystroke == expected
                    })
            )
        });
        assert!(has_over_focused_submit);
    }
}
