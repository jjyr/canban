//! Desktop Chats home (operating host Bot, General & Project conversations, streaming ACP feed,
//! inline ActionCards, and Bot Settings drawer).
#[cfg(not(target_arch = "wasm32"))]
pub mod bot_drawer;
pub mod channel_state;
pub(crate) mod commands;
pub(crate) mod diff_summary;
pub mod state;
#[cfg(not(target_arch = "wasm32"))]
mod view;

pub use state::{
    ChatImageAttachment, ChiefFilter, DrawerTab, MachineChatGroup, MachineProjectGroup,
    QueuedChatMessage, State, conversation_scope_host, create_conversation,
    creating_conversation_scopes, delete_conversation, general_create_button_label,
    general_creating_button_label, general_display_name, general_scope_for_host,
    group_chat_machines, group_projects_by_machine, init, is_creating_conversation,
    is_creating_conversation_untracked, is_disabled_host_connection, is_visible_chat_thread,
    is_visible_pending_action, needs_you_count, normalize_conversation_scope,
    offline_remote_host_error, open_chief, open_create_bot_drawer, open_edit_bot_drawer, open_main,
    open_thread, resolve_action, resolve_conversation_scope, send_message, set_action_card_status,
    update_conversation, visible_chats_unread_count,
};
#[cfg(not(target_arch = "wasm32"))]
pub use view::{chrome_bar, screen};
