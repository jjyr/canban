# UI Architecture, Board Interaction, Motion & Design System

Canban's desktop UI is built in native Rust on NSH (`nsh-core` / `nsh-base`), separated into a domain-free `canban-ui-kit` and product-level `canban-ui`, paired with a Mobile Web App (PWA) in `canban-web-app`.

## Architecture and Crate Split

```text
canban-ui
  Sidebar: collapsible Machine -> General + Projects tree
  Screens: Chats / Board / Task / Git / Schedules / Insights / Settings
  Collapsible Right Workbench: [Tasks | Diff | Files | >_ Shell]
  Global overlays: Quick Open & Command Palette / Hosts popover
       |
  Product components: CardTile / StageColumn / TimelineItem / EmbeddedTerminal
                      AgentRunPanel / MentionComposer / ReportViewer / ChromeSlots
       |
       +----------------------------> canban-ui-kit
       |                                semantic tokens / typography / icons
       |                                styled controls / motion / layouts
       |                                        |
  Presenters / UI state                         v
       |                                    nsh-base
       v                                        |
  UiBackend (MultiHostClient)                   v
                                            nsh-core
                                      elements / runtime / platform
```

- **`canban-ui-kit`** (`crates/ui-kit`): Generic design tokens, icons, motion primitives, and styled NSH controls. Zero dependencies on `AppServer`, SQLite, Task IDs, or workflow/domain crates.
- **`canban-ui`** (`crates/ui`): Reusable product components, screens, presenters, and `UiBackend`. Uses ordinary modules rather than per-widget crates.

## Product Hierarchy and Design Rules

```text
Unified 42-point Window Chrome (all pages)
  +-- Left: traffic-light clearance + stable Back/Forward (< >) + breadcrumbs
  +-- Center: window drag region
  +-- Right: page primary actions + Workbench toggle + Hosts pill

Collapsible Sidebar: Machine -> General + Projects tree
  +-- Chats (100% ACP Bot home: Main + Custom Bots, Task Outcome Reports)
  +-- Board (Project Kanban columns, Backlog / Develop / Review, Archive)
  +-- Task workspace (context, Timeline, approvals, Bot @mention composer)
  +-- Git (standalone Git client, Diff, staging, commit, fetch/pull/push)
  +-- Schedules (cron workflows and run history)
  +-- Insights (usage, token/cost, machine & agent cockpit)
  +-- Settings (App & Host Settings, GitHub Account & access, Hosts, Agents, Diagnostics)

Collapsible Right Workbench ([Tasks | Diff | Files | >_ Shell], Command+J)
  +-- Tasks preview, Diff inspection, File editor, and >_ Shell (manual human PTY via canban-pty)
```

Core UI design rules:
- **Unified 42-point window chrome:** Every screen shares one 42-point top bar with fixed coordinates for traffic-light clearance and `<` / `>` Back/Forward buttons, with page actions, the Workbench toggle, and the `Hosts` pill anchored on the right.
- **No explanatory UI copy:** Show data, state, and actions directly. Never write instructional sentences, rule explanations, or meta-captions explaining how a section, badge, filter, or interaction works.
- **Flat hierarchy, no nested borders:** Keep lists, tables, and report sections directly on the canvas separated by 1px hairline dividers, spacing, and subtle accent bars rather than bordered boxes inside bordered boxes.
- **Independent visual semantics:** Never overload one color or badge with stage, execution state, and attention. Every clickable target uses `cursor_pointer()` (via UI Kit `press_target()`); disabled targets use the default cursor.
- **Single active manual PTY (`>_ Shell`):** At most one `canban/terminal` viewer mounts a manual `canban-pty` shell at a time inside the Right Workbench `>_ Shell` tab. Collapsing the Workbench or switching tabs detaches only the UI viewer without killing the shell PTY.

## Desktop Workspace Panes and Right Workbench

- Desktop supports split workspace panes with independent navigation history, Project selection, and tabs, plus a resizable divider.
- **Toggle Workbench (`Command+J`)** opens the collapsible Right Workbench (`[Tasks | Diff | Files | >_]`). File, Diff, and worktree links from Chats and Tasks open directly in the corresponding Workbench tab while keeping the primary workspace in place.
- **Files tab (Editor):** Opens UTF-8 files editable on demand (with optional `Read-Only` toggle), supports `Save` (`⌘S` / `Ctrl+S`), `Save As…` (`⇧⌘S` / `Ctrl+Shift+S`), `Find` (`⌘F` / `Ctrl+F`), `Replace` (`⌥⌘F` / `Ctrl+H`), dirty-tab close confirmation, and conflict-checked disk saves.

## Board Interaction, Dragging, and Durable Order

### Card Tile Surface & Stage Tabs

A Card's entire surface accepts click/drag (the Grip is decorative). Click opens the Card; native pan recognition uses a movement threshold before claiming a drag. Hover lightens via `CARD_HOVER` without changing its low-contrast border; selection and keyboard focus remain distinct.

```text
#16  Title wraps beside the number            (3) [>_]
GitHub Issue #12 · open · by author          (GitHub Cards only)
First body line, truncated                    (when present)
Needs review  ⎇ branch       [((●)) ✦ Task Agent]    (when present)
```

Tasks actively merging (`Snapshot.merging_cards`, UI-initiated merge in flight, or an unheld `waiting_delivery` workflow step) render a live `Merging` status chip (`ui-kit::live_status("Merging", Tone::Info)` with `live_dot`) until merged, held, or paused. Columns cap at 420pt. When the Task pane is open and the Board is narrower than every column at its 220pt minimum, the Board switches to single-stage tabs (`Backlog 3 | Develop 1 | Review 1`) following the opened Task.

### Placement Preview & Motion Ownership

- **Direct pointer tracking:** The dragged Card floats above scroll clipping and tracks the pointer directly via NSH native pan values; the target column shows a full-height insertion placeholder while peers spring apart (`ui/board/drag.rs`, `ui/board/model.rs`, `ui/board/columns.rs`, `ui/components/card_tile.rs`). Escape or leaving the viewport cancels cleanly.
- **Deep-column scroll culling:** Board rows bind `.top(resting_y)` (`Layout::resting`) so NSH offscreen culling (`Core::sync_culled_in`), AppKit visibility, and `Measurement::page` see true vertical coordinates, while `bind_translate_y` carries only transient drag displacement (`target_y - resting_y`, `0` at rest). Native row owners cover the viewport plus one viewport of overscan (minimum 2 rows), pinning lifted and focused rows. Each row renders via a per-Card `computed` `CardTileModel` with keyed subviews.
- **Gesture & async delivery:** `BoardDrag` scopes eligibility to in-flight `"card.move"` requests (not global `ui.pending`), keeps `pan_enabled` mounted across active gesture phases so `PanEnd` always fires, and defers background snapshots while landing settles. Live `AppServer` mutations wake a dedicated background delivery worker (`request_deliveries` / `start_delivery_worker`) so dropping a Task with a branch into `Review` returns its `card.move` receipt immediately while upstream `git push` runs asynchronously.

### Durable Board Order (`board_order`)

- `card.move` accepts optional `before_card_id` (an active Card in the destination stage, or `null` to append). Same-column movement changes only sparse `board_order` rank, increments `revision`, records `card.order_changed`, and preserves human gates/running work.
- Cross-column movement updates stage and order atomically, cancels obsolete queued stage work, and enqueues the destination workflow once. Rare numeric normalization preserves peer order without altering content revisions.

## Client-Transport and Terminal Decoupling

```text
canban-ui (pure UI core: --no-default-features)
  Screens / Presenters / Components / UiBackend trait
       |                                    |
       v                                    v
  [feature: local-host]              canban-terminal (core: --no-default-features)
    desktop startup / updater          model.rs (libghostty-vt) + view_state.rs
    canban-client / MultiHostClient    LiveSession LRU pool + PtyTransport trait
                                            |                        |
                                            v                        v
                                    [feature: pty-local]      Renderer / View host
                                      canban-pty (openpty)      apple_render.m (CG/CT)
                                                                + macos_view.m / ios_view.m
                                                                / linux.rs (NSH canvas)
```

- **`UiBackend` boundary:** All RPC routing, merged snapshots, host summaries, event subscriptions, and draft persistence flow through `UiBackend` backed by `canban-client::MultiHostClient`. Desktop-only daemon startup, updater, and `canban-app-server` sit behind `local-host` so `cargo check -p canban-ui --no-default-features` stays free of server/SQLite/subprocess crates.
- **`PtyTransport` boundary:** `LiveSession`, the bounded LRU session pool, and `model.rs` (`libghostty-vt`) communicate through transport-agnostic `PtyTransport` (`attach`, `write`, `resize`, `detach`). Local `canban-pty` sits behind `pty-local`.

## State Synchronization, Responsiveness, and Memory Cost

AppServer pushes invalidations and side-channel events over `app.subscribe`; `canban-ui` consumes them via async `BackendEvent` (zero timer polling):
- Pure runtime invalidations (`"terminals"`, `"reclaim"`) fetch bounded `runtime.state` and reconcile reminders locally without rebuilding `SnapshotIndex`.
- Durable workspace batches fetch `app.state` and reuse unchanged index slices via `SnapshotIndex::reuse_or_build`.
- **Non-blocking mutations:** Interactive mutations apply optimistic projections, hydrate write receipts on completion, and gate controls on method-scoped `ui.is_method_pending(...)` rather than global `ui.pending`.
- **Narrow reactive granularity:** Never read `ui.runtime_clock`, raw text-input signals, or full `ui.snapshot` inside an outer `dynamic(...)` that builds a whole screen or list row. Derive narrow `PartialEq` `Memo` view models (`ui.index`, `ui.card_status`, `ui.active_card`, `ui.active_project`) and wrap multi-signal route/tab transitions in `batch(|| { ... })`.
- **Cache-first & scroll anchoring:** Hydrate initial mount from the bootstrap snapshot, restore saved scroll offsets synchronously via `.content_offset(pos)`, and preserve scroll anchors when expandable sections resize. See [Memory Profiling](memory-profiling.md).

## Native UI Motion Policy

`canban-ui-kit::motion` owns durations, reduced-motion handling, and retained `Presence`. Motion communicates state changes and never delays navigation or operations. The OS Reduce Motion preference disables transitions.

| Surface | Transition | Lifetime and Interaction |
| --- | --- | --- |
| Board → Task pane | 220ms ease-out reveal and fade | Board stays mounted; content lays out at final pane width |
| Task pane → Board | 180ms ease-out collapse and fade | Outgoing pane stays mounted until animation completes; input stops immediately |
| Toggleable split panes | `reveal_split` / `reveal_left_split` (220ms in / 180ms out) | Primary pane stays mounted while secondary pane animates width + opacity |
| Focused/unfocused composer | 160ms scoped layout transition | Same editor/undo owner; expands on focus and compacts on blur |
| Native modals (Quick Open, choosers) | NSH native 200ms fade | Dismissal stops interaction immediately and fades outgoing image |
| `SearchPopover` / `tooltip_box` | 150ms ease-out opacity (`PopupPresence`) | Uses `POPUP_CLASS` + `POPUP_STARTING_CLASS` / `POPUP_ENDING_CLASS` |
| Toasts / error banners / dropdowns | `Presence` (220ms in / 180ms out) | Bound via `.bind_opacity(&presence.opacity)`; retains text during exit fade |
| Interactive controls & collapsibles | 150ms ease-out (`CONTROL_TRANSITION`) / `collapsible().reveal(...)` | Toggle thumbs animate via `translate_x`; skips when reduced motion is active |

## Archive Browser and Task Lifecycle

Archive opens from the current Project's Board header (**Archive**) and displays that Project's archived Tasks while keeping **Board** selected.
- Rows show Task number, title, **Merged** badge when delivered, archive age, and known Agent names. Removed GitHub source Tasks are excluded.
- Clicking an archived row opens read-only history without restoring or scheduling work; **Restore** returns the Task to active status without implicitly running column workflows.
- Local search debounces at **120ms** using Quick Open's case-insensitive Unicode subsequence matcher without querying AppServer or the filesystem.
- Local Tasks expose **Archive** (active) and **Restore** (archived)—there is no destructive Delete Task action. GitHub source Tasks additionally expose **Remove from Board** (see [GitHub Workspace](github-workspace.md)).

## NSH Integration Notes (Version-Scoped Workarounds)

Pinned NSH dependency lives in root [Cargo.toml](../Cargo.toml). Audit and retire these workarounds when upgrading NSH:
1. **Reactive tracking during theme installation:** Keep `install_theme()` at the top-level shell and wrap `sync_nsh_tokens()` in `untracked(...)` (`crates/ui-kit/src/tokens.rs`) to avoid remount loops on non-default themes.
2. **macOS CoreText monospace CJK-Latin spacing:** Keep `MONO_FONT` as an explicit named fallback cascade (`"SF Mono, Menlo, PingFang SC"` on macOS/iOS; `"JetBrains Mono, DejaVu Sans Mono, Liberation Mono, Noto Sans Mono, Noto Sans CJK SC, monospace"` on Linux) with caret-drift coverage in `crates/ui/src/editor.rs`.
3. **Native terminal IME buffers and synchronized output:** Preserve mutable IME preedit/commit buffers, explicitly restore responder focus, and stabilize cursor updates across synchronized output frames in `crates/terminal`.
4. **KeyOptions and mobile controls:** `crates/ui-kit/src/markdown.rs` uses `OverFocused::Always` for `mod+enter` submission over focused Markdown editors. Mobile native bindings use Canban's tactile segmented/toggle controls and `MobileTerminalSink` (`multiline(true)` + `SubmitBehavior::Submit`).

## Verification

Durable rank ordering, rank compaction, stale revision conflicts, and Board/UI projection invariants are verified in `canban-sim` (`card_automation`, `chaos`, `ui_perf_async`, `oracle.column_ranks_ordered_checked`). Verify native drag, scroll culling, reduced-motion, and end-to-end flows in an isolated `mise run dev` / `mise run dev-stop` instance.
