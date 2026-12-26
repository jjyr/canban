# UI Architecture & Design System

Desktop UI runs in native Rust on NSH (`canban-ui` + domain-free `canban-ui-kit`), paired with the Mobile Web App PWA (`canban-web-app`) and `canban-ios`. All RPCs, merged snapshots, and subscriptions flow through `UiBackend` (`canban-client::MultiHostClient`); terminal sessions flow through transport-agnostic `PtyTransport` in `canban-terminal`.

## `canban-ui-kit` as Single UI Source of Truth

All shared visual primitives, semantic tokens, icons, and motion policies live in [`crates/ui-kit/src/lib.rs`](../crates/ui-kit/src/lib.rs) (zero domain, SQLite, or AppServer dependencies):

- **Core layout & interaction primitives:**
  - `accent_rail_row` (`AccentRailRow`) — locked 2px left semantic accent rail + optional 1px bottom hairline divider.
  - `disclosure_drawer` (`DisclosureDrawer`, `DisclosureState<K>`) — type-safe mutual-exclusion disclosure state + flat hairline drawer.
  - `empty_state` (`EmptyState`) — unified zero-state surface without explanatory prose.
  - `hairline_table` (`HairlineTable`) — flat canvas table separated by 1px `BORDER_SUBTLE` hairlines.
  - `inline_confirm` — inline confirmation bar without modal interruption.
  - `kpi_strip` (`KpiItem`) — horizontal metric strip for compact summaries.
  - `split_action_button` (`SplitActionButton`) — primary action + secondary dropdown trigger.
  - `toolbar_strip` (`ToolbarStrip`) — unified horizontal toolbar rhythm.
  - Standard controls: `button` (`press_target`, `action`, `toggle`, `switch`), `chrome`, `segmented`, `section_group`, `settings`, `status` (`Tone`, `live_status`, `live_dot`), `picker`, `search_dialog`, `markdown`, `motion`.
- **Semantic tokens ([`crates/ui-kit/src/tokens.rs`](../crates/ui-kit/src/tokens.rs)):**
  - Surfaces & borders: `BACKGROUND`, `SURFACE`, `INSET`, `ELEVATED`, `CARD_HOVER`, `CODE_BG`, `BORDER`, `BORDER_SUBTLE`, `CLEAR`.
  - Foreground & tones: `TEXT`, `MUTED`, `ACCENT`, `ACCENT_FILL`, `ON_ACCENT`, `SELECTED`, `SUCCESS`/`SUCCESS_SURFACE`, `ATTENTION`/`ATTENTION_SURFACE`/`ATTENTION_FILL`, `DANGER`/`DANGER_SURFACE`/`DANGER_FILL`, `HIGHLIGHT`/`HIGHLIGHT_SURFACE`.
  - Geometry & type: `SPACE_XS..XL` (`4/8/12/16/24`), `RADIUS_SM/MD/RADIUS` (`4/6/8`), `CONTROL_HEIGHT` (`34`), `PROSE_SIZE`/`PROSE_LINE_HEIGHT` (`14/22`), `BODY_SIZE` (`13`), `CAPTION_SIZE` (`12`), `MONO_FONT`.
- **Mechanical UI consistency lint ([`scripts/lint-ui-consistency.py`](../scripts/lint-ui-consistency.py)):** Wired into `mise run lint` with a shrinking per-file baseline (`scripts/ui-lint-baseline.json`). Enforces zero hardcoded `Color::rgb`/`rgba`/`hex` literals in `crates/ui/src` and blocks new raw `.rounded(px(...))`, `.border_width(`, and `.border_1()` drift.

## Hard UI Invariants & Element Budgets

- **Unified 42pt window chrome:** Every screen shares one 42pt top bar with fixed traffic-light clearance, `<` / `>` Back/Forward buttons, breadcrumbs, center drag region, and right-anchored page actions, Right Workbench toggle (`Command+J`), and `Hosts` pill.
- **Zero explanatory UI copy:** Show data, state, and actions directly. Never render instructional sentences, rule explanations, or meta-captions explaining how a section, badge, filter, or control works. Strictly English-only.
- **Flat hierarchy, zero nested borders:** Place lists, tables, and reports directly on the canvas separated by 1px `BORDER_SUBTLE` hairlines and spacing—never bordered boxes inside bordered boxes.
- **At most 1 open drawer per pane:** Use `DisclosureState<K>` so opening a secondary drawer in a pane closes any peer drawer automatically.
- **2px accent rail & independent semantics:** Use `accent_rail_row(Tone)` for status/attention emphasis; never overload one color or badge with stage, execution state, and attention. Interactive targets use `press_target()` (`cursor_pointer()`); disabled targets use default cursor.
- **Desktop / Mobile parity:** Share `canban-client` projections, `canban-ui` pure core (`--no-default-features --features web-client` for WASM), and consistent Board/Chat/Diff/Insights workflows across Desktop NSH and Mobile WebUI (`canban-web-app`). At most one active manual `>_ Shell` PTY viewer mounts at a time in the Right Workbench; collapsing or switching tabs detaches only the viewer without killing the PTY.
- **Board drag & durable order:** Whole Card surface drags via NSH native pan; deep columns bind `.top(resting_y)` for offscreen culling and `bind_translate_y` only for transient drag displacement. `card.move` persists sparse `board_order` atomically.

## State Sync, Reactive Granularity & Motion

- **Push-based sync (zero timer polling):** `app.subscribe` drives `BackendEvent`; runtime-only invalidations fetch bounded `runtime.state`, while workspace batches fetch `app.state` and reuse unchanged slices via `SnapshotIndex::reuse_or_build`.
- **Non-blocking optimistic UI:** Apply optimistic projections immediately, hydrate write receipts on completion, and gate controls on method-scoped `ui.is_method_pending(...)` (never global `ui.pending`).
- **Narrow reactive granularity:** Never read `ui.runtime_clock`, raw text-input signals, or full `ui.snapshot` inside an outer screen/row `dynamic(...)`. Derive narrow `PartialEq` `Memo` view models and wrap multi-signal transitions in `batch(|| { ... })`.
- **Motion (`canban-ui-kit::motion`):** Communicates state changes without delaying input (150–220ms ease-out, `Presence` exit retention, `reveal_split` / `collapsible().reveal(...)`); OS Reduce Motion disables transitions.

## Visual Verification Loop

- **Deterministic PNG snapshots (`mise run ui-snap`):** Runs [`scripts/ui-snap.py`](../scripts/ui-snap.py) to capture Light + Dark PNGs for Desktop NSH (`board`, `task-proof`, `diff-review`, `insights`, `workflow-studio`, `chats`, `ui-kit-gallery`) and Mobile WebUI (`mobile-diff`, `mobile-insights`) in isolated temporary homes.
- **Live E2E & DST:** Verify interactive flows in an isolated `mise run dev` / `mise run dev-stop` instance and backend-coupled UI projections via `canban-sim` (`ui_hover_stability`, `ui_perf_async`, `chaos` Shadow UI oracles).

## NSH Version-Scoped Workarounds

Audit and retire these when bumping the NSH pin in root [`Cargo.toml`](../Cargo.toml):

1. **Theme install tracking:** Keep `install_theme()` at the top-level shell and wrap `sync_nsh_tokens()` in `untracked(...)` (`crates/ui-kit/src/tokens.rs`) to avoid remount loops on non-default themes.
2. **Monospace Latin + CJK caret metrics:** Keep `MONO_FONT` as an explicit named fallback cascade in `crates/ui-kit/src/tokens.rs` (caret-drift coverage in `crates/ui/src/editor.rs`).
3. **Terminal IME & synchronized output:** Preserve mutable IME preedit/commit buffers, explicit responder focus restore, and synchronized-output cursor stabilization in `crates/terminal`.
4. **Focused Markdown submit & mobile controls:** `crates/ui-kit/src/markdown.rs` uses `OverFocused::Always` for `mod+enter`; mobile native bindings use Canban's segmented/toggle controls and `MobileTerminalSink`.
