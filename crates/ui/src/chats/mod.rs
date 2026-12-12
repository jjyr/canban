//! Desktop Chats home (operating host Primary Bot, per-host custom Bots, streaming ACP feed,
//! inline ActionCards, and Bot Settings & Memory drawer).
pub(crate) mod commands;
pub mod state;
#[cfg(not(target_arch = "wasm32"))]
mod view;

pub use state::{
    ChatImageAttachment, ChiefFilter, DrawerTab, QueuedChatMessage, State, init, needs_you_count,
    open_chief, open_main, open_thread, resolve_action, send_message,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use view::render_subagent_group;
#[cfg(not(target_arch = "wasm32"))]
pub use view::{chrome_bar, screen};
