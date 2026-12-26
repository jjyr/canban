---
name: canban
description: "Operate Canban tasks (Kanban cards), workflows, comments, reviews, and execution outcomes through the injected CANBAN_CLI or MCP tools."
---

# Canban CLI & MCP Skill

Canban tracks each **task** as a card on the board (CLI subcommand `task` / `card`, RPC namespace `card.*`, MCP tools `canban_list_tasks`, `canban_get_task`, `canban_create_task`, `canban_update_task`). When talking to users, always refer to tracked work items as **tasks** (not "cards").

Canban injects `CANBAN_CLI` and task environment variables when launching an ACP Agent session on a task or Project. Use `"$CANBAN_CLI"` (or the equivalent Canban MCP tools when attached) for all Canban mutations and queries.

## Guardrails

1. **Check environment first**: Before running task-scoped CLI commands, verify Canban injected a live session:
   ```sh
   test -n "${CANBAN_CLI:-}" && test -n "${CANBAN_ENDPOINT:-}"
   ```
   If unset, you are outside a Canban-launched session (or pass `--home` / `--endpoint` explicitly when asked).
2. **Always use current environment variables**: Use `"$CANBAN_CLI"`, `"$CANBAN_ENDPOINT"`, `"$CANBAN_CARD"`, `"$CANBAN_PROJECT"`, and `"$CANBAN_RUN_DIR"` from the current process environment. Never copy stale values from earlier turns.
3. **Never touch storage directly**: Never read or edit `canban.sqlite` directly, and do not archive tasks unless explicitly asked.
4. **Keep scratch and Markdown payloads outside Git**: Write report and body files under `"${CANBAN_RUN_DIR:-/tmp}"` (for example `"$CANBAN_RUN_DIR/report.md"`), never inside the repository worktree.

## Injected Environment

| Variable | Purpose |
| --- | --- |
| `CANBAN_CLI` | Absolute path to the matching `canban` executable (or remote bridge wrapper). |
| `CANBAN_ENDPOINT` | AppServer Unix socket path (or `spool:...` on remote execution hosts). |
| `CANBAN_HOME` | Active Canban application home directory. |
| `CANBAN_CARD` | Short task number (for example `42`), injected into task-scoped runs. |
| `CARD_ID` | Internal task ID, injected alongside `CANBAN_CARD`. |
| `CANBAN_PROJECT` | Active Project ID (CLI commands also infer the Project from a git repository or worktree CWD when omitted). |
| `CANBAN_RUN_DIR` | Scratch directory outside the repository worktree for Markdown payloads. |
| `CANBAN_SCHEDULE_RUN_ID` | Scheduled run ID (`scheduled:<project_id>:<short_id>`), injected into cardless scheduled runs. |
| `CANBAN_SCHEDULE_ID` | Parent schedule state ID (`schedule:<project_id>:<workflow_id>:<rule_id>`), injected into cardless scheduled runs. |

## MCP Tools (Task & Bot Operations)

When Canban MCP tools are available in an ACP session, prefer them for routine queries and delegation:
- `canban_list_tasks` / `canban_get_task` — list or inspect tasks (explicitly request needed fields; default responses are compact).
- `canban_create_task` / `canban_update_task` — create a new task on a Project Board or update an existing task's title/body/stage.
- `canban_get_diff`, `canban_post_message`, `canban_ask_user`, `canban_report_outcome`, `canban_batch_report`, `canban_workflow_check`, `canban_workflow_apply`, `canban_bot_schedule_*`, `canban_worktree_*`, `canban_pr_create`.

## Core Execution Commands

### Report task outcome

```sh
"$CANBAN_CLI" report \
  --state <completed|backlog|blocked|failed|working> \
  --message 'Concise one-line summary' \
  [--file "$CANBAN_RUN_DIR/report.md"]
```

- `completed`: Deliverable work is finished. For code tasks, stage and `git commit` deliverable changes on the task branch before reporting `completed` (do not `git push` unless instructed).
- `blocked`: Waiting on human clarification, credentials, or a design decision.
- `backlog`: Task is already implemented, obsolete, or not actionable right now; returns it to Backlog with your explanation.
- `failed`: Unrecoverable execution error.
- `working`: Optional interim progress update without finishing the assignment.

### Report batch merge queue outcome (`batch report`)

When running in a project `_merge_queue` Merge Agent session (`CANBAN_BATCH_ID` is injected):

```sh
"$CANBAN_CLI" batch report \
  --state <completed|blocked|failed|working> \
  --message 'Concise summary of batch resolution' \
  [--evict <CARD_NUMBER> ...] \
  [--file "$CANBAN_RUN_DIR/report.md"]
```

- Do not `git push` or modify the main checkout directly; Canban fast-forwards and pushes once on `completed`.
- Use repeatable `--evict <CARD_NUMBER>` only if you rebuilt `_merge_queue` cleanly from `refs/canban/batch/<short_id>/target` without those broken task(s) and verified tests on the remaining tasks.

### Inspect or update the current task (`task show` / `task update`)

```sh
"$CANBAN_CLI" task show
"$CANBAN_CLI" task show --fields number,title,body,stage,revision
"$CANBAN_CLI" task update [--title 'Updated title'] --file "$CANBAN_RUN_DIR/card.md"
```

### Stage local diff review comments (`review draft`)

When reviewing a task or GitHub PR, write line-specific findings and an overall summary as a **local unpublished review draft** (never publish directly to GitHub) so a human can inspect, edit, or publish them from the local Diff UI:

```sh
"$CANBAN_CLI" review draft --file "$CANBAN_RUN_DIR/review_draft.json"
```

Expected JSON schema for `review_draft.json`:

```json
{
  "summary": "Overall review summary...",
  "verdict": "comment",
  "comments": [
    {
      "path": "crates/scheduler/src/lib.rs",
      "line": 86,
      "side": "RIGHT",
      "snippet": "let _ = self.reconcile_slots();",
      "body": "Explain the issue and suggested fix..."
    }
  ]
}
```

- `verdict`: `"comment"` (default), `"approve"`, or `"request_changes"`.
- `side`: `"RIGHT"` (added or context line on the new file) or `"LEFT"` (deleted line on the old file).
- Use `"$CANBAN_CLI" review clear` to discard the local review draft for the current task.

## Efficient RPC & CLI Usage

CLI and RPC defaults are Agent-first: compact summaries, explicit `--fields` / `--full` expansion (mutually exclusive; `--human` only pretty-prints), keyset pagination on `card.list` / `timeline.list`, and idempotent `request_key` write receipts. See [`crates/cli/src/main.rs`](../../crates/cli/src/main.rs) and [`docs/development.md`](../../docs/development.md).

```sh
"$CANBAN_CLI" snapshot
"$CANBAN_CLI" status
"$CANBAN_CLI" call project.list '{}'
"$CANBAN_CLI" call card.list '{"project_id":"<PROJECT_ID>","stage":"backlog","limit":50}'
"$CANBAN_CLI" call card.get '{"card":<CARD_NUMBER>,"project_id":"<PROJECT_ID>","fields":["number","title","body","stage","revision"]}'
"$CANBAN_CLI" call timeline.list '{"card":<CARD_NUMBER>,"project_id":"<PROJECT_ID>","kinds":["comment.created","comment.updated"],"after_sequence":0,"limit":50}'
"$CANBAN_CLI" call review.preview '{"card":<CARD_NUMBER>,"project_id":"<PROJECT_ID>"}'
"$CANBAN_CLI" call comment.add '{"card":<CARD_NUMBER>,"project_id":"<PROJECT_ID>","body":"Progress update","mentions":[],"request_key":"comment-unique"}'
"$CANBAN_CLI" call card.create '{"project_id":"<PROJECT_ID>","title":"Follow-up task","body":"Details..."}'
```

## Authoring Workflows & Schedules (`schema: 15`)

Workflow definitions live in SQLite (`workflow_sources`), not Git files:

```sh
# Project-scoped workflow collection
"$CANBAN_CLI" workflow sources --project-id <PROJECT_ID>
"$CANBAN_CLI" workflow export --project-id <PROJECT_ID> --name development.yaml --output "$CANBAN_RUN_DIR/development.yaml"
"$CANBAN_CLI" workflow submit --project-id <PROJECT_ID> --revision <REVISION> --file "$CANBAN_RUN_DIR/development.yaml" --check
"$CANBAN_CLI" workflow submit --project-id <PROJECT_ID> --revision <REVISION> --file "$CANBAN_RUN_DIR/development.yaml"

# Global host-level workflow collection (`scope: global`, no Board columns or tasks)
"$CANBAN_CLI" workflow sources --global
"$CANBAN_CLI" workflow export --global --name cleanup.yaml --output "$CANBAN_RUN_DIR/cleanup.yaml"
"$CANBAN_CLI" workflow submit --global --revision <REVISION> --file "$CANBAN_RUN_DIR/cleanup.yaml"
```

### Scheduled Workflows (Cron Tasks)

Workflows support cron triggers (`schema: 15`) across two scopes (`scope: global` for host-level maintenance without Board columns, and `scope: project` for cardless or task-creating schedules). Missed ticks while offline are skipped.

#### 1. Script-First + On-Failure Agent Escalation

Starting with `uses: script` (or `run:`) consumes zero `scheduler.max_agents` slots when it exits `0`. Only when `on_failure` transitions into `uses: agent` does Canban start an ACP agent turn (defaulting to the host's `default_acp_agent`, or an optional mutually exclusive `bot` or `runtime` in `with:`), passing the failed exit code and output tail. Reporting `--state blocked` surfaces the run in **Needs you** for human follow-up.

```yaml
schema: 15
scope: global
id: global:worktree_gc
name: Worktree GC (7d)
on:
  schedule:
    - cron: "0 3 * * *"
      timezone: Local
      overlap: skip          # skip (default) | queue | allow
steps:
  - id: gc
    run: |
      "$CANBAN_CLI" worktree gc --merged-before 7d --fail-on-dirty --env-dirty DIRTY_WORKTREES
    on_failure: ask_agent
    next: finish
  - id: ask_agent
    uses: agent
    with:
      instruction: |
        Worktree cleanup found dirty or active worktrees ($DIRTY_WORKTREES).
        Inspect the affected paths and call `$CANBAN_CLI report --state blocked --message "..."`
        if human input is required, or clean safe items and report `--state completed`.
    next: finish
  - id: finish
    uses: complete
```

Inside a cardless scheduled Agent (`CANBAN_SCHEDULE_RUN_ID` is injected, `CANBAN_CARD` is unset; Global runs inject `CANBAN_SCOPE=global`), report your outcome with `"$CANBAN_CLI" report --state <completed|blocked|failed|working> --message '...'`.

#### 2. Task-Creating Mode (`scope: project` with `card:`)

```yaml
schema: 15
id: nightly_qa:example
name: Nightly QA
on:
  nightly:
    cron: "30 3 * * 1-5"
    timezone: UTC
    overlap: skip
    start_at: run_qa
    card:
      column: develop
      title: "Nightly QA ({{date}} #{{run_number}})"
      body: "Automated scheduled check for {{workflow}} ({{datetime}})."
steps:
  - id: run_qa
    uses: agent
    with:
      instruction: Run full integration suite and fix or report regressions.
    next: finish
  - id: finish
    uses: complete
```

Supported placeholders in `card.title` / `card.body`: `{{date}}`, `{{datetime}}`, `{{run_number}}`, `{{workflow}}`, `{{rule}}`. Supported `timezone` values: `Local` (default), `UTC`, fixed offsets (`+08:00`), or IANA names (`Asia/Shanghai`, `America/New_York`, etc.).

#### 3. Operating Schedules & Worktree GC via CLI

```sh
"$CANBAN_CLI" schedule list [--global]
"$CANBAN_CLI" schedule runs --global [--schedule-id <SCHEDULE_ID>] [--limit 20]
"$CANBAN_CLI" schedule create --global --name "Worktree GC" --cron "0 3 * * *" \
  --mode script_agent --script '"$CANBAN_CLI" worktree gc --merged-before 7d --fail-on-dirty --env-dirty DIRTY_WORKTREES' \
  --instruction "Inspect dirty worktrees and ask the user with --state blocked if needed."
"$CANBAN_CLI" schedule trigger --schedule-id <SCHEDULE_ID>
"$CANBAN_CLI" schedule toggle --schedule-id <SCHEDULE_ID> --off|--on
"$CANBAN_CLI" schedule delete --schedule-id <SCHEDULE_ID>
"$CANBAN_CLI" schedule artifact --schedule-run-id <RUN_ID> --path <REPORT_OR_OUTPUT_PATH>
"$CANBAN_CLI" worktree gc --merged-before 7d [--project-id <PROJECT_ID>] [--dry-run] [--fail-on-dirty] [--env-dirty DIRTY_WORKTREES]
```

## Exporting, Importing & Archiving Projects

Canban packages Projects as `*.canban.tar.zst` bundles for backup, cross-host migration, or cold archiving:

```sh
# Export active tasks, workflows, schedules, timeline, and artifacts (pass --include-archived for full history)
"$CANBAN_CLI" project export --project-id <PROJECT_ID_OR_NAME> --output /tmp/project.canban.tar.zst [--include-archived] [--overwrite]

# Import onto a target host pointing at its local repository directory
"$CANBAN_CLI" project import --file /tmp/project.canban.tar.zst --directory /path/to/repo [--name <OVERRIDE_NAME>] [--pause-github]

# Cold-archive / list / restore idle Projects
"$CANBAN_CLI" project archive --project-id <PROJECT_ID_OR_NAME>
"$CANBAN_CLI" project archived
"$CANBAN_CLI" project restore --project-id <PROJECT_ID_OR_NAME> [-d /path/to/repo] [--name <NAME>] [--resume-github]
```

- Project secrets (`vault_entries`) and Git repository checkouts/worktrees are omitted from bundles; inspect `missing_secrets`, `git_hints`, and `warnings` in the import receipt and sync the Git repo and any unpushed branches separately.
- Once verified on the target host, pause GitHub intake/schedules or archive the source Project to prevent duplicate polling.
