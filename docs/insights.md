# Insights

Status: active contract (reconciled 2026-12-26, Stage 2).

Insights is a streamlined multi-day cockpit (`14D` default, `30D`, `90D`) combining a flat 4-cell **Headline KPI Strip** (`Leverage`, `First-Pass`, `Cache Hit`, `Context ≥80%`) with five visual sections: **Projects**, **Machines**, **Agents**, **Token Usage** (with Main/Subagent split and collapsible **Cache Diagnostics**), and **Delivery & Task Effort**. It combines personal active dwell time (`Me`), Agent working duration (`Agent`), task throughput, rework/effort medians, and token/prompt-cache efficiency across local and connected remote hosts without cluttering the screen with legacy 1D hourly swimlanes or redundant summary tables. A minimal read-only Mobile summary (`Settings → Insights`) reuses the same pure model with a pinned `2×2` hairline KPI strip and segmented `Overview | Tokens | Effort` tabs.

## Periods, scope, and chrome controls

- **Top Chrome**:
  - Date navigation (`◀ <date> ▶ Today`, with clicking the formatted date opening a lightweight `YYYY-MM-DD` date popover). Future dates are unavailable.
  - Range selector: **`14D`** (default), **`30D`**, and **`90D`**.
  - Host scope picker (`All Hosts ▾`, shown when remote hosts are configured) and Project scope picker (`All Projects ▾`).
  - Fixed `16×16` loading spinner slot.
- **Calendar boundaries**: All period boundaries resolve in the display machine's local timezone rather than subtracting fixed 24-hour durations. Returning from a Card retains scope, range, date, and scroll position.

## Async loading & zero-jitter rendering

- **Coordinated Background Loader**: A single `refresh_data` pipeline fetches `insights.events` (when scope or snapshot generation changes) and period + baseline `insights.activity` / `insights.activity_buckets` across connected hosts in one background task fenced by `request_seq` and committed in a single reactive `batch`. Offline or unreachable hosts are recorded in `unavailable_hosts` without blocking connected host data.
- **Stale-While-Revalidate & Fixed-Height Skeletons**: Initial cold loads show fixed-height section skeletons matching the `Projects`, `Machines`, and `Agents` footprint. Subsequent range, date, host, or project scope switches keep the last loaded dataset visible while spinning the fixed-size chrome indicator, avoiding `0s` flashes or layout shifts.

## Streamlined cockpit layout

1. **Projects**:
   - Header showing total Project count and aggregate period time (`Total <duration>`), followed by a proportional multi-project split bar.
   - Responsive 2-column grid of per-Project combo-chart cards. Each card displays a dual-color stacked time bar chart (`Agent` working time + `Me` active dwell time) overlaid with a smooth SVG `Tasks` polyline and aligned point markers with hover tooltips (`Total`, `Agent`, `Me`, `tasks`).
   - Clicking a Project card toggles that Project as the active scope filter.
2. **Machines**:
   - Header showing host count and aggregate time, followed by a proportional multi-host split bar.
   - Responsive 2-column grid of per-Machine (`This Mac` and connected remote `canband` hosts) combo-chart cards using the same dual-color `Agent` + `Me` time bars and `Tasks` line overlay.
   - Clicking a Machine card toggles that host as the active host filter.
3. **Agents**:
   - Header with count and a **`Profile` | `Model`** grouping toggle.
   - Descending horizontal bar ranking showing each Profile or Model's working duration, share percentage, task count, card count, and average time per task in row tooltips.
4. **Token Usage**:
   - Header showing aggregate token-weighted prompt cache hit percentage (`Cache <pct>%`) alongside total input and output volume, plus a **`Model` | `Runtime`** grouping toggle.
   - Daily combo chart pairing stacked input bars (cached vs uncached) with a `Cache %` polyline and day-level breakdown tooltips.
   - Descending ranking (sorted by total input volume) showing each Model or Runtime's cache hit bar (`0–100%`), cache percentage, input volume, and output volume, with full breakdowns in row tooltips.

## Time, Agent activity, and Token Usage collection

- **Personal dwell (`Me`)**: `crates/ui/src/activity.rs` tracks page, Card, and Workbench focus transitions via `DwellMachine` (`Card`, `Terminal`, `Other` lanes) and checks macOS `CGEventSourceSecondsSinceLastEventType` on the existing 60-second `utility_clock` interval (zero extra background timers, zero keystroke/pointer hooks, and zero cross-application focus sampling). Activity enforces a 300-second idle cutoff (with 60-second clock grace), drops segments shorter than 5 seconds, checkpoints every 5 minutes, caps in-memory pending segments at 500, and flushes closed/checkpointed segments asynchronously to the local host via `activity.record`, incrementing `ui.activity_flush_seq` on successful flushes so Insights updates automatically.
- **Agent working duration (`Agent`)**: `crates/app-server/src/observation.rs` and `activity.rs` derive Agent work directly from Robot / runtime state transitions (`working`, minimum 2 seconds). Completed intervals flush during runtime `tick()` and server shutdown; live open `working` intervals are merged on query.
- **Token Usage & Prompt Cache**: Per-turn `TokenUsage` (`uncached_input_tokens`, `cached_read_tokens`, `cached_write_tokens`, `output_tokens`, `thought_tokens`) and `ContextUsage` (`used_tokens`, `window_tokens`) are normalized at the agent transport boundary, persisted in SQLite table `token_usage` without foreign keys (400-day retention alongside `activity_segments`), streamed live to the active Chats composer footer via `ChatDeltaPatch::SessionTokenUsage`, and aggregated across connected hosts via `insights.token_usage`.
- **Storage, RPCs, and multi-host merging**: Segments persist in SQLite table `activity_segments` without foreign keys (so deleted Cards/Projects keep historical durations) and prune automatically after 400 days alongside event pruning. `activity.record` routes strictly to the local host, while `insights.activity` (`<= 8` days, boundary-clipped + live open intervals), `insights.activity_buckets` (`<= 400` boundaries), and `insights.token_usage` (`<= 400` boundaries) query all connected hosts and merge results deterministically.
- **Intentional omissions & scope**: Commit counts and billing/pricing estimates are intentionally omitted. Dwell records active Canban window focus and does not track time spent in external tools.

## Verification

DST (`canban-sim` `client_pages` and `chaos`) and retained model tests cover `activity_segments`, `activity.record`, `insights.activity`, `insights.activity_buckets`, `DwellMachine` idle cutoffs and flush re-queueing, model aggregation, and interactive range/scope/group switching. Verify UI charts and transitions in an isolated `mise run dev` / `mise run dev-stop` instance.
