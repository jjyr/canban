//! Pure deterministic inbound routing and access-control policy engine.
//!
//! Enforces:
//! - Most-specific-wins binding precedence: `Topic > Group > Direct > Account > DefaultBot`.
//! - Anti-bot-loop guard (`max_bot_hops`) evaluated before any dispatch or pairing action.
//! - Non-Owner DMs ALWAYS route to isolated per-peer threads (`thread:channel:{account}:{bot}:{chat}`).
//! - Non-Owner senders ALWAYS receive `SourceTrust::UntrustedExternal`.

use crate::{InboundEvent, channel_thread_id};
use canban_bots::{
    ChannelAccountSummary, ChannelBinding, ChannelBindingKind, ChannelPolicyConfig, DmPolicy,
    DmScope, GroupPolicy, GroupSenderPolicy, GroupTrigger, SourceTrust,
};
use canban_chat::bot_thread_id;

/// Deterministic decision produced by [`evaluate_inbound`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteOutcome {
    /// Persist the inbound message and dispatch a Bot turn on `thread_id`.
    Dispatch {
        bot_id: String,
        thread_id: String,
        source_trust: SourceTrust,
        is_group: bool,
        policy: ChannelPolicyConfig,
    },
    /// Persist the unmentioned group message into the bounded ambient buffer without triggering an LLM turn.
    BufferAmbient {
        bot_id: String,
        chat_id: String,
        topic_id: Option<String>,
        sender_label: String,
        text: String,
        limit: usize,
    },
    /// Reject dispatch and initiate/reuse a 6-char DM pairing challenge for this peer.
    RequirePairing {
        account_id: String,
        peer_user_id: String,
        peer_chat_id: String,
    },
    /// Drop the inbound event without persisting or replying.
    Drop { reason: String },
}

fn binding_matches_event(binding: &ChannelBinding, event: &InboundEvent) -> bool {
    match binding.kind {
        ChannelBindingKind::Topic => {
            event.topic_id.is_some()
                && binding.chat_id.as_deref() == Some(event.chat_id.as_str())
                && binding.topic_id == event.topic_id
        }
        ChannelBindingKind::Group => {
            event.is_group && binding.chat_id.as_deref() == Some(event.chat_id.as_str())
        }
        ChannelBindingKind::Direct => {
            !event.is_group && binding.chat_id.as_deref() == Some(event.chat_id.as_str())
        }
        ChannelBindingKind::Account => true,
    }
}

/// Resolve the target `(bot_id, effective_policy)` using most-specific-wins precedence:
/// `Topic > Group > Direct > Account > DefaultBot`.
pub fn resolve_binding(
    account: &ChannelAccountSummary,
    bindings: &[ChannelBinding],
    event: &InboundEvent,
) -> (String, ChannelPolicyConfig) {
    let best = bindings
        .iter()
        .filter(|b| b.enabled && b.account_id == account.id && binding_matches_event(b, event))
        .max_by(|a, b| {
            a.kind
                .specificity()
                .cmp(&b.kind.specificity())
                .then_with(|| b.id.cmp(&a.id))
        });

    if let Some(binding) = best {
        let policy = binding
            .policy_override
            .clone()
            .unwrap_or_else(|| account.policy.clone());
        (binding.bot_id.clone(), policy)
    } else {
        (account.default_bot_id.clone(), account.policy.clone())
    }
}

/// Evaluate access control, thread scoping, trust classification, ambient buffering,
/// and anti-bot-loop protection for an inbound channel event.
pub fn evaluate_inbound(
    account: &ChannelAccountSummary,
    bindings: &[ChannelBinding],
    event: &InboundEvent,
) -> RouteOutcome {
    if event.account_id != account.id {
        return RouteOutcome::Drop {
            reason: "account_mismatch".to_owned(),
        };
    }
    if !account.enabled {
        return RouteOutcome::Drop {
            reason: "account_disabled".to_owned(),
        };
    }

    let (bot_id, policy) = resolve_binding(account, bindings, event);

    // Anti-bot-loop guard runs FIRST before any pairing, ambient buffering, or dispatch.
    if event.sender_is_bot
        && (policy.max_bot_hops == 0 || event.bot_hop_count >= policy.max_bot_hops)
    {
        return RouteOutcome::Drop {
            reason: "bot_loop_guard".to_owned(),
        };
    }

    let is_owner = policy
        .owner_user_ids
        .iter()
        .any(|id| id == &event.sender_user_id);
    let is_allowlisted_user = is_owner
        || policy
            .allowlisted_user_ids
            .iter()
            .any(|id| id == &event.sender_user_id);

    // Hard security invariant: non-Owner senders ALWAYS receive UntrustedExternal.
    let source_trust = if is_owner {
        SourceTrust::TrustedOwner
    } else {
        SourceTrust::UntrustedExternal
    };

    if !event.is_group {
        if is_owner {
            let thread_id = match policy.dm_scope {
                DmScope::UnifiedMain => bot_thread_id(&bot_id),
                DmScope::PerPeer => channel_thread_id(&account.id, &bot_id, &event.chat_id, None),
            };
            return RouteOutcome::Dispatch {
                bot_id,
                thread_id,
                source_trust,
                is_group: false,
                policy,
            };
        }

        // Hard isolation invariant: non-Owner DM ALWAYS uses an isolated per-peer thread.
        let isolated_thread_id = channel_thread_id(&account.id, &bot_id, &event.chat_id, None);
        return match policy.dm_policy {
            DmPolicy::Disabled => RouteOutcome::Drop {
                reason: "dm_disabled".to_owned(),
            },
            DmPolicy::Allowlist => {
                if is_allowlisted_user {
                    RouteOutcome::Dispatch {
                        bot_id,
                        thread_id: isolated_thread_id,
                        source_trust,
                        is_group: false,
                        policy,
                    }
                } else {
                    RouteOutcome::Drop {
                        reason: "dm_not_allowlisted".to_owned(),
                    }
                }
            }
            DmPolicy::Pairing => {
                if is_allowlisted_user {
                    RouteOutcome::Dispatch {
                        bot_id,
                        thread_id: isolated_thread_id,
                        source_trust,
                        is_group: false,
                        policy,
                    }
                } else {
                    RouteOutcome::RequirePairing {
                        account_id: account.id.clone(),
                        peer_user_id: event.sender_user_id.clone(),
                        peer_chat_id: event.chat_id.clone(),
                    }
                }
            }
            DmPolicy::Open => RouteOutcome::Dispatch {
                bot_id,
                thread_id: isolated_thread_id,
                source_trust,
                is_group: false,
                policy,
            },
        };
    }

    // Group / supergroup / forum topic handling.
    if policy.group_policy == GroupPolicy::Allowlist
        && !policy
            .allowlisted_group_ids
            .iter()
            .any(|id| id == &event.chat_id)
    {
        return RouteOutcome::Drop {
            reason: "group_not_allowlisted".to_owned(),
        };
    }

    match policy.group_sender_policy {
        GroupSenderPolicy::OwnerOnly if !is_owner => {
            return RouteOutcome::Drop {
                reason: "group_sender_owner_only".to_owned(),
            };
        }
        GroupSenderPolicy::Allowlist if !is_allowlisted_user => {
            return RouteOutcome::Drop {
                reason: "group_sender_not_allowlisted".to_owned(),
            };
        }
        GroupSenderPolicy::OwnerOnly
        | GroupSenderPolicy::Allowlist
        | GroupSenderPolicy::EveryoneUntrusted => {}
    }

    let triggered = match policy.group_trigger {
        GroupTrigger::Always => true,
        GroupTrigger::MentionOnly => event.mentions_bot || event.reply_to_bot,
    };

    if !triggered {
        if policy.ambient_buffer_limit > 0 && !event.text.trim().is_empty() {
            return RouteOutcome::BufferAmbient {
                bot_id,
                chat_id: event.chat_id.clone(),
                topic_id: event.topic_id.clone(),
                sender_label: event.sender_display_name.clone(),
                text: event.text.clone(),
                limit: policy.ambient_buffer_limit,
            };
        }
        return RouteOutcome::Drop {
            reason: "group_unmentioned".to_owned(),
        };
    }

    let thread_id = channel_thread_id(
        &account.id,
        &bot_id,
        &event.chat_id,
        event.topic_id.as_deref(),
    );
    RouteOutcome::Dispatch {
        bot_id,
        thread_id,
        source_trust,
        is_group: true,
        policy,
    }
}
