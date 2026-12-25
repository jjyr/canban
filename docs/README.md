# Canban Documentation

Canban is a Kanban-centered engineering workbench built on **Human Context**: a person describes work in a Task (Card), organizes it across Projects and Boards, delegates implementation and delivery to native AI agents over **100% ACP**, and inspects diffs, files, shells, and outcomes in one place.

- **Two-Layer Architecture:** Layer 1 **Bots** (`Main` + Custom Bots, reachable in-app and via outbound-only Telegram, Discord, Slack, and Feishu channels) coordinate across Projects and delegate work to Layer 2 **Tasks** (each owning an isolated Git worktree, unified Timeline, and ACP Task Agent session).
- **Unified Runtime:** A standalone `AppServer` (`canban serve` / remote `canband`) owns SQLite persistence, the `schema: 15` Workflow Engine, Scheduler, FIFO Batch Merge Queue, and embedded `canban-pty` (`libghostty-vt`) for manual `>_ Shell` and script steps.
- **Native Desktop & Mobile Web App:** Desktop runs in native Rust/NSH with a collapsible `Machine -> General + Projects` sidebar and Unified Right Workbench (`Tasks | Diff | Files | >_`); Mobile runs as a WebAssembly PWA served by `canban-web` / `canban-web-app` alongside `canban-ios`.
- **DST-First Verification:** Core backend, sync, client, scheduler, workflow, and protocol behavior is verified through Deterministic Simulation Testing (`crates/sim`).

Current protocol & schema sources of truth:
- **Workflow YAML schema:** `CURRENT` (`schema: 15`) in [`crates/workflow-engine/src/migrations.rs`](../crates/workflow-engine/src/migrations.rs)
- **Desktop API:** `DESKTOP_API` in [`crates/updater/src/lib.rs`](../crates/updater/src/lib.rs)
- **SQLite schema:** `CURRENT` in [`crates/storage/src/migrations.rs`](../crates/storage/src/migrations.rs)
- **NSH pin:** root [`Cargo.toml`](../Cargo.toml)

## Documentation Index

### Core Architecture & Engineering

| Document | Purpose |
| --- | --- |
| [Canban Architecture](architecture.md) | System overview, process/persistence boundaries, `~/.canban/` layout, SQLite WAL & Task archives, crate boundary table, acyclic dependency rule, and event/timing ownership |
| [Development Guide](development.md) | Naming, crate layout, Apache-2.0 licensing, deterministic time/clock rules, `canban-exec` boundaries, and branch-scoped `mise run dev` / `dev-stop` isolation |
| [Deterministic Simulation Testing (DST)](dst.md) | Turmoil-backed multi-host DST (`canban-sim`), chaos fuzzing, failpoints, oracles, and regression corpus |
| [Memory Profiling & Synchronization](memory-profiling.md) | Push-based state sync, bounded `runtime.state` refreshes, SQL pagination, UI indexes, and Instruments profiling |
| [Releases & Updates](updates.md) | Manual release dispatch (`mise run release`), push-to-main CI, daily release checks, local backend activation, and recovery |

### Product & Workflow Contracts

| Document | Purpose |
| --- | --- |
| [Bots & Channels](bots-and-channels.md) | Canonical Layer 1 Bot (`Main` + Custom Bots) and Layer 2 Task (`Task === Card`, worktree, ACP thread, `chat.steer`) contract, plus outbound-only Telegram, Discord, Slack, and Feishu connectors |
| [Unified Workflow Engine, Scheduling & Delivery](workflow-engine.md) | `schema: 15` YAML engine, Visual Studio, Scheduler budgets/`admit` gates, FIFO Batch Merge Queue, and manual Review/Merge |
| [Events, Subscriptions, Timeline & Notifications](events-and-notifications.md) | Durable event journal, subscription delivery, cross-GitHub loop suppression, Task Timeline, reminders, sound rules, and Activity popover |
| [GitHub Workspace & Disposable Cache](github-workspace.md) | `gh` CLI primary auth + optional `canban-app` Device Flow, Issue/PR intake, Board filters, remote PR review, and disposable caching |
| [Agent RPC & CLI Response Contract](agent-response-contract.md) | Agent-first defaults, explicit fields/full views, idempotent write receipts, and pagination |
| [Insights](insights.md) | Usage, token/cost, Project/Machine/Agent comparisons, annual cadence, and timing analytics |

### UI, Clients & Multi-Host

| Document | Purpose |
| --- | --- |
| [UI Architecture, Board Interaction & Design System](ui-architecture.md) | `canban-ui` vs `canban-ui-kit`, 42pt chrome, Right Workbench, whole-Task dragging, durable Board order, `UiBackend`/`PtyTransport` decoupling, motion policy, Archive browser, and NSH notes |
| [Git Workbench](git-workbench.md) | Standalone Git client, checkout/range separation, commit history, staging/commit composer, and async cached reads |
| [Multi-Host Daemons, Client & Offline Sync](multi-host-and-sync.md) | Simultaneous local + remote `canband` hosts over `Noise_XX` + `yamux/1`, unified `canban-client` (`MultiHostClient`), Tailscale/SSH discovery, `canban-sync` offline 3-way reconciliation, and Diagnostics |
| [Mobile Web App & Cloudflare Tunnel](mobile-web.md) | Mobile Web App (PWA) & iOS interaction flows, Tailscale auto-auth, Board, Chats, Workbench Diff/Shell, and optional Cloudflare Named Tunnel (`cloudflared`) HTTPS setup |

## Shipped Core Capabilities

- **Two-Layer Bot & Task Architecture (`canban-bots`, `canban-chat`, `canban-acp`):** Layer 1 `Main` + Custom Bots (`~/.canban/bots/<bot_id>/`) coordinate across Projects and delegate to Layer 2 Tasks (`Task === Card`, isolated worktree `<dir>-<proj4>/<number>`, unified Timeline, 100% ACP Task Conversation). Default Task turns display **`Task Agent`**; Bot-only `@<bot-slug>` mentions route to and display the Bot's name. See [Bots & Channels](bots-and-channels.md).
- **Outbound-Only Bot Channels (`canban-bot-connector`):** Native connectors for **Telegram** (long polling + HTML), **Discord** (Gateway WebSocket + REST v10), **Slack** (Socket Mode + Web API), and **Feishu** (Long-Connection proto3 WebSocket + Open API), with `XChaCha20-Poly1305` Vault credentials, `Topic > Group > Direct > Account > default_bot_id` precedence, DM pairing (`XXXX-XX`), and turn-completion replies.
- **Workflow Engine, Scheduler & FIFO Batch Merge Queue (`canban-workflow-engine`, `canban-scheduler`):** Declarative `schema: 15` YAML in SQLite (`workflow_sources` + `workflow_revisions`) with Visual Studio and **Edit with agent**. Supports `agent` / `deliver` (optional mutually exclusive `bot` or `runtime`, defaulting to host `default_acp_agent`), `script`/`run`, `card.move`, `condition`, `approval`, `admit`, `notify`, `complete`, cron schedules, Vault secrets, and an ACP Merge Agent for `_merge_queue` conflict resolution. See [Workflow Engine](workflow-engine.md).
- **Multi-Host `Noise_XX` E2EE, Unified Client & Offline Sync (`canban-transport`, `canban-client`, `canban-sync`):** Mandatory `Noise_XX_25519_ChaChaPoly_BLAKE2s` over `yamux/1` TCP, X25519 public-key auth (`authorized_devices.json`), `?pk=` pinning, Tailscale `WhoIs` auto-auth, `host.discover_canban`, 500-op offline outbox with 3-way field merge, and 64 MiB per-host read cache. See [Multi-Host & Offline Sync](multi-host-and-sync.md).
- **Mobile Web App (PWA) & Cloudflare Tunnel (`canban-web`, `canban-web-app`, `canban-ios`):** Shared `canban-client` PWA served on `127.0.0.1:7421` with simultaneous **Tailscale Serve** and optional **Cloudflare Named Tunnel** (`cloudflared`, Vault-encrypted token, optional Cloudflare Access). See [Mobile Web App](mobile-web.md).
- **GitHub Workspace, Git Workbench, Insights & Notifications:** `gh` CLI primary auth + optional `canban-app` Device Flow, standalone Git client, timeline-first Insights (`activity_segments`, `token_usage`), and durable event/notification delivery.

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

See [Development Guide](development.md), [DST Architecture](dst.md), and [Releases & Updates](updates.md) for detailed workflows.
