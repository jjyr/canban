//! Desktop Chats home (`* Chief`, Project & Specialist Bots, streaming ACP feed,
//! inline ActionCards, Bot Settings & Memory drawer, and Chief split-brain resolution).
pub mod state;
mod view;

pub use state::{
    ChatImageAttachment, ChiefFilter, DrawerTab, QueuedChatMessage, State, init, needs_you_count,
    open_chief, open_thread, resolve_action, send_message,
};
pub(crate) use view::render_subagent_group;
pub use view::{chrome_bar, screen};
