//! Shared `/` slash command & skill trigger detection, filtering, and insertion helpers
//! used by both Desktop (`chats::view`) and Mobile (`mobile::chats`) Bot Chat composers.

use canban_types::BotCommandInfo;
use serde_json::Value;

/// Maximum number of slash commands displayed in the mobile autocomplete picker.
pub const MOBILE_MAX_VISIBLE_COMMANDS: usize = 8;

/// Active `/<query>` token detected at the caret (or end of input).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashTrigger {
    /// Byte offset of the leading `/` in the input string.
    pub start_byte: usize,
    /// Byte offset of the end of the `/<query>` token (caret or end of input).
    pub end_byte: usize,
    /// UTF-16 code-unit offset of the leading `/`.
    pub start_utf16: u32,
    /// UTF-16 code-unit offset of the end of the `/<query>` token.
    pub end_utf16: u32,
    /// Query text after `/` (without leading `/`).
    pub query: String,
}

/// Detect an active `/<query>` token at the caret (or at the end of `text` when
/// `caret_utf16` is `None`).
///
/// Triggers only when the current whitespace-delimited token begins with `/` at
/// line start or immediately after whitespace. Never triggers on `@` or `#` tokens.
pub fn detect_slash_trigger(text: &str, caret_utf16: Option<u32>) -> Option<SlashTrigger> {
    let prefix = match caret_utf16 {
        Some(offset) => {
            let mut u16_pos = 0u32;
            let mut byte_end = 0usize;
            for (idx, ch) in text.char_indices() {
                let next = u16_pos + ch.len_utf16() as u32;
                if next > offset {
                    break;
                }
                u16_pos = next;
                byte_end = idx + ch.len_utf8();
            }
            &text[..byte_end]
        }
        None => text,
    };

    let token_start_byte = prefix
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);

    let token = &prefix[token_start_byte..];
    let query = token.strip_prefix('/')?;

    let start_utf16 = prefix[..token_start_byte].encode_utf16().count() as u32;
    let end_utf16 = prefix.encode_utf16().count() as u32;

    Some(SlashTrigger {
        start_byte: token_start_byte,
        end_byte: prefix.len(),
        start_utf16,
        end_utf16,
        query: query.to_owned(),
    })
}

/// Returns `true` when `cmd` is a project-scoped skill discovered from the active
/// project or worktree directory.
pub fn is_project_skill(cmd: &BotCommandInfo) -> bool {
    cmd.kind.as_deref() == Some("skill") && cmd.scope.as_deref() == Some("project")
}

/// Filter and rank commands case-insensitively by `query`:
/// 1. Exact `name` match
/// 2. Prefix match on `name`
/// 3. Substring match on `name`
/// 4. Substring match on `description`
///
/// Within the same match rank, project-scoped skills sort ahead of global
/// commands and skills. Capped at `limit` items so large catalogs stay responsive.
pub fn filter_commands<'a>(
    commands: &'a [BotCommandInfo],
    query: &str,
    limit: usize,
) -> Vec<&'a BotCommandInfo> {
    if commands.is_empty() || limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        let mut ordered: Vec<(bool, usize, &'a BotCommandInfo)> = commands
            .iter()
            .enumerate()
            .map(|(idx, cmd)| (cmd.scope.as_deref() != Some("project"), idx, cmd))
            .collect();
        ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        return ordered
            .into_iter()
            .take(limit)
            .map(|(_, _, cmd)| cmd)
            .collect();
    }

    let mut ranked: Vec<(u8, bool, String, usize, &'a BotCommandInfo)> = commands
        .iter()
        .enumerate()
        .filter_map(|(idx, cmd)| {
            let name_lower = cmd.name.to_ascii_lowercase();
            let rank = if name_lower == needle {
                0
            } else if name_lower.starts_with(&needle) {
                1
            } else if name_lower.contains(&needle) {
                2
            } else if cmd.description.to_ascii_lowercase().contains(&needle) {
                3
            } else {
                return None;
            };
            let not_project = cmd.scope.as_deref() != Some("project");
            Some((rank, not_project, name_lower, idx, cmd))
        })
        .collect();

    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, _, _, cmd)| cmd)
        .collect()
}

/// Replace the active `/<query>` token in `text` with `/<command_name> `.
pub fn apply_slash_completion(text: &str, trigger: &SlashTrigger, command_name: &str) -> String {
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.clamp(start, text.len());
    let mut out = String::with_capacity(text.len() + command_name.len() + 2);
    out.push_str(&text[..start]);
    out.push('/');
    out.push_str(command_name);
    out.push(' ');
    out.push_str(&text[end..]);
    out
}

/// Parse the `"commands"` array returned by the `bot.commands.list` RPC.
pub fn parse_bot_commands_response(val: &Value) -> Vec<BotCommandInfo> {
    val.get("commands")
        .cloned()
        .and_then(|v| serde_json::from_value::<Vec<BotCommandInfo>>(v).ok())
        .unwrap_or_default()
}
