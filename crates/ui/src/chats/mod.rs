//! Desktop Chats home (operating host Bot, General & Project conversations, streaming ACP feed,
//! inline ActionCards, and Bot Settings drawer).
pub(crate) mod commands;
pub mod state;
#[cfg(not(target_arch = "wasm32"))]
mod view;

pub use state::{
    ChatImageAttachment, ChiefFilter, DrawerTab, QueuedChatMessage, State, create_conversation,
    delete_conversation, init, needs_you_count, open_chief, open_main, open_thread, resolve_action,
    send_message, update_conversation,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use view::render_subagent_group;
#[cfg(not(target_arch = "wasm32"))]
pub use view::{chrome_bar, screen};
