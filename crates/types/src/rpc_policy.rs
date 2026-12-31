//! Centralized RPC policy table unifying read-only classification, host-local routing,
//! upgrade-handoff safety, bounded read-cache eligibility, and WebUI gateway allowlisting.

/// Whether an RPC method is permitted over the authenticated WebUI HTTP/WebSocket gateway
/// (`POST /api/rpc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebRpcPolicy {
    Allow,
    Block,
}

/// Consolidated routing, caching, upgrade-handoff, and WebUI gateway policy for an RPC method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcPolicy {
    /// True for read-only RPCs whose remote response can be qualified directly without
    /// triggering snapshot/state invalidation in `MultiHostClient`.
    pub read_only: bool,
    /// True when the RPC targets host-local capabilities and routes to `"local"` when a
    /// built-in local host is available.
    pub local_only: bool,
    /// True when the RPC is permitted while a service upgrade handoff is in progress.
    pub upgrade_safe: bool,
    /// True when responses are stored in and served from the per-host bounded read cache.
    pub cacheable_read: bool,
    /// WebUI gateway (`POST /api/rpc`) allow/block decision.
    pub web_policy: WebRpcPolicy,
}

const ALLOW: WebRpcPolicy = WebRpcPolicy::Allow;
const BLOCK: WebRpcPolicy = WebRpcPolicy::Block;

const fn policy(
    read_only: bool,
    local_only: bool,
    upgrade_safe: bool,
    cacheable_read: bool,
    web_policy: WebRpcPolicy,
) -> RpcPolicy {
    RpcPolicy {
        read_only,
        local_only,
        upgrade_safe,
        cacheable_read,
        web_policy,
    }
}

fn is_local_only_prefix(method: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "utilities.",
        "update.",
        "workflow.default.",
        "acp.runtimes.",
        "github.auth.",
    ];
    PREFIXES.iter().any(|p| method.starts_with(p))
}

fn default_web_policy(method: &str) -> WebRpcPolicy {
    const BLOCKED_PREFIXES: &[&str] = &[
        "web.",
        "device.",
        "terminal.",
        "directory.",
        "workspace.file.",
        "herdr.",
        "updater.",
        "update.",
        "mcp.",
        "shell.",
    ];
    if BLOCKED_PREFIXES.iter().any(|p| method.starts_with(p)) {
        return BLOCK;
    }

    const ALLOWED_PREFIXES: &[&str] = &[
        "bot.",
        "channel.",
        "chat.",
        "action.",
        "acp.",
        "project.",
        "card.",
        "comment.",
        "review.",
        "schedule.",
        "github.",
        "workflow.",
        "git.",
        "notifications.",
        "overview.",
        "timeline.",
        "worktree.",
        "note.",
        "activity.",
        "draft.",
        "snippet.",
        "autopilot.",
    ];
    if ALLOWED_PREFIXES.iter().any(|p| method.starts_with(p)) {
        ALLOW
    } else {
        BLOCK
    }
}

impl RpcPolicy {
    /// Returns the unified [`RpcPolicy`] for `method`.
    pub fn for_method(method: &str) -> Self {
        match method {
            //                                     read   local  upg    cache  web
            "app.ping" => policy(true, false, true, false, ALLOW),
            "app.state" => policy(true, false, true, false, ALLOW),
            "runtime.state" => policy(true, false, true, false, ALLOW),
            "app.snapshot" => policy(true, false, true, false, BLOCK),
            "app.shutdown" => policy(false, false, true, false, BLOCK),
            "app.focus" => policy(false, false, true, false, BLOCK),
            "viewer.presence" => policy(true, false, true, false, BLOCK),
            "presence.update" => policy(false, false, false, false, ALLOW),
            "config.get" => policy(false, false, true, false, ALLOW),
            "profile.presets" => policy(false, false, true, false, ALLOW),
            "agent.catalog" => policy(true, false, true, false, BLOCK),
            "snippet.list" => policy(true, false, true, true, ALLOW),
            "snippet.global.sync" => policy(false, false, false, false, BLOCK),
            "autopilot.status" => policy(true, false, true, true, ALLOW),
            "device.list" => policy(false, false, true, false, BLOCK),
            "directory.list" => policy(true, false, false, false, BLOCK),
            "workspace.file.read" => policy(true, false, false, false, ALLOW),
            "workspace.file.read_chunk" => policy(true, false, false, false, ALLOW),
            "herdr.check" => policy(false, false, true, false, BLOCK),
            "host.probe" => policy(false, false, true, false, BLOCK),
            "host.discover" => policy(false, true, true, false, BLOCK),
            "host.discover_canban" => policy(false, true, true, false, BLOCK),
            "host.env.keys" => policy(true, false, false, false, BLOCK),
            "host.set_primary" => policy(false, false, false, false, BLOCK),
            "env.preview" => policy(true, false, false, false, BLOCK),
            "env.save" => policy(false, false, false, false, BLOCK),
            "diagnostics.status" => policy(true, false, true, false, ALLOW),
            "diagnostics.logs" => policy(true, false, true, false, ALLOW),
            "update.state" => policy(false, true, true, false, BLOCK),
            "utilities.state" => policy(false, true, true, false, ALLOW),
            "usage.state" => policy(false, false, false, false, ALLOW),
            "usage.status" => policy(true, false, true, false, ALLOW),
            "usage.refresh" => policy(true, false, false, false, ALLOW),
            "draft.list" => policy(false, false, true, false, ALLOW),
            "workflow.default.get" => policy(false, true, true, false, ALLOW),
            "project.detect_github" => policy(true, false, true, false, ALLOW),
            "project.archived.list" => policy(true, false, false, false, ALLOW),
            "project.export" => policy(true, false, false, false, ALLOW),
            "git.compare" => policy(true, false, false, true, ALLOW),
            "git.refs" => policy(true, false, false, true, ALLOW),
            "git.log" => policy(true, false, false, true, ALLOW),
            "git.commit_detail" => policy(true, false, false, true, ALLOW),
            "git.file_lines" => policy(true, false, false, true, ALLOW),
            "review.preview" => policy(true, false, false, true, ALLOW),
            "review.github_pr" => policy(false, true, false, false, ALLOW),
            "review.github_pr_file" => policy(false, true, false, false, ALLOW),
            "github.status" => policy(false, true, false, false, ALLOW),
            "github.search" => policy(false, true, false, false, ALLOW),
            "github.item" => policy(false, true, false, false, ALLOW),
            "card.resolve.preview" => policy(true, false, false, false, ALLOW),
            "execution.output" => policy(true, false, false, false, BLOCK),
            "resource.read" => policy(true, false, false, false, BLOCK),
            "timeline.list" => policy(true, false, false, true, ALLOW),
            "activity.record" => policy(true, true, false, false, ALLOW),
            "insights.events" => policy(true, false, false, false, BLOCK),
            "insights.activity" => policy(true, false, false, false, BLOCK),
            "insights.activity_buckets" => policy(true, false, false, false, BLOCK),
            "insights.token_usage" => policy(true, false, false, false, BLOCK),
            "chat.messages.list" => policy(true, false, false, true, ALLOW),
            "chat.user_prompts.list" => policy(true, false, false, true, ALLOW),
            "chat.session_usage" => policy(true, false, false, true, ALLOW),
            "chat.threads.list" => policy(true, false, false, false, ALLOW),
            "acp.runtimes.list" => policy(true, true, false, true, ALLOW),
            "acp.commands.list" => policy(true, false, false, false, ALLOW),
            "bot.commands.list" => policy(true, false, false, false, ALLOW),
            "bot.memory.get" => policy(true, false, false, false, ALLOW),
            "agent.runs.list" => policy(true, false, false, true, ALLOW),
            "agent.run.transcript" => policy(true, false, false, true, ALLOW),
            "agent.run.control" => policy(false, false, false, false, ALLOW),
            "swarm.list" => policy(true, false, false, false, ALLOW),
            "swarm.get" => policy(true, false, false, true, ALLOW),
            "swarm.board.list" => policy(true, false, false, true, ALLOW),
            "web.push.vapid_public_key"
            | "web.push.subscribe"
            | "web.push.unsubscribe"
            | "web.push.status"
            | "web.push.test" => policy(false, false, false, false, ALLOW),
            _ => Self {
                read_only: false,
                local_only: is_local_only_prefix(method),
                upgrade_safe: false,
                cacheable_read: false,
                web_policy: default_web_policy(method),
            },
        }
    }

    /// Returns `true` when this RPC is permitted over the authenticated WebUI gateway.
    pub const fn is_web_allowed(self) -> bool {
        matches!(self.web_policy, WebRpcPolicy::Allow)
    }
}
