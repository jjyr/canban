# Canban Documentation

Canban is a Kanban-centered engineering workbench built on **Human Context**: a person describes work in a Task (Card), organizes it across Projects and Boards, delegates implementation and delivery to native AI agents over **100% ACP**, and inspects diffs, files, shells, and outcomes in one place.

- **Two-Layer Architecture:** Layer 1 **Bots** (`Main` + Custom Bots, reachable in-app and via outbound-only Telegram, Discord, Slack, and Feishu channels) coordinate across Projects and delegate work to Layer 2 **Tasks** (each owning an isolated Git worktree, unified Timeline, and ACP Task Bot session).
- **Unified Runtime:** A standalone `AppServer` (`canban serve` / remote `canband`) owns SQLite persistence, the `schema: 14` Workflow Engine, Scheduler, FIFO Batch Merge Queue, and embedded `canban-pty` (`libghostty-vt`) for manual `>_ Shell` and script steps.
- **Native Desktop & Mobile Web App:** Desktop runs in native Rust/NSH with a collapsible `Machine -> General + Projects` sidebar and Unified Right Workbench (`Tasks | Diff | Files | >_`); Mobile runs as a WebAssembly PWA served by `canban-web` / `canban-web-app`.
- **DST-First Verification:** Core backend, sync, client, scheduler, workflow, and protocol behavior is verified through Deterministic Simulation Testing (`crates/sim`).

Documentation is strictly English. Start with [Implementation Status](implementation.md) and [Canban Architecture](architecture.md) for current shipped behavior, then follow the topic guides below.

## Core Architecture & Engineering

| Document | Purpose |
| --- | --- |
| [Canban Architecture](architecture.md) | System overview, process/persistence boundaries, crate boundary table, acyclic dependency rule, and event/timing ownership |
| [Implementation Status](implementation.md) | Current delivered capabilities, architecture baselines (`schema: 14`, `DESKTOP_API`), and verification commands |
| [Data Architecture](data-architecture.md) | `~/.canban/` home layout, SQLite WAL storage, managed files/attachments, and `zstd`-compressed Task archives |
| [Development Conventions](development-conventions.md) | Naming, crate layout, Apache-2.0 licensing, deterministic time/clock rules, and `canban-exec` process boundaries |
| [Development Startup & Isolation](development-startup.md) | Branch-scoped `mise run dev` / `dev-stop`, home ownership, isolation rules, and startup compatibility checks |
| [Deterministic Simulation Testing (DST)](dst.md) | Turmoil-backed multi-host DST (`canban-sim`), chaos fuzzing, failpoints, oracles, and regression corpus |
| [Memory Profiling & Synchronization](memory-profiling.md) | Push-based state sync, bounded `runtime.state` refreshes, SQL pagination, UI indexes, and Instruments profiling |
| [Releases & Updates](updates.md) | Manual release dispatch (`mise run release`), push-to-main CI, daily release checks, local backend activation, and recovery |

## Product & Workflow Contracts

| Document | Purpose |
| --- | --- |
| [Two-Layer Architecture: Bot & Task Bot](product/bot-and-task-bot.md) | Canonical Layer 1 Bot (`Main` + Custom Bots) and Layer 2 Task (`Task === Card`, worktree, ACP thread, `chat.steer`) contract |
| [Bot Channels (Telegram, Discord, Slack, Feishu)](bot-channels.md) | Outbound-only external messaging connectors (`canban-bot-connector`), Vault encryption, DM pairing, and platform setup |
| [Unified Workflow Engine, Scheduling & Delivery](product/workflow-engine.md) | `schema: 14` YAML engine, Visual Studio, Scheduler budgets/`admit` gates, FIFO Batch Merge Queue (`@merger`), and manual Review/Merge |
| [Events, Subscriptions, Timeline & Notifications](product/events-and-notifications.md) | Durable event journal, subscription delivery, cross-GitHub loop suppression, Task Timeline, reminders, sound rules, and Activity popover |
| [GitHub Workspace & Disposable Cache](github-workspace.md) | `gh` CLI primary auth + optional `canban-app` Device Flow, Issue/PR intake, Board filters, remote PR review, and disposable caching |
| [Agent RPC & CLI Response Contract](agent-response-contract.md) | Agent-first defaults, explicit fields/full views, idempotent write receipts, and pagination |
| [Insights](insights.md) | Usage, token/cost, Project/Machine/Agent comparisons, annual cadence, and timing analytics |

## UI, Clients & Multi-Host

| Document | Purpose |
| --- | --- |
| [UI Architecture, Motion & Design System](ui-architecture.md) | `canban-ui` vs `canban-ui-kit`, 42pt chrome, Right Workbench, `UiBackend`/`PtyTransport` decoupling, motion policy, Archive browser, and NSH notes |
| [Board Interaction & Dragging](board-interaction.md) | Whole-Task dragging, animated placeholders/peers, durable ordering, and workflow boundaries |
| [Git Workbench](git-workbench.md) | Standalone Git client, checkout/range separation, commit history, staging/commit composer, and async cached reads |
| [Multi-Host Daemons & Diagnostics](multi-host.md) | Simultaneous local + remote `canband` hosts over `Noise_XX` + `yamux/1`, Tailscale/SSH discovery, offline cache, and Diagnostics |
| [Unified Client Architecture](unified-client.md) | Shared `canban-client` layer for Desktop, Mobile Web App (PWA), and CLI with `HostConnector` and `ClientCapabilities` |
| [Offline Editing & Synchronization](offline-sync.md) | Cross-platform offline Task mutations, `canban-sync` 3-way reconciliation, and field-level conflict merge |
| [Mobile Interaction Design](mobile-interaction.md) | Mobile Web App (PWA) & native mobile interaction flows, Tailscale auto-auth, Board, Chats, Workbench Diff, and Shell |
| [Cloudflare Tunnel (Mobile WebUI)](cloudflare-tunnel.md) | Optional Cloudflare Named Tunnel (`cloudflared`) HTTPS setup for Mobile WebUI alongside Tailscale Serve, Vault token storage, Cloudflare Access, and security model |
