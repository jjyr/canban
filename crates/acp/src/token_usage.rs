//! Normalization of backend-specific token and context usage payloads into canonical
//! [`TokenUsage`] and [`ContextUsage`] models.
//!
//! Empirically verified accounting semantics across supported backends:
//! - **Agy (`agy acp --stdio`)**: `inputTokens` is **uncached input only** (exclusive of
//!   `cachedReadTokens` / `cachedWriteTokens`); `totalTokens == inputTokens + cachedReadTokens
//!   + cachedWriteTokens + outputTokens`; `thoughtTokens` is a subset of `outputTokens`.
//! - **Codex (`codex app-server`)**: `inputTokens` **includes** `cachedInputTokens` (and
//!   `cacheWriteInputTokens`); `totalTokens == inputTokens + outputTokens`;
//!   `reasoningOutputTokens` is a subset of `outputTokens`.
//! - **Generic / other adapters**: checks explicit canonical flags, mathematical consistency
//!   with `totalTokens`, and key conventions so `cached_read_tokens` never exceeds
//!   `total_input_tokens()`.

use canban_chat::{ContextUsage, TokenUsage};
use serde_json::{Map, Value, json};

use crate::launch::AcpBackendKind;

fn read_u64(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        obj.get(*key).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
        })
    })
}

/// Serializes a canonical [`TokenUsage`] into the wire `usage` JSON object embedded in
/// `AcpSessionPromptResult` or normalized `usage_update` frames.
pub fn encode_canonical_token_usage(usage: &TokenUsage) -> Value {
    json!({
        "canonical": true,
        "uncachedInputTokens": usage.uncached_input_tokens,
        "cachedReadTokens": usage.cached_read_tokens,
        "cachedWriteTokens": usage.cached_write_tokens,
        "outputTokens": usage.output_tokens,
        "thoughtTokens": usage.thought_tokens,
        "totalTokens": usage.total_tokens(),
    })
}

/// Parses a raw backend token-usage JSON object into canonical [`TokenUsage`].
pub fn parse_wire_token_usage(raw: &Value, backend: AcpBackendKind) -> Option<TokenUsage> {
    let obj = raw.as_object()?;

    if obj.get("canonical").and_then(Value::as_bool) == Some(true)
        || obj.contains_key("uncachedInputTokens")
        || obj.contains_key("uncached_input_tokens")
    {
        let usage = TokenUsage {
            uncached_input_tokens: read_u64(obj, &["uncachedInputTokens", "uncached_input_tokens"])
                .unwrap_or(0),
            cached_read_tokens: read_u64(
                obj,
                &[
                    "cachedReadTokens",
                    "cached_read_tokens",
                    "cacheReadInputTokens",
                    "cache_read_input_tokens",
                ],
            )
            .unwrap_or(0),
            cached_write_tokens: read_u64(
                obj,
                &[
                    "cachedWriteTokens",
                    "cached_write_tokens",
                    "cacheWriteInputTokens",
                    "cache_write_input_tokens",
                    "cacheCreationInputTokens",
                    "cache_creation_input_tokens",
                ],
            )
            .unwrap_or(0),
            output_tokens: read_u64(obj, &["outputTokens", "output_tokens"]).unwrap_or(0),
            thought_tokens: read_u64(
                obj,
                &[
                    "thoughtTokens",
                    "thought_tokens",
                    "reasoningOutputTokens",
                    "reasoning_output_tokens",
                ],
            )
            .unwrap_or(0),
        };
        return (!usage.is_empty()).then_some(usage);
    }

    let input = read_u64(
        obj,
        &[
            "inputTokens",
            "input_tokens",
            "promptTokens",
            "prompt_tokens",
        ],
    );
    let cached_read = read_u64(
        obj,
        &[
            "cachedReadTokens",
            "cached_read_tokens",
            "cachedInputTokens",
            "cached_input_tokens",
            "cacheReadInputTokens",
            "cache_read_input_tokens",
            "cacheReadTokens",
            "cache_read_tokens",
        ],
    );
    let cached_write = read_u64(
        obj,
        &[
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheWriteInputTokens",
            "cache_write_input_tokens",
            "cacheCreationInputTokens",
            "cache_creation_input_tokens",
            "cacheWriteTokens",
            "cache_write_tokens",
        ],
    );
    let output = read_u64(
        obj,
        &[
            "outputTokens",
            "output_tokens",
            "completionTokens",
            "completion_tokens",
        ],
    );
    let thought = read_u64(
        obj,
        &[
            "thoughtTokens",
            "thought_tokens",
            "reasoningOutputTokens",
            "reasoning_output_tokens",
            "reasoningTokens",
            "reasoning_tokens",
        ],
    );
    let total = read_u64(obj, &["totalTokens", "total_tokens"]);

    if input.is_none()
        && cached_read.is_none()
        && cached_write.is_none()
        && output.is_none()
        && thought.is_none()
    {
        return None;
    }

    let raw_in = input.unwrap_or(0);
    let cr = cached_read.unwrap_or(0);
    let cw = cached_write.unwrap_or(0);
    let out = output.unwrap_or(0);
    let th = thought.unwrap_or(0);

    let input_is_inclusive = classify_input_inclusivity(obj, backend, raw_in, cr, cw, out, total);
    let uncached_input = if input_is_inclusive {
        raw_in.saturating_sub(cr).saturating_sub(cw)
    } else {
        raw_in
    };

    let usage = TokenUsage {
        uncached_input_tokens: uncached_input,
        cached_read_tokens: cr,
        cached_write_tokens: cw,
        output_tokens: out,
        thought_tokens: th,
    };
    (!usage.is_empty()).then_some(usage)
}

fn classify_input_inclusivity(
    obj: &Map<String, Value>,
    backend: AcpBackendKind,
    raw_in: u64,
    cached_read: u64,
    cached_write: u64,
    output: u64,
    total: Option<u64>,
) -> bool {
    let cached_sum = cached_read.saturating_add(cached_write);
    if cached_sum == 0 {
        return false;
    }
    // If cached tokens exceed raw `inputTokens`, `inputTokens` cannot possibly include them.
    if cached_sum > raw_in {
        return false;
    }

    // When `totalTokens` is supplied, check arithmetic consistency directly first.
    if let Some(tot) = total.filter(|&t| t > 0) {
        let inclusive_tot = raw_in.saturating_add(output);
        let exclusive_tot = raw_in.saturating_add(cached_sum).saturating_add(output);
        let inc_err = tot.abs_diff(inclusive_tot);
        let exc_err = tot.abs_diff(exclusive_tot);
        if inc_err != exc_err {
            return inc_err < exc_err;
        }
    }

    // Explicit provider key hints when `totalTokens` is absent or ambiguous.
    if obj.contains_key("cachedInputTokens") || obj.contains_key("cached_input_tokens") {
        return true;
    }
    if obj.contains_key("cache_read_input_tokens")
        || obj.contains_key("cache_creation_input_tokens")
        || obj.contains_key("cacheReadInputTokens")
        || obj.contains_key("cacheCreationInputTokens")
    {
        return false;
    }

    match backend {
        AcpBackendKind::Codex => true,
        AcpBackendKind::Agy => false,
        AcpBackendKind::Pi => false,
    }
}

/// Parses context-window occupancy (`used` / `size`) from a `usage_update` session update.
pub fn parse_wire_context_usage(update: &Value) -> Option<ContextUsage> {
    let obj = update.as_object()?;
    let used = read_u64(obj, &["used", "usedTokens", "used_tokens", "contextUsed"]);
    let window = read_u64(
        obj,
        &[
            "size",
            "window",
            "windowTokens",
            "window_tokens",
            "modelContextWindow",
            "contextWindow",
            "contextSize",
        ],
    )
    .filter(|&w| w > 0);
    if used.is_none() && window.is_none() {
        return None;
    }
    let ctx = ContextUsage {
        used_tokens: used.unwrap_or(0),
        window_tokens: window,
    };
    (!ctx.is_empty()).then_some(ctx)
}

/// Extracts optional per-turn [`TokenUsage`] embedded inside a `usage_update` notification
/// (`_meta.canban.turnUsage`, `_meta.antigravity.turnUsage`, or `update.usage`).
pub fn parse_usage_update_turn_usage(
    update: &Value,
    meta: Option<&Value>,
    backend: AcpBackendKind,
) -> Option<TokenUsage> {
    let candidate = update
        .get("_meta")
        .and_then(|m| {
            m.get("canban")
                .and_then(|c| c.get("turnUsage"))
                .or_else(|| m.get("antigravity").and_then(|a| a.get("turnUsage")))
        })
        .or_else(|| {
            meta.and_then(|m| {
                m.get("canban")
                    .and_then(|c| c.get("turnUsage"))
                    .or_else(|| m.get("antigravity").and_then(|a| a.get("turnUsage")))
            })
        })
        .or_else(|| update.get("usage"))?;
    parse_wire_token_usage(candidate, backend)
}

/// Returns `true` when `key` is an additive token-count field that should be summed when
/// merging multiple prompt responses within a single steered turn.
pub fn is_additive_usage_key(key: &str) -> bool {
    matches!(
        key,
        "uncachedInputTokens"
            | "uncached_input_tokens"
            | "inputTokens"
            | "input_tokens"
            | "promptTokens"
            | "prompt_tokens"
            | "cachedReadTokens"
            | "cached_read_tokens"
            | "cachedInputTokens"
            | "cached_input_tokens"
            | "cacheReadInputTokens"
            | "cache_read_input_tokens"
            | "cacheReadTokens"
            | "cache_read_tokens"
            | "cachedWriteTokens"
            | "cached_write_tokens"
            | "cacheWriteInputTokens"
            | "cache_write_input_tokens"
            | "cacheCreationInputTokens"
            | "cache_creation_input_tokens"
            | "cacheWriteTokens"
            | "cache_write_tokens"
            | "outputTokens"
            | "output_tokens"
            | "completionTokens"
            | "completion_tokens"
            | "thoughtTokens"
            | "thought_tokens"
            | "reasoningOutputTokens"
            | "reasoning_output_tokens"
            | "reasoningTokens"
            | "reasoning_tokens"
            | "totalTokens"
            | "total_tokens"
    )
}
