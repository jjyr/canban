//! Window composition, pane focus, and drag-only tab transfers.
use crate::presenter::Ui;
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Side {
    #[default]
    Left,
    Right,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Tab {
    Terminal(String),
    File(crate::files::Key),
}

#[derive(Clone, Copy)]
pub(crate) struct Panes {
    left: Stored<Option<Ui>>,
    right: Stored<Option<Ui>>,
    pub open: Signal<bool>,
    pub active: Signal<Side>,
    size: Signal<(f32, f32)>,
    width: Signal<f32>,
    target: Signal<Option<Side>>,
    terminals: Signal<BTreeMap<String, Side>>,
}

impl Panes {
    pub fn new() -> Self {
        Self {
            left: stored(None),
            right: stored(None),
            open: signal(false),
            active: signal(Side::Left),
            size: signal((0., 0.)),
            width: signal(0.),
            target: signal(None),
            terminals: signal(BTreeMap::new()),
        }
    }

    fn pane(self, side: Side) -> Option<Ui> {
        match side {
            Side::Left => self.left.get(),
            Side::Right => self.right.get(),
        }
    }
}

impl Ui {
    pub(crate) fn focused_pane(self) -> Ui {
        self.panes.pane(self.panes.active.get()).unwrap_or(self)
    }

    pub(crate) fn focus_pane(self) {
        if self.pane_side == Side::Left || self.panes.open.get_untracked() {
            self.panes.active.set(self.pane_side);
        }
    }

    pub(crate) fn pane_is_active(self) -> bool {
        self.panes.active.get() == self.pane_side
    }

    pub(crate) fn is_pane_visible(self) -> bool {
        if !self.panes.open.get() {
            return self.pane_side == Side::Left;
        }
        self.panes.size.get().0 >= 660. || self.pane_is_active()
    }

    pub(crate) fn other_visible_pane(self) -> Option<Ui> {
        self.panes
            .pane(self.pane_side.other())
            .filter(|pane| pane.is_pane_visible())
    }

    pub(crate) fn other_open_pane(self) -> Option<Ui> {
        if !self.panes.open.get_untracked() {
            return None;
        }
        self.panes.pane(self.pane_side.other())
    }

    pub(crate) fn open_other_pane(self) -> Option<Ui> {
        let other = self.panes.pane(self.pane_side.other())?;
        if !self.panes.open.get_untracked() {
            let (width, _) = self.panes.size.get_untracked();
            self.panes.width.set(width / 2.);
            other.project.set(self.project.get_untracked());
            self.panes.open.set(true);
            let terminal = visible_terminal(self);
            if !terminal.is_empty() {
                self.claim_terminal(&terminal);
            }
        }
        other.focus_pane();
        Some(other)
    }

    pub(crate) fn terminal_in_other_pane(self, id: &str) -> bool {
        if !self.panes.open.get() {
            return false;
        }
        self.panes.terminals.with(|map| {
            if let Some(side) = map.get(id) {
                return *side != self.pane_side;
            }
            self.pane_side == Side::Right
                && self
                    .panes
                    .pane(Side::Left)
                    .is_some_and(|left| visible_terminal(left) == id)
        })
    }

    pub(crate) fn claim_terminal(self, id: &str) {
        if self.panes.open.get_untracked() {
            self.panes.terminals.update(|map| {
                map.insert(id.to_owned(), self.pane_side);
            });
        }
    }

    pub(crate) fn activate_terminal_owner(self, id: &str) -> bool {
        if !self.terminal_in_other_pane(id) {
            return false;
        }
        if let Some(owner) = self.panes.pane(self.pane_side.other()) {
            owner.focus_pane();
            owner.open_terminal(id.to_owned());
        }
        true
    }
}

fn visible_terminal(ui: Ui) -> String {
    match ui.page.get().as_str() {
        "terminals" | "terminal" => ui.terminal_selection.get(),
        "card" if ui.card_terminal_open.get() => ui.card_tab.get(),
        _ => String::new(),
    }
}

pub(crate) fn close(ui: Ui) {
    let ui = ui.panes.pane(Side::Left).unwrap_or(ui);
    let panes = ui.panes;
    if !panes.open.get_untracked() {
        return;
    }
    if let Some(right) = panes.pane(Side::Right) {
        crate::files::merge_tab_lists(right, ui);
        right.terminal_selection.set(String::new());
        right.terminal_tabs.set(Vec::new());
        right.card_terminal_open.set(false);
        right.navigate("board");
    }
    panes.target.set(None);
    panes.open.set(false);
    panes.active.set(Side::Left);
    panes.terminals.set(BTreeMap::new());
}

pub(crate) fn close_button(ui: Ui) -> impl IntoElement {
    chrome_button(Icon::Close, "Close pane", move |_| close(ui))
}

pub(crate) fn compact_switch(ui: Ui) -> impl IntoElement {
    when(
        move || ui.panes.open.get() && ui.panes.size.get().0 < 660.,
        move || {
            chrome_button(Icon::Sidebar, "Switch pane", move |_| {
                if let Some(other) = ui
                    .other_visible_pane()
                    .or_else(|| ui.panes.pane(ui.pane_side.other()))
                {
                    other.focus_pane();
                }
            })
        },
    )
}

fn drop_side(ui: Ui, point: Point<Points>) -> Option<Side> {
    let panes = ui.panes;
    let (width, height) = panes.size.get_untracked();
    let (x, y) = (point.x.0, point.y.0);
    if x < 0. || x > width || y < 0. || y > height {
        return None;
    }
    if !panes.open.get_untracked() {
        return (x >= width - 64.).then_some(Side::Right);
    }
    let split_at = panes
        .width
        .get_untracked()
        .clamp(320., (width - 320.).max(320.));
    let side = if x < split_at {
        Side::Left
    } else {
        Side::Right
    };
    (side != ui.pane_side).then_some(side)
}

fn transfer(from: Ui, tab: &Tab) {
    let Some(to) = from.open_other_pane() else {
        return;
    };
    batch(|| match tab {
        Tab::Terminal(id) => {
            to.claim_terminal(id);
            crate::terminals::detach_tab_for_move(from, id);
            to.open_terminal(id.clone());
        }
        Tab::File(key) => crate::files::transfer_tab(from, to, key),
    });
}

pub(crate) fn draggable(ui: Ui, element: View, tab: Tab) -> View {
    let target = ui.panes.target;
    element
        .claim_touches(TouchClaim::on_move().ask(|request: &ClaimRequest| {
            let delta = request.event.gesture.delta;
            if delta.x.0.hypot(delta.y.0) >= 6. {
                request.claim();
            }
        }))
        .keep_touches(true)
        .on_responder_move(move |event: &ResponderEvent| {
            target.set(drop_side(ui, event.page));
        })
        .on_responder_release(move |event: &ResponderEvent| {
            target.set(None);
            if drop_side(ui, event.page).is_some() {
                transfer(ui, &tab);
            }
        })
        .on_responder_terminate(move |_: &ResponderEvent| target.set(None))
}

pub(crate) fn focused(ui: Ui, child: AnyElement) -> impl IntoElement {
    let region = element_ref();
    region.on_focus_in(move || ui.focus_pane());
    view()
        .element_ref(&region)
        .on_press_down(move || ui.focus_pane())
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_hidden()
        .child(child)
}

pub(crate) fn layout(ui: Ui, render: impl Fn(Ui) -> AnyElement + 'static) -> impl IntoElement {
    let panes = ui.panes;
    let right = ui.make_right_pane();
    panes.left.replace(Some(ui));
    panes.right.replace(Some(right));
    crate::navigation::watch(right);
    crate::terminals::watch(right);
    crate::review::init(right);
    crate::github::filters::init(right);
    crate::terminals::bindings(right);
    crate::commands::pane_bindings(right);
    effect(move || {
        if panes.open.get() && crate::backend::is_connected() {
            let _ = (
                right.page.get(),
                right.project.get(),
                right.settings_host.get(),
            );
            let config = crate::config_for_host(&right.effective_config_host());
            right.apply_config(&config);
        }
    });
    let left_view = render(ui);
    let right_built = signal(false);
    effect(move || {
        if panes.open.get() {
            right_built.set(true);
        }
    });
    let right_view = when(move || right_built.get(), move || render(right));
    let wide = move || panes.open.get() && panes.size.get().0 >= 660.;
    let left_hidden = move || panes.open.get() && !wide() && panes.active.get() == Side::Right;
    let right_hidden = move || !panes.open.get() || !wide() && panes.active.get() == Side::Left;
    let highlight = move || {
        let target = panes.target.get()?;
        let (width, _) = panes.size.get();
        let left = if !panes.open.get() {
            (width - 64.).max(0.)
        } else if target == Side::Right {
            panes.width.get()
        } else {
            0.
        };
        let right = if panes.open.get() && target == Side::Left {
            (width - panes.width.get()).max(0.)
        } else {
            0.
        };
        Some(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(left))
                .right(px(right))
                .bg(ACCENT)
                .opacity(0.14)
                .pointer_events(PointerEvents::None),
        )
    };
    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .on_layout(move |bounds: &Bounds<Points>| {
            let size = (bounds.size.width.0, bounds.size.height.0);
            if panes.size.get_untracked() != size {
                panes.size.set(size);
            }
        })
        .child(
            canban_ui_kit::split::horizontal_group("Resize workspace panes")
                .disabled(move || !wide())
                .handle_class(move || {
                    Some(SharedString::from(if wide() {
                        canban_ui_kit::split::HANDLE_CLASS
                    } else {
                        "w-0"
                    }))
                })
                .on_resize(move |sizes: &Vec<Points>| {
                    if wide()
                        && let Some(size) = sizes.first()
                    {
                        panes.width.set(size.0);
                    }
                })
                .child(
                    nsh_base::resizable_panel()
                        .size(move || {
                            let total = panes.size.get().0;
                            px(if left_hidden() {
                                0.
                            } else if wide() {
                                panes.width.get().clamp(320., (total - 320.).max(320.))
                            } else {
                                total
                            })
                        })
                        .min_size(move || px(if wide() { 320. } else { 0. }))
                        .max_size(move || {
                            px(if left_hidden() {
                                0.
                            } else {
                                panes.size.get().0
                            })
                        })
                        .fixed(move || !wide())
                        .child(left_view),
                )
                .child(
                    nsh_base::resizable_panel()
                        .size(move || {
                            let total = panes.size.get().0;
                            px(if right_hidden() {
                                0.
                            } else if wide() {
                                total - panes.width.get().clamp(320., (total - 320.).max(320.))
                            } else {
                                total
                            })
                        })
                        .min_size(move || px(if wide() { 320. } else { 0. }))
                        .max_size(move || {
                            px(if right_hidden() {
                                0.
                            } else {
                                panes.size.get().0
                            })
                        })
                        .fixed(move || !wide())
                        .child(right_view),
                ),
        )
        .child(dynamic(highlight))
}
