# Unified Workflow Engine, Scheduling, and Delivery

This is the canonical product and engineering contract for Canban's Workflow Engine (`schema: 16`), Visual Studio, Scheduler admission, workspace/worktree lifecycle, and code delivery (FIFO Batch Merge Queue and manual Review/Merge). [Events and Notifications](events-and-notifications.md) owns the durable event journal and trigger delivery.

## Core Design Principles

1. **Single source of truth and one runtime:** Declarative YAML stored in SQLite (`workflow_sources` + immutable `workflow_revisions`) is the sole workflow definition and authoring model (`schema: 15`, sequentially migrated via `crates/workflow-engine/src/migrations.rs`). Manual YAML edits, Visual Studio edits, and **Edit with agent** submissions all pass through the same schema validation, optimistic concurrency revision checks, and transactional publication path.
2. **Unified `WorkflowRun` & thin `ScheduledRun`:** Every workflow execution—Task-bound runs, cardless GitHub event runs (`script -> condition -> agent` with `$CANBAN_OUTPUT`), and cardless scheduled runs—executes as a first-class **`WorkflowRun`** (`card_id: Option<String>`, optional `trigger_event_id`) in `canban-workflow-engine`. Task-only steps (`card.move`, `approval`, `deliver`, `admit`) require `card_id`, while `script`, `condition`, `agent`, `notify`, and `complete` run identically with or without a Task. `ScheduledRun` is the thin cron firing, overlap (`skip` / `queue` / `allow`), and bounded 50-row audit ledger pointing to `workflow_run_id`.
3. **Graph-derived, non-destructive Visual Studio:** Visual Studio renders one Stage lane per Board column directly from the active YAML graph (`canban_workflow_engine::stages`). Structural edits (add/move/disable/delete steps, set Stage exits, add/rename/reorder/remove columns) splice only the affected edges while preserving custom columns, custom steps, prompts, and rework/branch references.
4. **Independent axes of Task state:**
   - **Board column** (`Backlog` / `Develop` / `Review` or custom YAML `columns`): business position.
   - **Workflow progress**: active `WorkflowRun` step and visit checkpoint.
   - **Scheduler / execution state**: `Queued`, `Starting`, `Active`, `Input needed`, `Failed`, `Unknown`.
   - **Human gate / outcome**: `Awaiting approval`, `Approved`, `Changes requested`, `Merged`.
   - **Archive**: `Active` vs `Archived`.
5. **Pragmatic default flow:**
   - **Backlog (quiet intake):** Entering Backlog does not automatically run an Agent by default. Optional **Backlog Auto-Analyze** and **Backlog Auto-Start Develop** (Immediate or When Agent Free via `uses: admit`) can be enabled in Studio or YAML.
   - **Develop (automated implementation):** Entering Develop runs an ACP implementation step in an isolated managed worktree and moves the Task to `Review`.
   - **Review (Queue Merge & upstream sync):** By default Review enters **Queue Merge (`deliver:review`, `sync_upstream: true`)**, integrating clean worktrees onto the target branch and syncing upstream. Teams can switch to **Manual Review** (`approval:review`) or **Merge Only (Local)** (`sync_upstream: false`). Untrusted external PRs (`card.source_trust == "external_pr"`) route to human approval by default.
6. **100% ACP AI execution & embedded PTY scripts:** All AI agents (including Task agents and Merge Batch conflict resolution) execute over **100% ACP** (`canban-acp`). `uses: agent` and `uses: deliver` accept optional mutually exclusive `bot` or `runtime` fields, defaulting to the host's `default_acp_agent`. `uses: script` steps and manual `>_ Shell` sessions run on embedded `canban-pty` (`libghostty-vt`).
7. **Explicit completion & frozen revisions:** Only an Agent's bound CLI `completed` report (or structured turn outcome) advances its owning step. Each `WorkflowRun` and queued `EventDelivery` captures the published definition revision at creation so publishing new YAML never mutates in-flight runs.

## Project, Board, and Worktree Lifecycle

A Project owns a stable identity, execution host/directory, Board columns, SQLite workflow sources/revisions, durable event subscriptions, and Tasks (Cards, each with an immutable internal ID and monotonically increasing Project-local number).

```yaml
workspace:
  create_worktree: true
  base_branch: main
  sync_base: true
  remote: origin
```

- **Preparation & base sync:** When a Task prepares a Git worktree (`create_worktree: true`), Canban optionally fetches and fast-forwards `base_branch` (`sync_base: true`) if clean, then allocates `<directory-name>-<project-id-4>/<task-number>` (e.g., branch `canban-4e5r/42`, path `<execution-home>/worktrees/canban-4e5r/42`). Collisions select matching numeric suffixes (`42-2`, `42-3`) using exclusive directory reservation and atomic Git ref creation. Divergence, dirty checked-out bases, or fetch failures pause safely instead of rebasing or discarding edits. Non-Git projects disable `create_worktree` and `sync_base`.
- **Reuse across stages:** The managed worktree is reused across Develop, Review, and rework—never recreated per step.
- **Standalone managed worktrees:** `canban-workspaces` also supports standalone Project worktrees (`worktree.create`, `worktree.status`, `worktree.promote`, `worktree.remove`) that can be promoted into Tasks without moving files.

## YAML Language (`schema: 15`)

YAML 1.2 parsing uses `serde_yaml_ng` with `deny_unknown_fields`. Duplicate keys, unknown fields, specifying both `bot` and `runtime` together, missing step targets, undeclared columns, and automatic cycles fail validation before publication.

```yaml
schema: 15
id: delivery:example
name: Development
enabled: true
env:
  CI: "true"
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  develop:
    event: card.column_entered
    start_at: agent:develop
    match:
      column: develop
  review:
    event: card.column_entered
    start_at: script:check
    match:
      column: review
steps:
  - id: agent:develop
    name: Implement
    uses: agent
    next: move:develop
  - id: move:develop
    name: Move to Review
    uses: card.move
    with:
      column: $next
    next: $entry
  - id: script:check
    name: Run checks
    run: |
      cargo check --workspace
      echo "gate=ok" >> "$CANBAN_OUTPUT"
    on_failure: agent:develop
    next: condition:external_pr
  - id: condition:external_pr
    name: External PR check
    uses: condition
    with:
      pointer: /card/source_trust
      equals: external_pr
      then: approval:review
      otherwise: deliver:review
  - id: deliver:review
    name: Queue merge
    uses: deliver
    with:
      sync_upstream: true
    next: __end
    on_changes_requested: agent:develop
  - id: approval:review
    name: Human approval
    uses: approval
    with:
      title: External PR; human approval is required before merging
    next: __end
    on_changes_requested: agent:develop
  - id: __end
    uses: complete
workspace:
  create_worktree: true
  sync_base: true
  remote: origin
max_steps: 100
```

### Stages, Disabled Steps, and Relative Moves

- `stage: <column>` records the Stage lane a step belongs to (inferred from column entry rules when omitted).
- `enabled: false` skips a step at compile time without breaking `next`, rework, or branch references.
- `card.move` accepts `column: $next` and `next: $entry` so reordering or inserting columns preserves Stage transitions.
- Removing a column moves its active Tasks to the first column (`card.stage_changed`, reason `column_removed`). Deleting a step currently executing in an active run marks it `stop_after_step`.

### Supported Step Types

| `uses` | Arguments and Behavior |
| --- | --- |
| `agent` | Runs an ACP agent step (`canban-acp` + `canban-runtimes`), supporting optional mutually exclusive `bot` (enabled Bot slug/ID) or `runtime` (direct runtime ID, defaulting to the host's `default_acp_agent`), `instruction` (built-in default prompt when omitted), and `env`. Injects merged workflow/step/`$CANBAN_ENV` variables. |
| `script` (or `run:`) | Runs a shell/interpreter script (`bash -eo pipefail` default, `sh -e` fallback, `zsh`, `python3`, etc.) via embedded `canban-pty` without consuming `scheduler.max_agents` slots. Supports `working_directory`, `timeout_minutes`/`timeout_seconds`, `continue_on_error`, `env`, `on_failure` (at most 1 automatic fallback before pausing in `waiting_approval`), `$CANBAN_ENV`, and `$CANBAN_OUTPUT`. |
| `card.move` | Moves the Task to `column` (or `$next`) with `origin: "workflow"`, continuing the active run without duplicate column-entry triggers. |
| `condition` | Evaluates a JSON `pointer` into `{inputs, outputs, card}` against `equals`, branching to `then` or `otherwise`. Supports `max_reworks` (`0..=50`, or inherited from top-level `max_reworks`) to cut bounded rework loops; pauses in `waiting_approval` Human Gate once exhausted. |
| `parallel` | Read-only adversarial fan-out (`mode: read_only`, `1..=8` branches with mutually exclusive `bot` or `runtime`, `failure_policy: allow_partial \| fail_fast`, `min_quorum`, `timeout_seconds`, `publish_draft`). Runs isolated ephemeral ACP turns guarded by argv-only `ReadOnlyPermissionGuard` and `WorktreeFingerprint`, merges findings deterministically into `review-draft:{cid}`, and aggregates verdict/counts in `$CANBAN_OUTPUT`. |
| `approval` | Pauses in `waiting_approval` and sets `Card.human_gate` with `title` and optional `on_changes_requested` rework target. |
| `deliver` | Enters the Project's FIFO Batch Merge Queue (`waiting_delivery`). Supports optional mutually exclusive `bot` or `runtime` conflict-resolution target (defaulting to the host's `default_acp_agent`), `strategy` (`rebase` default \| `squash` \| `merge`), `target_branch`, `sync_upstream` (default `true`), `batch_size` (`1..=50`, default `5`), `test_command`, `max_conflict_attempts` (default `3`), and `on_changes_requested`. |
| `admit` | Enters `waiting_capacity`; supports `agent_slot` (wait for a free global Agent slot) and `max_ready` (`1..=100`, cap ready Tasks in the column). |
| `notify` | Appends a `workflow.notification` Timeline event with `message`. |
| `complete` | Terminal node ending the `WorkflowRun` as `completed`. |

### Environment Variables, Secrets, and Trust Boundaries

Environment merging applies in ascending precedence:
1. Trust-scoped host environment + built-in `CANBAN_*` context (`CANBAN_CLI`, `CANBAN_HOME`, `CANBAN_ENDPOINT`, `CANBAN_PROJECT`, `CANBAN_PROJECT_DIR`, `CANBAN_WORKSPACE`, `CANBAN_CARD`, `CARD_ID`, `CANBAN_CARD_TITLE`, `CANBAN_BRANCH`, `CANBAN_BASE_BRANCH`, `CANBAN_SOURCE_TRUST`, `CANBAN_WORKFLOW`, `CANBAN_RUN_ID`, `CANBAN_STEP_ID`, `CANBAN_STAGE`, `CANBAN_RUN_DIR`, plus GitHub context and `$CANBAN_ENV` / `$CANBAN_OUTPUT` in scripts).
2. Workflow top-level `env` and decrypted `XChaCha20-Poly1305` Vault secrets referenced by the workflow.
3. Dynamic exports from earlier scripts' `$CANBAN_ENV`.
4. Step-level `env`.

Trust-scoped host environment policy:
- **Interactive Workbench `>_ Shell` & trusted AppServer actions**: unrestricted login shell / AppServer credentials.
- **Unattended `agent` / `script` steps on `local` or `collaborator` trust**: inherit filtered host environment when Host Settings is `Inherit` (excluding `DYLD_*`, `LD_PRELOAD`, `CANBAN_*`, `GIT_*`, etc.), or minimal `PATH`-only when set to `Minimal`.
- **Unattended steps on `external_pr` or untrusted external GitHub events**: default to **minimal / `PATH`-only** host environment to prevent secret exfiltration.

## Scheduler, Capacity, and Human Gates

`canban-scheduler` owns global concurrency admission, depth-first priority, `admit` gates, and cron/timer readiness (always driven by an injected `Clock`):

- **Global budget (`scheduler.max_agents`, default 8):** Shared across all Boards in a Canban home (`config/agents.json` / `scheduler.configure`). Lowering the limit leaves running Agents alive; new launches wait until active slots drop below the limit.
- **Depth-first priority:** Later template stages win over earlier stages across Boards; equal depth uses FIFO enqueue order.
- **Workflow `admit` gates:** Before each dispatch, `canban_scheduler::admissions` evaluates `waiting_capacity` runs in Board position order, respecting `agent_slot` and `max_ready`.
- **Persistent human approval (`Card.human_gate`):** `approval` steps, blocked/failed reports, held deliveries, and uncertain recoveries pause automatic progression across restarts. Notifications, comments, or Agent completions never clear a human gate; only explicit human `workflow.decide` (`approve` / `rework`) or `card.continue` advances it. Agent execution tokens are rejected on human-only endpoints.

## FIFO Batch Merge Queue and Manual Review Delivery

### Automated Queue Merge (`deliver`)

1. Eligible `waiting_delivery` runs drain in strict FIFO order (`inputs.queued_at`), grouping up to `batch_size` compatible queue-head Tasks (`target_branch`, `strategy`, `sync_upstream`, `test_command`) into `<home>/worktrees/<project-ns>/_merge_queue` with zero artificial wait delay.
2. Each batch commits clean Task worktrees, integrates them onto `target_branch` via `strategy` (`rebase` default, `squash`, or `--first-parent` `merge`), and—when `test_command` is set—runs it once against the integrated batch worktree.
3. Clean batches fast-forward the Project target branch once and push once (if `sync_upstream: true` and a remote exists) without spawning a conflict-resolution session.
4. On conflict or batch test failure, AppServer persists a `MergeBatch` (`merge-queue:<pid>:<short_id>`) with an ACP chat thread (`MergeBatch.thread_id`), writes Git safety refs `refs/canban/batch/<short_id>/{target,card-<N>}`, transitions participating runs to `waiting_batch`, and dispatches a single Project-scoped **ACP Merge Agent** session (or the `deliver` step's configured `bot` / `runtime`) in `_merge_queue`. It resolves in place or evicts incompatible Tasks via `canban batch report --state completed --evict <number>`, after which the remaining batch re-verifies once and lands.
5. Per-Task **Hold auto-merge** (`card.hold_auto_merge`), dirty target checkouts, or upstream push failures (`review.upstream_sync_failed`) pause safely in `waiting_approval`.

### Manual Review, Quick Merge, and Retry Contract

- **Diff & Review (`review.preview` / `review.merge`):** `review.preview` is read-only and returns an immutable preview token fingerprinting target HEAD, Task HEAD, working changes, and Task revision. `review.merge` requires `request_key`, `revision`, and `token` (plus optional `strategy`: `rebase` | `squash` | `merge`), persists delivery intent before Git effects, and returns `merged`, `failed`, or `unknown` with strict idempotency.
- **Quick Merge:** Active local-delivery Tasks expose a one-click **Merge** action in the Task header that runs `review.preview` and immediately calls `review.merge` (prompting only on non-blocking warnings such as an active Agent run).
- **Local-timezone next-day auto-archive:** Merged and resolved Tasks remain visible on the Board for the remainder of the local calendar day and auto-archive on the next local calendar day once no active Agent, workflow run, human gate, or dirty worktree remains. Archiving preserves `refs/canban/cards/<card-id>` and removes clean managed worktrees.

## Visual Studio, Edit with Agent, and Reusable Templates

- **Storage:** All workflow definitions live in SQLite (`workflow_templates`, `workflow_sources`, `workflow_revisions`, `workflow_runs`, `scheduled_runs`, `event_subscriptions`, `event_deliveries`, `configuration_sessions`).
- **Global default & copying:** **Set as default** (`workflow.default.set`) saves a Project's workflow collection as `workflow_templates` (`id = "default"`) for new Projects; `project.create` supports `workflow_mode`: `"default"`, `"builtin"`, or `"project"`.
- **Edit with agent:** Opens or resumes a Project-owned ACP configuration conversation (`workflow.prompt` / `configuration.open`) that inspects the schema and active YAML, presents an overview, and publishes changes via `workflow.check` / `workflow.apply`.

## Key RPC and CLI Operations

| Operation | Purpose |
| --- | --- |
| `workflow.schema` / `.sources` / `.check` / `.apply` | Discover schema, read/validate/publish YAML collections atomically |
| `workflow.default.get` / `.set` / `.reset` | Manage global default workflow template for new Projects |
| `workflow.list` / `.get` / `.runs` / `.run` / `.step.output` | Inspect immutable revision history, active/historical `WorkflowRun`s, and full on-demand step `$CANBAN_OUTPUT` / branch details |
| `workflow.start` / `.decide` / `.replay` / `.deliver` / `.stop` | Start runs, submit human approval/rework (including `grant_reworks`), safely replay failed/paused steps, retry Queue Merge, or cancel runs |
| `batch.bind` / `batch.report` | Bind ACP Merge Agent (`MergeBatch.thread_id`) and report resolution or `--evict` |
| `card.hold_auto_merge` / `card.continue` | Toggle auto-merge hold or approve/continue a human gate |
| `review.preview` / `review.merge` | Read-only diff preview token and idempotent local merge |
| `schedule.list` / `.runs` / `.trigger` / `.toggle` | Inspect and control cron schedules and bounded run history |
| `scheduler.status` / `.configure` | Inspect slot usage and update `scheduler.max_agents` |
| `event.list` / `subscription.*` | Durable journal pagination and trigger subscription management |

## Migrations and Verification

Linear YAML schema migrations live in `crates/workflow-engine/src/migrations.rs` (`BASELINE = 1`, `CURRENT = 16`). `source::parse`, `workflow.apply`, and `AppServer` startup automatically upgrade older supported YAML revisions to `CURRENT` while keeping historical revisions immutable and in-flight runs pinned to their captured revision.

Verification is driven by `canban-sim` (`workflow_faults`, `review_and_events`, `merge_queue`, `chaos`) and retained `mise run test` suites.
