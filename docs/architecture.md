# Canban Architecture & Data Storage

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
       Projects & Tasks     schema: 15 YAML engine     admission & priority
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
      100% ACP agents & Merge Agent             libghostty-vt for >_ Shell & scripts
```

`canban-app-server` composes domain crates and owns their transactional and runtime boundaries. It has no dependency on NSH, AppKit, or UI handles. All AI agents (including Bots, Task Agents, and Merge Agents) execute over **100% ACP** (`canban-acp`). Direct shell access (`>_ Shell` in the Right Workbench) and `uses: script` workflow steps run on embedded `canban-pty` (`libghostty-vt`) with zero external PTY daemon required.

## Process and Persistence Boundaries

Desktop startup connects to `canban serve` or starts it as a separate process. Closing the UI preserves background scheduling, active ACP sessions, and bot connectors. A single-owner lock (`server.lock`) protects each Canban home.

Canban stores application state in a single per-instance home directory (`~/.canban/` by default, or `CANBAN_HOME` / branch-scoped dev homes) using one SQLite WAL database for structured state and managed filesystem directories for large artifacts, attachments, and `zstd`-compressed Task archives.

```text
Desktop UI (NSH) / Mobile Web App (PWA) / CLI
                     |
                AppServer RPC
                     |
        domain crates own rules & operations
                     |
          shared storage boundary (canban-storage)
                     |
      +--------------+--------------+--------------+
      |                             |              |
canban.sqlite (WAL)           managed files   disposable caches
  current records             images/reports   cache/github/{gh,app}/
  durable event journal       bot dirs         (evictable, never archived)
  workflow revisions          zstd archives
  encrypted Vault secrets

Project directories & Git worktrees: code lives on disk outside SQLite
```

A single database simplifies global scheduling, cross-Project queries, notifications, and atomic state + event commits. UI clients and Agents always go through AppServer RPCs rather than writing SQLite directly. Git worktree and branch operations execute on the host where the workspace lives. See [Multi-Host & Offline Sync](multi-host-and-sync.md).

## Home Directory Layout

```text
~/.canban/                        (mode 0700)
  server-id                       stable server identity
  app.sock                        local Unix socket (mode 0600)
  server.lock / server.log        single-owner lock & logs
  noise.key                       server X25519 Noise_XX static key
  vault.key                       XChaCha20-Poly1305 Vault master key
  authorized_devices.json         paired client X25519 public keys
  canban.sqlite                   SQLite WAL database (+ -wal / -shm)
  config/
    agents.json                   runtime/scheduler config
    desktop.json                  UI preferences (theme, filters, sounds)
    hosts.json                    remote canband host registry
    server.json                   server listener & Tailscale WhoIs settings
  credentials/
    github.json                   optional canban-app OAuth tokens (0700/0600)
  bots/<bot-id>/                  Layer 1 Bot instructions & workspace files
  projects/<pid>/cards/<number>/  managed attachments, prompts, reports, script logs
  archives/<pid>/<number>/        checksummed tar+zstd Task archives
  worktrees/<dir>-<pid4>/         managed Git worktrees & _merge_queue
  cache/github/{gh,app}/          disposable GitHub response caches
```

Files are published via temporary file + fsync + atomic rename before committing SQLite references. Operation receipts (`operations` table) enforce `request_key` idempotency across retries and crashes.

## SQLite WAL, Data Ownership & Archives

`canban.sqlite` runs in `PRAGMA journal_mode=WAL` so readers never block writers. Keep write transactions short: perform ACP I/O, Git subprocesses, file writes, and archive compression outside SQLite write transactions. Never delete `-wal` or `-shm` sidecar files while the database is open.

State transitions and canonical event facts commit in the same transaction. In-memory broadcast channels only wake subscribers after commit; recovery always reconciles from durable SQLite tables and cursors.

| Data | Durable Owner | Representation |
| --- | --- | --- |
| Projects, Boards, Tasks (Cards), columns, timing | `canban-kanban` | Relational rows, immutable 8-char hex IDs, Project-local monotonic numbers, `revision` |
| Bots, chat threads, messages, channel bindings | `canban-bots` / `canban-chat` | Relational rows + Bot directories under `~/.canban/bots/<bot_id>/` |
| Workflows (`schema: 15`) & immutable revisions | `canban-workflow-engine` | `workflow_templates`, `workflow_sources`, `workflow_revisions` (SQLite-only; no YAML mirror files) |
| Workflow runs, cron schedules & merge batches | `canban-workflow-engine` / `canban-scheduler` | `workflow_runs` (nullable `card_id`), `schedule_states`, `scheduled_runs` (50-row cap), `merge_batches` |
| Durable events, subscriptions & deliveries | `canban-app-server` / `canban-timeline` | Event journal, `event_subscriptions`, `event_deliveries`, `source_observations` |
| Read cursors & notifications | `canban-notifications` | `card_reads` (monotonic per-Task Timeline sequence) |
| Activity & usage metrics | `canban-usage` / Insights | `activity_segments`, `token_usage` (400-day retention) |
| Encrypted secrets & channel credentials | `canban-storage` (Vault) | `XChaCha20-Poly1305` encrypted rows with `<home>/vault.key` |
| Descriptions, comments, reports, attachments | `canban-context` / `canban-timeline` | Short text in SQLite; images, prompts, and reports as managed files published atomically before DB commit |
| GitHub remote bodies, lists & diffs | `canban-github` | Disposable memory + file cache under `<home>/cache/github/` (never stored in business SQLite tables) |
| Repository files & Git worktrees | Git / `canban-workspaces` | Paths and Git refs tracked in SQLite; working trees on disk under `<home>/worktrees/` |

### Compressed Task Archives & Backups

- **Task archives:** Archiving a Task builds a verified, checksummed `tar+zstd` package (`manifest.json`, `records.json`, and Task-owned attachments/reports) before publishing its archive index and removing redundant expanded files. Structured SQLite lookup/history rows remain online so archived Tasks stay searchable and readable on demand. Clean managed worktrees are removed after preserving their commit under `refs/canban/cards/<card-id>`; dirty worktrees are retained with a notice. Restoring expands archived files and restores active status without implicitly scheduling work.
- **SQLite migrations:** Paired transactional `up` / `down` steps (`crates/storage/src/migrations.rs`). See [Releases & Updates](updates.md#migration-authoring-rules).
- **Workflow YAML migrations:** Sequential upgrades in `crates/workflow-engine/src/migrations.rs` (`BASELINE = 1`, `CURRENT = 15`). See [Workflow Engine](workflow-engine.md).
- **Backups:** Use SQLite's online backup API or copy while `AppServer` is stopped (never copy only `canban.sqlite` while WAL sidecars are active).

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
| Client | `canban-client` | `crates/client` | Shared async client (`SingleHostSession` / `MultiHostClient`) for desktop, CLI, and web |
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
| Workflow Engine | `canban-workflow-engine` | `crates/workflow-engine` | `schema: 15` YAML workflow validation, sequential migrations, stage/job/approval interpretation, and FIFO merge queue |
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

AppServer commits state transitions and canonical durable event facts in the same SQLite transaction. Advisory change channels wake subscribed clients and consumers; recovery always reconciles from durable checkpoints. See [Events and Notifications](events-and-notifications.md).

Timing responsibilities are split by domain:
- **Kanban** persists Task-level timing fields (reminders, due metadata).
- **Scheduler** owns deterministic clock waiting, cron schedules, and due-time readiness (always driven by injected `Clock`, never stray wall-clock sleeps).
- **Workflow Engine** interprets and applies workflow actions when triggers fire.
- **Notifications** delivers internal and channel-routed alerts.

All backend, sync, client, scheduler, workflow, and protocol behavior is verified through Deterministic Simulation Testing in `crates/sim`; see [DST Architecture](dst.md).
