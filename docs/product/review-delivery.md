# Review and code delivery

Status: active product contract (reconciled 2026-12-10). By default, entering the `Review` column runs direct **Queue Merge** (`deliver:review`, `sync_upstream: true`) for trusted Cards, while manual human review, Diff inspection, and explicit commit/merge remain available for held Cards, external PRs, and workflows configured with `approval:review`. Review reports remain ordinary Card-owned Markdown reports.

## Default Queue Merge and human disposition

When a Card enters `Review` under the default workflow (`development.yaml`), trusted Cards proceed directly to **Queue Merge (`deliver:review`)** with `sync_upstream: true` (integrating clean worktrees onto the target branch and pushing upstream when a remote is configured). Untrusted external PRs (`source_trust == "external_pr"`), held Cards (`Hold auto-merge`), paused/conflicted deliveries, and workflows using **Manual Review** (`approval:review`) pause for human disposition.

From Card details choose **Review changes** (or open the right-hand Workbench `Diff` tab). Refresh the diff, read report/Timeline context, and choose one of these paths:

- Ask a configured Agent (Robot / ACP) through the existing Card composer. A live question is appended immediately; an exited conversation resumes cleanly.
- Return to Develop using the workflow stage action. Add feedback to the Card/comment first. The workflow schedules that stage with the existing profile conversation and a new invocation binding.
- Accept using **Accept · commit and merge**. This is a deliberate Git operation; merged Cards remain visible on the Board for the rest of the local calendar day and auto-archive on the next local calendar day (or can be archived manually).

### Quick merge from the Card header

Status: implemented 2026-11-13 (Card #22; user selected the one-click option and no Board-tile button).

The Card header shows **Merge** next to `Diff` / `Review` for an active local-delivery Card that has a worktree, no Local delivery receipt and no PR binding (effective delivery mode is not GitHub PR, and the Card is not a GitHub PR source). It is hidden on the Review page, whose own merge control remains, and on Board tiles.

Pressing it calls the read-only `review.preview` for the Project target branch without rendering the diff, then:

- `merge_allowed == false`: shows the preview reason as an operation error and changes nothing.
- A preview `warning` (for example a still-running or queued Card Agent): opens a confirmation dialog with the Card branch, target, changed-file count and warning. **Merge anyway** continues; **Cancel** does not merge.
- Otherwise: immediately calls `review.merge` with the preview token/revision and the default message `Canban #<number>: <title>`.

The merge is skipped if the Card revision changed while previewing. AppServer still revalidates the token, target cleanliness and conflicts, records the delivery receipt, and completes waiting delivery steps. The merged Card stays visible on the Board until the next local calendar day before auto-archiving (or can be archived manually). No RPC or schema changed. Gallery scenes: `card-quick-merge` and `card-quick-merge-warning`.

Project creation captures its current local branch as `target_branch`; callers can specify it explicitly. Review can choose another existing local branch. The Project checkout must already be on that target branch and clean. Canban does not silently switch branches, discard local edits, push, or publish a PR. Non-Git/unborn Projects or Cards without a separate Git worktree do not support this merge path.

The diff includes tracked changes since the merge base and untracked files. Acceptance includes the complete reviewed Card checkout, including untracked source files; there is no partial staging/hunk selector. The preview indicates truncation beyond 2 MiB; inspect the complete checkout in the right-hand Workbench `>_` Shell when truncated. Binary patches are represented as Git binary diffs.

## Execution boundary

```text
Refresh diff
   |
   +-> target HEAD + Card HEAD + working changes + Card revision
   |                      |
   |                immutable preview token
   v                      v
Human accepts -> persist unknown delivery intent / request key
                           |
                    revalidate preview
                           |
                    commit Card changes (if dirty)
                           |
       integrate into target via selected strategy:
         - rebase (default): rebase Card commits onto target HEAD (linear fast-forward)
         - squash: single squashed commit on target HEAD
         - merge: forward two-parent merge commit on target HEAD
                           |
             +-------------+------------------+
             |                                |
          conflict                          success
             |                                |
      retain in Card worktree        recheck clean/unchanged target
      target branch unchanged                 |
      route to @merger (Queue Merge)   fast-forward target checkout
      or attention + failure receipt          |
                                     Delivery + Timeline receipt
                                              |
                             Stay visible today -> auto-archive next local day
```

Delivery supports three local integration strategies (`MergeStrategy`, configured on the Workflow `deliver` step via `with.strategy` or selected per-merge in the Diff & Review workbench):

- `rebase` (**default**): Rebases the Card's commits linearly onto `target_branch` and fast-forwards the target checkout, preserving developer commit granularity and semantic commit messages without raw reverse merge commits (`Merge commit '<sha>' into ...`). If a custom commit message is explicitly typed for a single-commit Card, that commit's message is amended.
- `squash`: Integrates the net tree diff against `target_branch` as a single commit directly on `target_branch` (reusing a single commit's message, formatting a multi-commit summary under `Canban #<number>: <title>`, or using the reviewer's custom commit message).
- `merge`: Creates a forward two-parent semantic merge commit (`Merge card #<number>: <title>` or custom commit message) with `target_branch` as `--first-parent` and the Card commit history (excluding any reverse conflict-sync helper commit) as the second parent.

Across **all three strategies**, conflict handling is uniform: if Git integration fails due to textual conflicts, the target branch remains untouched, conflict state is materialized in the Card worktree (`rebase-merge` for `rebase`, `MERGE_HEAD` for `squash`/`merge`), and Queue Merge automatically dispatches `@merger` (up to `max_conflict_attempts`) before retrying delivery. Manual `review.merge` leaves the conflict in the Card worktree and surfaces attention.

Git readiness (`merge_allowed` and `reason`) governs whether a diff can be accepted. Active Card Agent work or queued/uncertain requests never disable `Merge` or `Publish PR`: `review.preview` exposes an informational `warning` only when an Agent run is still running/disconnected or when a Request is `queued`/`starting`/`unknown`. When a Robot (ACP) Agent session is `idle`, `done`, or `finished`, no warning is shown. Git hooks remain active; a hook changing the committed tree or leaving checkout edits stops delivery for inspection. Divergent non-conflicting target changes are integrated in the Card worktree first. Conflicts stay there; the Project source checkout is not left in a half-merged state. Resolve/abort them in the Workbench `>_` Shell, rerun validation and refresh the diff before another acceptance.

Runtime activity advisories use the shared Attempt lifecycle (`Attempt::agent_stopped`). A `continued` assignment is historical: its execution belongs to the subsequent assignment. Idle/completed Agent sessions are treated as stopped. Actively working/blocked sessions and `queued`/`starting`/`unknown` requests surface a non-blocking `warning` in Review while still permitting explicit human merge; preview token verification continues to reject stale diffs if files change concurrently.

Card and target changes are checked again, but Canban does not lock arbitrary external editors/Git commands. Profiles on one Card still share a worktree. Keep that checkout quiescent during acceptance. External Git hooks, permissions, identity/signing failures and concurrent source changes surface as attention; any created Card commit remains available for inspection. A global delivery mutex prevents two Canban merges from updating checkouts concurrently; it is not an Agent concurrency cap.

## API and retry contract

```sh
canban call review.preview '{"card_id":"CARD_ID","target_branch":"main"}'
canban call review.merge '{"card_id":"CARD_ID","revision":7,"target_branch":"main","strategy":"rebase","token":"PREVIEW_TOKEN","message":"Implement the reviewed task","request_key":"unique-acceptance-id"}'
```

`review.preview` is read-only. It returns revision, heads, target/source branch, worktree, file paths, patch, truncation/dirty/conflict flags, token, merge_allowed, reason and optional non-blocking warning. The token fingerprints full content/status/heads (including paused merge or rebase states) even if the displayed patch is truncated. A stale token or revision rejects acceptance before staging/committing.

`review.merge` requires the request key, revision and preview token, and accepts optional `strategy` (`"rebase"` | `"squash"` | `"merge"`, defaulting to the Project's active `deliver` step strategy or `"rebase"`) and `message_customized` (boolean). It returns `state: merged`, `failed` or `unknown`. Reusing a key with the identical payload returns its stored receipt before any Git action; changing its payload is a conflict. The intent is saved before Git effects. A crash/lost result can leave unknown; inspect the target and Card Git heads and Timeline before a new acceptance. There is no blind replay of an uncertain physical operation. The native UI clears the preview after a returned result, requiring a fresh inspection.

Success saves `Card.delivery` with target branch, commit, request key and merged timestamp. Timeline events are review.merge_started, review.merged or review.merge_failed. Failed operations request attention. Delivery metadata does not change the workflow stage immediately; the merged Card remains visible on the Board until next-day auto-archive (or manual Archive). Subsequent rework retains the earlier delivery as history until a newer successful acceptance replaces the Card's latest-delivery summary.

## Archive and remote PR merge

Card work uses a named branch plus worktree. A successful merge (Queue Merge `deliver`, manual `review.merge`, or `github.pr.merge`) clears the review gate, applies any configured completion steps, and records `Card.delivery` (`Merged` status).

**Local-timezone next-day auto-archive:** Resolved and merged Cards stay visible on the Board for the remainder of the **local calendar day** so the day's shipped work remains reviewable at a glance. Once the **next local calendar day** begins, Canban automatically archives eligible resolved Cards when no active Agent session, active workflow run, attention/human gate, or uncommitted worktree changes remain. Users can still archive a Card manually at any time.

When a delivery PR (`card.pull_request`) or a GitHub PR source Card (`CardContent::GitHubPr`) is merged directly on GitHub, Canban reconciles the remote merge state (`Card.delivery` + `Merged` badge), attempts a best-effort fast-forward of the local Project target branch when its checkout is clean (`sync_target`), and schedules the Card for the same **local-timezone next-day auto-archive** once no live Agent session or uncommitted worktree edits remain. Restoring an archived Card retains its `Merged` badge without re-archiving it automatically.

Archive packages Card-owned reports/context/replies/output and exported records with zstd. Clean managed worktrees are removed after retaining their HEAD under the Card ref and retaining the named branch; dirty worktrees remain with a notice. Restore expands content without scheduling work. Provider-owned conversation files are outside this portable archive boundary.

## Standalone Git client

Status: implemented 2026-11-14 (Card #49; refined in Cards #77 and #106).

In addition to Card and GitHub PR review, the **Git** route (Left Rail `Git`) serves as a lightweight Git client for any registered checkout of the active Project:

- **Worktree selector and optional Card context**: The top searchable picker selects one physical checkout (Project directory, managed worktree or Card worktree), defaulting to Uncommitted changes. A unique canonical worktree path match exposes one related Card link; branch names do not bind a Card. Duplicate Workspace/Card/PR navigation is removed.
- **Optional Base & Compare refs**: Compare… expands searchable, typeable Base/Compare controls for branches, tags, commit SHAs and working-directory targets. These controls change the comparison, never the operation checkout.
- **Branch commit history**: Left sidebar **Commits** section includes an independent searchable + typeable branch/ref selector, SHA/subject filter input, and paginated history (`git.log`) with **Load more commits…**.
- **Single-commit inspection**: Clicking any commit in the sidebar or in **Commits in range** displays a dedicated commit detail header (`git.commit_detail` / `commit_detail` in `git.compare`) with full commit subject + multiline body, author/timestamp metadata, **Copy SHA**, **← Newer** / **Older →** commit navigation, **← Back to range** restoration, and parent switching (`Parent 1` / `Parent 2`) for merge commits.
- **Working tree staging & commit composer**: Selecting **Uncommitted** splits local changes into **Staged** and **Unstaged** (including untracked files), displaying independent HEAD-to-index and index-to-disk patches even for the same path with file-level `+` / `−` buttons, **+ Stage All** / **− Unstage All**, right-click context actions (**Stage**, **Unstage**, **Discard changes…** with modal confirmation), and an inline **Commit** composer supporting summary + description, **Amend**, **Stage All & Commit**, and **Commit & Push** (`git.stage`, `git.unstage`, `git.discard`, `git.commit`).
- **Remote sync**: Top-bar **Fetch** (`git.fetch --prune`), **Pull** (`git.pull` using safe `--ff-only`, surfacing divergent branch errors without silent merges or rebases), and **Push** (`git.push`, automatically configuring `--set-upstream` when publishing a branch without upstream, never force-pushing). Gallery regression scenes: `review-commits`, `review-working-tree` and `review-uncommitted`. See [Git workbench](../git-workbench.md) for continuous Changes navigation and synchronized file folding.
