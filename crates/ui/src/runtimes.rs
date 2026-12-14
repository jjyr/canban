//! Registry projections reused by Settings and the Card mention composer.
pub use canban_runtimes::{addressed, remove_address};
use canban_types::{Bot, RuntimeConfig};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

/// Materialize a `RuntimeConfig` view for an enabled `Bot` so Card `@mention`
/// autocomplete, recipient resolution, and Assignee pickers treat `@<bot.slug>`
/// and `@<runtime.id>` uniformly.
pub fn bot_as_runtime(bot: &Bot) -> RuntimeConfig {
    let id = if !bot.slug.trim().is_empty() {
        bot.slug.trim().to_owned()
    } else {
        bot.id.clone()
    };
    let engine = if !bot.acp_agent.trim().is_empty() {
        Some(bot.acp_agent.trim().to_owned())
    } else if !bot.profile_id.trim().is_empty() {
        Some(bot.profile_id.trim().to_owned())
    } else {
        None
    };
    RuntimeConfig {
        id,
        name: Some(bot.name.clone()),
        enabled: bot.enabled,
        identity: true,
        preset: engine,
        model: bot.model.clone(),
        effort: bot.reasoning_effort.clone(),
        orchestrator: bot.orchestrator.clone(),
        role_instruction: bot.role_instruction.clone(),
        ..RuntimeConfig::default()
    }
}

/// Merge enabled `Bot`s (`@<bot.slug>`) and enabled `RuntimeConfig`s (`@<runtime.id>`)
/// into a single deduplicated target list (enabled Bots take precedence on id collisions).
pub fn merged_targets(runtimes: &[RuntimeConfig], bots: &[Bot]) -> Vec<RuntimeConfig> {
    let mut out = Vec::with_capacity(bots.len() + runtimes.len());
    for bot in bots.iter().filter(|b| b.enabled) {
        let rt = bot_as_runtime(bot);
        if !rt.id.is_empty()
            && !out
                .iter()
                .any(|existing: &RuntimeConfig| existing.id == rt.id)
        {
            out.push(rt);
        }
    }
    for rt in runtimes.iter().filter(|r| r.enabled) {
        if !rt.id.is_empty() && !out.iter().any(|existing| existing.id == rt.id) {
            out.push(rt.clone());
        }
    }
    out
}

/// Merge `@runtime` / `@bot` mentions from one or more prose sources with explicit selections,
/// excluding any recipients suppressed by chip dismissal.
pub fn active_recipients(
    sources: &[&str],
    explicit: &[String],
    suppressed: &[String],
    runtimes: &[RuntimeConfig],
) -> Vec<String> {
    let mut ids = Vec::new();
    for source in sources {
        for id in addressed(source, runtimes) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    for id in explicit {
        if runtimes.iter().any(|p| p.enabled && p.id == *id) && !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids.retain(|id| !suppressed.contains(id));
    ids
}

/// Resolve recipients while respecting explicit-`@` exclusion for `assignee`:
/// when any Agent is explicitly addressed in `sources` or `explicit`, ONLY those
/// explicit recipients receive the message (do not CC `assignee`). Otherwise, an
/// enabled `assignee` is included unless listed in `suppressed`.
pub fn active_recipients_with_assignee(
    sources: &[&str],
    explicit: &[String],
    assignee: Option<&str>,
    suppressed: &[String],
    runtimes: &[RuntimeConfig],
) -> Vec<String> {
    let base = active_recipients(sources, explicit, &[], runtimes);
    if !base.is_empty() {
        return active_recipients(sources, explicit, suppressed, runtimes);
    }
    if let Some(aid) = assignee
        && runtimes.iter().any(|p| p.enabled && p.id == aid)
        && !suppressed.iter().any(|s| s == aid)
    {
        return vec![aid.to_owned()];
    }
    Vec::new()
}

pub fn registry(runtimes: Signal<Vec<RuntimeConfig>>) -> SectionGroup {
    settings_section("Runtimes", "").child(registry_items(runtimes))
}
/// Content-only projection for composition inside the screen's settings group.
pub fn registry_items(runtimes: Signal<Vec<RuntimeConfig>>) -> impl IntoElement {
    dynamic(move || {
        view().min_w(px(0.)).gap_2().children(
            runtimes
                .get()
                .into_iter()
                .map(|runtime| {
                    let (provider_icon, provider_name) = provider(&runtime);
                    let model_badge = if runtime.is_orchestrator() {
                        Some(runtime.effective_model())
                    } else {
                        runtime.model.clone()
                    };
                    let effort_badge = if runtime.is_orchestrator() {
                        None
                    } else {
                        runtime.effort.clone()
                    };
                    view()
                        .min_w(px(0.))
                        .py_2()
                        .px_2p5()
                        .rounded(px(RADIUS))
                        .bg(INSET)
                        .gap_1()
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .min_w(px(0.))
                                .child(icon(provider_icon).w(px(14.)).h(px(14.)).flex_shrink_0())
                                .child(
                                    label(format!("@{}", runtime.id))
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate(),
                                )
                                .child(badge(provider_name))
                                .child(if let Some(m) = model_badge {
                                    badge(m).into_element()
                                } else {
                                    view().into_element()
                                })
                                .child(if let Some(e) = effort_badge {
                                    badge(format!("effort: {e}")).into_element()
                                } else {
                                    view().into_element()
                                }),
                        )
                        .into_element()
                })
                .collect::<Vec<_>>(),
        )
    })
}

/// Canonical icon for any Herdr built-in agent / binary / template key.
pub fn agent_icon(key: &str) -> Icon {
    let normalized = key.trim().to_ascii_lowercase();
    let clean = normalized.strip_prefix("herdr:").unwrap_or(&normalized);
    match clean {
        "codex" => Icon::Codex,
        "claude" => Icon::Claude,
        "agy" | "antigravity" => Icon::Agy,
        "gemini" => Icon::Gemini,
        "opencode" => Icon::OpenCode,
        "cursor" | "cursor-agent" => Icon::Cursor,
        "pi" => Icon::Pi,
        "omp" => Icon::Omp,
        "copilot" => Icon::Copilot,
        "droid" => Icon::Droid,
        "amp" => Icon::Amp,
        "kimi" => Icon::Kimi,
        "kiro" | "kiro-cli" => Icon::Kiro,
        "qwen" => Icon::Qwen,
        "devin" => Icon::Devin,
        "cline" => Icon::Cline,
        "grok" => Icon::Grok,
        "hermes" => Icon::Hermes,
        "kilo" => Icon::Kilo,
        "qodercli" | "qoder" => Icon::Qoder,
        "letta" => Icon::Letta,
        "mastracode" | "mastra" => Icon::Mastra,
        "maki" => Icon::Maki,
        "muse" => Icon::Muse,
        _ => Icon::Agent,
    }
}

/// Same provider identity on Cards, Terminal inventory and tabs.
pub fn provider(runtime: &RuntimeConfig) -> (Icon, String) {
    let command = runtime.command_name();
    let provider_key = match command.as_str() {
        "codex" | "claude" => command.as_str(),
        _ => runtime.preset.as_deref().unwrap_or_else(|| {
            if !runtime.is_identity() && canban_runtimes::display_name(&runtime.id).is_some() {
                runtime.id.as_str()
            } else {
                &command
            }
        }),
    };
    if let Some(tpl) = provider_key.strip_prefix("herdr:") {
        let name = canban_runtimes::display_name(tpl)
            .map(str::to_owned)
            .unwrap_or_else(|| tpl.to_owned());
        return (agent_icon(tpl), name);
    }
    match provider_key {
        "codex" => (Icon::Codex, "Codex".into()),
        "claude" => (Icon::Claude, "Claude".into()),
        other => (
            agent_icon(other),
            canban_runtimes::display_name(other)
                .map(str::to_owned)
                .or_else(|| runtime.name.clone())
                .unwrap_or_else(|| other.to_owned()),
        ),
    }
}

/// Effective provider display for a runtime in an optional Project context (respecting `agent_overrides`).
pub fn effective_provider(
    runtime: &RuntimeConfig,
    project: Option<&canban_types::Project>,
) -> (Icon, String, bool) {
    if runtime.is_identity()
        && let Some(proj) = project
        && let Some(ov) = proj
            .agent_overrides
            .get(&runtime.id)
            .map(canban_types::ProjectAgentOverride::normalized)
            .filter(|ov| !ov.is_empty())
    {
        if let Some(override_id) = ov.agent.as_deref() {
            let clean_id = override_id.strip_prefix("herdr:").unwrap_or(override_id);
            let label = canban_runtimes::display_name(clean_id)
                .map(str::to_owned)
                .unwrap_or_else(|| clean_id.to_owned());
            return (agent_icon(override_id), label, true);
        }
        let (mark, label) = provider(runtime);
        return (mark, label, true);
    }
    let (mark, label) = provider(runtime);
    (mark, label, false)
}

/// Effective provider display name for a runtime in an optional Project context (respecting `agent_overrides`).
pub fn effective_provider_name(
    runtime: &RuntimeConfig,
    project: Option<&canban_types::Project>,
) -> (String, bool) {
    let (_, label, overridden) = effective_provider(runtime, project);
    (label, overridden)
}

#[cfg(test)]
mod mention_tests {
    use super::*;
    #[test]
    fn prose_mentions_are_addressed_while_code_and_quotes_are_ignored() {
        let runtimes = canban_types::Config::default().runtimes;
        assert_eq!(
            addressed("@codex @claude explain this", &runtimes),
            vec!["codex", "claude"]
        );
        assert_eq!(
            addressed("Please ask @claude, and let (@codex) review.", &runtimes),
            vec!["claude", "codex"]
        );
        assert!(addressed("> @claude quoted", &runtimes).is_empty());
        assert!(addressed("Use `@claude` inline or email user@codex", &runtimes).is_empty());
        assert!(addressed("```md\n@claude in fence\n```", &runtimes).is_empty());
        assert!(addressed("\\@claude escaped", &runtimes).is_empty());
        assert_eq!(
            remove_address(
                "  @codex  @codex\n@claude  explain\n  details",
                "claude",
                &runtimes
            ),
            "@codex explain\n  details"
        );
        assert_eq!(
            remove_address("@codex\n  question", "codex", &runtimes),
            "question"
        );
        assert_eq!(
            remove_address("@codex @claude explain this", "claude", &runtimes),
            "@codex explain this"
        );
        assert_eq!(
            remove_address("Please ask @claude to check", "claude", &runtimes),
            "Please ask @claude to check"
        );
    }
}

/// Offer a recipient only at a standalone @word outside quotations/code/email.
/// Editor offsets use UTF-16, not UTF-8 bytes.
pub fn mention_context(body: &str, offset: u32) -> bool {
    let prefix = body
        .chars()
        .scan(0u32, |n, c| {
            *n += c.len_utf16() as u32;
            Some((*n, c))
        })
        .take_while(|(n, _)| *n <= offset)
        .map(|(_, c)| c)
        .collect::<String>();
    let Some(at) = prefix.rfind('@') else {
        return false;
    };
    if prefix[at + 1..]
        .chars()
        .any(|c| !c.is_alphanumeric() && c != '-' && c != '_')
    {
        return false;
    }
    let before = &prefix[..at];
    if before
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
    {
        return false;
    }
    let line = before.rsplit('\n').next().unwrap_or_default();
    if line.trim_start().starts_with('>') {
        return false;
    }
    let mut fence = None;
    for line in before.lines() {
        let line = line.trim_start();
        let mark = if line.starts_with("```") {
            Some('`')
        } else if line.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        if let Some(mark) = mark {
            if fence == Some(mark) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(mark);
            }
        }
    }
    fence.is_none() && line.matches('`').count() % 2 == 0
}
#[cfg(test)]
mod completion_tests {
    use super::*;
    #[test]
    fn completion_respects_markdown_context_and_utf16_positions() {
        for body in ["@", "Please ask @dev", "😀 help @cod", "done\n@claude"] {
            assert!(
                mention_context(body, body.encode_utf16().count() as u32),
                "{body}"
            );
        }
        for body in [
            "hello@example",
            "`@cod",
            "Use `hello @cod",
            "> @cod",
            "```rust\n@cod",
            "~~~\n@dev",
            "\\@cod",
            "@cod hello",
            "prefix@cod",
        ] {
            assert!(
                !mention_context(body, body.encode_utf16().count() as u32),
                "{body}"
            );
        }
        let body = "😀 @cod trailing";
        assert!(mention_context(
            body,
            "😀 @cod".encode_utf16().count() as u32
        ));
    }
}
