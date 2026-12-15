# Events, Subscriptions, Timeline, and Notifications

This is the canonical contract for Canban's durable event journal, subscription dispatcher, Task Timeline projection, reminder/sound rules, and global Activity & Notifications popover.

## Facts, Subscriptions, and Execution

An event records a committed fact. A subscription selects facts and targets an internal consumer or workflow entry. Workflow Engine interprets configured actions; Scheduler admits Agent execution. An event alone does not authorize Agent launch, human approval, or GitHub publication.

```text
UI / CLI operations     GitHub observations      Agent reports
          +--------------------+---------------------+
                               |
                  validate and commit product facts
                               |
                    durable event journal (SQLite)
                               |
                    in-memory wake-up notification
                               |
                       subscription dispatcher
                               |
                    durable delivery / entry intent
                               |
              +----------------+----------------+
              |                |                |
          Timeline        Notifications     Workflow Engine
                                                |
                                  Task action / wait / Agent request
                                                             |
                                                         Scheduler
```

State tables remain authoritative; the durable journal supports history and reactions without requiring full event-sourcing rebuilds. Transient UI invalidation and raw terminal streams stay outside the durable journal.

## Event Envelope and Local Catalog

Each durable event carries:
- **ID / type / schema version**: immutable identity and typed payload (unknown variants are preserved on read and never executed).
- **Journal offset**: transactional consumption order within one AppServer home (never wall-clock order).
- **Subject & IDs**: Task, GitHub Issue/PR, workflow run, or repository (`project_id` and `card_id` are empty for unbound repository events).
- **Task sequence**: monotonic local Task history order.
- **Actor / origin & causation**: validated local caller or attributed remote `github:<login>`, local/GitHub/workflow provenance, and `workflow_run_id` / step / request / attempt causality.

Local event families:
- **Membership**: `card.created`, `card.restored`, `card.removed`, `card.archived`.
- **Content**: `card.content_changed` (changed fields and revisions).
- **Column**: `card.stage_changed` (canonical fact; `card.column_entered` and `card.column_left` are subscription views over it, never competing duplicate records). Same-column reorder is neither enter nor leave; restore does not implicitly trigger column workflows unless explicitly subscribed.
- **Comments & resources**: `comment.created`, `comment.replied`, `comment.updated`, `comment.deleted`, plus typed resource references (notes, tasks, files, URLs, images, attachments).
- **Execution & workflow**: queued, started, reported, failed, uncertain, approval requested/resolved, and attention/notification events.

## GitHub Source Events and Loop Suppression

- **Canonical naming & actor**: Issue and PR observations use a single canonical taxonomy (`github.issue.opened`, `github.issue.comment_created`, `github.pr.comment_created`, `github.pr.review_submitted`, `github.pr.head_changed`, etc.) with `actor = "github:<login>"`.
- **Body-free payloads**: Durable GitHub events carry lightweight metadata (repository, object kind/number, event IDs, actor, `self_action`, changed-field evidence, related-Task links) without embedding remote prose bodies, preserving the [disposable-cache contract](../github-workspace.md).
- **Repository-scoped cardless matching**: Unbound repository events keep `project_id = ""` and `card_id = ""`. Project workflow rules targeting `github.*` bind `selector.repository` from `project.github.repository`.
- **Durable baseline watermarks**: Repository polling runs even when Card `intake` is `off` if active `github.*` subscriptions exist. Each repository maintains a durable baseline watermark in `source_observations` so objects with `created_at >= baseline` emit `opened`, while pre-existing objects emit `discovered`.
- **Cross-GitHub loop suppression**: Combines `selector.exclude_self` with receipt-tracked remote IDs (`comment_id` and `review_id` recorded in `source_observations` whenever Canban publishes a comment or review) so Canban-originated writes never re-trigger workflows.

## Transactions and Delivery

1. **Producer transaction**: Updates authoritative state and appends the canonical fact atomically, then sends an advisory wake-up.
2. **Dispatcher transaction**: Matches the event against active subscription revisions, persists unique delivery / workflow entry intent (atomically queuing cardless `WorkflowRun`s with `card_id: None` when applicable), and advances the dispatch cursor.
3. **Consumer transaction**: Applies local effects/checkpoints and acknowledges delivery atomically.

Delivery is at-least-once with idempotent consumers and bounded retry backoff. Dropped wake-up signals cannot lose committed work because startup and recovery scans reconcile pending deliveries. Rule edits record a new revision/offset boundary so rules never apply retroactively.

## Unified Task Timeline

Task detail presents human/Agent narrative comments, structured reports, resource references, and semantic milestone badges along one continuous vertical spine, collapsing runs of consecutive routine milestones into `+N earlier` disclosure pills.

- Comments carry stable IDs, revisions, Markdown bodies, typed resource references, and structured `@mention` targets. Edits preserve revisions without redelivering old mentions; deletions retain tombstones.
- Pasted images and large report bodies are stored as managed files under `<CANBAN_HOME>/projects/<pid>/tasks/<number>/` and committed only when durably written.
- GitHub discussion activity can display alongside local history from disposable cache without permanently mirroring remote prose into SQLite.

## Reminders, Durable Read Cursor, and Sound Delivery

`canban-notifications` computes unified reminder counts and audible events:

- **Counts**: Projects count **Tasks with reminders**; each Task counts deduplicated unread Agent updates (`comment.replied` and final `execution.reported`) plus unresolved user actions (human gates, permission waits, blocked/failed runs). Reading clears the unread flag; pending actions clear only when resolved.
- **Durable read cursor (`card_reads`)**: Monotonic per-Task Timeline sequence updated via `notifications.read` / `notifications.read_all` after foreground viewport visibility dwell. Opening a Task above unread replies or while inactive never marks them read; Agent execution contexts are rejected.
- **Audible notifications (`canban-notifications::sound_items`)**: Uses a bundled 240ms chime (650ms batching, local to the viewing client, persisted in `config/desktop.json`). Sounds play only for four categories—staying silent on routine automated stage transitions and transient `idle`/`done` pauses:
  1. **Human intervention & `@agent` replies**: permission/input waits, human approval gates, `blocked`/`backlog` reports, explicit `@agent` replies, and 1-hour unreported automatic stalls (`UNREPORTED_IDLE_ALERT_MS`).
  2. **Agent failures**: `failed` reports, unreported exits, missing sessions, runtime errors, and uncertain deliveries.
  3. **Merge failures / paused deliveries**: `review.merge_failed`, `review.upstream_sync_failed`, and exhausted conflict retries.
  4. **Completed background merges**: automated Queue Merge (`review.merged` by `system`) and remote GitHub PR merge reconciliation (manual user-initiated merges rely on UI toast feedback).

## Global Activity & Notifications Popover (`Command+I`)

Cross-Project execution visibility and human intervention live in the persistent **top-right Activity & Notifications pill** (`⚡ N · ● M`) in the 42-point window chrome across every screen (`Chats`, `Board`, `Task`, `Git`, `Schedules`, `Insights`, `Settings`).

- Clicking the pill or pressing `Command+I` opens a right-anchored popover with optional Project filtering (`All` or per-Project) and sections: **`Needs you`**, **`Updates`**, **`Running`**, **`Queued`**, and collapsible **`Idle`** / **`Closed`**.
- `Running` tracks all active Canban-managed ACP Agents (Task, Workflow, Merge, Scheduled, and Bot Chat sessions).
- Each row leads with a semantic icon tile (`ShieldAlert`, `CircleHelp`, `CirclePause`, `Eye`, `GitMerge`, `TriangleAlert`, `MessageSquare`, `Check`) and offers 1-step navigation (**Open Chats →**, **Task →**, **Review →**, **Merge**, **✓ Read**, **✓ Read all**).
- While open, Escape or clicking outside dismisses the popover and restores focus; underlying `>_ Shell` keyboard input is gated so shortcuts never leak to a live shell PTY.
