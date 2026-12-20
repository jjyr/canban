# Implementation Status and Verification

Canban is a native Rust desktop workbench (macOS AppKit/Metal and Linux GTK4 via NSH) with a standalone `AppServer` (`canban serve` / remote `canband`), a Mobile Web App (PWA) served by `canban-web` / `canban-web-app`, 100% ACP agent execution, embedded `canban-pty` (`libghostty-vt`) shells, outbound-only Bot Channels, and Deterministic Simulation Testing (`crates/sim`).

Current protocol & schema baselines:
- **Workflow YAML schema:** `schema: 15` (`crates/workflow-engine/src/migrations.rs`)
- **Desktop API:** `DESKTOP_API = 129` (`crates/updater/src/lib.rs`)
- **NSH pin:** `cf062a0c0d944174a28f8f4e31bf5ab6487f3f3d` (`Cargo.toml`)

## Shipped Core Capabilities

### Two-Layer Bot & Task Architecture
- **Layer 1 Bots (`canban-bots`, `canban-chat`):** `Main` + Custom Bots with dedicated directories (`~/.canban/bots/<bot_id>/`), streaming ACP chat feeds, status-only Task embeds, and cross-bot trust routing. See [Two-Layer Architecture](product/bot-and-task-bot.md).
- **Layer 2 Tasks (`Task === Card`):** Each Task owns a Project-local number, isolated Git worktree (`<dir>-<proj4>/<number>`), unified Timeline, and 100% ACP Task Conversation thread (`canban-acp`, `canban-runtimes` catalog supporting `agy`, `codex`, `pi`, and custom ACP runtimes; no `Card.assignee` or legacy built-in role identities `developer`/`reviewer`/`planner`/`merger`). Default Task turns display sender label **`Task Agent`**; Bot-only `@<bot-slug>` mentions route to and display the Bot's name without an `@` prefix. Task titles, bodies, and comments treat `@` references as passive links only (no background `Question` rows or turns).
- **Unified Right Workbench (`[Tasks | Diff | Files | >_ Shell]`):** Embedded `canban-pty` (`libghostty-vt`) powers manual `>_ Shell` sessions and `uses: script` workflow steps with zero external PTY daemon required. See [UI Architecture](ui-architecture.md).

### Bot Channels (Telegram, Discord, Slack, Feishu)
- `canban-bot-connector` implements outbound-only connectors for **Telegram** (long polling + HTML), **Discord** (Gateway WebSocket + REST v10), **Slack** (Socket Mode + Web API), and **Feishu** (Long-Connection proto3 WebSocket + Open API).
- Credentials are encrypted at rest in SQLite Vault (`XChaCha20-Poly1305`) and redacted in DTOs/RPCs. Inbound routing enforces `Topic > Group > Direct > Account > default_bot_id` precedence, anti-bot-loop hops, DM pairing (`XXXX-XX` via `canban pairing list|approve|reject`), and turn-completion replies. See [Bot Channels](bot-channels.md).

### Workflow Engine, Scheduler & FIFO Batch Merge Queue
- Declarative YAML (`schema: 15`) stored in SQLite (`workflow_sources` + immutable `workflow_revisions`) with Visual Studio, Step Inspector, and **Edit with agent**.
- Supports `agent` (optional mutually exclusive `bot` or `runtime`, otherwise host default ACP runtime), `script`/`run`, `card.move`, `condition`, `approval`, `deliver` (optional mutually exclusive `bot` or `runtime`, otherwise host default ACP runtime), `admit`, `notify`, and `complete` steps, cron schedules (`Schedules`), `XChaCha20-Poly1305` Vault secrets, and trust-scoped host environments.
- **FIFO Batch Merge Queue (`deliver`):** Integrates clean worktrees via `rebase` (default), `squash`, or `merge` in `_merge_queue`, optionally runs `test_command`, syncs upstream (`sync_upstream: true`), and dispatches a single Project-scoped **ACP Merge Agent** session (`MergeBatch.thread_id`, or the configured `bot` / `runtime`) on conflicts or test failures. See [Workflow Engine](product/workflow-engine.md).

### Multi-Host `Noise_XX` E2EE, Sync & Mobile Web App
- **Mandatory `Noise_XX_25519_ChaChaPoly_BLAKE2s` E2EE** over `yamux/1` TCP (`canban-transport`, zero plaintext downgrade) with pure X25519 public-key auth (`authorized_devices.json`), strict `?pk=` host-key pinning, Tailscale `WhoIs` auto-auth, and on-demand Tailnet discovery (`host.discover_canban`). See [Multi-Host Daemons](multi-host.md).
- **Offline 3-way sync (`canban-sync`):** Up to 500 queued offline mutations per host with optimistic overlays, 64 MiB per-host read cache, and FIFO replay with 3-way field merge. See [Offline Sync](offline-sync.md).
- **Mobile Web App (PWA):** Served by `canban-web` / `canban-web-app` (WebAssembly) alongside `canban-ios` native host support, sharing `canban-client`. Supports optional **Cloudflare Named Tunnel** (`cloudflared`, Vault-encrypted token, optional Cloudflare Access) alongside **Tailscale Serve** for HTTPS exposure (both can run simultaneously). See [Unified Client](unified-client.md), [Mobile Interaction](mobile-interaction.md), and [Cloudflare Tunnel](cloudflare-tunnel.md).

### GitHub Workspace, Git Workbench, Insights & Notifications
- **GitHub (`canban-github`):** `gh` CLI primary transport + optional `canban-app` Device Flow fallback, automatic remote detection, Issue/PR intake, Board filters, remote PR review, automated `canban review publish`, and disposable file-backed ETag caches. See [GitHub Workspace](github-workspace.md).
- **Git Workbench:** Standalone Git client with branch commit history, single-commit detail, working-tree staging/commit composer, and `fetch`/`pull`/`push`. See [Git Workbench](git-workbench.md).
- **Insights:** Timeline-first activity tracking (`activity_segments`), Project/Machine/Agent comparisons, usage/cost analytics, and 365-day cadence heatmaps. See [Insights](insights.md).
- **Events & Notifications:** Durable event journal, cross-GitHub loop suppression, `card_reads` cursors, and 4-category sound notifications. See [Events & Notifications](product/events-and-notifications.md).

## Build, Dev, and Verification Commands

```sh
# Fast formatting and workspace compile check
mise run check

# Full Clippy lint (-D warnings) + formatting
mise run lint

# Isolated branch-scoped dev instance (never touches ~/.canban)
mise run dev
mise run dev-stop

# Deterministic Simulation Testing (primary verification harness)
cargo run --release --locked -p canban-sim --bin canban-sim -- corpus --jobs 4 --seed-timeout 60
cargo run --release --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage --seed-timeout 60
cargo run --release --locked -p canban-sim --bin canban-sim -- random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --seed-timeout 60 --assert-coverage

# Retained unit tests (regression check only; do not add new unit tests)
mise run test

# Install / release
mise run install-app
mise run release
```

See [Development Startup](development-startup.md), [DST Architecture](dst.md), and [Releases & Updates](updates.md) for detailed workflows.
