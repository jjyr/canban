# Bot Autopilot

Bot Autopilot is a per-project autonomous execution loop owned by `AppServer`. It watches durable project events, wakes a bound Bot in a dedicated project thread to advance the Kanban queue, and enforces kernel-level safety limits independently of LLM output.

## Mental Model & Separation of Concerns

| Mechanism | Scope | Trigger | Owns |
| --- | --- | --- | --- |
| **Project Autopilot** | One per project (`project_autopilots`) | Durable `event_journal` cursor + trailing-edge debounce | Queue-level triage, dispatch, and pacing in `thread:autopilot:<project_id>` |
| **Per-Card Workflows** | One run per card (`workflow_runs`) | Stage transitions, manual trigger, or Autopilot/Bot dispatch | Deterministic step graphs, gates, worktrees, and merge batches for a single card |
| **Recurring Bot Schedules** | Global or scoped cron/interval (`schedules`) | Deterministic `Clock` timer/cron | Periodic maintenance or reporting turns on a fixed schedule |

- **Dedicated thread & Bot binding:** Every project Autopilot runs in `thread:autopilot:<project_id>` bound to any enabled `Global` or `Specialist` Bot (default: `main`). `BotScope::Project` is retired and rejected by the kernel.
- **State machine:** `Off` → `Running` → `Draining` (finishes active cards, schedules no new wakeups, then settles to `Off`) or `Paused` (halts wakeups with an explicit `pause_reason` and `pause_summary` until resumed or stopped). All transitions increment a monotonic `revision`.

## Quick Start & UI Controls

### Desktop (`canban-ui`)

- **Board top bar:** `SplitActionButton` / status pill shows live Autopilot state and opens the Autopilot Popover to set the optional goal, choose the bound Bot, adjust the per-run card cap, and trigger `Start`, `Pause`, `Drain`, `Resume`, or `Stop`.
- **Paused banner:** When `Paused`, the Board renders a single-line `accent_rail_row` with the pause summary and direct resume/dismiss actions.
- **Board cards:** Cards actively driven by a running workflow, card thread, or terminal display a 2px live execution rail and active step indicator.
- **Sidebar:** Projects display a live Autopilot status dot alongside a pinned `Autopilot` thread entry under the project.
- **Chat surface:** Viewing `thread:autopilot:<project_id>` mirrors Autopilot status and controls in the Chat top bar; cross-thread updates render as a generic Bot `RichEmbed` (`kind: "autopilot"`).

### Mobile WebUI (390px)

- **Entry points:** Accessible from the Board `stage_strip` and `ProjectPicker`.
- **Active strip:** When Autopilot is active or paused, a 44px `accent_rail_row` strip displays live status and opens `MobileSheet::Autopilot` on tap.
- **Control sheet:** `MobileSheet::Autopilot` hosts the full control surface (goal, Bot binding, per-run card cap, and lifecycle actions).
- **Chats:** The project's `Autopilot` thread is pinned in the Chats list for direct observation and human steering.

## Two-Tier `Autopilot card cap` Inheritance

The shipped-card limit for a run is resolved deterministically by `effective_autopilot_card_cap(global, project_override, run_override)` (`crates/types/src/lib.rs`), where `0` (or a blank input in UI) means **Unlimited** (`None`):

1. **Global Settings → Scheduling (`scheduler.autopilot_card_cap`):** Workspace default (`5`).
2. **Project Settings override (`project.autopilot_card_cap`):** `None` inherits the global default; `Some(0)` sets Unlimited; `Some(n)` overrides global for that project.
3. **Per-run direct numeric input (`card_cap` on `autopilot.start` / `autopilot.update`):** Overrides project and global settings for the active run (`0` = Unlimited; `null` on `autopilot.update` re-inherits project/global).

## Event-Driven Wakeup, Circuit Breakers & Safety

### Event-Driven Wakeup & Debounce Coalescing

`AppServer::pump_autopilots` advances each active Autopilot's persisted `event_cursor` through `event_journal`:

- **High-signal filtering:** Watches completion, failure, and gate events (`review.merged`, `card.resolved`, `card.reopened`, `review.merge_failed`, `review.merge_conflict`, `review.batch_test_failed`, `review.upstream_sync_failed`, `review.batch_evicted`, `workflow.{failed,completed,waiting_for_human,approved,circuit_breaker_tripped,stopped}`, `github.pr_{merged,delivered}`). Ignores `card.updated` and `autopilot.*` self-events.
- **3s / 15s trailing-edge debounce:** New high-signal events schedule a wakeup `3s` out (`AUTOPILOT_DEBOUNCE_MS = 3_000`), capped at `15s` from the first buffered event (`AUTOPILOT_MAX_DEBOUNCE_WAIT_MS = 15_000`). Up to 20 coalesced event lines are attached to the wakeup prompt, and a new turn is never spawned while `thread:autopilot:<project_id>` already has an active turn.

### Kernel Circuit Breakers

Before firing a wakeup and after every completed Autopilot turn, `evaluate_circuit_breakers` enforces five kernel-level guards independently of LLM output:

1. **Queue / Goal Complete (`GoalComplete` / `QueueEmpty`):** Pauses when zero actionable cards and zero active tasks remain (`GoalComplete` if `shipped_count > 0`, otherwise `QueueEmpty`).
2. **Card Cap Reached (`CardCapReached`):** Pauses once `shipped_count >= card_cap`.
3. **Max Wakeups Reached (`MaxWakeupsReached`):** Pauses once `wakeup_count >= max_wakeups` (default `25`).
4. **Consecutive Failures (`ConsecutiveFailures`):** Pauses after `3` consecutive failure events or failed turns (counter resets on any shipped event or `autopilot.resume`).
5. **Idle / Blocked Guard (`IdleNoProgress` / `WaitingForHuman`):** Pauses after `2` consecutive idle turns with zero active tasks, or when all actionable cards are blocked waiting for human approval. Calling `canban_autopilot_checkpoint` with `action: "wait"` when zero tasks are actually running is rejected by the kernel and pauses with `IdleNoProgress`.

Additionally, disabling or deleting the bound Bot immediately pauses any active Autopilot with `BotUnavailable`.

### Restart Safety & Human Steer Absorption

- **Restart safety (`reconcile_startup_autopilots`):** On server startup, `Off` and `Paused` clear stale debounce buffers and are never auto-woken; `Draining` with zero active card runs settles cleanly to `Off`; `Running` preserves its durable `event_cursor` without spawning duplicate runs.
- **Human steer absorption (`on_autopilot_thread_human_message`):** Sending or steering a human message in `thread:autopilot:<project_id>` clears buffered pending events and advances `event_cursor` to the current highwater so the human turn absorbs them. Human messages **never** auto-transition `Paused` or `Off` into `Running`.

## Control RPCs & MCP Tools

### Control RPCs

All mutating RPCs accept an optional `expected_revision` for optimistic concurrency control and return `{ "autopilot": ProjectAutopilot, "revision": u64 }`.

| RPC Method | Parameters | Behavior |
| --- | --- | --- |
| `autopilot.status` | `project_id?` | Returns `{ autopilot }` for one project or `{ autopilots }` across all projects |
| `autopilot.start` | `project_id`, `bot_id?`, `goal?`, `card_cap?`, `max_wakeups?`, `expected_revision?` | Initializes counters, anchors `event_cursor` to highwater, transitions to `Running`, and queues immediate wakeup |
| `autopilot.pause` | `project_id`, `summary?`, `expected_revision?` | Transitions to `Paused` (`UserPaused`) and clears pending wakeups |
| `autopilot.drain` | `project_id`, `expected_revision?` | Transitions to `Draining` (or immediately `Off` if no cards or autopilot turn are active) |
| `autopilot.resume` | `project_id`, `expected_revision?` | Re-validates bound Bot, resets failure/idle counters, anchors `event_cursor`, and queues immediate wakeup |
| `autopilot.stop` | `project_id`, `expected_revision?` | Transitions to `Off`, clears pause state and pending wakeups |
| `autopilot.update` | `project_id`, `bot_id?`, `goal?`, `card_cap?`, `max_wakeups?`, `pause_acknowledged?`, `expected_revision?` | Updates live configuration or acknowledges a pause banner without changing lifecycle status |

### MCP Tools

| Tool | Domain | Parameters | Behavior |
| --- | --- | --- | --- |
| `canban_autopilot_status` | `Read` | `project_id?` | Inspects Autopilot state for one project or all projects |
| `canban_autopilot_checkpoint` | `Dispatch` | `project_id`, `action` (`wait` \| `pause`), `reason?`, `summary?` | Reports cycle progress; kernel verifies real running tasks before accepting `wait` |
| `canban_autopilot_control` | `Dispatch` (`high_risk_write`) | `project_id`, `action` (`start` \| `pause` \| `drain` \| `resume` \| `stop`), `goal?`, `bot_id?`, `card_cap?`, `summary?` | Lifecycle control over project Autopilot from an authorized Bot |

## Code-of-Truth Pointers

- **Kernel, RPCs, debounce & circuit breakers:** [`crates/app-server/src/autopilot.rs`](../crates/app-server/src/autopilot.rs)
- **Persistence (`project_autopilots`):** [`crates/storage/src/autopilots.rs`](../crates/storage/src/autopilots.rs)
- **Shared types & cap inheritance:** [`crates/types/src/lib.rs`](../crates/types/src/lib.rs)
- **MCP tool schemas:** [`crates/app-server/src/mcp.rs`](../crates/app-server/src/mcp.rs)
- **Desktop & Mobile UI controls:** [`crates/ui/src/autopilot.rs`](../crates/ui/src/autopilot.rs)
- **DST lifecycle coverage:** [`crates/sim/src/scenarios/bot_autopilot_lifecycle.rs`](../crates/sim/src/scenarios/bot_autopilot_lifecycle.rs)
