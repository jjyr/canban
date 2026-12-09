use crate::{Bot, SourceTrust, is_valid_bot_slug};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Decision produced when evaluating a cross-bot routing request (`route_to_bot`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingDecision {
    pub target_bot_id: String,
    pub target_slug: String,
    /// Effective trust level propagated to the downstream bot turn / workflow run.
    pub propagated_trust: SourceTrust,
    /// Whether routing requires explicit human approval before dispatching.
    pub require_approval: bool,
}

/// Deterministic bot mention extraction and cross-bot routing rules.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingRules {
    /// When true (default), routing from `SourceTrust::UntrustedExternal` always requires
    /// human approval to prevent prompt-injection laundering into privileged bots like `* Chief`.
    #[serde(default = "default_true")]
    pub require_approval_for_untrusted_routing: bool,
}

impl Default for RoutingRules {
    fn default() -> Self {
        Self::strict()
    }
}

fn default_true() -> bool {
    true
}

impl RoutingRules {
    pub fn strict() -> Self {
        Self {
            require_approval_for_untrusted_routing: true,
        }
    }

    /// Extract deduplicated `@slug` mentions from message text in order of first appearance.
    pub fn extract_mentions(text: &str) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'@' {
                let prev_ok = i == 0
                    || !(bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'-');
                if prev_ok {
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-')
                    {
                        end += 1;
                    }
                    if end > start {
                        let slug = text[start..end].to_ascii_lowercase();
                        if is_valid_bot_slug(&slug) && seen.insert(slug.clone()) {
                            out.push(slug);
                        }
                        i = end;
                        continue;
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// Evaluate routing from `source_trust` to a target bot identified by `target_slug_or_id`.
    pub fn evaluate_route(
        &self,
        bots: &[Bot],
        target_slug_or_id: &str,
        caller_trust: SourceTrust,
    ) -> Option<RoutingDecision> {
        let raw_needle = target_slug_or_id
            .trim()
            .trim_start_matches('@')
            .to_ascii_lowercase();
        let needle = if raw_needle == "chief" {
            crate::MAIN_BOT_SLUG
        } else {
            raw_needle.as_str()
        };
        let raw_id = target_slug_or_id.trim();
        let canonical_id = if raw_id.eq_ignore_ascii_case("chief") {
            crate::MAIN_BOT_ID
        } else {
            raw_id
        };
        let bot = bots
            .iter()
            .find(|b| b.enabled && (b.slug == needle || b.id == canonical_id))?;
        let propagated_trust = SourceTrust::combine(caller_trust, SourceTrust::TrustedOwner);
        let require_approval = self.require_approval_for_untrusted_routing
            && propagated_trust == SourceTrust::UntrustedExternal;
        Some(RoutingDecision {
            target_bot_id: bot.id.clone(),
            target_slug: bot.slug.clone(),
            propagated_trust,
            require_approval,
        })
    }
}
