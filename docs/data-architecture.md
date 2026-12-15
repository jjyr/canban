# Data Architecture

Canban stores application state in a single per-instance home directory (`~/.canban/` by default, or `CANBAN_HOME` / branch-scoped dev homes) using one SQLite WAL database for structured state and managed filesystem directories for large artifacts, attachments, and `zstd`-compressed Task archives.

## Storage Boundary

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

A single database simplifies global scheduling, cross-Project queries, notifications, and atomic state + event commits. UI clients and Agents always go through AppServer RPCs rather than writing SQLite directly.

## SQLite WAL and Transaction Rules

`canban.sqlite` runs in `PRAGMA journal_mode=WAL` so readers never block writers. Keep write transactions short: perform ACP I/O, Git subprocesses, file writes, and archive compression outside SQLite write transactions. Never delete `-wal` or `-shm` sidecar files while the database is open.

State transitions and canonical event facts commit in the same transaction. In-memory broadcast channels only wake subscribers after commit; recovery always reconciles from durable SQLite tables and cursors.

## Data Ownership

| Data | Durable Owner | Representation |
| --- | --- | --- |
| Projects, Boards, Tasks (Cards), columns, timing | `canban-kanban` | Relational rows, immutable 8-char hex IDs, Project-local monotonic numbers, `revision` |
| Bots, chat threads, messages, channel bindings | `canban-bots` / `canban-chat` | Relational rows + Bot directories under `~/.canban/bots/<bot_id>/` |
| Workflows (`schema: 14`) & immutable revisions | `canban-workflow-engine` | `workflow_templates`, `workflow_sources`, `workflow_revisions` (SQLite-only; no YAML mirror files) |
| Workflow runs, cron schedules & merge batches | `canban-workflow-engine` / `canban-scheduler` | `workflow_runs` (nullable `card_id`), `schedule_states`, `scheduled_runs` (50-row cap), `merge_batches` |
| Durable events, subscriptions & deliveries | `canban-app-server` / `canban-timeline` | Event journal, `event_subscriptions`, `event_deliveries`, `source_observations` |
| Read cursors & notifications | `canban-notifications` | `card_reads` (monotonic per-Task Timeline sequence) |
| Activity & usage metrics | `canban-usage` / Insights | `activity_segments` (400-day retention) |
| Encrypted secrets & channel credentials | `canban-storage` (Vault) | `XChaCha20-Poly1305` encrypted rows with `<home>/vault.key` |
| Descriptions, comments, reports, attachments | `canban-context` / `canban-timeline` | Short text in SQLite; images, prompts, and reports as managed files published atomically before DB commit |
| GitHub remote bodies, lists & diffs | `canban-github` | Disposable memory + file cache under `<home>/cache/github/` (never stored in business SQLite tables) |
| Repository files & Git worktrees | Git / `canban-workspaces` | Paths and Git refs tracked in SQLite; working trees on disk under `<home>/worktrees/` |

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

## Compressed Task Archives

Archiving a Task builds a verified, checksummed `tar+zstd` package (`manifest.json`, `records.json`, and Task-owned attachments/reports) before publishing its archive index and removing redundant expanded files. Structured SQLite lookup/history rows remain online so archived Tasks stay searchable and readable on demand.

Clean managed worktrees are removed after preserving their commit under `refs/canban/cards/<card-id>`; dirty worktrees are retained with a notice. Restoring a Task expands its archived files and restores active status without implicitly scheduling work.

## Migrations and Backups

- **SQLite migrations:** Paired transactional `up` / `down` steps (`crates/storage`). Release installation uses transactional rollback on failed `up` and reverse-order `down` on failed candidate boot; local installed-App activation snapshots before upgrading pending schemas. See [Releases & Updates](updates.md#migration-authoring-rules).
- **Workflow YAML migrations:** Sequential in-memory and startup upgrades in `crates/workflow-engine/src/migrations.rs` (`BASELINE = 1`, `CURRENT = 14`). See [Workflow Engine](product/workflow-engine.md).
- **Backups:** Use SQLite's online backup API or copy while `AppServer` is stopped (never copy only `canban.sqlite` while WAL sidecars are active).
