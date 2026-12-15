# UI Architecture, Motion, and Design System

Canban's desktop UI is built in native Rust on NSH (`nsh-core` / `nsh-base`), separated into a domain-free `canban-ui-kit` and product-level `canban-ui`, paired with a Mobile Web App (PWA) in `canban-web-app`.

## Architecture and Crate Split

```text
canban-ui
  Sidebar: collapsible Machine -> Project tree
  Screens: Chats / Board / Task / Git / Schedules / Insights / Settings
  Collapsible Right Workbench: [Tasks | Diff | Files | >_ Shell]
  Global overlays: Quick Open & Command Palette / Right-side Activity & Notifications popover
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
  UiBackend (AppClient)                         v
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
  +-- Right: page primary actions + Workbench toggle + Hosts pill + Activity & Notifications [⚡ N · ● running]

Collapsible Sidebar: Machine -> Project tree
  +-- Chats (100% ACP Bot home: Main + Custom Bots, Task Outcome Reports)
  +-- Board (Project Kanban columns, Backlog / Develop / Review, Archive)
  +-- Task workspace (context, Timeline, approvals, @agent composer)
  +-- Git (standalone Git client, Diff, staging, commit, fetch/pull/push)
  +-- Schedules (cron workflows and run history)
  +-- Insights (usage, token/cost, machine & agent cockpit)
  +-- Settings (App & Host Settings, GitHub Account & access, Hosts, Agents, Diagnostics)

Collapsible Right Workbench ([Tasks | Diff | Files | >_ Shell], Command+J)
  +-- Tasks preview, Diff inspection, File editor, and >_ Shell (manual human PTY via canban-pty)
```

Core UI design rules:
- **Unified 42-point window chrome:** Every screen shares one 42-point top bar with fixed coordinates for traffic-light clearance and `<` / `>` Back/Forward buttons, and the global Activity & Notifications pill anchored on the far right.
- **No explanatory UI copy:** Show data, state, and actions directly. Never write instructional sentences, rule explanations, or meta-captions explaining how a section, badge, filter, or interaction works.
- **Flat hierarchy, no nested borders:** Keep lists, tables, and report sections directly on the canvas separated by 1px hairline dividers, spacing, and subtle accent bars rather than bordered boxes inside bordered boxes.
- **Independent visual semantics:** Never overload one color or badge with stage, execution state, and attention. Every clickable target uses `cursor_pointer()` (via UI Kit `press_target()`); disabled targets use the default cursor.
- **Single active manual PTY (`>_ Shell`):** At most one `canban/terminal` viewer mounts a manual `canban-pty` shell at a time inside the Right Workbench `>_ Shell` tab. Collapsing the Workbench or switching tabs detaches only the UI viewer without killing the shell PTY.

## Desktop Workspace Panes and Right Workbench

- Desktop supports split workspace panes with independent navigation history, Project selection, and tabs, plus a resizable divider.
- **Toggle Workbench (`Command+J`)** opens the collapsible Right Workbench (`[Tasks | Diff | Files | >_]`). File, Diff, and worktree links from Chats and Tasks open directly in the corresponding Workbench tab while keeping the primary workspace in place.
- **Files tab (Editor):** Opens UTF-8 files editable on demand (with optional `Read-Only` toggle), supports `Save` (`⌘S` / `Ctrl+S`), `Save As…` (`⇧⌘S` / `Ctrl+Shift+S`), `Find` (`⌘F` / `Ctrl+F`), `Replace` (`⌥⌘F` / `Ctrl+H`), dirty-tab close confirmation, and conflict-checked disk saves.

## Client-Transport and Terminal Decoupling

```text
canban-ui (pure UI core: --no-default-features)
  Screens / Presenters / Components / UiBackend trait
       |                                    |
       v                                    v
  [feature: local-host]              canban-terminal (core: --no-default-features)
    desktop startup / updater          model.rs (libghostty-vt) + view_state.rs
    canban-app-server / HostRegistry   LiveSession LRU pool + PtyTransport trait
                                            |                        |
                                            v                        v
                                    [feature: pty-local]      Renderer / View host
                                      canban-pty (openpty)      apple_render.m (CG/CT)
                                                                + macos_view.m / ios_view.m
                                                                / linux.rs (NSH canvas)
```

- **`UiBackend` boundary:** All RPC routing, merged snapshots, host summaries, event subscriptions, and draft persistence flow through `UiBackend`. Desktop-only daemon startup, updater, and `canban-app-server` sit behind the `local-host` feature so `cargo check -p canban-ui --no-default-features` stays free of local server, SQLite, and subprocess crates.
- **`PtyTransport` boundary:** `LiveSession`, the bounded LRU session pool, and `model.rs` (`libghostty-vt`) communicate through transport-agnostic `PtyTransport` (`attach`, `write`, `resize`, `detach`). Local `canban-pty` sits behind `pty-local`.

## State Synchronization, Responsiveness, and Memory Cost

AppServer pushes invalidations and side-channel events over `app.subscribe`; `canban-ui` consumes them via async `BackendEvent` (zero timer polling):
- Pure runtime invalidations (`"terminals"`, `"reclaim"`) fetch bounded `runtime.state` and reconcile reminders locally without rebuilding `SnapshotIndex`.
- Durable workspace batches fetch `app.state` and reuse unchanged index slices via `SnapshotIndex::reuse_or_build`.
- **Non-blocking mutations:** Interactive mutations apply optimistic projections, hydrate write receipts on completion, and gate controls on method-scoped `ui.is_method_pending(...)` rather than global `ui.pending`.
- **Narrow reactive granularity:** Never read `ui.runtime_clock`, raw text-input signals, or full `ui.snapshot` inside an outer `dynamic(...)` that builds a whole screen or list row. Derive narrow `PartialEq` `Memo` view models (`ui.index`, `ui.card_status`, `ui.active_card`, `ui.active_project`) and wrap multi-signal route/tab transitions in `batch(|| { ... })`.
- **Cache-first & scroll anchoring:** Hydrate initial mount from the bootstrap snapshot, restore saved scroll offsets synchronously via `.content_offset(pos)`, and preserve scroll anchors when expandable sections resize. See [Memory Profiling](memory-profiling.md) for profiling methodology.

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
- Local search debounces at **120ms** using Quick Open's case-insensitive Unicode subsequence matcher across title, number, Project, and Agent metadata without querying AppServer or the filesystem.
- Local Tasks expose **Archive** (active) and **Restore** (archived)—there is no destructive Delete Task action. GitHub source Tasks additionally expose **Remove from Board** (local sync exclusion; see [GitHub Workspace](github-workspace.md)).

## NSH Integration Notes (Version-Scoped Workarounds)

Pinned NSH dependency in root [Cargo.toml](../Cargo.toml): `nsh-core`, `nsh-base`, `nsh-platform-macos`, `nsh-platform-linux`, `nsh-platform-ios`, `nsh-platform-web` at rev `79cdf201c902501d60cb01e786373207c05e33af`. Audit and retire workarounds below when upgrading NSH:

1. **Reactive tracking during theme installation:** Calling `install_theme()` or `sync_nsh_tokens()` inside a reactive `dynamic()` subtree can cause non-default themes to remount-loop. Keep `install_theme()` at the top-level shell and wrap `sync_nsh_tokens()` in `untracked(...)` (`crates/ui-kit/src/tokens.rs`).
2. **macOS CoreText monospace CJK-Latin spacing:** `.AppleSystemUIFontMonospaced` adds synthetic CJK-Latin inter-script spacing, drifting per-grapheme caret X in `Editor`. Keep `MONO_FONT` as an explicit named fallback cascade (`"SF Mono, Menlo, PingFang SC"` on macOS/iOS; `"JetBrains Mono, DejaVu Sans Mono, Liberation Mono, Noto Sans Mono, Noto Sans CJK SC, monospace"` on Linux) with caret-drift coverage in `crates/ui/src/editor.rs`.
3. **Native terminal IME buffers and synchronized output:** Preserve mutable IME preedit/commit buffers, explicitly restore responder focus, and stabilize cursor updates across synchronized output frames in `crates/terminal`.
4. **KeyOptions and mobile controls:** `crates/ui-kit/src/markdown.rs` uses `OverFocused::Always` for `mod+enter` submission over focused Markdown editors. Mobile native bindings use Canban's tactile segmented/toggle controls and `MobileTerminalSink` (`multiline(true)` + `SubmitBehavior::Submit`) for soft-keyboard Enter/Backspace handling.

## Verification

Verify UI components and end-to-end flows in an isolated `mise run dev` / `mise run dev-stop` instance (compilation alone is not acceptance), alongside DST projection coverage in `crates/sim`.
