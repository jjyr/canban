//! Document-local find and replace controls for the mounted source editor.
use super::*;
use std::collections::VecDeque;

/// Persistent per-document find/replace state preserved across tab and workbench switches.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct FindState {
    pub(super) open: Signal<bool>,
    pub(super) expanded: Signal<bool>,
    pub(super) query: Signal<String>,
    pub(super) replacement: Signal<String>,
    pub(super) case_sensitive: Signal<bool>,
    pub(super) whole_word: Signal<bool>,
    pub(super) regex: Signal<bool>,
    pub(super) results: Signal<EditorSearchResult>,
}

impl FindState {
    pub(super) fn new() -> Self {
        Self {
            open: signal(false),
            expanded: signal(false),
            query: signal(String::new()),
            replacement: signal(String::new()),
            case_sensitive: signal(false),
            whole_word: signal(false),
            regex: signal(false),
            results: signal(Default::default()),
        }
    }
}

/// A field owns its undo history only for its mounted lifetime. The document
/// keeps its own undo stack when the user moves between the two.
fn find_input(
    value: Signal<String>,
    target: ElementRef,
    label: &'static str,
) -> nsh_core::element::Input {
    let focused = signal(false);
    target.on_focus_in(move || focused.set(true));
    target.on_focus_out(move || focused.set(false));
    let history = stored(VecDeque::<String>::new());
    effect(move || {
        if focused.get() {
            on_key_with(
                "mod+z",
                KeyOptions {
                    when: When::Always,
                    over_focused: nsh_core::keymap::OverFocused::Always,
                    ..Default::default()
                },
                move |_| {
                    if let Some(previous) = history.with(VecDeque::pop_back) {
                        value.set(previous);
                    }
                },
            );
        }
    });
    bound_field(
        move || value.get(),
        move |next| {
            if value.with_untracked(|current| current != next) {
                history.with(|items| {
                    if items.len() == 64 {
                        items.pop_front();
                    }
                    items.push_back(value.get_untracked());
                });
                value.set(next.to_owned());
            }
        },
        label,
    )
    .element_ref(&target)
    .label(label)
    .min_w(px(0.))
    .flex_1()
    .select_text_on_focus(true)
    .submit_behavior(SubmitBehavior::Submit)
}

fn find_option_toggle(
    text_label: &'static str,
    tip: &'static str,
    active: Signal<bool>,
) -> impl IntoElement {
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(
            press_target()
                .h(px(22.))
                .min_w(px(22.))
                .px_1()
                .rounded(px(RADIUS_SM))
                .items_center()
                .justify_center()
                .bg(move || if active.get() { SELECTED } else { CLEAR })
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(tip)
                .selected(move || active.get())
                .on_press(move || active.update(|v| *v = !*v))
                .child(
                    text(text_label)
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || if active.get() { ACCENT } else { MUTED }),
                ),
        )
}

#[derive(Clone, Copy)]
pub(super) struct FindBar {
    state: FindState,
    search_input: ElementRef,
    replace_input: ElementRef,
    search_focused: Signal<bool>,
    editor: ComponentRef<Editor>,
    read_only: Signal<bool>,
    disk_view: Signal<bool>,
}

impl FindBar {
    pub(super) fn new(doc: &Document) -> Self {
        let search_input = element_ref();
        let search_focused = signal(false);
        search_input.on_focus_in(move || search_focused.set(true));
        search_input.on_focus_out(move || search_focused.set(false));
        Self {
            state: doc.find,
            search_input,
            replace_input: element_ref(),
            search_focused,
            editor: doc.editor,
            read_only: doc.read_only,
            disk_view: doc.disk_view,
        }
    }

    pub(super) fn search(self) -> Option<EditorSearch> {
        self.state.open.get().then(|| {
            let mut search = EditorSearch::new(self.state.query.get());
            search.case_sensitive = self.state.case_sensitive.get();
            search.whole_word = self.state.whole_word.get();
            search.regex = self.state.regex.get();
            search
        })
    }

    pub(super) fn update(self, result: &EditorSearchResult) {
        self.state.results.set(result.clone());
    }

    pub(super) fn writable(self) -> bool {
        !self.read_only.get() && !self.disk_view.get()
    }

    pub(super) fn writable_untracked(self) -> bool {
        !self.read_only.get_untracked() && !self.disk_view.get_untracked()
    }

    pub(super) fn show(self, replace: bool) {
        if !self.state.open.get_untracked()
            && let Some(api) = self.editor.api::<EditorApi>()
        {
            let selected = api.selected_text();
            if !selected.is_empty() && !selected.contains('\n') {
                self.state.query.set(selected);
            }
        }
        if replace || !self.state.open.get_untracked() {
            self.state.expanded.set(replace);
        }
        self.state.open.set(true);
        let target = if replace {
            self.replace_input
        } else {
            self.search_input
        };
        if target.node().is_some() {
            target.focus();
            target.select_all();
        }
    }

    fn close(self) {
        self.state.open.set(false);
        if let Some(api) = self.editor.api::<EditorApi>() {
            api.focus();
        }
    }

    fn navigate(self, command: EditorCommand) {
        if let Some(api) = self.editor.api::<EditorApi>() {
            api.run(command);
        }
    }

    pub(super) fn bind(self, keys: KeyOptions) {
        on_key_with("mod+f", keys, move |_| self.show(false));
        if self.writable() {
            let chord = if apple_keys() { "alt+mod+f" } else { "ctrl+h" };
            on_key_with(chord, keys, move |_| self.show(true));
        }
        if self.state.open.get() {
            on_key_with("escape", keys, move |_| self.close());
            if self.search_focused.get() {
                on_key_with("shift+enter", keys, move |_| {
                    self.navigate(EditorCommand::FindPrevious)
                });
            }
        }
    }

    fn replace(self, ui: Ui, all: bool) {
        if !self.writable() || self.state.query.with_untracked(String::is_empty) {
            return;
        }
        let Some(api) = self.editor.api::<EditorApi>() else {
            return;
        };
        let replacement = self.state.replacement.get_untracked();
        if all {
            // NSH caps highlighted matches. Replace every occurrence in one undoable
            // edit when the document reaches that cap, including off-screen matches.
            let count = if self.state.results.with_untracked(|r| r.count >= 10_000) {
                let text = api.value();
                let query = self
                    .state
                    .query
                    .get_untracked()
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                let use_regex = self.state.regex.get_untracked();
                let whole_word = self.state.whole_word.get_untracked();
                let case_sensitive = self.state.case_sensitive.get_untracked();
                let source = if use_regex {
                    if whole_word {
                        format!(r"\b(?:{query})\b")
                    } else {
                        query
                    }
                } else {
                    let escaped = regex::escape(&query);
                    if whole_word {
                        format!(r"\b{escaped}\b")
                    } else {
                        escaped
                    }
                };
                let Ok(pattern) = regex::RegexBuilder::new(&source)
                    .case_insensitive(!case_sensitive)
                    .build()
                else {
                    ui.notify("Invalid regular expression");
                    return;
                };
                let mut count = 0;
                let changed = if use_regex {
                    pattern.replace_all(&text, |caps: &regex::Captures<'_>| {
                        count += 1;
                        let mut expanded = String::new();
                        caps.expand(&replacement, &mut expanded);
                        expanded
                    })
                } else {
                    pattern.replace_all(&text, |_: &regex::Captures<'_>| {
                        count += 1;
                        replacement.as_str()
                    })
                };
                api.edit(vec![nsh_base::editor::EditorEdit::new(
                    nsh_base::editor::EditorRange::new(
                        EditorPosition::new(0, 0),
                        api.offset_to_position(u32::MAX),
                    ),
                    changed.into_owned(),
                )]);
                count
            } else {
                api.replace_all(replacement).count
            };
            ui.notify(format!(
                "Replaced {count} {}",
                if count == 1 { "match" } else { "matches" }
            ));
        } else {
            if self.state.results.with_untracked(|r| r.count == 0) {
                return;
            }
            if self.state.results.with_untracked(|r| r.current.is_none()) {
                api.set_selections(vec![EditorSelection::caret(EditorPosition::new(0, 0))]);
                api.run(EditorCommand::FindNext);
            } else {
                api.replace(replacement);
            }
        }
    }

    pub(super) fn view(self, ui: Ui) -> impl IntoElement {
        let empty = move || self.state.results.with(|r| r.count == 0);
        when(
            move || self.state.open.get(),
            move || {
                view()
                    .border_b_1()
                    .border_color(BORDER)
                    .py_1()
                    .gap_1()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .px_2()
                            .gap_1()
                            .child(dynamic(move || {
                                let expanded = self.state.expanded.get() && self.writable();
                                chrome_button_disabled(
                                    if expanded {
                                        Icon::ChevronDown
                                    } else {
                                        Icon::Forward
                                    },
                                    if expanded {
                                        "Hide Replace"
                                    } else {
                                        "Show Replace"
                                    },
                                    move || !self.writable(),
                                    move |_| {
                                        if expanded {
                                            self.state.expanded.set(false);
                                        }
                                        self.show(!expanded)
                                    },
                                )
                            }))
                            .child(
                                find_input(self.state.query, self.search_input, "Find in file")
                                    .auto_focus(!self.state.expanded.get_untracked())
                                    .on_submit(move |_: &str| {
                                        self.navigate(EditorCommand::FindNext)
                                    }),
                            )
                            .child(find_option_toggle(
                                "Aa",
                                "Match Case",
                                self.state.case_sensitive,
                            ))
                            .child(find_option_toggle("W", "Whole Word", self.state.whole_word))
                            .child(find_option_toggle(
                                ".*",
                                "Use Regular Expression",
                                self.state.regex,
                            ))
                            .child(
                                text(move || {
                                    self.state.results.with(|r| {
                                        if r.error.is_some() {
                                            "Err".to_owned()
                                        } else {
                                            match r.current {
                                                Some(index) => format!("{}/{}", index + 1, r.count),
                                                None => r.count.to_string(),
                                            }
                                        }
                                    })
                                })
                                .font_family(MONO_FONT)
                                .tabular_nums()
                                .text_size(px(11.))
                                .text_color(move || {
                                    if self.state.results.with(|r| r.error.is_some()) {
                                        DANGER
                                    } else {
                                        MUTED
                                    }
                                })
                                .flex_shrink_0(),
                            )
                            .child(chrome_button_disabled(
                                Icon::ArrowUp,
                                "Previous Match",
                                empty,
                                move |_| self.navigate(EditorCommand::FindPrevious),
                            ))
                            .child(chrome_button_disabled(
                                Icon::ArrowDown,
                                "Next Match",
                                empty,
                                move |_| self.navigate(EditorCommand::FindNext),
                            ))
                            .child(chrome_button(Icon::Close, "Close Find", move |_| {
                                self.close()
                            })),
                    )
                    .child(when(
                        move || self.state.expanded.get() && self.writable(),
                        move || {
                            view()
                                .flex_row()
                                .items_center()
                                .px_2()
                                .gap_1()
                                .child(
                                    find_input(
                                        self.state.replacement,
                                        self.replace_input,
                                        "Replace with",
                                    )
                                    .auto_focus(true)
                                    .on_submit(move |_: &str| self.replace(ui, false)),
                                )
                                .child(
                                    action("Replace", Variant::Quiet, move |_| {
                                        self.replace(ui, false)
                                    })
                                    .accessibility_label("Replace")
                                    .disabled(empty),
                                )
                                .child(
                                    action("Replace All", Variant::Quiet, move |_| {
                                        self.replace(ui, true)
                                    })
                                    .accessibility_label("Replace All")
                                    .disabled(empty),
                                )
                        },
                    ))
            },
        )
    }
}
