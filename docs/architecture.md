# Canban Architecture

```text
Desktop UI (canban-ui)    Mobile Web App (canban-web-app)    CLI / Bots (canban-cli)
          \                             |                              /
           +--------------- canban-client (MultiHostClient) ----------+
                                        |  local Unix socket / Noise_XX + yamux/1 TCP
                                        v
                            canban-app-server (AppServer)
                     RPC routing / transactions / durable events
                                        |
         +------------------------------+------------------------------+
         |                              |                              |
   Domain Crates                Runtime & I/O Crates            Storage & Sync
   kanban, workflow-engine,     acp, runtimes, pty, exec,       storage (SQLite WAL),
   scheduler, bots, chat,       bot-connector, github,          sync, transport,
   context, timeline, usage,    workspaces, mcp, web            updater
   notifications
```

## Process & Persistence Ownership (`~/.canban/`)

- **Standalone `AppServer`:** `canban serve` (local) or `canband` (remote Linux) owns SQLite, scheduling, ACP sessions, and bot connectors. Closing Desktop UI leaves background work running. A single-owner lock (`server.lock`) guards each home.
- **Single home directory (`~/.canban/` or `CANBAN_HOME`):**
  - `canban.sqlite` (`PRAGMA journal_mode=WAL`) stores structured records, workflow revisions, durable event journal, and `XChaCha20-Poly1305` Vault secrets (`vault.key`). Never write SQLite directly from UI or Agents; keep write transactions short (no ACP/Git/file I/O inside write transactions); never delete `-wal`/`-shm` sidecars while open.
  - Managed files (`bots/`, `projects/<pid>/cards/<number>/`, `archives/<pid>/<number>/` checksummed `tar+zstd`) are published via temp file + fsync + atomic rename before committing SQLite references.
  - Disposable caches (`cache/github/{gh,app}/`) are evictable and never archived.
  - Git repositories and managed worktrees (`worktrees/<dir>-<pid4>/`, including `_merge_queue`) live on disk outside SQLite on the host owning the workspace.
  - Transport & host state: `server-id`, `app.sock` (`0600`), `noise.key`, `authorized_devices.json`, `config/{agents,desktop,hosts,server}.json`, `credentials/github.json` (`0700`/`0600`).

## Bounded `Snapshot` & Non-Blocking Write-Receipt Contracts

- **Bounded `Snapshot` (`app.state`):** Keep `Snapshot` bounded to active projections (`card_summaries`, `reminders`, `sound_event_ids`); serve unbounded histories via paginated or on-demand RPCs (`timeline.list`, `insights.events`).
- **Transactional state + events:** State transitions and canonical durable event facts commit in the same SQLite transaction. In-memory broadcast channels (`app.subscribe`) are advisory wakeups; recovery reconciles from durable SQLite cursors.
- **Non-blocking mutations:** Mutation RPCs return a hydratable write receipt (with updated Card `revision`) without blocking on full workspace refreshes or slow upstream network I/O. Operation receipts enforce `request_key` idempotency across retries and crashes.
- **Timing & execution identity:** `canban-kanban` persists timing metadata; `canban-scheduler` owns deterministic `Clock` timers/cron; `canban-workflow-engine` interprets workflow actions; `canban-notifications` delivers alerts. Runs snapshot host/worktree/runtime config at launch; neither PTY exit nor idle output implies completion—completion requires structured ACP turn completion or explicit Task reports.

## Crate Boundaries (Code-of-Truth Pointers)

Cargo packages use `canban-<name>` in `crates/<name>/` (see root [`Cargo.toml`](../Cargo.toml)):

| Layer | Crates (directories under `crates/`) |
| --- | --- |
| Boundary & shared types | `types`, `exec` (all subprocesses/CLI probes), `themes` |
| Core server & persistence | `app-server`, `storage` ([`migrations.rs`](../crates/storage/src/migrations.rs)), `transport`, `sync`, `updater` ([`lib.rs`](../crates/updater/src/lib.rs)) |
| Workflow & domain | `kanban`, `workflow-engine` ([`migrations.rs`](../crates/workflow-engine/src/migrations.rs)), `scheduler`, `context`, `timeline`, `notifications`, `usage` |
| Agents, bots & workspaces | `acp`, `runtimes`, `pty`, `bots`, `bot-connector`, `chat`, `mcp`, `workspaces`, `github` |
| Clients & UI | `client`, `cli`, `ui-kit` ([`lib.rs`](../crates/ui-kit/src/lib.rs)), `ui`, `terminal`, `web`, `web-app`, `ios` |
| Verification & profiling | `sim` ([DST guide](dst.md)), `profiler` |

## Acyclic Dependency Rule

Runtime control flows loop via events and actions, but Cargo dependencies are strictly acyclic:

```text
canban-ui / canban-web-app  -> canban-client -> canban-types
canban-ui-kit               -> nsh-base / nsh-core (zero domain or AppServer deps)
canban-app-server           -> domain, runtime, storage, sync, transport crates
all domain crates           -> canban-types (never back to canban-app-server or canban-ui)
```

`canban-app-server` has zero dependency on NSH, AppKit, or UI handles. `canban-ui --no-default-features` stays free of server, SQLite, and subprocess crates (`local-host` feature gates desktop daemon/updater wiring; `pty-local` in `canban-terminal` gates local `canban-pty`).
