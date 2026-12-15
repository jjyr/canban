# Git workbench

Current contract, updated 2026-11-19 (Cards #100, #106, #108 and #138).

Git is a checkout-oriented workbench with **Commits / Files / Changes** columns.
The top Worktree picker selects the Project checkout, a managed worktree, or a
Card worktree. Each physical directory appears once, including canonical path
aliases. Selecting a checkout defaults to **Uncommitted**, even when it is clean.
Fetch, Pull, Push, staging and commits act in that checkout. Re-entering Git
retains the selected checkout and comparison for the same host and Project.

Cards are optional context. AppServer matches active Cards by canonical worktree
path on the owning machine; branch names and Board selection do not establish
an association. Exactly one match exposes a compact `#N ↗` link to that Card.
Ambiguous or absent matches expose no Card link. The hint never changes the
comparison or authorizes Card reporting, workflow changes or delivery. The
Worktree picker and Commits column do not repeat Card/PR inventories. Opening a
local Card or managed worktree in Git selects its checkout and Uncommitted view;
remote PR diffs remain available from GitHub without a local worktree.

Open any Git working tree from **Open Repository…** in the Git selector or
from the Terminal's Git button. The selected host resolves nested directories
and aliases to their physical worktree root. The Terminal entry opens
**Uncommitted**, and Back restores the original terminal tab. Standalone
worktrees use the same comparison, history, staging and commit actions.
The Terminal sync button follows the observed checkout and its configured
remote. Detached HEAD, repositories without commits, and repositories without a
remote keep their Diff available with sync disabled.

The Commits column contains one Uncommitted entry followed by searchable commit
history. Uncommitted displays separate **Staged** (HEAD to index) and **Unstaged**
(index to working directory, including untracked files) groups in Files and
Changes. A path modified in both groups has two independently selectable and
foldable patches. This preserves edits that cancel out in the net HEAD-to-disk
diff. Repositories without a first commit use the empty tree as the index base.
Selecting a commit displays its parent-to-commit diff and metadata, including the
existing merge-parent selector.

Custom Base/Compare selectors, swap and merge-base controls are hidden behind
**Compare…**. They retain arbitrary ref, branch and tag comparison support. A
comparison never switches the operation checkout. Choosing another worktree
returns to its Uncommitted view rather than carrying refs from another checkout.
The Worktree picker displays its directory and branch, with the full path on hover.

Changes is a continuous file view. Clicking a file name reveals and expands its
patch without filtering out other files, and each file header exposes a
copy-path icon button beside the selectable filename to copy the full relative
path. Chevron icons in Files and Changes share the same per-patch fold state. A collapsed patch retains its file name,
source group, status and change statistics. Refresh of the same query retains
fold state; changing comparison or checkout resets it. Command Palette entries
expose Compare, checkout selection, related Card navigation and file reveal/fold.

Clicking the Git entry from a Card or Terminal resolves that context's Project;
entering from other pages retains the existing Project. Re-entering the same
Project retains its selected checkout and range. Changing Project clears the
old branches, comparison range, checkout and results before loading the new
refs, fencing late reads. History retains its own Project without entry-point
inference; foreign Git selections are cleared when that page mounts.

The commit-history branch selector, search input and Uncommitted row remain
pinned above the scrollable commit list so asynchronous reads never replace an
open branch popover, clear its query or remove keyboard focus. Commit search is
debounced by 150 ms; Enter requests it immediately. The refs response supplies
the initial commit page and updates the active branch's head commits whenever
fresh refs arrive without a search filter, while preserving already-appended
pagination when HEAD is unchanged. Pulling down at the top of the Commits scroll
view (native trackpad pull-to-refresh or discrete mouse-wheel overscroll at the
top edge) invalidates cached reads for the active checkout and fetches fresh
refs and commits from local Git. Scrolling near the bottom of the Commits list
automatically appends the next 40-commit page when more history exists, with
`Load more commits…` retained as an explicit fallback.

## Direct change navigation

Card #104 extends branch labels into direct Compare entry points. A Card's branch
opens its bound workspace, while a Terminal's branch follows the observed
checkout, including after the Agent changes directory. Neither opens a workspace
switching dropdown. Local Card and managed-worktree entries default to Uncommitted. Explicit
Terminal range actions retain their observed checkout and range; a Project root
compares HEAD with Working tree. These views include staged, unstaged and
untracked files. Worktree management stays in the Worktree picker, Terminal tree
context menus and the Command Palette.

The visible Card header summarizes delivery changes against its bound target
branch in its checkout. This is independent of Git's default Uncommitted view.
It shares the window's bounded read cache and in-flight request coalescing. No Board-tile Git queries or polling timers are
added. Unrelated Snapshot changes do not reload statistics. Known review events,
host recovery, explicit Refresh Card Diff and reopening after cache expiry reread
the relevant scope. Query tickets discard late results after a Card/context
switch; unavailable hosts and errors never appear as zero-change results.

Header counts summarize the rendered patch; a truncated patch is labelled `≥`
and explains that the counts are partial. Empty, loading, unavailable and missing
workspace are distinct states. Binary-only changes remain discoverable through
the tooltip's file count even when line totals are zero. Card context menus and
the Command Palette provide branch copying and diff refresh. Ordinary Card open
still collapses Terminal; returning directly from Compare restores the prior
split and selected live tab without replaying execution. Drafts and Card reading
positions continue using their existing route owners.

## Verification

Client Git RPCs (`git.{refs,compare,file_lines,log,commit_detail,stage,unstage,commit,fetch,sync}`), cache invalidation, and checkout isolation are verified in `canban-sim` (`review_and_events`, `chaos`). Verify interactive Diff folding, staging, and commit flows in an isolated `mise run dev` / `mise run dev-stop` instance.

## Asynchronous reads and cache

Each window owns a capacity-bounded LRU of 24 Git read results with a ten-second
reuse interval. Keys include host, checkout scope, method and complete query parameters
(including checkout, Card, range, merge-base setting, search and pagination).
RPC calls and patch-line parsing run on the blocking pool. Concurrent identical
reads share one request and prepared result. Failed reads are not cached.

Invalidation follows the event's owning host. A connection-status change does
not invalidate Git data. Actual host recovery (`resync`) invalidates only that
host's reads; known Card `review` events narrow this to its Project/worktree.
Manual refresh and Git mutations invalidate the active checkout. Unknown event
ownership falls back to the originating host, never every host. Hidden-page
caches follow the same rules and re-entry reads again. Incompatible remote
daemons cannot refresh a local Git view, even when they recover successfully.

Invalidation detaches matching in-flight reads, preventing older completions
from refilling the cache or replacing a newer flight. Per-query tickets prevent
older responses from replacing the current view after a context/range change.
Repeated refresh requests during a read batch queue at most one trailing batch,
allowing the current reads to finish. Changing context/range drops the old pending
refresh. External filesystem changes without an event are observed on the next
expired read or explicit refresh. An initial refs response must not overwrite a
range edited while it was loading.

Loading state is separate from the code content. Only an unresolved initial
query shows the full-size loading placeholder. Refreshing an existing result,
including an empty result, retains the code scroll container and current content.
Unrelated Snapshot/connection updates do not rebuild code rows; account identity
and working-tree status use equality-filtered projections. Commit-history
navigation updates are confined to the commit header. Switching queries clears
mismatched content. An offline remote view retains known content, shows the host
notice, and waits for recovery rather than repeatedly issuing Git reads.

Prepared patch lines and parsed unified hunks are shared with rendering and keyed
by source group plus path so file expansion never re-parses patches on the UI
thread. Changes initially mounts four patches and automatically expands subsequent
batches as the user scrolls near the bottom of the Changes viewport (`Show more
files` remains available as an explicit button and Command Palette action).
Selecting a later file reveals intervening headers with their unseen bodies
folded, then expands and scrolls to the target. Already mounted patches retain
their state. Expanded files render their complete diff hunks without mid-file
line truncation; generated/lockfiles (such as `Cargo.lock`, `package-lock.json`,
`pnpm-lock.yaml`, `*.min.js`) and extreme single-file diffs (> 5,000 diff lines)
start collapsed by default with a `Load diff` prompt, rendering in full once
expanded.

## Sync feedback

Fetch, Pull and Push mark pending before dispatching their asynchronous RPC.
The adjacent Refresh control uses the shared native rotation animation until
the operation and subsequent Git reads finish. Reduced-motion preferences use
the same busy label and disabled state without rotation. Both Refresh controls
share the state. Concurrent sync actions are disabled; completion and errors
are visible in the existing notification/error surfaces.

Sync completion refreshes Git data for the original active context. It does not
explicitly fetch and replace the complete application snapshot. Navigating to
another checkout during an operation cannot let its response overwrite that
checkout's data. AppServer events continue to deliver durable changes through
the normal application subscription.
