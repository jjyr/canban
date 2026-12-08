//! Document-local find and replace controls for the mounted source editor.
use super::*;
use std::collections::VecDeque;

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

#[derive(Clone, Copy)]
pub(super) struct FindBar {
    open: Signal<bool>,
    expanded: Signal<bool>,
    query: Signal<String>,
    replacement: Signal<String>,
    results: Signal<EditorSearchResult>,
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
            open: signal(false),
            expanded: signal(false),
            query: signal(String::new()),
            replacement: signal(String::new()),
            results: signal(Default::default()),
            search_input,
            replace_input: element_ref(),
            search_focused,
            editor: doc.editor,
            read_only: doc.read_only,
            disk_view: doc.disk_view,
        }
    }

    pub(super) fn search(self) -> Option<EditorSearch> {
        self.open.get().then(|| EditorSearch::new(self.query.get()))
    }

    pub(super) fn update(self, result: &EditorSearchResult) {
        self.results.set(result.clone());
    }

    pub(super) fn writable(self) -> bool {
        !self.read_only.get() && !self.disk_view.get()
    }

    pub(super) fn writable_untracked(self) -> bool {
        !self.read_only.get_untracked() && !self.disk_view.get_untracked()
    }

    pub(super) fn show(self, replace: bool) {
        if !self.open.get_untracked()
            && let Some(api) = self.editor.api::<EditorApi>()
        {
            let selected = api.selected_text();
            if !selected.is_empty() && !selected.contains('\n') {
                self.query.set(selected);
            }
        }
        if replace || !self.open.get_untracked() {
            self.expanded.set(replace);
        }
        self.open.set(true);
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
        self.open.set(false);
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
        if self.open.get() {
            on_key_with("escape", keys, move |_| self.close());
            if self.search_focused.get() {
                on_key_with("shift+enter", keys, move |_| {
                    self.navigate(EditorCommand::FindPrevious)
                });
            }
        }
    }

    fn replace(self, ui: Ui, all: bool) {
        if !self.writable() || self.query.with_untracked(String::is_empty) {
            return;
        }
        let Some(api) = self.editor.api::<EditorApi>() else {
            return;
        };
        let replacement = self.replacement.get_untracked();
        if all {
            // NSH caps highlighted matches. Replace every occurrence in one undoable
            // edit when the document reaches that cap, including off-screen matches.
            let count = if self.results.with_untracked(|r| r.count >= 10_000) {
                let text = api.value();
                let query = self
                    .query
                    .get_untracked()
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                let pattern = regex::RegexBuilder::new(&regex::escape(&query))
                    .case_insensitive(true)
                    .build()
                    .expect("valid literal editor search");
                let mut count = 0;
                let changed = pattern.replace_all(&text, |_: &regex::Captures<'_>| {
                    count += 1;
                    replacement.as_str()
                });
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
            if self.results.with_untracked(|r| r.count == 0) {
                return;
            }
            if self.results.with_untracked(|r| r.current.is_none()) {
                api.set_selections(vec![EditorSelection::caret(EditorPosition::new(0, 0))]);
                api.run(EditorCommand::FindNext);
            } else {
                api.replace(replacement);
            }
        }
    }

    pub(super) fn view(self, ui: Ui) -> impl IntoElement {
        let empty = move || self.results.with(|r| r.count == 0);
        when(
            move || self.open.get(),
            move || {
                view()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .px_2()
                            .gap_1()
                            .child(dynamic(move || {
                                let expanded = self.expanded.get() && self.writable();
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
                                            self.expanded.set(false);
                                        }
                                        self.show(!expanded)
                                    },
                                )
                            }))
                            .child(
                                find_input(self.query, self.search_input, "Find in file")
                                    .auto_focus(!self.expanded.get_untracked())
                                    .on_submit(move |_: &str| {
                                        self.navigate(EditorCommand::FindNext)
                                    }),
                            )
                            .child(muted(move || {
                                self.results.with(|r| match r.current {
                                    Some(index) => format!("{}/{}", index + 1, r.count),
                                    None => r.count.to_string(),
                                })
                            }))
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
                        move || self.expanded.get() && self.writable(),
                        move || {
                            view()
                                .flex_row()
                                .items_center()
                                .px_2()
                                .gap_1()
                                .child(
                                    find_input(
                                        self.replacement,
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
