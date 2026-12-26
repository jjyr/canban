//! Desktop Chats home (operating host Bot, General & Project conversations, streaming ACP feed,
//! inline ActionCards, and Bot Settings drawer).
pub mod acp_catalog;
#[cfg(not(target_arch = "wasm32"))]
pub mod bot_drawer;
pub mod bot_settings;
pub mod channel_state;
pub(crate) mod commands;
#[cfg(not(target_arch = "wasm32"))]
mod composer_view;
pub(crate) mod diff_summary;
#[cfg(not(target_arch = "wasm32"))]
mod message_view;
pub mod orchestration;
pub mod parts;
pub(crate) mod presenters;
pub mod projection;
pub mod state;
pub(crate) mod turn_engine;
#[cfg(not(target_arch = "wasm32"))]
mod view;

pub use state::{
    ChatImageAttachment, DrawerTab, INPUT_HISTORY_CAP, InputHistory, MachineChatGroup,
    MachineProjectGroup, PendingTurnState, QueuedChatMessage, State, caret_on_first_line,
    caret_on_last_line, clear_input_history, composer_history_down, composer_history_up,
    conversation_scope_host, create_conversation, creating_conversation_scopes,
    delete_conversation, general_create_button_label, general_creating_button_label,
    general_display_name, general_scope_for_host, group_chat_machines, group_projects_by_machine,
    hydrate_thread_from_cache, init, is_browsing_input_history, is_creating_conversation,
    is_creating_conversation_untracked, is_disabled_host_connection, is_message_offline_queued,
    is_selected_thread_streaming, is_visible_chat_thread, is_visible_pending_action,
    needs_you_count, normalize_conversation_scope, offline_remote_host_error, open_chief,
    open_create_bot_drawer, open_edit_bot_drawer, open_main, open_thread, push_input_history,
    reset_input_history_cursor, resolve_action, resolve_chat_delta_thread_key,
    resolve_conversation_scope, send_message, set_action_card_status, set_slash_commands,
    should_skip_thread_fetch, thread_is_streaming_in_ui, update_conversation,
    visible_chats_unread_count,
};
#[cfg(not(target_arch = "wasm32"))]
pub use view::{chrome_bar, screen};
