use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf};

const SKILL_HELP: &str = "Agent skill:
  Read the bundled instructions: canban skill (or canban --skill).
  To add the skill to your agent, create canban/SKILL.md in that agent's skills
  directory and write the output of canban skill into that file.";

#[derive(Parser)]
#[command(
    name = "canban",
    version,
    about = "Organize with Kanban. Work with native agent CLIs.",
    after_help = SKILL_HELP
)]
struct Args {
    #[arg(long, env = "CANBAN_HOME")]
    home: Option<PathBuf>,
    #[arg(long, env = "CANBAN_ENDPOINT")]
    endpoint: Option<PathBuf>,
    /// Print the bundled Canban CLI SKILL.md to stdout and exit.
    #[arg(long)]
    skill: bool,
    #[command(flatten)]
    output: Output,
    #[command(subcommand)]
    command: Option<Cmd>,
}
/// Formatting is local; content selection is an AppServer responsibility.
#[derive(clap::Args, Default)]
struct Output {
    /// Pretty-print the selected JSON for human reading. Does not fetch more data.
    #[arg(long, global = true)]
    human: bool,
    /// Select response fields (comma-separated). See the RPC response contract.
    #[arg(long, global = true, value_delimiter = ',', conflicts_with = "full")]
    fields: Option<Vec<String>>,
    /// Request the complete business view, still with normalized comment bodies.
    #[arg(long, global = true, conflicts_with = "fields")]
    full: bool,
}
impl Output {
    fn params(&self, method: &str, p: &mut Value) -> Result<()> {
        if self.full || self.fields.is_some() {
            anyhow::ensure!(
                p.get("view").is_none() && p.get("fields").is_none(),
                "Specify output selection in flags or RPC parameters, not both"
            );
        }
        if self.full {
            p["view"] = json!("full");
        }
        if let Some(fields) = &self.fields {
            p["fields"] = json!(fields);
        }
        canban_app_server::representation::validate(method, p)
    }
    fn encode(&self, value: &Value) -> Result<String> {
        Ok(if self.human {
            serde_json::to_string_pretty(value)?
        } else {
            serde_json::to_string(value)?
        })
    }
}
#[derive(Subcommand)]
enum Cmd {
    /// Show immutable release identity without opening application data.
    BuildInfo,
    /// Print the bundled Canban CLI SKILL.md without opening application data.
    #[command(after_help = SKILL_HELP)]
    Skill,
    /// Submit/export YAML; SQLite remains the only configuration source.
    Workflow {
        #[command(subcommand)]
        command: WorkflowCmd,
    },
    /// Apply a supported schema up/down batch without starting product services.
    Database {
        #[arg(long)]
        target: u32,
    },
    /// Run the shared AppServer without a UI (also useful for remote daemons and acceptance).
    Serve {
        /// Bind to the host's Tailscale IPv4 address for direct remote client access.
        #[arg(long)]
        tailscale: bool,
        /// TCP port when `--tailscale` is enabled (default: 7680).
        #[arg(long, default_value_t = canban_types::DEFAULT_DAEMON_PORT)]
        port: u16,
        /// Explicit TCP bind address (`ip:port`). Traffic is end-to-end encrypted with Noise_XX.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Generate a single-use Noise_XX pairing URI (`canban://addr:port?pk=...#pair_...`) or authorize a client public key.
    Pair {
        #[arg(long)]
        tailscale: bool,
        #[arg(long, default_value_t = canban_types::DEFAULT_DAEMON_PORT)]
        port: u16,
        #[arg(long)]
        listen: Option<String>,
        /// Directly authorize this base64url client Noise X25519 public key instead of issuing a one-time pairing code.
        #[arg(long)]
        client_pubkey: Option<String>,
        /// Friendly device name recorded alongside `--client-pubkey`.
        #[arg(long)]
        device_name: Option<String>,
        /// Time-to-live in seconds for a single-use pairing code (default: 300).
        #[arg(long, default_value_t = 300)]
        ttl_secs: u64,
        #[arg(long)]
        json: bool,
    },
    /// Run the built-in MCP JSON-RPC 2.0 stdio bridge forwarding to `mcp.sock`.
    Mcp,
    /// Manage host topology and Primary Host designation for Bot.
    Host {
        #[command(subcommand)]
        command: HostCmd,
    },
    /// Manage paired remote devices and single-use pairing invites on this daemon.
    Device {
        #[command(subcommand)]
        command: DeviceCmd,
    },
    /// Manage external Bot channel DM pairing requests (Telegram, etc.).
    Pairing {
        #[command(subcommand)]
        command: PairingCmd,
    },
    /// Install or inspect the user background daemon (`systemd --user` on Linux, `launchd` on macOS).
    Service {
        #[command(subcommand)]
        command: ServiceCmd,
    },
    /// Call a public operation with JSON parameters. See docs/agent-response-contract.md.
    Call {
        method: String,
        #[arg(default_value = "{}")]
        params: String,
    },
    Snapshot,
    Status,
    /// Inspect, update, or resolve the current task (Kanban card) from an Agent session.
    #[command(visible_alias = "task")]
    Card {
        #[command(subcommand)]
        command: CardCmd,
    },
    /// Legacy Note compatibility for already captured executions.
    #[command(hide = true)]
    Note {
        #[command(subcommand)]
        command: NoteCmd,
    },
    /// Bind the actual provider conversation supplied by your runtime integration.
    BindSession {
        #[arg(long, env = "CANBAN_SESSION_ID")]
        session_id: String,
        #[arg(long, env = "CANBAN_CARD")]
        card: Option<u64>,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
    },
    /// Compatibility shim for an older in-flight callback; lifecycle is observed directly by AppServer.
    #[command(hide = true)]
    AgentNotify {
        provider: String,
        payload: Option<String>,
    },
    /// Report your own outcome for the task (Kanban card) or Scheduled Run injected by Canban.
    Report {
        /// Outcome state: completed | backlog | blocked | failed | working
        #[arg(long)]
        state: String,
        #[arg(long, default_value = "")]
        message: String,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, env = "CANBAN_CARD")]
        card: Option<u64>,
        #[arg(long, env = "CANBAN_SCHEDULE_RUN_ID")]
        schedule_run_id: Option<String>,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Inspect, create, trigger, toggle, or delete Global and Project scheduled tasks.
    Schedule {
        #[command(subcommand)]
        command: ScheduleCmd,
    },
    /// Inspect or garbage-collect merged worktrees across projects.
    Worktree {
        #[command(subcommand)]
        command: WorktreeCmd,
    },
    /// Batch merge queue reporting for a project `_merge_queue` Agent session.
    Batch {
        #[command(subcommand)]
        command: BatchCmd,
    },
    /// Export or import a portable Project bundle (`*.canban.tar.zst`) for cross-host migration or backup.
    Project {
        #[command(subcommand)]
        command: ProjectCmd,
    },
    /// Stage or clear local unpublished PR/diff review drafts for the current task (Kanban card).
    Review {
        #[command(subcommand)]
        command: ReviewCmd,
    },
    /// Start the Canban WebUI HTTP/WebSocket gateway or generate a one-time pairing code.
    Web {
        #[command(subcommand)]
        command: WebCmd,
    },
}

#[derive(Subcommand)]
enum WebCmd {
    /// Start the Canban WebUI gateway (HTTP + WebSocket + PWA assets).
    Start {
        /// TCP port to listen on (default: 7421).
        #[arg(long, default_value_t = canban_web::DEFAULT_PORT)]
        port: u16,
        /// Bind address (default: 127.0.0.1).
        #[arg(long, default_value = canban_web::DEFAULT_BIND)]
        bind: String,
        /// Expose the local gateway over Tailscale HTTPS via `tailscale serve --bg`.
        #[arg(long)]
        tailscale_serve: bool,
        /// Expose the local gateway via a Cloudflare Named Tunnel (`cloudflared`).
        #[arg(long)]
        cloudflare_tunnel: bool,
        /// Public HTTPS hostname for the Cloudflare Named Tunnel (e.g. https://canban.example.com).
        #[arg(long)]
        cloudflare_url: Option<String>,
        /// Environment variable containing the Cloudflare Named Tunnel token.
        #[arg(long, default_value = "CANBAN_CF_TUNNEL_TOKEN")]
        cloudflare_token_env: String,
        /// Optional directory containing override PWA assets (index.html, nsh.js, canban_web.wasm).
        #[arg(long)]
        assets_dir: Option<PathBuf>,
    },
    /// Generate a one-time WebUI pairing code and QR code for a running AppServer.
    Pair {
        /// Base WebUI URL (defaults to active Cloudflare Tunnel URL, then Tailscale Serve HTTPS URL, else http://127.0.0.1:7421).
        #[arg(long)]
        url: Option<String>,
        /// Time-to-live in seconds for the single-use pairing code (default: 600).
        #[arg(long, default_value_t = 600)]
        ttl_secs: u64,
        /// Print machine-readable JSON instead of human-readable text and QR code.
        #[arg(long)]
        json: bool,
    },
}
#[derive(Subcommand)]
enum ProjectCmd {
    /// Export a Project to a self-contained `*.canban.tar.zst` bundle (active Cards by default).
    Export {
        /// Project ID, hex prefix, or exact Project name.
        #[arg(long, env = "CANBAN_PROJECT")]
        project_id: String,
        /// Destination bundle path (for example `/tmp/fiber.canban.tar.zst`).
        #[arg(short = 'o', long)]
        output: PathBuf,
        /// Include archived Cards, compressed `archives/` packages, Notes, and Insights activity history.
        #[arg(long)]
        include_archived: bool,
        /// Overwrite the destination file if it already exists.
        #[arg(long)]
        overwrite: bool,
    },
    /// Import a Project from a `*.canban.tar.zst` bundle into a target repository directory.
    Import {
        /// Path to the `*.canban.tar.zst` bundle file.
        #[arg(short = 'f', long)]
        file: PathBuf,
        /// Target repository directory on this host (created if missing).
        #[arg(short = 'd', long)]
        directory: PathBuf,
        /// Optional Project display name override.
        #[arg(long)]
        name: Option<String>,
        /// Pause imported GitHub Issue/PR intake to avoid duplicate polling with the source host.
        #[arg(long)]
        pause_github: bool,
        /// Optional idempotency request key.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Cold-archive an idle Project into `<CANBAN_HOME>/project-archives/` and remove it from active SQLite.
    Archive {
        /// Project ID, prefix, or exact name (defaults to CANBAN_PROJECT).
        #[arg(long, env = "CANBAN_PROJECT")]
        project_id: String,
        /// Optional idempotency request key.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// List cold-archived Projects stored on this host.
    Archived,
    /// Restore a cold-archived Project back onto this host and remove its archive bundle.
    Restore {
        /// Archived Project ID, prefix, or exact name.
        #[arg(long)]
        project_id: String,
        /// Optional target directory override (defaults to the original source directory if it still exists).
        #[arg(short = 'd', long)]
        directory: Option<PathBuf>,
        /// Optional Project display name override.
        #[arg(long)]
        name: Option<String>,
        /// Resume GitHub Issue/PR sync immediately on restore instead of keeping it paused.
        #[arg(long)]
        resume_github: bool,
        /// Optional idempotency request key.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Permanently delete a cold-archived Project bundle from `<CANBAN_HOME>/project-archives/`.
    DeleteArchive {
        /// Archived Project ID, prefix, or exact name.
        #[arg(long)]
        project_id: String,
        /// Optional idempotency request key.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Permanently delete an active Project and its Canban records (source repository untouched).
    Delete {
        /// Project ID, prefix, or exact name.
        #[arg(long)]
        project_id: String,
        /// Optional idempotency request key.
        #[arg(long)]
        request_key: Option<String>,
    },
}
#[derive(Subcommand)]
enum ServiceCmd {
    /// Install and enable the background daemon service.
    Install {
        #[arg(long)]
        tailscale: bool,
        #[arg(long, default_value_t = canban_types::DEFAULT_DAEMON_PORT)]
        port: u16,
        #[arg(long)]
        listen: Option<String>,
    },
    /// Show background service installation and active status.
    Status,
}
#[derive(Subcommand)]
enum HostCmd {
    /// Designate which host runs `* Chief` (supports `--force` failover promotion/demotion).
    SetPrimary {
        /// Target host ID (`local` or a configured remote host ID).
        #[arg(long)]
        host: String,
        /// Force failover without exporting from an unreachable old Primary Host.
        #[arg(long)]
        force: bool,
    },
}
#[derive(Subcommand)]
enum DeviceCmd {
    /// List all authorized remote devices and this daemon's Noise public key fingerprint.
    List,
    /// Generate a single-use short-lived pairing invite URI on the running daemon.
    Invite {
        #[arg(long, default_value_t = 300)]
        ttl_secs: u64,
    },
    /// Authorize a remote client's base64url Noise X25519 public key directly.
    Authorize {
        #[arg(long)]
        pubkey: String,
        #[arg(long, default_value = "Remote device")]
        name: String,
    },
    /// Immediately revoke a paired device by ID and disconnect active sessions.
    Revoke { device_id: String },
}
#[derive(Subcommand)]
enum PairingCmd {
    /// List external channel DM pairing requests.
    List {
        /// Filter by channel account ID.
        #[arg(long)]
        account: Option<String>,
    },
    /// Approve a pending external channel DM pairing code.
    Approve {
        /// 6-character pairing code (hyphens ignored).
        code: String,
        /// Optional channel account ID when multiple accounts are configured.
        #[arg(long)]
        account: Option<String>,
        /// Grant full Owner trust (adds peer to owner_user_ids instead of allowlisted_user_ids).
        #[arg(long)]
        as_owner: bool,
    },
    /// Reject a pending external channel DM pairing code.
    Reject {
        /// 6-character pairing code (hyphens ignored).
        code: String,
        /// Optional channel account ID when multiple accounts are configured.
        #[arg(long)]
        account: Option<String>,
    },
}
#[derive(Subcommand)]
enum ScheduleCmd {
    /// List configured scheduled tasks and recent runs.
    List {
        #[arg(long, env = "CANBAN_PROJECT", conflicts_with = "global")]
        project_id: Option<String>,
        /// Filter to Global (`__global`) host-level schedules.
        #[arg(long)]
        global: bool,
    },
    /// List recent execution history for scheduled tasks.
    Runs {
        #[arg(long, env = "CANBAN_PROJECT", conflicts_with = "global")]
        project_id: Option<String>,
        /// Filter to Global (`__global`) host-level schedules.
        #[arg(long)]
        global: bool,
        #[arg(long)]
        schedule_id: Option<String>,
        #[arg(long, default_value_t = 25)]
        limit: u64,
    },
    /// Create a new Global or Project scheduled task workflow.
    Create(Box<ScheduleCreateArgs>),
    /// Manually trigger a scheduled task immediately.
    Trigger {
        #[arg(long)]
        schedule_id: Option<String>,
        #[arg(long, env = "CANBAN_PROJECT", conflicts_with = "global")]
        project_id: Option<String>,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        workflow_id: Option<String>,
        #[arg(long, alias = "rule")]
        rule_id: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Enable or disable a scheduled task rule in its Workflow YAML.
    Toggle {
        #[arg(long)]
        schedule_id: Option<String>,
        #[arg(long, env = "CANBAN_PROJECT", conflicts_with = "global")]
        project_id: Option<String>,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long, alias = "rule")]
        rule_id: Option<String>,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: Option<bool>,
        #[arg(long, conflicts_with_all = ["enabled", "off"])]
        on: bool,
        #[arg(long, conflicts_with_all = ["enabled", "on"])]
        off: bool,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Remove a scheduled trigger rule (and standalone schedule file when empty).
    Delete {
        #[arg(long)]
        schedule_id: Option<String>,
        #[arg(long, env = "CANBAN_PROJECT", conflicts_with = "global")]
        project_id: Option<String>,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long, alias = "rule")]
        rule_id: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Read a log or report artifact produced by a scheduled run.
    Artifact {
        #[arg(long, env = "CANBAN_SCHEDULE_RUN_ID")]
        schedule_run_id: String,
        #[arg(long)]
        path: String,
    },
}
#[derive(clap::Args)]
struct ScheduleCreateArgs {
    #[arg(long, env = "CANBAN_PROJECT", conflicts_with = "global")]
    project_id: Option<String>,
    /// Create under Global (`__global`) scope instead of a Project.
    #[arg(long)]
    global: bool,
    #[arg(long)]
    name: String,
    #[arg(long)]
    cron: String,
    #[arg(long)]
    timezone: Option<String>,
    #[arg(long, default_value = "skip")]
    overlap: String,
    /// Mode: agent | script | script_agent | card.
    #[arg(long, default_value = "agent")]
    mode: String,
    #[arg(long)]
    script: Option<String>,
    #[arg(long)]
    shell: Option<String>,
    #[arg(long)]
    working_directory: Option<String>,
    #[arg(long)]
    timeout_minutes: Option<u32>,
    #[arg(long)]
    profile_id: Option<String>,
    #[arg(long)]
    instruction: Option<String>,
    #[arg(long)]
    card_column: Option<String>,
    #[arg(long)]
    card_title: Option<String>,
    #[arg(long)]
    card_body: Option<String>,
    #[arg(long)]
    filename: Option<String>,
    #[arg(long)]
    disabled: bool,
    #[arg(long)]
    request_key: Option<String>,
}
#[derive(Subcommand)]
enum WorktreeCmd {
    /// Remove clean worktrees for Cards resolved or merged before the retention window.
    Gc {
        /// Retention window (e.g. 7d, 24h, 30m).
        #[arg(long, alias = "resolved-before", default_value = "7d")]
        merged_before: String,
        /// Restrict cleanup to a specific Project id.
        #[arg(long)]
        project_id: Option<String>,
        /// Report candidates without deleting worktrees.
        #[arg(long)]
        dry_run: bool,
        /// Write skipped dirty/active worktrees to $CANBAN_ENV under this variable name.
        #[arg(long)]
        env_dirty: Option<String>,
        /// Exit non-zero if any dirty or active worktrees could not be removed.
        #[arg(long)]
        fail_on_dirty: bool,
    },
}
#[derive(Subcommand)]
enum BatchCmd {
    /// Report batch resolution outcome (and optionally evict unresolvable Cards).
    Report {
        /// Outcome state: completed | blocked | failed | working
        #[arg(long)]
        state: String,
        #[arg(long, default_value = "")]
        message: String,
        #[arg(long)]
        file: Option<PathBuf>,
        /// Card number or ID to evict back to human review (repeatable).
        #[arg(long)]
        evict: Vec<String>,
        #[arg(long, env = "CANBAN_BATCH_ID")]
        batch: Option<String>,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
}
#[derive(Subcommand)]
enum ReviewCmd {
    /// Save a local unpublished PR/diff review draft (summary, verdict, inline line comments).
    Draft {
        /// Path to JSON file (`-` for stdin) containing `{ summary, verdict, comments }`.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Overall review summary (used when `--file` is omitted or to override `summary`).
        #[arg(long)]
        summary: Option<String>,
        /// Suggested verdict: comment | approve | request_changes.
        #[arg(long)]
        verdict: Option<String>,
        #[arg(long, env = "CANBAN_CARD")]
        card: Option<u64>,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Clear the local unpublished review draft for a Card.
    Clear {
        #[arg(long, env = "CANBAN_CARD")]
        card: Option<u64>,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
    },
    /// Publish the local review draft for a PR Card to GitHub.
    Publish {
        /// Override the review verdict event: COMMENT | APPROVE | REQUEST_CHANGES.
        #[arg(long)]
        event_override: Option<String>,
        #[arg(long, env = "CANBAN_CARD")]
        card: Option<u64>,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
}
#[derive(Subcommand)]
enum CardCmd {
    /// Show the current task's (Kanban card's) details and discussion.
    Show {
        #[arg(long, env = "CANBAN_CARD")]
        card: u64,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
    },
    /// Update the current task's (Kanban card's) title, Markdown body, and/or Agent assignee.
    Update {
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        /// Assign an enabled Bot or Runtime ID (task replies sync automatically).
        #[arg(long, conflicts_with = "unassign")]
        assignee: Option<String>,
        /// Clear the task's assigned Bot or Runtime.
        #[arg(long, conflicts_with = "assignee")]
        unassign: bool,
        #[arg(long, env = "CANBAN_CARD")]
        card: u64,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Mark the task (Kanban card) as resolved (stops active runs and schedules next-day auto-archive).
    Resolve {
        /// Optional resolution reason or summary message.
        #[arg(long, alias = "reason")]
        message: Option<String>,
        #[arg(long, env = "CANBAN_CARD")]
        card: u64,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Reopen a manually resolved task (Kanban card) (cannot reopen tasks with merged code).
    Reopen {
        #[arg(long, env = "CANBAN_CARD")]
        card: u64,
        #[arg(long, env = "CANBAN_PROJECT")]
        project: Option<String>,
        #[arg(long)]
        request_key: Option<String>,
    },
}
#[derive(Subcommand)]
enum NoteCmd {
    List {
        #[arg(long)]
        project_id: Option<String>,
    },
    Read {
        note_id: String,
        #[arg(long)]
        json: bool,
    },
    Create {
        #[arg(long)]
        project_id: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Write {
        note_id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Rename {
        note_id: String,
        title: String,
        #[arg(long)]
        revision: u64,
    },
    History {
        note_id: String,
    },
    Revision {
        note_id: String,
        revision: u64,
    },
}
fn input_body(file: Option<PathBuf>) -> Result<String> {
    if let Some(file) = file.filter(|p| p.as_os_str() != "-") {
        return Ok(std::fs::read_to_string(file)?);
    }
    let mut body = String::new();
    std::io::stdin().read_to_string(&mut body)?;
    Ok(body)
}
fn card_scope(card: Option<u64>, project: Option<String>) -> Value {
    let mut params = json!({});
    if let Some(n) = card {
        params["card"] = json!(n);
    }
    if let Some(proj) = project.filter(|s| !s.trim().is_empty()) {
        params["project_id"] = json!(proj);
    } else if let Ok(cwd) = std::env::current_dir() {
        params["cwd"] = json!(cwd);
    }
    if let Ok(profile) = std::env::var("CANBAN_PROFILE_ID")
        && !profile.trim().is_empty()
    {
        params["profile_id"] = json!(profile);
    }
    params
}
fn resolve_cli_path(path: PathBuf) -> Result<String> {
    let raw = path.to_string_lossy();
    if path.is_absolute() || raw == "~" || raw.starts_with("~/") {
        Ok(raw.into_owned())
    } else {
        Ok(std::env::current_dir()?
            .join(path)
            .to_string_lossy()
            .into_owned())
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{}", json!({"error":{"message":format!("{e:#}")}}));
        std::process::exit(1)
    }
}
#[derive(Subcommand)]
enum WorkflowCmd {
    /// Inspect stored YAML sources and current revision for a Project or Global scope.
    Sources {
        #[arg(long, required_unless_present = "global", conflicts_with = "global")]
        project_id: Option<String>,
        /// Target Global (`__global`) workflows.
        #[arg(long)]
        global: bool,
    },
    Submit {
        #[arg(long, required_unless_present = "global", conflicts_with = "global")]
        project_id: Option<String>,
        /// Target Global (`__global`) workflows.
        #[arg(long)]
        global: bool,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        check: bool,
    },
    Export {
        #[arg(long, required_unless_present = "global", conflicts_with = "global")]
        project_id: Option<String>,
        /// Target Global (`__global`) workflows.
        #[arg(long)]
        global: bool,
        #[arg(long)]
        name: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Save a Project's published workflow collection as the global default for new Projects.
    SetDefault {
        #[arg(long)]
        project_id: String,
    },
    /// Reset the global default workflow for new Projects back to the built-in default.
    ResetDefault,
}

fn run() -> Result<()> {
    let args = Args::parse();
    let output = args.output;
    if args.skill || matches!(args.command, Some(Cmd::Skill)) {
        print!("{}", canban_context::SKILL_MD);
        return Ok(());
    }
    let Some(command) = args.command else {
        use clap::CommandFactory;
        Args::command().print_help()?;
        println!();
        return Ok(());
    };
    let home = args.home.unwrap_or(canban_app_server::default_home()?);
    let endpoint = args.endpoint.unwrap_or_else(|| home.join("app.sock"));
    if matches!(command, Cmd::Mcp) {
        return run_mcp_stdio_bridge(&home);
    }
    if matches!(command, Cmd::BuildInfo) {
        println!(
            "{}",
            serde_json::to_string(&canban_updater::Build::current())?
        );
        return Ok(());
    }
    if let Cmd::Database { target } = command {
        let _startup = canban_updater::handoff::startup_guard(&home)?;
        let _service = canban_updater::service_lock(&home)?;
        let version = canban_storage::migrations::migrate(&home, target)?;
        println!("{}", json!({"schema":version}));
        return Ok(());
    }
    if let Cmd::Serve {
        tailscale,
        port,
        listen,
    } = command
    {
        let override_listen = if tailscale || listen.is_some() {
            let mut cfg = canban_app_server::network::load_listen_config(&home);
            if tailscale {
                cfg.tailscale = true;
            }
            if port != canban_types::DEFAULT_DAEMON_PORT || cfg.port == 0 {
                cfg.port = port;
            }
            if listen.is_some() {
                cfg.listen = listen;
            }
            canban_app_server::network::save_listen_config(&home, &cfg)?;
            Some(cfg)
        } else {
            None
        };
        let app = canban_app_server::AppServer::open(home, std::env::current_exe()?)?;
        let _runtime = app.start_with_listen(override_listen)?;
        let web_controller = std::sync::Arc::new(canban_web::LiveWebGatewayController::new(
            app.clone(),
            app.exec_runner().clone(),
            app.home.clone(),
        ));
        app.set_web_gateway_controller(web_controller.clone());
        if let Err(err) = web_controller.auto_start_if_enabled() {
            eprintln!("Warning: failed to auto-start WebUI gateway: {err:#}");
        }
        println!("Canban AppServer listening at {}", app.endpoint().display());
        for tcp in app.bound_tcp_addrs() {
            println!("Canban TCP listener bound at {tcp} (Noise_XX E2EE)");
        }
        app.wait_stopped();
        return Ok(());
    }
    if let Cmd::Web { command } = command {
        match command {
            WebCmd::Start {
                port,
                bind,
                tailscale_serve,
                cloudflare_tunnel,
                cloudflare_url,
                cloudflare_token_env,
                assets_dir,
            } => {
                let normalized_cf_url = if cloudflare_tunnel {
                    let raw = cloudflare_url.as_deref().context(
                        "--cloudflare-url <https://...> is required when --cloudflare-tunnel is enabled",
                    )?;
                    Some(canban_web::cloudflare::normalize_public_url(raw)?)
                } else {
                    None
                };
                let exe = std::env::current_exe()?;
                let sock = home.join("app.sock");
                let (_in_process_guard, backend) =
                    match canban_app_server::AppClient::connect_ssh_socket(sock) {
                        Ok(client) => (None, canban_web::GatewayBackend::Remote(client)),
                        Err(_) => {
                            let app = canban_app_server::AppServer::open(home.clone(), exe)?;
                            let running = app.start()?;
                            (Some(running), canban_web::GatewayBackend::InProcess(app))
                        }
                    };
                let cf_token = if cloudflare_tunnel {
                    let from_env = std::env::var(&cloudflare_token_env)
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    let resolved = match from_env {
                        Some(tok) => Some(tok),
                        None => match &backend {
                            canban_web::GatewayBackend::InProcess(app) => {
                                app.load_cloudflare_tunnel_token()?.map(|z| z.to_string())
                            }
                            canban_web::GatewayBackend::Remote(_) => {
                                canban_app_server::load_cloudflare_tunnel_token_from_home(&home)?
                                    .map(|z| z.to_string())
                            }
                        },
                    };
                    Some(resolved.with_context(|| {
                        format!(
                            "Cloudflare Tunnel token not found in environment variable {cloudflare_token_env} or local Vault"
                        )
                    })?)
                } else {
                    None
                };
                let config = canban_web::GatewayConfig {
                    bind,
                    port,
                    assets_dir,
                };
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?;
                rt.block_on(async move {
                    let (listener, local_addr, router) =
                        canban_web::bind_gateway(&config, backend.clone()).await?;
                    let ts_url = if tailscale_serve {
                        Some(canban_web::tailscale::enable_tailscale_serve(
                            &canban_exec::SystemRunner,
                            local_addr.port(),
                        )?)
                    } else {
                        None
                    };
                    let cf_handle = if let Some(token) = cf_token.as_deref() {
                        use canban_web::cloudflare::{
                            CloudflareTunnelFactory, SystemCloudflareTunnelFactory,
                        };
                        let factory =
                            SystemCloudflareTunnelFactory::new(canban_exec::system_runner());
                        Some(factory.spawn_named(token)?)
                    } else {
                        None
                    };
                    let base_url = normalized_cf_url
                        .clone()
                        .or_else(|| ts_url.clone())
                        .unwrap_or_else(|| format!("http://{local_addr}"));
                    let pair = backend
                        .call("web.pair.create".to_owned(), json!({}))
                        .await?;
                    let code = pair["code"].as_str().unwrap_or_default();
                    let pair_url = format!("{}/?pair={code}", base_url.trim_end_matches('/'));
                    println!("Canban WebUI listening at http://{local_addr}");
                    if let Some(ref cf) = normalized_cf_url {
                        println!("Cloudflare:   {cf}");
                    }
                    if let Some(ref ts) = ts_url {
                        println!("Tailscale:    {ts}");
                    }
                    println!("WebUI URL:    {base_url}");
                    println!("Pairing code: {code}");
                    println!("Pairing URL:  {pair_url}");
                    if let Ok(qr) = canban_web::qr::render_unicode_qr(&pair_url) {
                        println!("\n{qr}");
                    }
                    let serve_res = canban_web::serve_until_shutdown(listener, router).await;
                    if let Some(handle) = cf_handle {
                        handle.terminate();
                    }
                    serve_res
                })?;
                return Ok(());
            }
            WebCmd::Pair {
                url,
                ttl_secs,
                json: as_json,
            } => {
                let exe = std::env::current_exe()?;
                let client = canban_app_server::AppClient::connect_home(home, &exe)?;
                let pair = client.call("web.pair.create", json!({ "ttl_secs": ttl_secs }))?;
                let code = pair["code"].as_str().unwrap_or_default();
                let expires_at = pair["expires_at"].as_u64().unwrap_or(0);
                let base_url = url
                    .map(|u| u.trim().trim_end_matches('/').to_owned())
                    .filter(|u| !u.is_empty())
                    .unwrap_or_else(|| {
                        let status =
                            client
                                .call("web.server.status", json!({}))
                                .ok()
                                .and_then(|v| {
                                    serde_json::from_value::<canban_types::WebServerStatus>(v).ok()
                                });
                        let from_status = status.and_then(|st| {
                            if st.cloudflare_tunnel
                                && let Some(cf) = st
                                    .cloudflare_url
                                    .as_deref()
                                    .map(|u| u.trim().trim_end_matches('/'))
                                    .filter(|u| !u.is_empty())
                            {
                                return Some(cf.to_owned());
                            }
                            if st.tailscale_serve
                                && let Some(ts) = st
                                    .tailscale_url
                                    .as_deref()
                                    .map(|u| u.trim().trim_end_matches('/'))
                                    .filter(|u| !u.is_empty())
                            {
                                return Some(ts.to_owned());
                            }
                            None
                        });
                        from_status
                            .or_else(|| {
                                canban_web::tailscale::tailscale_https_url(
                                    &canban_exec::SystemRunner,
                                )
                                .ok()
                            })
                            .unwrap_or_else(|| {
                                format!(
                                    "http://{}:{}",
                                    canban_web::DEFAULT_BIND,
                                    canban_web::DEFAULT_PORT
                                )
                            })
                    });
                let pair_url = format!("{base_url}/?pair={code}");
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "url": base_url,
                            "code": code,
                            "pair_url": pair_url,
                            "expires_at": expires_at,
                            "ttl_secs": ttl_secs,
                        }))?
                    );
                } else {
                    println!("WebUI URL:    {base_url}");
                    println!("Pairing code: {code}");
                    println!("Pairing URL:  {pair_url}");
                    if let Ok(qr) = canban_web::qr::render_unicode_qr(&pair_url) {
                        println!("\n{qr}");
                    }
                }
                return Ok(());
            }
        }
    }
    if let Cmd::Pair {
        tailscale,
        port,
        listen,
        client_pubkey,
        device_name,
        ttl_secs,
        json: as_json,
    } = command
    {
        let mut cfg = canban_app_server::network::load_listen_config(&home);
        if tailscale {
            cfg.tailscale = true;
        }
        if port != canban_types::DEFAULT_DAEMON_PORT || cfg.port == 0 {
            cfg.port = port;
        }
        if listen.is_some() {
            cfg.listen = listen;
        }
        if !cfg.tcp_enabled() {
            cfg.tailscale = true;
        }
        canban_app_server::network::save_listen_config(&home, &cfg)?;
        let server_kp = canban_transport::load_or_create_server_keypair(
            &home,
            true,
            canban_transport::system_noise_rng().as_ref(),
        )?;
        let server_pubkey = server_kp.public_b64();
        let server_pubkey_fp = server_kp.fingerprint();
        let non_unspec = |raw: &str| {
            let norm = canban_types::normalize_daemon_addr(raw);
            norm.parse::<std::net::SocketAddr>()
                .ok()
                .is_none_or(|sa| !sa.ip().is_unspecified())
                .then_some(norm)
        };
        let addr = if let Some(explicit) = cfg.listen.as_deref().and_then(non_unspec) {
            explicit
        } else if let Ok(ts_ip) = canban_app_server::network::detect_tailscale_ipv4() {
            format!("{ts_ip}:{}", cfg.port)
        } else {
            format!("<host-ip>:{}", cfg.port)
        };
        let (pairing_code, kind, device_id, expires_at, uri) = if let Some(cpk) = client_pubkey
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let name = device_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Remote device");
            let store = canban_app_server::auth::AuthorizedDeviceStore::open(&home);
            let dev = store.authorize_pubkey(name, cpk)?;
            (None, "authorized_key", Some(dev.id), None, None)
        } else {
            let codes = canban_app_server::auth::PairingCodeStore::open(&home);
            let (code, exp) = codes.create_code(ttl_secs)?;
            let uri = canban_types::format_pairing_uri(&addr, &server_pubkey, &code);
            (Some(code), "pairing_code", None, Some(exp), Some(uri))
        };
        if as_json {
            let sid = std::fs::read_to_string(home.join("server-id"))
                .ok()
                .map(|s| s.trim().to_owned());
            println!(
                "{}",
                json!({
                    "addr": addr,
                    "server_pubkey": server_pubkey,
                    "server_pubkey_fingerprint": server_pubkey_fp,
                    "pairing_code": pairing_code,
                    "uri": uri,
                    "kind": kind,
                    "device_id": device_id,
                    "expires_at": expires_at,
                    "server_id": sid,
                    "hostname": canban_app_server::network::hostname_string(),
                    "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                })
            );
        } else if let Some(uri) = uri {
            println!("{uri}");
        } else {
            println!(
                "Authorized device {} on {addr} (server key fingerprint: {server_pubkey_fp})",
                device_id.as_deref().unwrap_or("unknown")
            );
        }
        return Ok(());
    }
    if let Cmd::Service { command } = command {
        match command {
            ServiceCmd::Install {
                tailscale,
                port,
                listen,
            } => {
                let status = canban_app_server::network::install_user_service(
                    &home,
                    &std::env::current_exe()?,
                    tailscale,
                    port,
                    listen,
                )?;
                println!("{}", output.encode(&status)?);
            }
            ServiceCmd::Status => {
                let status = canban_app_server::network::service_status(&home);
                println!("{}", output.encode(&status)?);
            }
        }
        return Ok(());
    }
    if let Cmd::Workflow { command } = &command {
        let mut selection = json!({});
        output.params("workflow.sources", &mut selection)?;
        let workflow_scope_id = |project_id: &Option<String>, global: bool| -> Result<String> {
            if global {
                Ok(canban_types::GLOBAL_PROJECT_ID.to_owned())
            } else {
                project_id
                    .clone()
                    .context("Specify `--project-id <ID>` or `--global`")
            }
        };
        match command {
            WorkflowCmd::Sources { project_id, global } => {
                let scope_id = workflow_scope_id(project_id, *global)?;
                let collection = canban_client::rpc_once(
                    &endpoint,
                    "workflow.sources",
                    json!({"project_id": scope_id}),
                )?;
                println!("{}", output.encode(&collection)?);
            }
            WorkflowCmd::Submit {
                project_id,
                global,
                revision,
                file,
                name,
                check,
            } => {
                let scope_id = workflow_scope_id(project_id, *global)?;
                let collection = canban_client::rpc_once(
                    &endpoint,
                    "workflow.sources",
                    json!({"project_id": scope_id}),
                )?;
                anyhow::ensure!(
                    collection["revision"].as_str() == Some(revision),
                    "revision_conflict: read workflow.sources before submitting"
                );
                let name = name
                    .clone()
                    .or_else(|| file.file_name().map(|s| s.to_string_lossy().into_owned()))
                    .context("Source name required")?;
                let raw = std::fs::read_to_string(file)?;
                let mut sources = collection["sources"]
                    .as_array()
                    .context("No Workflow sources")?
                    .iter()
                    .filter(|s| s["filename"] != name)
                    .map(|s| json!({"filename":s["filename"],"source":s["source"]}))
                    .collect::<Vec<_>>();
                sources.push(json!({"filename":name,"source":raw}));
                let value = canban_client::rpc_once(
                    &endpoint,
                    if *check {
                        "workflow.check"
                    } else {
                        "workflow.apply"
                    },
                    json!({"project_id":scope_id,"revision":revision,"sources":sources,"request_key":canban_types::id()}),
                )?;
                println!("{}", output.encode(&value)?);
            }
            WorkflowCmd::Export {
                project_id,
                global,
                name,
                output,
            } => {
                use std::io::Write;
                let scope_id = workflow_scope_id(project_id, *global)?;
                let collection = canban_client::rpc_once(
                    &endpoint,
                    "workflow.sources",
                    json!({"project_id": scope_id}),
                )?;
                let source = collection["sources"]
                    .as_array()
                    .context("No Workflow sources")?
                    .iter()
                    .find(|s| s["filename"] == *name)
                    .context("Workflow source not found")?;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(output)
                    .context(
                        "Choose a new output path; export never overwrites an existing file",
                    )?;
                file.write_all(
                    source["source"]
                        .as_str()
                        .context("YAML missing")?
                        .as_bytes(),
                )?;
                file.sync_all()?;
                println!(
                    "{}",
                    json!({"output":output,"revision":collection["revision"]})
                );
            }
            WorkflowCmd::SetDefault { project_id } => {
                let value = canban_client::rpc_once(
                    &endpoint,
                    "workflow.default.set",
                    json!({"project_id": project_id, "request_key": canban_types::id()}),
                )?;
                println!("{}", output.encode(&value)?);
            }
            WorkflowCmd::ResetDefault => {
                let value = canban_client::rpc_once(
                    &endpoint,
                    "workflow.default.reset",
                    json!({"request_key": canban_types::id()}),
                )?;
                println!("{}", output.encode(&value)?);
            }
        }
        return Ok(());
    }
    let raw_note = matches!(
        &command,
        Cmd::Note {
            command: NoteCmd::Read { json: false, .. }
        }
    );
    let (method, mut p) = match command {
        Cmd::Workflow { .. } => unreachable!(),
        Cmd::Review { command } => match command {
            ReviewCmd::Draft {
                file,
                summary,
                verdict,
                card,
                project,
                request_key,
            } => {
                let mut params = card_scope(card, project);
                if let Some(path) = file {
                    let raw = input_body(Some(path))?;
                    let parsed: Value = serde_json::from_str(&raw)
                        .context("Review draft file must contain valid JSON")?;
                    let obj = parsed
                        .as_object()
                        .context("Review draft JSON must be an object")?;
                    for (k, v) in obj {
                        params[k] = v.clone();
                    }
                }
                if let Some(s) = summary {
                    params["summary"] = json!(s);
                }
                if let Some(v) = verdict {
                    params["verdict"] = json!(v);
                }
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                if params.get("card_id").is_none()
                    && params.get("card").is_none()
                    && let Ok(cid) = std::env::var("CARD_ID")
                    && !cid.trim().is_empty()
                {
                    params["card_id"] = json!(cid);
                }
                ("review.draft.set".into(), params)
            }
            ReviewCmd::Clear { card, project } => {
                let mut params = card_scope(card, project);
                if params.get("card_id").is_none()
                    && params.get("card").is_none()
                    && let Ok(cid) = std::env::var("CARD_ID")
                    && !cid.trim().is_empty()
                {
                    params["card_id"] = json!(cid);
                }
                ("review.draft.clear".into(), params)
            }
            ReviewCmd::Publish {
                event_override,
                card,
                project,
                request_key,
            } => {
                let mut params = card_scope(card, project);
                if let Some(ev) = event_override {
                    params["event_override"] = json!(ev);
                }
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                if params.get("card_id").is_none()
                    && params.get("card").is_none()
                    && let Ok(cid) = std::env::var("CARD_ID")
                    && !cid.trim().is_empty()
                {
                    params["card_id"] = json!(cid);
                }
                if let Ok(run_id) = std::env::var("CANBAN_RUN_ID")
                    && !run_id.trim().is_empty()
                {
                    params["workflow_run_id"] = json!(run_id);
                }
                if let Ok(step_id) = std::env::var("CANBAN_STEP_ID")
                    && !step_id.trim().is_empty()
                {
                    params["step_id"] = json!(step_id);
                }
                ("github.review.publish".into(), params)
            }
        },
        Cmd::Card { command } => match command {
            CardCmd::Show { card, project } => {
                ("card.show".into(), card_scope(Some(card), project))
            }
            CardCmd::Update {
                title,
                file,
                assignee,
                unassign,
                card,
                project,
                request_key,
            } => {
                anyhow::ensure!(
                    title.is_some() || file.is_some() || assignee.is_some() || unassign,
                    "Supply --title, --file, --assignee, or --unassign to update the Card"
                );
                let mut params = card_scope(Some(card), project);
                params["agent"] = json!(true);
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                if let Some(t) = title {
                    params["title"] = json!(t);
                }
                if let Some(f) = file {
                    params["body"] = json!(input_body(Some(f))?);
                }
                if let Some(a) = assignee {
                    params["assignee"] = json!(a);
                } else if unassign {
                    params["assignee"] = Value::Null;
                }
                ("card.update".into(), params)
            }
            CardCmd::Resolve {
                message,
                card,
                project,
                request_key,
            } => {
                let mut params = card_scope(Some(card), project);
                params["request_key"] = json!(request_key.unwrap_or_else(canban_types::id));
                if let Some(msg) = message {
                    params["message"] = json!(msg);
                }
                if let Ok(terminal) = std::env::var("HC_TERMINAL_ID")
                    && !terminal.trim().is_empty()
                {
                    params["runtime_terminal"] = json!(terminal);
                }
                ("card.resolve".into(), params)
            }
            CardCmd::Reopen {
                card,
                project,
                request_key,
            } => {
                let mut params = card_scope(Some(card), project);
                params["request_key"] = json!(request_key.unwrap_or_else(canban_types::id));
                ("card.reopen".into(), params)
            }
        },
        Cmd::Note { command } => match command {
            NoteCmd::List { project_id } => ("note.list".into(), json!({"project_id":project_id})),
            NoteCmd::Read { note_id, .. } => ("note.read".into(), json!({"note_id":note_id})),
            NoteCmd::Create {
                project_id,
                title,
                file,
            } => (
                "note.save".into(),
                json!({"project_id":project_id,"title":title,"body":input_body(file)?}),
            ),
            NoteCmd::Write {
                note_id,
                revision,
                file,
            } => (
                "note.write".into(),
                json!({"note_id":note_id,"revision":revision,"body":input_body(file)?}),
            ),
            NoteCmd::Rename {
                note_id,
                title,
                revision,
            } => (
                "note.rename".into(),
                json!({"note_id":note_id,"title":title,"revision":revision}),
            ),
            NoteCmd::History { note_id } => ("note.history".into(), json!({"note_id":note_id})),
            NoteCmd::Revision { note_id, revision } => (
                "note.revision".into(),
                json!({"note_id":note_id,"revision":revision}),
            ),
        },
        Cmd::Call { method, params } => (
            method,
            serde_json::from_str::<Value>(&if let Some(path) = params.strip_prefix('@') {
                std::fs::read_to_string(path)
                    .with_context(|| format!("Could not read parameter file {path}"))?
            } else {
                params
            })
            .context("Parameters must be a JSON object")?,
        ),
        Cmd::BindSession {
            session_id,
            card,
            project,
        } => {
            if let Ok(configuration) = std::env::var("CANBAN_CONFIGURATION_ID") {
                (
                    "configuration.bind".into(),
                    json!({"configuration_id":configuration,"generation":std::env::var("CANBAN_CONFIGURATION_GENERATION")?.parse::<u64>()?,"session_id":session_id}),
                )
            } else if let Ok(schedule_run_id) = std::env::var("CANBAN_SCHEDULE_RUN_ID")
                && !schedule_run_id.trim().is_empty()
            {
                let mut params = card_scope(card, project);
                params["schedule_run_id"] = json!(schedule_run_id);
                params["session_id"] = json!(session_id);
                ("schedule.bind".into(), params)
            } else if let Ok(batch_id) = std::env::var("CANBAN_BATCH_ID")
                && !batch_id.trim().is_empty()
            {
                let mut params = card_scope(card, project);
                params["batch_id"] = json!(batch_id);
                params["session_id"] = json!(session_id);
                ("batch.bind".into(), params)
            } else {
                let mut params = card_scope(card, project);
                params["session_id"] = json!(session_id);
                ("agent.bind".into(), params)
            }
        }
        Cmd::AgentNotify { .. } => {
            // Accept old callbacks without duplicating Herdr's lifecycle channel.
            println!("{{}}");
            return Ok(());
        }
        Cmd::Snapshot => ("app.snapshot".into(), json!({})),
        Cmd::Status => ("herdr.status".into(), json!({})),
        Cmd::Report {
            state,
            message,
            file,
            card,
            schedule_run_id,
            project,
            request_key,
        } => {
            let srid = schedule_run_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            anyhow::ensure!(
                card.is_some() || srid.is_some(),
                "Supply --card (or CANBAN_CARD) or --schedule-run-id (or CANBAN_SCHEDULE_RUN_ID)"
            );
            let mut params = card_scope(card, project);
            params["request_key"] = json!(request_key.unwrap_or_else(canban_types::id));
            params["state"] = json!(state);
            params["message"] = json!(message);
            params["body"] = json!(file.map(std::fs::read_to_string).transpose()?);
            if let Some(srid) = srid
                && card.is_none()
            {
                params["schedule_run_id"] = json!(srid);
                ("schedule.report".into(), params)
            } else {
                ("execution.report".into(), params)
            }
        }
        Cmd::Schedule { command } => match command {
            ScheduleCmd::List { project_id, global } => (
                "schedule.list".into(),
                json!({
                    "project_id": project_id,
                    "scope": if global { Some("global") } else { None },
                }),
            ),
            ScheduleCmd::Runs {
                project_id,
                global,
                schedule_id,
                limit,
            } => (
                "schedule.runs".into(),
                json!({
                    "project_id": project_id,
                    "scope": if global { Some("global") } else { None },
                    "schedule_id": schedule_id,
                    "limit": limit,
                }),
            ),
            ScheduleCmd::Create(args) => (
                "schedule.create".into(),
                json!({
                    "project_id": args.project_id,
                    "scope": if args.global || args.project_id.is_none() { "global" } else { "project" },
                    "name": args.name,
                    "cron": args.cron,
                    "timezone": args.timezone,
                    "overlap": args.overlap,
                    "mode": args.mode,
                    "script": args.script,
                    "shell": args.shell,
                    "working_directory": args.working_directory,
                    "timeout_minutes": args.timeout_minutes,
                    "profile_id": args.profile_id,
                    "instruction": args.instruction,
                    "card_column": args.card_column,
                    "card_title": args.card_title,
                    "card_body": args.card_body,
                    "filename": args.filename,
                    "enabled": !args.disabled,
                    "request_key": args.request_key.unwrap_or_else(canban_types::id),
                }),
            ),
            ScheduleCmd::Trigger {
                schedule_id,
                project_id,
                global,
                filename,
                workflow_id,
                rule_id,
                request_key,
            } => (
                "schedule.trigger".into(),
                json!({
                    "schedule_id": schedule_id,
                    "project_id": project_id,
                    "scope": if global { Some("global") } else { None },
                    "filename": filename,
                    "workflow_id": workflow_id,
                    "rule_id": rule_id,
                    "request_key": request_key.unwrap_or_else(canban_types::id),
                }),
            ),
            ScheduleCmd::Toggle {
                schedule_id,
                project_id,
                global,
                filename,
                rule_id,
                enabled,
                on,
                off,
                request_key,
            } => {
                let target_enabled = if let Some(v) = enabled {
                    v
                } else if on {
                    true
                } else if off {
                    false
                } else {
                    anyhow::bail!("Specify `--enabled <true|false>`, `--on`, or `--off`");
                };
                (
                    "schedule.toggle".into(),
                    json!({
                        "schedule_id": schedule_id,
                        "project_id": project_id,
                        "scope": if global { Some("global") } else { None },
                        "filename": filename,
                        "rule_id": rule_id,
                        "enabled": target_enabled,
                        "request_key": request_key.unwrap_or_else(canban_types::id),
                    }),
                )
            }
            ScheduleCmd::Delete {
                schedule_id,
                project_id,
                global,
                filename,
                rule_id,
                request_key,
            } => (
                "schedule.delete".into(),
                json!({
                    "schedule_id": schedule_id,
                    "project_id": project_id,
                    "scope": if global { Some("global") } else { None },
                    "filename": filename,
                    "rule_id": rule_id,
                    "request_key": request_key.unwrap_or_else(canban_types::id),
                }),
            ),
            ScheduleCmd::Artifact {
                schedule_run_id,
                path,
            } => (
                "schedule.read_artifact".into(),
                json!({
                    "schedule_run_id": schedule_run_id,
                    "path": path,
                }),
            ),
        },
        Cmd::Worktree { command } => match command {
            WorktreeCmd::Gc {
                merged_before,
                project_id,
                dry_run,
                env_dirty,
                fail_on_dirty,
            } => {
                let mut params = json!({
                    "merged_before": merged_before,
                    "project_id": project_id,
                    "dry_run": dry_run,
                });
                output.params("worktree.gc", &mut params)?;
                let value = canban_client::rpc_once(&endpoint, "worktree.gc", params)?;
                let dirty = value["dirty"].as_array().cloned().unwrap_or_default();
                if let Some(env_key) = env_dirty
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && !dirty.is_empty()
                {
                    use std::io::Write;
                    let serialized = serde_json::to_string(&dirty)?;
                    if let Ok(env_file) = std::env::var("CANBAN_ENV")
                        && !env_file.trim().is_empty()
                    {
                        let mut f = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(env_file)?;
                        writeln!(f, "{env_key}={serialized}")?;
                    } else if env_key.contains('/') || env_key.contains('\\') {
                        std::fs::write(env_key, format!("{serialized}\n"))?;
                    }
                }
                println!("{}", output.encode(&value)?);
                if fail_on_dirty && !dirty.is_empty() {
                    anyhow::bail!(
                        "{} dirty or active worktree(s) prevented full cleanup",
                        dirty.len()
                    );
                }
                return Ok(());
            }
        },
        Cmd::Batch { command } => match command {
            BatchCmd::Report {
                state,
                message,
                file,
                evict,
                batch,
                project,
                request_key,
            } => {
                let mut params = card_scope(None, project);
                if let Some(bid) = batch.filter(|s| !s.trim().is_empty()) {
                    params["batch_id"] = json!(bid);
                }
                if !evict.is_empty() {
                    params["evict"] = json!(evict);
                }
                params["request_key"] = json!(request_key.unwrap_or_else(canban_types::id));
                params["state"] = json!(state);
                params["message"] = json!(message);
                params["body"] = json!(file.map(std::fs::read_to_string).transpose()?);
                ("batch.report".into(), params)
            }
        },
        Cmd::Project { command } => match command {
            ProjectCmd::Export {
                project_id,
                output,
                include_archived,
                overwrite,
            } => (
                "project.export".into(),
                json!({
                    "project_id": project_id,
                    "output": resolve_cli_path(output)?,
                    "include_archived": include_archived,
                    "overwrite": overwrite,
                }),
            ),
            ProjectCmd::Import {
                file,
                directory,
                name,
                pause_github,
                request_key,
            } => {
                let mut params = json!({
                    "file": resolve_cli_path(file)?,
                    "directory": resolve_cli_path(directory)?,
                    "pause_github": pause_github,
                });
                if let Some(name) = name {
                    params["name"] = json!(name);
                }
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                ("project.import".into(), params)
            }
            ProjectCmd::Archive {
                project_id,
                request_key,
            } => {
                let mut params = json!({ "project_id": project_id });
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                ("project.archive".into(), params)
            }
            ProjectCmd::Archived => ("project.archived.list".into(), json!({})),
            ProjectCmd::Restore {
                project_id,
                directory,
                name,
                resume_github,
                request_key,
            } => {
                let mut params = json!({
                    "project_id": project_id,
                    "pause_github": !resume_github,
                });
                if let Some(dir) = directory {
                    params["directory"] = json!(resolve_cli_path(dir)?);
                }
                if let Some(name) = name {
                    params["name"] = json!(name);
                }
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                ("project.restore".into(), params)
            }
            ProjectCmd::DeleteArchive {
                project_id,
                request_key,
            } => {
                let mut params = json!({ "project_id": project_id });
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                ("project.archived.delete".into(), params)
            }
            ProjectCmd::Delete {
                project_id,
                request_key,
            } => {
                let mut params = json!({ "project_id": project_id });
                if let Some(key) = request_key {
                    params["request_key"] = json!(key);
                }
                ("project.delete".into(), params)
            }
        },
        Cmd::Host { command } => match command {
            HostCmd::SetPrimary { host, force } => (
                "host.set_primary".into(),
                json!({
                    "host_id": host,
                    "force": force,
                }),
            ),
        },
        Cmd::Device { command } => match command {
            DeviceCmd::List => ("device.list".into(), json!({})),
            DeviceCmd::Invite { ttl_secs } => (
                "device.invite.create".into(),
                json!({ "ttl_secs": ttl_secs }),
            ),
            DeviceCmd::Authorize { pubkey, name } => (
                "device.authorize".into(),
                json!({ "pubkey": pubkey, "name": name }),
            ),
            DeviceCmd::Revoke { device_id } => {
                ("device.revoke".into(), json!({ "device_id": device_id }))
            }
        },
        Cmd::Pairing { command } => match command {
            PairingCmd::List { account } => {
                let mut params = json!({});
                if let Some(acc) = account {
                    params["account_id"] = json!(acc);
                }
                ("channel.pairing.list".into(), params)
            }
            PairingCmd::Approve {
                code,
                account,
                as_owner,
            } => {
                let mut params = json!({
                    "code": code,
                    "as_owner": as_owner,
                });
                if let Some(acc) = account {
                    params["account_id"] = json!(acc);
                }
                ("channel.pairing.approve".into(), params)
            }
            PairingCmd::Reject { code, account } => {
                let mut params = json!({ "code": code });
                if let Some(acc) = account {
                    params["account_id"] = json!(acc);
                }
                ("channel.pairing.reject".into(), params)
            }
        },
        Cmd::Mcp
        | Cmd::Serve { .. }
        | Cmd::Pair { .. }
        | Cmd::Web { .. }
        | Cmd::Service { .. }
        | Cmd::BuildInfo
        | Cmd::Skill
        | Cmd::Database { .. } => unreachable!(),
    };
    anyhow::ensure!(p.is_object(), "Parameters must be an object");
    output.params(&method, &mut p)?;
    if !matches!(
        method.as_str(),
        "app.snapshot"
            | "app.ping"
            | "config.get"
            | "device.list"
            | "herdr.status"
            | "herdr.templates"
            | "profile.presets"
            | "review.preview"
            | "resource.read"
            | "execution.output"
            | "card.show"
            | "card.get"
            | "diagnostics.status"
            | "diagnostics.logs"
            | "host.discover"
            | "host.discover_canban"
            | "host.probe"
            | "schedule.list"
            | "schedule.runs"
            | "schedule.read_artifact"
            | "project.export"
            | "project.archived.list"
            | "channel.pairing.list"
            | "channel.account.list"
            | "channel.binding.list"
    ) && p.get("request_key").is_none()
    {
        p["request_key"] = json!(canban_types::id());
    }
    if (matches!(
        method.as_str(),
        "note.save"
            | "note.write"
            | "note.rename"
            | "card.continue"
            | "card.move"
            | "card.reopen"
            | "execution.retry"
            | "review.merge"
            | "card.archive"
            | "update.install"
            | "update.daemon"
            | "workflow.decide"
            | "workflow.deliver"
            | "workflow.stop"
            | "schedule.create"
            | "schedule.trigger"
            | "schedule.toggle"
            | "schedule.delete"
            | "card.hold_auto_merge"
            | "project.delete"
            | "project.archived.delete"
    ) || (method.starts_with("github.") && method != "github.context"))
        && p.get("execution").is_none()
        && let Ok(profile) = std::env::var("CANBAN_PROFILE_ID")
        && !profile.trim().is_empty()
    {
        let mut ex = json!({
            "agent": true,
            "profile_id": profile,
        });
        if let Ok(cwd) = std::env::current_dir() {
            ex["cwd"] = json!(cwd);
        }
        if let Ok(card) = std::env::var("CANBAN_CARD")
            && let Ok(n) = card.trim().trim_start_matches('#').parse::<u64>()
        {
            ex["card"] = json!(n);
        }
        if let Ok(proj) = std::env::var("CANBAN_PROJECT")
            && !proj.trim().is_empty()
        {
            ex["project_id"] = json!(proj);
        }
        p["execution"] = ex;
    }
    let retryable = matches!(
        method.as_str(),
        "execution.report" | "batch.report" | "schedule.report"
    ) && endpoint == home.join("app.sock");
    let queued = if retryable {
        Some(canban_updater::handoff::enqueue(&home, &method, &p)?)
    } else {
        None
    };
    if retryable && canban_updater::handoff::active(&home) {
        println!("{}", json!({"queued":true,"request_key":p["request_key"]}));
        return Ok(());
    }
    let result = match canban_client::rpc_once(&endpoint, &method, p.clone()) {
        Ok(result) => {
            if let Some(path) = queued {
                let _ = std::fs::remove_file(path);
            }
            result
        }
        Err(error) => {
            if retryable && canban_updater::handoff::active(&home) {
                println!("{}", json!({"queued":true,"request_key":p["request_key"]}));
                return Ok(());
            }
            if let Some(path) = queued {
                let _ = std::fs::remove_file(path);
            }
            return Err(error);
        }
    };
    if raw_note {
        print!("{}", result["body"].as_str().context("Note body missing")?);
        return Ok(());
    }
    println!("{}", output.encode(&result)?);
    Ok(())
}

fn run_mcp_stdio_bridge(home: &std::path::Path) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let token = std::env::var("CANBAN_MCP_TOKEN")
        .context("CANBAN_MCP_TOKEN environment variable is required for `canban mcp`")?;
    anyhow::ensure!(
        !token.trim().is_empty(),
        "CANBAN_MCP_TOKEN must not be empty"
    );
    let mcp_socket = std::env::var_os("CANBAN_MCP_ENDPOINT")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("mcp.sock"));

    let mut sock_write = UnixStream::connect(&mcp_socket).with_context(|| {
        format!(
            "Failed to connect to Canban MCP socket at {}",
            mcp_socket.display()
        )
    })?;
    let mut sock_read = BufReader::new(sock_write.try_clone()?);

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut stdout_lock = stdout.lock();
    let mut seq: u64 = 0;

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let inner_req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {err}") }
                });
                writeln!(stdout_lock, "{}", serde_json::to_string(&err_resp)?)?;
                stdout_lock.flush()?;
                continue;
            }
        };
        seq = seq.saturating_add(1);
        let envelope = json!({
            "jsonrpc": "2.0",
            "id": seq,
            "method": "mcp.call",
            "params": {
                "token": token,
                "request": inner_req,
            }
        });
        let mut encoded = serde_json::to_vec(&envelope)?;
        encoded.push(b'\n');
        sock_write.write_all(&encoded)?;
        sock_write.flush()?;

        let mut resp_line = String::new();
        let n = sock_read.read_line(&mut resp_line)?;
        if n == 0 {
            break;
        }
        let outer: Value = serde_json::from_str(resp_line.trim())?;
        if let Some(err_obj) = outer.get("error") {
            let err_resp = json!({
                "jsonrpc": "2.0",
                "id": inner_req.get("id").cloned().unwrap_or(Value::Null),
                "error": err_obj,
            });
            writeln!(stdout_lock, "{}", serde_json::to_string(&err_resp)?)?;
            stdout_lock.flush()?;
        } else if let Some(inner_resp) = outer.get("result")
            && !inner_resp.is_null()
        {
            writeln!(stdout_lock, "{}", serde_json::to_string(inner_resp)?)?;
            stdout_lock.flush()?;
        }
    }
    Ok(())
}
