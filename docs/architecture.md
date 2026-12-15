# Canban Architecture

Canban is a native Rust desktop application (built on NSH) with a standalone `AppServer` backend, a Mobile Web App (PWA) served by `canban-web` / `canban-web-app`, and remote Linux `canband` execution hosts over `Noise_XX`-encrypted `yamux/1` TCP.

```text
Desktop UI (Rust/NSH)     Mobile Web App (PWA)     Agent CLI / Bots
        |                          |                       |
        +-------------------- AppServer RPC ---------------+
                                   |
                       +-----------+-----------+
                       |       AppServer       |
                       | command/query/report  |
                       | transactions / events |
                       +-----------+-----------+
                                   |
          +------------------------+------------------------+
          |                        |                        |
       Kanban               Workflow Engine            Scheduler
       Projects & Tasks     schema: 14 YAML engine     admission & priority
       Board columns        stages, jobs, approvals    cron & timers
          |                        |                        |
          +------------------------+------------------------+
                                   |
         Bots / Chat / Context / Timeline / Notifications / Usage
         Workspaces / GitHub / Storage / Sync / Transport
                                   |
              +--------------------+--------------------+
              |                                         |
      ACP Runtime Layer                         Embedded PTY Layer
      (canban-acp + canban-runtimes)            (canban-pty + canban-terminal)
      100% ACP agents & @merger                 libghostty-vt for >_ Shell & scripts
```

`canban-app-server` composes domain crates and owns their transactional and runtime boundaries. It has no dependency on NSH, AppKit, or UI handles. All AI agents (including `@bot`, task-scoped agents, and `@merger`) execute over **100% ACP** (`canban-acp`). Direct shell access (`>_ Shell` in the Right Workbench) and `uses: script` workflow steps run on embedded `canban-pty` (`libghostty-vt`) with zero external PTY daemon required.

## Process and Persistence Boundaries

Desktop startup connects to `canban serve` or starts it as a separate process. Closing the UI preserves background scheduling, active ACP sessions, and bot connectors. A single-owner lock (`server.lock`) protects each Canban home.

```text
~/.canban/                       remote canband host
  server-id                        ~/.canban/ (or configured CANBAN_HOME)
  app.sock                           canband Noise_XX + yamux/1 listener
  server.lock / server.log           worktrees/<project>/<task>/
  config/                            projects/<project>/tasks/<task>/
  canban.sqlite (WAL)                provider state remains provider-owned
  projects/<project>/tasks/<task>/
    resources/
    runs/<request>/<attempt>/
  archives/
  worktrees/ (local execution)
```

SQLite (WAL mode) stores structured product records, durable events, and ordered Timeline metadata. Managed files store large captures, reports, attachments, and logs, published before database references are committed. Task archives package exported records and managed files into verified `zstd` archives. Git worktree and branch operations execute on the host where the workspace lives. See [Data Architecture](data-architecture.md) and [Multi-Host Architecture](multi-host.md).

## Execution Identity

A Project has a configured host and repository path. Task execution snapshots its location, worktree/branch, and runtime/model configuration onto the run record so existing resumes and reviews stay bound to their saved location. Changing Project settings affects future runs and never silently moves prior results.

```text
Project location   -> new Task / queued execution admission
Task + Bot/Agent   -> ACP thread / session (`canban-acp`) + optional manual Shell (`canban-pty`)
Report / Outcome   -> declared outcome + durable report + workflow_run_id
Human gate         -> explicit disposition (approve / request changes) before workflow continues
```

A runtime permission prompt and a reported blocked outcome are distinct signals. Neither PTY exit nor idle output implies task completion; completion is driven by structured ACP turn completion and explicit Task reports/outcomes.

## Crate Boundaries

Workspace packages use the `canban-` prefix in `Cargo.toml`, while directory names under `crates/` omit the prefix (e.g., `canban-scheduler` lives in `crates/scheduler`).

| Component | Cargo package | Directory | Responsibility |
| --- | --- | --- | --- |
| AppServer | `canban-app-server` | `crates/app-server` | Shared RPC operations, composition, lifecycle, and routing to domain crates |
| ACP | `canban-acp` | `crates/acp` | 100% ACP protocol client, session lifecycle, streaming turns, and tool/permission bridging |
| Bots | `canban-bots` | `crates/bots` | Layer 1 Bot definitions, slugs, cross-bot trust routing, and WASM-safe channel/binding/pairing DTOs |
| Bot Connector | `canban-bot-connector` | `crates/bot-connector` | Native outbound-only external messaging transports (Telegram, Discord, Slack, Feishu), deterministic inbound routing/policy, and formatting/chunking |
| Chat | `canban-chat` | `crates/chat` | Bot chat threads, messages, streaming turns, and task-scoped conversations |
| CLI | `canban-cli` | `crates/cli` | Thin CLI adapter (`canban`) and headless `canban serve` / `canband` entry points |
| Client | `canban-client` | `crates/client` | Shared async client (`AppClient` / transport-agnostic RPC client) for desktop, CLI, and web |
| Context | `canban-context` | `crates/context` | Notes, resources, attachments, and captured execution context |
| Exec | `canban-exec` | `crates/exec` | Deterministic child-process and CLI probing abstraction (all subprocess launches route here) |
| GitHub | `canban-github` | `crates/github` | GitHub repository/issue/PR integration and authentication |
| iOS | `canban-ios` | `crates/ios` | Native iOS platform host bindings |
| Kanban | `canban-kanban` | `crates/kanban` | Projects, Boards, Tasks (cards), columns, labels, priorities, and timing attributes |
| MCP | `canban-mcp` | `crates/mcp` | Model Context Protocol integration for agent tools |
| Notifications | `canban-notifications` | `crates/notifications` | Durable notifications, reminders, and attention routing |
| Profiler | `canban-profiler` | `crates/profiler` | Memory and performance profiling instrumentation |
| PTY | `canban-pty` | `crates/pty` | Embedded PTY lifecycle and `libghostty-vt` terminal backing for manual `>_ Shell` and script steps |
| Runtimes | `canban-runtimes` | `crates/runtimes` | ACP runtime catalog (`agy`, `codex`, `pi`, custom ACP runtimes), model/effort detection, and execution modes |
| Scheduler | `canban-scheduler` | `crates/scheduler` | Admission, priority ordering, cron/timed triggers, and concurrency budgets |
| Sim (DST) | `canban-sim` | `crates/sim` | Deterministic Simulation Testing harness, chaos runner, failpoints, oracles, and regression corpus |
| Storage | `canban-storage` | `crates/storage` | SQLite persistence, migrations, and managed file/attachment I/O |
| Sync | `canban-sync` | `crates/sync` | Offline 3-way sync and snapshot reconciliation across hosts and clients |
| Terminal | `canban-terminal` | `crates/terminal` | `libghostty-vt` view model, transport-agnostic `PtyTransport`, and platform renderer without domain dependencies |
| Themes | `canban-themes` | `crates/themes` | Color palettes and theme definitions |
| Timeline | `canban-timeline` | `crates/timeline` | Durable Task history, comments, reports, and paginated history queries |
| Transport | `canban-transport` | `crates/transport` | Local Unix socket and remote `Noise_XX` + `yamux/1` TCP transport |
| Types | `canban-types` | `crates/types` | Narrow shared boundary types: IDs, RPC payloads, events, and action DTOs |
| UI | `canban-ui` | `crates/ui` | Product UI library, screens/presenters, `UiBackend` boundary, and desktop host |
| UI Kit | `canban-ui-kit` | `crates/ui-kit` | Design tokens and reusable NSH controls; zero domain or AppServer dependencies |
| Updater | `canban-updater` | `crates/updater` | `DESKTOP_API` compatibility checks, release discovery, and local backend activation |
| Usage | `canban-usage` | `crates/usage` | Token, cost, and runtime usage accounting for Insights |
| Web | `canban-web` | `crates/web` | HTTP/WebSocket server hosting the Mobile Web App (PWA) and web RPC bridge |
| Web App | `canban-web-app` | `crates/web-app` | Mobile Web App (PWA) frontend compiled to WebAssembly |
| Workflow Engine | `canban-workflow-engine` | `crates/workflow-engine` | `schema: 14` YAML workflow validation, sequential migrations, stage/job/approval interpretation, and FIFO merge queue |
| Workspaces | `canban-workspaces` | `crates/workspaces` | Git/worktree preparation and reuse, diff/commit/merge operations, and Task archiving |

## Acyclic Dependency Rule

Runtime control flows contain feedback loops (for example: column transition -> Workflow Engine -> Scheduler -> ACP execution -> Workflow Engine -> column transition), but Cargo dependencies must remain strictly acyclic:

```text
canban-ui / canban-web-app -> canban-client -> canban-types
canban-ui-kit              -> nsh-base / nsh-core (no domain or AppServer deps)

canban-app-server
  +-- canban-kanban
  +-- canban-workflow-engine
  +-- canban-scheduler
  +-- canban-acp / canban-runtimes / canban-pty
  +-- canban-bots / canban-bot-connector / canban-chat
  +-- canban-context / canban-timeline / canban-notifications / canban-usage
  +-- canban-workspaces / canban-github / canban-storage / canban-sync / canban-transport
  +-- all domain crates -> canban-types (never back to canban-app-server or canban-ui)
```

Domain crates do not import `canban-app-server` or `canban-ui`. Workflow Engine and Scheduler communicate via typed events and actions wired by `canban-app-server`.

## Events and Timing Ownership

AppServer commits state transitions and canonical durable event facts in the same SQLite transaction. Advisory change channels wake subscribed clients and consumers; recovery always reconciles from durable checkpoints. See [Events and Notifications](product/events-and-notifications.md).

Timing responsibilities are split by domain:
- **Kanban** persists Task-level timing fields (reminders, due metadata).
- **Scheduler** owns deterministic clock waiting, cron schedules, and due-time readiness (always driven by injected `Clock`, never stray wall-clock sleeps).
- **Workflow Engine** interprets and applies workflow actions when triggers fire.
- **Notifications** delivers internal and channel-routed alerts.

All backend, sync, client, scheduler, workflow, and protocol behavior is verified through Deterministic Simulation Testing in `crates/sim`; see [DST Architecture](dst.md) and [Implementation Status](implementation.md).
