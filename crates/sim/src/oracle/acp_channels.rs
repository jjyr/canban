//! ACP payload and multi-platform channel protocol invariants (Telegram HTML,
//! reply completeness, causal ordering, and bot/chat orchestration step checks).

use anyhow::{Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};

use crate::{oracle::StepSnapshotCache, world::SimWorld};

/// Runs all step-level Bot, ACP payload, and channel protocol invariants.
pub(super) fn check_step_invariants_cached(
    world: &SimWorld,
    cache: &StepSnapshotCache,
) -> Result<()> {
    crate::oracle_bots::check_bots_invariants_cached(world, cache)?;
    check_acp_payload_invariants(world)?;
    check_channel_protocol_invariants(world)?;
    Ok(())
}

fn extract_recent_conversation_summary(text: &str) -> Option<&str> {
    let header = "# Recent Conversation Summary";
    let start = text.find(header)? + header.len();
    let rest = &text[start..];
    let end = rest.find("\n# ").unwrap_or(rest.len());
    Some(&rest[..end])
}

fn contains_bounded_marker(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let needle_starts_alnum = needle
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric);
    let needle_ends_alnum = needle
        .as_bytes()
        .last()
        .is_some_and(u8::is_ascii_alphanumeric);
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = !needle_starts_alnum
            || start == 0
            || !haystack.as_bytes()[start - 1].is_ascii_alphanumeric();
        let right_ok = !needle_ends_alnum
            || end == haystack.len()
            || !haystack.as_bytes()[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < haystack.len() && !haystack.is_char_boundary(offset) {
            offset += 1;
        }
    }
    false
}

/// Verifies ACP wire payload deduplication and incremental warm-turn invariants across all
/// simulated hosts' [`crate::acp_fake::SimAcpTransport`] telemetry:
///
/// - **Invariant 1 (Incremental warm turns)**: For every turn with `turn_index >= 1` on the same
///   `session_id`, no prompt block may start with `"[System Context]"`, and if the current turn's
///   user block is distinct from earlier turns' user blocks, it must not contain prior turns'
///   distinct user prompt markers.
/// - **Invariant 2 (Zero fresh-session self-duplication)**: For every turn with `turn_index == 0`,
///   if the trimmed non-`"[System Context]"` user prompt is non-empty and `len >= 8`, neither
///   `system_prompt_text` (from `session/new` `_meta`) nor any leading `"[System Context]"` block
///   may contain that exact current user prompt text inside `# Recent Conversation Summary`.
pub fn check_acp_payload_invariants(world: &SimWorld) -> Result<()> {
    let mut checked_records = 0usize;
    for (host_name, handle) in &world.servers {
        let records = handle.acp.prompt_telemetry();
        if records.is_empty() {
            continue;
        }
        checked_records += records.len();

        let mut by_session: BTreeMap<&str, Vec<&crate::acp_fake::SimAcpPromptTelemetry>> =
            BTreeMap::new();
        for rec in &records {
            by_session
                .entry(rec.session_id.as_str())
                .or_default()
                .push(rec);
        }

        for (session_id, turns) in by_session {
            let mut prior_user_prompts: Vec<String> = Vec::new();
            let mut seen_trigger_ids: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            let mut seen_request_keys: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            for rec in turns {
                if let Some(trig) = rec.trigger_message_id.as_deref() {
                    ensure!(
                        seen_trigger_ids.insert(trig),
                        "[{host_name}] ACP DUPLICATE PROMPT DELIVERY (trigger_message_id): session={session_id} thread={:?} turn_index={} re-delivered trigger_message_id='{}'",
                        rec.thread_id,
                        rec.turn_index,
                        trig
                    );
                }
                if let Some(req_key) = rec.client_request_key.as_deref() {
                    ensure!(
                        seen_request_keys.insert(req_key),
                        "[{host_name}] ACP DUPLICATE PROMPT DELIVERY (client_request_key): session={session_id} thread={:?} turn_index={} re-delivered client_request_key='{}'",
                        rec.thread_id,
                        rec.turn_index,
                        req_key
                    );
                }
                let user_text = rec
                    .prompt_blocks
                    .iter()
                    .filter(|b| !b.trim_start().starts_with("[System Context]"))
                    .map(|b| b.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_owned();

                if rec.turn_index == 0 {
                    if user_text.len() >= 8 {
                        if let Some(sys) = rec.system_prompt_text.as_deref()
                            && let Some(summary) = extract_recent_conversation_summary(sys)
                        {
                            ensure!(
                                !contains_bounded_marker(summary, &user_text),
                                "[{host_name}] ACP FRESH-SESSION SELF-DUPLICATION (meta.systemPrompt): session={session_id} turn_index=0 duplicated current user prompt {:?} inside # Recent Conversation Summary",
                                user_text
                            );
                        }
                        for block in &rec.prompt_blocks {
                            if block.trim_start().starts_with("[System Context]")
                                && let Some(summary) = extract_recent_conversation_summary(block)
                            {
                                ensure!(
                                    !contains_bounded_marker(summary, &user_text),
                                    "[{host_name}] ACP FRESH-SESSION SELF-DUPLICATION ([System Context]): session={session_id} turn_index=0 duplicated current user prompt {:?} inside # Recent Conversation Summary",
                                    user_text
                                );
                            }
                        }
                    }
                } else {
                    for block in &rec.prompt_blocks {
                        ensure!(
                            !block.trim_start().starts_with("[System Context]"),
                            "[{host_name}] ACP WARM TURN SYSTEM CONTEXT LEAK: session={session_id} turn_index={} re-sent [System Context] block ({}B)",
                            rec.turn_index,
                            block.len()
                        );
                    }
                    let is_workflow_rework_or_retry_prompt = user_text.starts_with("Card #")
                        && (user_text.contains("\n\nHuman rework feedback for this visit:")
                            || user_text.contains("\n\nEarlier workflow step outputs:")
                            || (rec
                                .client_request_key
                                .as_deref()
                                .is_some_and(|k| k.starts_with("wf:"))
                                && rec.prompt_blocks.len() == 1
                                && !user_text.contains("\nCard #"))
                            || (rec.thread_id.is_none()
                                && rec.trigger_message_id.is_none()
                                && rec.client_request_key.is_none()));
                    // Only allow identical user_text when distinct trigger/request keys prove it
                    // was a genuinely distinct user message (duplicate trigger/request keys were
                    // already rejected above).
                    let has_distinct_delivery_key =
                        rec.trigger_message_id.is_some() || rec.client_request_key.is_some();
                    if !user_text.is_empty()
                        && !is_workflow_rework_or_retry_prompt
                        && !(has_distinct_delivery_key
                            && prior_user_prompts.iter().any(|prior| prior == &user_text))
                    {
                        for prior in &prior_user_prompts {
                            if prior.len() >= 8 {
                                ensure!(
                                    !contains_bounded_marker(&user_text, prior),
                                    "[{host_name}] ACP WARM TURN PROMPT REPLAY VIOLATION: session={session_id} turn_index={} user prompt {:?} re-sent prior turn prompt marker {:?}",
                                    rec.turn_index,
                                    user_text,
                                    prior
                                );
                            }
                        }
                    }
                }

                if !user_text.is_empty() {
                    prior_user_prompts.push(user_text);
                }
            }
        }
    }

    if checked_records > 0 {
        world.hit("oracle.acp_payload_invariants_checked");
    }
    Ok(())
}

fn is_allowed_telegram_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "b" | "i" | "u" | "s" | "code" | "pre" | "a" | "blockquote"
    )
}

/// Deterministic stack-based validator for Telegram HTML outbound payloads.
///
/// Verifies:
/// - Only supported Telegram HTML tags (`b`, `i`, `u`, `s`, `code`, `pre`, `a`, `blockquote`) appear.
/// - Every opening tag is properly closed in LIFO order with no unclosed or mismatched tags.
/// - No raw unescaped `<` or `>` characters appear outside valid tags.
/// - Tag attribute quotes are balanced.
pub fn validate_telegram_html(html: &str) -> std::result::Result<(), String> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut stack: Vec<&str> = Vec::new();
    let mut i = 0;

    while i < len {
        match bytes[i] {
            b'<' => {
                let Some(gt_rel) = html[i + 1..].find('>') else {
                    return Err(format!("unclosed '<' (raw unescaped '<') at byte {i}"));
                };
                let gt_idx = i + 1 + gt_rel;
                let inner = &html[i + 1..gt_idx];
                if inner.is_empty() {
                    return Err(format!("empty HTML tag '<>' at byte {i}"));
                }
                if inner.contains('<') {
                    return Err(format!(
                        "raw unescaped '<' inside HTML tag '<{inner}>' at byte {i}"
                    ));
                }
                if let Some(close_name) = inner.strip_prefix('/') {
                    if !is_allowed_telegram_html_tag(close_name) {
                        return Err(format!(
                            "disallowed or malformed closing tag '</{close_name}>' at byte {i}"
                        ));
                    }
                    match stack.pop() {
                        Some(open_name) if open_name == close_name => {}
                        Some(open_name) => {
                            return Err(format!(
                                "mismatched closing tag '</{close_name}>' for open '<{open_name}>' at byte {i}"
                            ));
                        }
                        None => {
                            return Err(format!(
                                "unexpected closing tag '</{close_name}>' with empty tag stack at byte {i}"
                            ));
                        }
                    }
                } else {
                    let (tag_name, attrs) = match inner.find(char::is_whitespace) {
                        Some(ws) => (&inner[..ws], inner[ws..].trim()),
                        None => (inner, ""),
                    };
                    if !is_allowed_telegram_html_tag(tag_name) {
                        return Err(format!(
                            "disallowed or malformed opening tag '<{inner}>' at byte {i}"
                        ));
                    }
                    if !attrs.is_empty() {
                        if attrs.ends_with('/') {
                            return Err(format!(
                                "self-closing syntax not allowed in Telegram HTML tag '<{inner}>' at byte {i}"
                            ));
                        }
                        let quote_count = attrs.bytes().filter(|&b| b == b'"').count();
                        if quote_count % 2 != 0 {
                            return Err(format!(
                                "unbalanced attribute quotes in Telegram HTML tag '<{inner}>' at byte {i}"
                            ));
                        }
                    }
                    stack.push(tag_name);
                }
                i = gt_idx + 1;
            }
            b'>' => {
                return Err(format!("raw unescaped '>' outside HTML tag at byte {i}"));
            }
            _ => {
                i += 1;
            }
        }
    }

    if !stack.is_empty() {
        return Err(format!("unclosed Telegram HTML tag(s): {stack:?}"));
    }
    Ok(())
}

/// Universal Channel Protocol & Deduplication Oracle.
///
/// Inspects every [`crate::channel_fake::RecordedChannelOp`] across all simulated servers'
/// [`crate::channel_fake::SimChannelTransport`] instances and enforces:
/// 1. Non-empty wire fields (`chat_id.trim()` and `text`).
/// 2. Platform wire format compliance:
///    - `Telegram`: `utf16_len <= TELEGRAM_MAX_UTF16_UNITS` (4,096) and balanced Telegram HTML
///      when `parse_mode == Some("HTML") && !used_plain_fallback`.
///    - `Discord`: `parse_mode == None` and `chars().count() <= DISCORD_MAX_CHARS` (2,000).
///    - `Slack`: `parse_mode == None` and `chars().count() <= SLACK_MAX_CHARS` (3,900).
///    - `Feishu`: `parse_mode == None` and `chars().count() <= FEISHU_MAX_CHARS` (3,500).
/// 3. Zero secret leakage (`xoxb-`, `xapp-`, `secret-`, `bot-token-`, or any configured account
///    token/secret from `SimChannelTransport`).
/// 4. Zero duplicate outbound delivery for non-edit sends (`!is_edit`).
pub fn check_channel_protocol_invariants(world: &SimWorld) -> Result<()> {
    use canban_bot_connector::{
        DISCORD_MAX_CHARS, FEISHU_MAX_CHARS, SLACK_MAX_CHARS, TELEGRAM_MAX_UTF16_UNITS, utf16_len,
    };
    use canban_bots::ChannelPlatform;

    const FORBIDDEN_SECRET_PREFIXES: &[&str] = &["xoxb-", "xapp-", "secret-", "bot-token-"];

    let mut ops_checked = 0usize;

    for (host_name, handle) in &world.servers {
        let ops = handle.channel_transport.recorded();
        if ops.is_empty() {
            continue;
        }
        ops_checked += ops.len();

        let configured_secrets = handle.channel_transport.configured_secrets();

        // Track exact reply-targeted non-edit sends to catch any duplicate delivery for the same
        // inbound message, even if interleaved with other traffic or differing only in `parse_mode`.
        #[allow(clippy::type_complexity)]
        let mut seen_reply_sends: BTreeSet<(&str, u8, &str, Option<&str>, &str, &str)> =
            BTreeSet::new();

        // Track the immediately preceding non-edit send per `(account_id, platform, chat_id, topic_id)`
        // to catch consecutive duplicate deliveries (including when `parse_mode` differs).
        #[allow(clippy::type_complexity)]
        let mut last_non_edit_by_target: BTreeMap<
            (&str, u8, &str, Option<&str>),
            (Option<&str>, &str, usize),
        > = BTreeMap::new();

        for op in &ops {
            let platform_ord: u8 = match op.platform {
                ChannelPlatform::Telegram => 0,
                ChannelPlatform::Discord => 1,
                ChannelPlatform::Slack => 2,
                ChannelPlatform::Feishu => 3,
            };
            // (a) Non-empty wire fields.
            ensure!(
                !op.chat_id.trim().is_empty(),
                "[{host_name}] CHANNEL WIRE VIOLATION: op {} ({:?}) had empty/blank chat_id",
                op.message_id,
                op.platform
            );
            ensure!(
                !op.text.is_empty(),
                "[{host_name}] CHANNEL WIRE VIOLATION: op {} ({:?}) to chat '{}' had empty text",
                op.message_id,
                op.platform,
                op.chat_id
            );

            // Plain-text fallback must always clear `parse_mode`.
            ensure!(
                !(op.used_plain_fallback && op.parse_mode.is_some()),
                "[{host_name}] CHANNEL FALLBACK VIOLATION: op {} ({:?}) to chat '{}' had used_plain_fallback=true with non-None parse_mode={:?}",
                op.message_id,
                op.platform,
                op.chat_id,
                op.parse_mode
            );

            // (b) Platform wire format compliance.
            let actual_utf16 = utf16_len(&op.text);
            let char_len = op.text.chars().count();
            match op.platform {
                ChannelPlatform::Telegram => {
                    ensure!(
                        op.utf16_len == actual_utf16 && actual_utf16 <= TELEGRAM_MAX_UTF16_UNITS,
                        "[{host_name}] CHANNEL TELEGRAM UTF-16 VIOLATION: op {} to chat '{}' exceeded {} UTF-16 units (recorded={}, actual={})",
                        op.message_id,
                        op.chat_id,
                        TELEGRAM_MAX_UTF16_UNITS,
                        op.utf16_len,
                        actual_utf16
                    );
                    if op.parse_mode.as_deref() == Some("HTML")
                        && !op.used_plain_fallback
                        && let Err(err) = validate_telegram_html(&op.text)
                    {
                        bail!(
                            "[{host_name}] CHANNEL TELEGRAM HTML VIOLATION: op {} to chat '{}': {err}",
                            op.message_id,
                            op.chat_id
                        );
                    }
                }
                ChannelPlatform::Discord => {
                    ensure!(
                        op.parse_mode.is_none(),
                        "[{host_name}] CHANNEL DISCORD PARSE_MODE LEAK: op {} to chat '{}' had parse_mode={:?} (expected None)",
                        op.message_id,
                        op.chat_id,
                        op.parse_mode
                    );
                    ensure!(
                        char_len <= DISCORD_MAX_CHARS,
                        "[{host_name}] CHANNEL DISCORD LIMIT VIOLATION: op {} to chat '{}' had {} chars (limit {})",
                        op.message_id,
                        op.chat_id,
                        char_len,
                        DISCORD_MAX_CHARS
                    );
                }
                ChannelPlatform::Slack => {
                    ensure!(
                        op.parse_mode.is_none(),
                        "[{host_name}] CHANNEL SLACK PARSE_MODE LEAK: op {} to chat '{}' had parse_mode={:?} (expected None)",
                        op.message_id,
                        op.chat_id,
                        op.parse_mode
                    );
                    ensure!(
                        char_len <= SLACK_MAX_CHARS,
                        "[{host_name}] CHANNEL SLACK LIMIT VIOLATION: op {} to chat '{}' had {} chars (limit {})",
                        op.message_id,
                        op.chat_id,
                        char_len,
                        SLACK_MAX_CHARS
                    );
                }
                ChannelPlatform::Feishu => {
                    ensure!(
                        op.parse_mode.is_none(),
                        "[{host_name}] CHANNEL FEISHU PARSE_MODE LEAK: op {} to chat '{}' had parse_mode={:?} (expected None)",
                        op.message_id,
                        op.chat_id,
                        op.parse_mode
                    );
                    ensure!(
                        char_len <= FEISHU_MAX_CHARS,
                        "[{host_name}] CHANNEL FEISHU LIMIT VIOLATION: op {} to chat '{}' had {} chars (limit {})",
                        op.message_id,
                        op.chat_id,
                        char_len,
                        FEISHU_MAX_CHARS
                    );
                }
            }

            // (c) Zero secret leakage.
            for prefix in FORBIDDEN_SECRET_PREFIXES {
                ensure!(
                    !op.text.contains(prefix),
                    "[{host_name}] CHANNEL SECRET LEAK VIOLATION: op {} ({:?}) to chat '{}' leaked forbidden secret prefix '{prefix}'",
                    op.message_id,
                    op.platform,
                    op.chat_id
                );
            }
            for secret in &configured_secrets {
                ensure!(
                    !op.text.contains(secret.as_str()),
                    "[{host_name}] CHANNEL SECRET LEAK VIOLATION: op {} ({:?}) to chat '{}' leaked configured channel account secret",
                    op.message_id,
                    op.platform,
                    op.chat_id
                );
            }

            // (d) Zero duplicate outbound delivery for non-edit sends.
            if !op.is_edit {
                if let Some(reply_to) = op.reply_to_message_id.as_deref() {
                    let key = (
                        op.account_id.as_str(),
                        platform_ord,
                        op.chat_id.as_str(),
                        op.topic_id.as_deref(),
                        reply_to,
                        op.text.as_str(),
                    );
                    ensure!(
                        seen_reply_sends.insert(key),
                        "[{host_name}] CHANNEL DUPLICATE OUTBOUND DELIVERY: op {} ({:?}) duplicated reply_to='{}' to chat '{}' (topic={:?})",
                        op.message_id,
                        op.platform,
                        reply_to,
                        op.chat_id,
                        op.topic_id
                    );
                }

                let target_key = (
                    op.account_id.as_str(),
                    platform_ord,
                    op.chat_id.as_str(),
                    op.topic_id.as_deref(),
                );
                if let Some((prev_reply_to, prev_text, prev_chars)) =
                    last_non_edit_by_target.get(&target_key)
                    && *prev_reply_to == op.reply_to_message_id.as_deref()
                    && *prev_text == op.text.as_str()
                {
                    // Guard against synthetic identical multi-chunk continuations (`reply_to == None`
                    // with full-size chunks); any short/identical consecutive duplicate is a violation.
                    let is_continuation_chunk =
                        op.reply_to_message_id.is_none() && *prev_chars >= 1000;
                    ensure!(
                        is_continuation_chunk,
                        "[{host_name}] CHANNEL CONSECUTIVE DUPLICATE OUTBOUND DELIVERY: op {} ({:?}) repeated identical text to chat '{}' (topic={:?}, reply_to={:?})",
                        op.message_id,
                        op.platform,
                        op.chat_id,
                        op.topic_id,
                        op.reply_to_message_id
                    );
                }
                last_non_edit_by_target.insert(
                    target_key,
                    (
                        op.reply_to_message_id.as_deref(),
                        op.text.as_str(),
                        char_len,
                    ),
                );
            }
        }
    }

    if ops_checked > 0 {
        world.hit("oracle.channel_protocol_invariants_checked");
    }
    Ok(())
}
