//! Canban's shared visual layer. No product/domain or service dependencies.
pub mod button;
pub mod cache;
pub mod checkbox;
pub mod input;
pub mod mermaid;
pub mod scrollbar;
pub mod surface;
pub mod tokens;
pub use button::{
    Variant, action, action_with_icon, compact_action, compact_action_with_icon, press_target,
    press_target_view, switch, toggle,
};
pub use checkbox::checkbox;
pub use input::{bound_field, cell_field, cell_secret_field, field, secret_field};
pub use scrollbar::vertical_scrollbar;
pub use surface::{badge, heading, label, muted, panel, read_text};

pub mod navigation;
pub mod pull_refresh;
pub mod split;
pub mod status;
pub use navigation::{navigation, subpage_header};
pub use pull_refresh::{PULL_REFRESH_HEIGHT, pull_refresh_indicator, pull_refresh_scroll};
pub use split::split;
pub use status::{
    Tone, attention_count, live_dot, live_status, loading_icon_badge, loading_indicator,
    loading_panel, loading_spinner, notice, progress_bar, reminder_count, status, status_button,
    status_dot, tone_colors, tone_icon_badge,
};

pub mod icons;
pub use icons::{Icon, icon, icon_action, icon_colored, icon_tinted};
pub mod search_dialog;
pub use search_dialog::{SearchChoice, search_dialog};
pub mod picker;
pub use picker::{PickerOption, SearchPopover, filter_picker_options, search_popover};

pub mod entry_card;
pub use entry_card::entry_card;
pub mod directory_field;
pub use directory_field::{
    PathCandidate, PathCandidateKind, PathEntry, PathListing, PathQuery, compact_home,
    directory_field, drill_down_path, expand_tilde, filter_path_candidates, finalize_path,
    parse_path_query, path_combobox,
};
pub mod settings;
pub use settings::{
    SettingsGroup, settings_field, settings_group, settings_kv_row, settings_nav_heading,
    settings_nav_item, settings_row, settings_section,
};
pub mod section_group;
pub use section_group::{SectionGroup, collapsible_section_group, section_group};
pub mod chrome;
pub use chrome::{
    chrome_action, chrome_button, chrome_button_disabled, chrome_indicator_button,
    copy_icon_button, utility_button,
};

pub mod segmented;
pub use segmented::{compact_segment, segment, segmented};

pub mod theme_choice;
pub use theme_choice::{theme_choice, theme_choice_card};

pub mod markdown;

pub mod motion;
pub mod search;
pub mod tree_group;
pub use tree_group::tree_group;

pub mod reference_link;
pub mod tooltip;
pub use tooltip::{hint_tooltip, tooltip_box};

pub mod accent_rail_row;
pub mod disclosure_drawer;
pub mod empty_state;
pub mod hairline_table;
pub mod inline_confirm;
pub mod kpi_strip;
pub mod split_action_button;
pub mod toolbar_strip;

pub use accent_rail_row::{AccentRailRow, accent_rail_row};
pub use disclosure_drawer::{DisclosureDrawer, DisclosureState, disclosure_drawer};
pub use empty_state::{EmptyState, empty_state};
pub use hairline_table::{HairlineTable, hairline_table};
pub use inline_confirm::inline_confirm;
pub use kpi_strip::{KpiItem, kpi_grid_2x2, kpi_strip};
pub use split_action_button::{SplitActionButton, split_action_button};
pub use toolbar_strip::{ToolbarStrip, toolbar_strip};
