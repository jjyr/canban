# Board placement and Card motion

Status: user-approved interaction, implemented 2026-11-10. This replaces the earlier handle-only horizontal stage drag. Verification below distinguishes native checks from layout/model tests.

## Layout and Card surface

The Project picker sits in the unified 42-point window chrome; there is no repeated Board caption above it. Work location and Add Task remain reachable alongside it, and columns retain stage names, counts, and workflow automation hints.

A Card's entire surface accepts click/drag. The small Grip is a decorative icon without its own button background or exclusive gesture target. Click opens the Card; native pan recognition uses a movement threshold before claiming a drag, suppressing click activation afterward. Card hover slightly lightens its background through the shared `CARD_HOVER` semantic token. Its ordinary low-contrast border does not change on hover or selection. Selected fill and keyboard focus remain distinct from hover.

### Compact Card tile and stage tabs (updated 2026-11-14, Card #58)

```text
#16  Title wraps beside the number            (3) [>_]
GitHub Issue #12 · open · by author          (GitHub Cards only)
First body line, truncated                    (when present)
Needs review  ⎇ branch          [((●)) ✦ @developer]   (when present)
```

The number shares the title row, and delivery/merge progress, gates/failures, branch and active Agents share one footer, so quiet Tasks take two rows. Tasks actively merging (`Snapshot.merging_cards`, UI-initiated merge in flight, or an unheld `waiting_delivery` workflow step) render a live `Merging` status chip (`ui-kit::live_status("Merging", Tone::Info)` with `live_dot`) in the footer and Task header until merged, held, or paused. Clicking the Task body opens the Task workspace. Columns are capped at 420pt so wide windows keep Task proportions. When the Task pane is open and the Board is narrower than every column at its 220pt minimum, the Board shows one stage at a time with stage tabs (`Backlog 3 | Develop 1 | Review 1`); the shown stage follows the opened Task. Dragging then reorders within that stage; stage moves use the Task stage menu.

## Placement preview

```text
Backlog                    Develop
                           +----------------------+
[dragged Card leaves gap]   | Existing Card A      |
                           +----------------------+
                           .----------------------.
                           | insertion placeholder|
                           '----------------------'
                           +----------------------+
                           | Existing Card B      |  moves down
                           +----------------------+
```

The dragged Card floats above scroll clipping and follows the pointer directly through NSH native pan/animation values. It has no delayed follower animation. The target column contains a full-height placeholder before release; peers move to make space. Empty columns accept a placeholder at their start. Leaving the Board/column viewport invalidates the drop; Escape cancels. Source and target lists spring back on cancellation.

The pointer is tested against measured column regions and resting Card midpoints, with a small hysteresis band. Animated peer frames are not used as moving thresholds. Column scroll offsets and horizontal Board scrolling participate in the same coordinate mapping. Near an edge, scrolling advances continuously with elapsed frame time rather than a fixed number of pixels per callback.

## Motion and update ownership

- `ui/board/drag.rs` owns the gesture, measured viewport geometry, lifted overlay, edge scrolling and final placement intent.
- `ui/board/model.rs` computes resting row coordinates (`Layout::resting`) alongside insertion/placeholder/peer target positions without changing saved Cards or dispatching work.
- `ui/board/columns.rs` keeps keyed native row owners positioned at their real layout `top` (`resting_y`), uses `bind_translate_y` only for transient drag displacement (`target_y - resting_y`, reset to `0` when idle), and renders each row through a per-Card `computed` `CardTileModel` with keyed tile subviews so unrelated `Snapshot` updates do not re-reconcile unchanged Cards. Only changed position targets receive a new native spring; new targets interrupt from the current position/velocity.
- `ui/components/card_tile.rs` owns Card content and surface presentation. UI Kit owns shared hover color, controls and NSH adaptation.

Card movement itself uses NSH's native animated graph. A display-frame task reads the current pan values for hit-testing/edge scrolling; it does not rebuild the Board for every pointer pixel or contact AppServer. Placeholder/row targets change only when the insertion slot or measured layout changes. Background snapshots are deferred while the gesture/placement settles, preserving pointer capture and the original revision. They are reconciled afterward. Navigation/disposal ends the local gesture owner without replaying a placement.

Peer movement and release/cancel use a critically damped spring, retaining current velocity on retarget. The lifted overlay stays mounted until the native landing animation completes and the operation receipt is available, rather than disappearing after an estimated timer. Reduced motion sets positions directly. Backend failure returns the preview and shows the operation error; uncertain effects require reconciliation, not automatic replay.

## Durable order and workflow

`card.move` accepts optional `before_card_id`: an active Card in the destination Project/stage, or explicit null to append. Omitting it on a same-stage call retains the old no-op behavior. Drag placement always supplies it. The source Card revision and existing request-key receipts apply.

Same-column movement changes only Board order, increments that Card's revision and records `card.order_changed`. It preserves human gates, queued/running work and completion callbacks. Cross-column movement saves stage/order atomically through the existing move operation, cancels obsolete queued stage work and enqueues the destination workflow once. Preview never changes a stage or starts an Agent.

Cards store optional sparse `board_order` ranks in their existing JSON records. Earlier Cards without a rank retain deterministic number order; no database rewrite is needed. A rank gap normally changes only the moved Card. Rare numeric normalization preserves peer relative order and content revisions, so it is not an additional user reorder. New Cards and ordinary workflow stage transitions append. Archive/Restore retain identity/history; removed/archived Cards are excluded from active drop targets.

## Asynchronous Review Delivery and Board Gesture Ownership

Live `AppServer` mutations (`card.move`, `card.hold_auto_merge`, `workflow.decide`, `workflow.deliver`, `review.merge`, and `continue_card`) and runtime ticks wake a dedicated background delivery worker (`request_deliveries` / `start_delivery_worker`) instead of running `pump_deliveries()` synchronously before returning the RPC response. Dropping a Task with a branch directly from `Backlog` into `Review` returns its `card.move` receipt immediately, lands the Task with the live `Merging` status chip (`Snapshot.merging_cards`), and keeps peer Tasks clickable and draggable while upstream `git push` runs in the background.

`BoardDrag` scopes drag eligibility to in-flight `"card.move"` requests rather than global `ui.pending`, keeps NSH `pan_enabled` mounted on the lifted row across active gesture phases (`1` and `2`) so `EventKind::PanEnd` fires on mouse release while disabling pan on peer rows and during landing (`3`), runs its spawned tasks and receipt signals under `BoardDrag`'s Board-scoped reactive `Owner`, bounds spring settlement waits, and aborts an active gesture if the lifted row unmounts.

## Deep-Column Scroll Culling and Large Board Ownership

Board rows bind layout `.top(resting_y)` (`Layout::resting`) so NSH offscreen culling (`Core::sync_culled_in`), AppKit layer visibility, and `Measurement::page` all see true vertical coordinates, while `bind_translate_y` carries only the active drag displacement `target_y - resting_y` (`0` at rest). Each row derives a `computed` `CardTileModel` (`PartialEq`) and keys all conditional/list subviews in `card_tile` so unrelated `Snapshot` mutations skip unchanged tiles cleanly.

Board geometry retains the complete filtered order and measured/estimated heights. Native row owners cover the viewport and one viewport of overscan (minimum two-row buffer), pinning lifted and keyboard-focused owners until their gesture/focus ends. Height callbacks merge into one reflow per display frame.

## Verification

Durable rank ordering, rank compaction, stale revision conflicts, and Board projection invariants are verified in `canban-sim` (`card_automation`, `chaos`, `ui_perf_async`, and `oracle.column_ranks_ordered_checked`). Native drag, deep-column scroll culling, and reduced-motion behavior are verified in an isolated `mise run dev` / `mise run dev-stop` instance.
