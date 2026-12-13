//! Desktop Chats home (operating host Bot, General & Project conversations, streaming ACP feed,
//! inline ActionCards, and Bot Settings drawer).
#[cfg(not(target_arch = "wasm32"))]
pub mod bot_drawer;
pub mod channel_state;
pub(crate) mod commands;
pub mod state;
#[cfg(not(target_arch = "wasm32"))]
mod view;

pub use state::{
    ChatImageAttachment, ChiefFilter, DrawerTab, MachineProjectGroup, QueuedChatMessage, State,
    create_conversation, delete_conversation, group_projects_by_machine, init,
    is_visible_chat_thread, is_visible_pending_action, needs_you_count, open_chief,
    open_create_bot_drawer, open_edit_bot_drawer, open_main, open_thread, resolve_action,
    send_message, set_action_card_status, update_conversation, visible_chats_unread_count,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use view::render_subagent_group;
#[cfg(not(target_arch = "wasm32"))]
pub use view::{chrome_bar, screen};
