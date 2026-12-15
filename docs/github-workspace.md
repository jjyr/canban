# GitHub Workspace, Authentication, and Disposable Cache

This is the canonical contract for GitHub authentication, source Tasks (Cards), repository synchronization, remote browsing/review, and disposable response caching.

## Navigation and Account Access

Account and access controls live in **`Settings → GitHub Account & access`** (reachable via Settings or Command Palette), while per-Project repository linking, synchronization status, and Issue/PR intake live on the Board header and Project repository settings.

- The Board header exposes an icon-only synchronization action next to the GitHub icon. Clock, rotating refresh (respecting reduced motion), warning, and pause icons show queued, running, failed/partial, and paused states; tooltips display repository, last success, additions, and errors. Clicking it queues a manual sync without opening settings.
- Clicking the Board header's GitHub icon opens the selected Project's repository and sync rules, showing a connected dot when a repository source is bound.
- Canban automatically inspects a Project's Git remote (`workflow.workspace.remote`, defaulting to `origin`, or a unique `github.com` remote) on Project creation, work-location updates, startup/background reconciliation, and post-sign-in checks. When a signed-in `gh` CLI or GitHub App account can resolve the repository, Canban auto-binds `Project.github` with both Open Issue intake (`intake`) and Open PR intake (`pr_intake`) defaulting to `off`. Manually disconnecting records `github_disconnected` so background reconciliation will not re-link until explicitly reconnected.

### Authentication: `gh` CLI Primary + Optional `canban-app` Fallback

- **GitHub CLI (`gh`) is the primary transport and authorization path.** When a signed-in `gh` CLI account is available, repository browsing, notifications, intake, and explicit API actions prefer `gh api` without extracting or copying its credentials.
- **Canban GitHub App (`canban-app`)** (`jjyr/canban-app`, App ID `5671006`, public Client ID `Iv23li1ImpryrkMbQjKF`, Device Flow, any-account installation, no webhook, no embedded Client Secret) remains available as an optional fallback when `gh` CLI is not signed in or an explicit App connection is configured.
- Notifications use `gh` CLI authorization. When both `gh` CLI and GitHub App are configured, their account logins must match. A failed API action never silently switches accounts.
- **Token lifecycle**: AppServer owns device-code polling, token refresh, and API requests; UI, execution hosts, and Agent contexts never receive API tokens. App credentials persist in `<CANBAN_HOME>/credentials/github.json` (directory `0700`, file `0600`, atomic replacement + fsync on refresh rotation, excluded from Git and archives). Expiring user tokens rotate via `grant_type=refresh_token` without a Client Secret.
- Git push continues to use the Git credentials on the saved execution host.

## Crate Boundaries and Operations

- `canban-github` owns `gh` CLI / API transport, protocol models, optional App Device Flow fallback, credentials, and disposable response caching. It has no Card workflow, SQLite, or UI policy.
- `canban-kanban::github` owns Project bindings, intake rules, source uniqueness, local exclusions/restoration, and delivery policy.
- `canban-app-server` wires lifetimes, background sync workers, and operations to storage, workspaces, and workflows.

Key RPC operations:

| Method | Purpose |
| --- | --- |
| `github.cli.status` / `github.auth.*` | Verify `gh` account or manage optional App Device Flow |
| `project.github` / `github.source.disconnect` | Bind, configure, or disconnect a Project repository source |
| `github.sync.request` / `github.sync` | Queue asynchronous sync (or synchronous compatibility sync) |
| `github.browse` / `github.detail` | Fetch a remote notification, Issue/PR list, or detail/diff/review/check page |
| `github.item.add` | Add or restore an Issue/PR source Task in a connected Project |
| `github.reference.add` / `.remove` | Edit local typed Issue/PR/commit URL references |
| `github.context` | Read current source context for a bound Task |
| `github.remote.comment` / `.update` / `.delete` / `.reply` / `.review` | Explicit receipt-backed remote publication and edits |
| `github.notification.read` / `.done` | Mark notifications read or done |
| `github.cache.status` / `.clear` | Inspect or clear disposable response caches |

## Task Ownership, References, and Local Removal

Tasks (Cards) carry Local, GitHub Issue, or GitHub PR content. Each source Task has one stable repository/object identity separate from its local number, and each Project owns at most one source Task per remote object. Source title, body, and state are cache-backed projections; local instructions, stage, execution history, and human decisions remain local.

- **Source vs Reference vs Delivery PR**: Source Issue/PR defines a GitHub Task's identity. Explicit Issue/PR/commit URL references supply supporting context and leave a Local Task local. A Delivery PR identifies code delivery for a Task and is excluded from duplicate automatic PR intake.
- **Unified Add Form**: Defaults to Local, with GitHub Issue and GitHub PR tabs. Search/select/preview precede creation; closed sources remain manually addable. Switching kind never overwrites local prose with remote content.
- **Local Removal & Restoration**: Removing a source Task is local-only and records an exclusion so automatic sync will not recreate it. Explicit restoration preserves the Task ID/number, local instructions, and execution/delivery history. Active or uncertain execution prevents removal. Archive is a separate lifecycle operation.

## Intake, Asynchronous Sync, and Collaborator Rules

- **Issue intake**: `off`, all Open Issues, or collaborator-authored Open Issues.
- **PR intake**: `off`, all Open PRs, collaborators, assigned to me, authored by me, or Review requested from me.
- Author and Label filters narrow new intake (author matching is case-insensitive; collaborator checks use GitHub user IDs; labels within a group are OR; distinct groups are AND). Draft PR inclusion is explicit.
- **Collaborator lookup**: Uses `GET /repos/{owner}/{repo}/collaborators` (cached complete list, matching by user ID). Access errors must never be treated as an empty list or negative membership; transient failures retain cached membership and surface an error.
- **Backlog-only intake**: Automatic intake creates Backlog Tasks without launching an Agent or worktree. Changing rules never ejects existing Tasks. Turning intake off keeps already-tracked sources refreshed. Pause stops automatic sync while manual sync and browsing still work.
- **Workflow event reactions**: Durable [event subscriptions](product/events-and-notifications.md) can react to source-bound Task creation and Issue/PR observations to trigger [Workflow Engine](product/workflow-engine.md) runs. When a linked Project has active `github.*` subscriptions, background polling scans repository-level endpoints (`/issues?since=...` excluding PRs, and `/issues/comments?since=...`) even when `intake` is `off`. Durable baseline watermarks live in `source_observations` so `opened` fires only when `created_at >= baseline`, while pre-existing objects emit `discovered`. Cross-GitHub feedback loops are suppressed via `exclude_self` and receipt-tracked remote `comment_id` / `review_id` entries.
- **Asynchronous sync**: `github.sync.request` queues a Project and returns immediately. Two background workers run independently of warm browsing-query refresh, coalescing same-generation requests and fencing stale results. Issue and PR stages run independently; last-success advances only when the complete run succeeds. Ephemeral `Snapshot.github_sync` status is merged across hosts.
- **Delivery merge**: Closing an Issue or merging a plain related PR does not move or archive a Task. A confirmed delivery merge records a local delivery receipt; merged Tasks remain visible on the Board until the next local calendar day before auto-archiving (or can be archived manually).

## Remote Lists, PR Review Workspace, and Automated Review Publishing

- Lists use remote filtering and pagination (50/page for notifications; 30/page for Issue/PR search and detail collections) with `Link`-header pagination and no fabricated page counts. Changing a filter resets to page 1; first-page refresh invalidates sibling cached pages with per-query epochs fencing late responses.
- The common detail view offers **Overview** and **Discussion**; PRs add **Files changed**, **Reviews**, **Review threads**, and **Checks**. Viewing a PR does not create or modify a local checkout. PR file pages are cached under both comparison SHAs; moving comparisons are rejected rather than cached under the wrong head.
- Every remote comment exposes an external **GitHub ↗** button on its header, with own-comment **Edit comment** and **Delete comment…** inside a `⋯` popup menu. Remote writes retain an idempotency intent/receipt keyed by request key; replaying a receipt never republishes. Remote discussion never invokes local `comment.add` or schedules an Agent.
- **Decoupled automated PR review publishing**: Automated PR review workflows keep `@reviewer` writing a local draft (`review_draft.json`) without direct remote write privileges. An optional post-review `script` step invokes `canban review publish` (with optional `--event-override COMMENT`), calling step-authorized `github.remote.review` through `github_action_gate` and clearing `review-draft:{cid}` on success.

## Disposable Cache Implementation

Provider-side response caching uses ordinary files and bounded in-memory maps under `<CANBAN_HOME>/cache/github/app/` and `<CANBAN_HOME>/cache/github/gh/`.

- Cache keys include host, authorization source/account, and complete request identity (never tokens). Files store a response envelope (body, `Link`, `ETag`, `Last-Modified`, poll interval, last validation time) via atomic temp-file replacement with restricted permissions. Corrupt entries act as misses. Cache files are excluded from Task archives.
- **No short freshness TTL**: Cache hits are immediately usable. Explicit refresh, the ~120s background worker, and successful remote actions update entries and bump a cache revision over the standard AppClient state channel. Notification requests respect `X-Poll-Interval`. Recently visited queries are kept in `cache/github/queries.json` for warm refresh.
- Conditional reads use `ETag`/`Last-Modified` (`304` retains body and updates validation time). Concurrent identical requests coalesce via a per-key gate. Account/cache generations fence late writes.
- Bounds per transport: 32 MiB in-memory (LRU), 256 MiB on disk (oldest eviction), 4 MiB max response body. Clearing cache preserves Tasks, bindings, rules, local history, and delivery receipts.

## Unified Board Filters and Large Project Performance

The Board uses one compact filter bar (`Type`, `Author`, `Tags`, `More`) persisted atomically in `config/desktop.json` per desktop account and host-qualified Project. `Mine` stores a relative mode matching the active GitHub login (or local creator when signed out).

For large linked Projects, Board filtering borrows the active identity and shared source index, mounts only viewport rows plus overscan (keeping lifted/focused rows mounted), and batches sync reconciliation at most 64 source changes per SQLite transaction so the Store lock is released between batches.

Validation is covered by `canban-sim` (`github_sync`, `workflow_faults`, `review_and_events`, `chaos`) and retained `mise run test` suites.
