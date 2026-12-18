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
        .text_size(px(13.))
        .text_color(TEXT)
        .min_w(px(0.))
}

/// Read-only Markdown rendered from a pre-parsed [`nsh_base::text_view::Document`].
pub fn reader_doc(doc: nsh_base::text_view::Document) -> TextViewElement {
    nsh_base::text_view()
        .document(move || Some(doc.clone()))
        .selectable(true)
        .text_size(px(13.))
        .text_color(TEXT)
        .min_w(px(0.))
}

#[derive(Debug, PartialEq, Eq)]
enum MarkdownSegment {
    Prose(String),
    CodeBlock { language: String, code: String },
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

fn split_markdown_segments(source: &str) -> Vec<MarkdownSegment> {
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
        });
    } else if !prose.trim().is_empty() {
        segments.push(MarkdownSegment::Prose(
            prose.trim_end_matches(['\r', '\n']).to_owned(),
        ));
    }

    segments
}

const CODE_COLLAPSE_LINE_LIMIT: usize = 25;

fn render_code_block(language: String, code: String, on_copy: impl Fn() + 'static) -> View {
    let lang_label = if language.is_empty() {
        "text".to_owned()
    } else {
        language
    };
    let lines: Vec<&str> = code.lines().collect();
    let total_lines = lines.len();
    let collapsible = total_lines > CODE_COLLAPSE_LINE_LIMIT;
    let remaining_lines = total_lines.saturating_sub(CODE_COLLAPSE_LINE_LIMIT);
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
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .gap_1()
        .bg(CLEAR)
        .hover(|s| s.bg(INSET))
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
                        text("✓ Copied")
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
        text(move || {
            if expanded.get() {
                SharedString::from(full_code.clone())
            } else {
                SharedString::from(preview_code.clone())
            }
        })
        .font_family(MONO_FONT)
        .text_size(px(12.5))
        .line_height(px(18.5))
        .text_color(TEXT)
        .select_text()
    } else {
        text(code)
            .font_family(MONO_FONT)
            .text_size(px(12.5))
            .line_height(px(18.5))
            .text_color(TEXT)
            .select_text()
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
        .border_color(BORDER)
        .bg(INSET)
        .overflow_hidden()
        .child(
            view()
                .w_full()
                .h(px(28.))
                .px_3()
                .bg(SURFACE)
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(lang_label)
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(MUTED),
                )
                .child(copy_btn),
        )
        .child(
            scroll()
                .horizontal()
                .w_full()
                .min_w(px(0.))
                .child(view().px_3().py_2p5().child(code_body)),
        )
        .children(collapsible.then(move || {
            let expand_text = expand_label.clone();
            let a11y_expand = expand_label;
            crate::press_target()
                .w_full()
                .h(px(28.))
                .px_3()
                .bg(SURFACE)
                .border_t_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(INSET))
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
                .child(
                    text(move || {
                        if expanded.get() {
                            SharedString::from("Collapse")
                        } else {
                            SharedString::from(expand_text.clone())
                        }
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(MUTED)
                    .pointer_events(PointerEvents::None),
                )
        }))
}

/// Rich read-only Markdown: renders prose (headings, inline code, lists, blockquotes, tables)
/// via NSH's Markdown TextView and fenced code blocks with a language header, monospace font,
/// horizontal scrolling, and a one-click Copy button.
pub fn rich_reader(body: &str, on_copy: impl Fn() + Clone + 'static) -> View {
    rich_reader_with_links(body, on_copy, |_| {})
}

/// Rich read-only Markdown with a link-press callback wired onto every rendered prose segment.
pub fn rich_reader_with_links(
    body: &str,
    on_copy: impl Fn() + Clone + 'static,
    on_link: impl Fn(&str) + Clone + 'static,
) -> View {
    let segments = split_markdown_segments(body);
    let mut container = view().w_full().min_w(px(0.)).gap_2();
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
            MarkdownSegment::CodeBlock { language, code } => {
                container = container.child(render_code_block(language, code, on_copy.clone()));
            }
        }
    }
    container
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
                    for key in ["enter", "mod+enter"] {
                        let submit = submit.clone();
                        on_key_with(
                            key,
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
    pub fn render_write_only(
        self,
        value: Signal<String>,
        source: impl IntoElement,
        compact: bool,
        max_height: Signal<f32>,
    ) -> View {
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
                return 44.;
            }
            if !compact {
                return max_height.get().max(120.);
            }
            let lines = value.with(|v| v.lines().count());
            (64. + lines.saturating_sub(2) as f32 * 20.).min(max_height.get().max(64.))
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
                    .h(move || px(height.get()))
                    .overflow_hidden()
                    .child(source),
            )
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
