# Memory profiling and state synchronization

The reusable [UI synchronization and memory cost contract](ui-architecture.md#state-synchronization-responsiveness-and-memory-cost)
governs synchronization, index, and cache changes. This document covers the
push synchronization boundaries and Instruments profiling procedure.

## Implemented boundaries

Canban exposes a persistent `app.subscribe` event stream and conditional
`app.state {after: cursor}`. Both local UI subscription and per-host remote
supervisors receive push invalidation events over dedicated persistent
`app.subscribe` streams instead of polling a cursor or retaining a full JSON
snapshot periodically. On `canban-ui`, `UiBackend::subscribe` delivers an async
`tokio::sync::mpsc::UnboundedReceiver<BackendEvent>` awaited directly inside
`ui.spawn`, covering both snapshot invalidations (`Host`) and side-channel
payloads (`UpdateChanged`, `UtilitiesChanged`, `UsageChanged`)
without periodic UI polling timers. A push invalidation triggers a debounced
conditional `app.state {after: cursor}` fetch once (or direct state fetch on
local UI), while remote supervision retains only cursor/GitHub metadata beside
its typed offline cache.

The cursor includes persistent server identity, a fresh per-boot instance ID, SQLite
connection total changes, an explicit in-memory invalidation generation, and runtime
observation freshness. It is not a durable event-journal offset. Rolled-back writes may
conservatively invalidate. `Store::write` commit hooks and explicit `emit()` calls
broadcast push events immediately without periodic database polling, while lagged
subscribers receive a `resync` event and service restart invalidates the old cursor
while preserving server identity. Heartbeats keep the subscription alive and refresh
observation freshness; this change is not a per-entity delta
protocol.

Timeline pages use `(card_id, number)` SQL selection and limit before JSON
parsing. Active Workflow revisions are selected in SQL. Delivery and remote
health workers use admission inputs instead of full history. UI global event
indexes contain positions and latest sequences; only the selected Card's Timeline
materializes event bodies. Pair indexes with their source Snapshot generation.

Full state still contains history needed by reminders, unread positions, Overview,
report deduplication and archival navigation. Moving this to compact summaries
and lazy history requires preserving those contracts; it is a separate next
step. No history is truncated. The observed footprint is not proof of a leak.

## Build and capture

```sh
mise run build-profiling
```

The `profiling` Cargo profile inherits release optimization and retains debug
symbols. Packaging uses the dedicated profile artifacts in `.local/Canban.app`;
it does not install the App. On macOS, only this profiling package is signed
with `com.apple.security.get-task-allow` so Instruments can attach; ordinary and
release packages retain their existing signing configuration. For interactive development use the branch-scoped
instance manager (`mise run dev`).
Preserve this binary and its `target/profiling` symbol artifacts with the trace.
Record the build before optimization and rerun the same scenario afterward.

Set `CANBAN_PROFILE=1` **before starting both UI and AppServer** to enable
`com.canban.profiler` / `PointsOfInterest` signposts. Attaching Instruments does not enable
signposts in an already-running process. Labels include `state.load_db`,
`state.encode`, `rpc.encode`, `rpc.request`, `rpc.decode`, `ui.apply`, `index.build`,
`timeline.load`, `terminal.attach` and `terminal.detach`. Intervals report known
counts/response bytes without scanning the heap or logging user contents.
Without opt-in, no native signposts or per-span string allocations occur.

Choose the actual PID (UI and backend are independent processes):

```sh
ps -axo pid,rss,comm | rg 'canban-ui|Contents/MacOS/canban$'
mise run profile -- --list-templates
mise run profile -- --pid PID --template Allocations --seconds 30
```

`profile` attaches only to an explicitly selected Canban process. It does not
start, terminate or reconfigure the application. A fresh directory contains
`capture.trace`, `record.log`, before/after `vmmap` summaries and metadata with target build,
checkout commit, dirty state, selected PID and capture exit status and target binary UUID. macOS may
require Developer Tools authorization for attachment; failed capture remains a
failed command with diagnostics retained. Trace files can contain process data;
keep them outside version control.

In Instruments, combine Allocations, VM Tracker, Time Profiler and Points of
Interest (or an installed custom template) to correlate signposts with memory
regions and allocation stacks. Use the template listing rather than assuming a
specific template is installed. Attach captures subsequent allocations; to obtain
allocation stacks from process startup, launch the isolated executable through
Instruments with the same home/Core environment and `CANBAN_PROFILE=1`.

## Repeatable comparison

1. Start an isolated instance with a representative fixture and record idle state.
2. Open and leave the same Card repeatedly, returning to the same view.
3. Switch through the same Terminal set; repeat with sustained output.
4. Mark allocation generations between phases and allow settling time.
5. Compare live bytes, persistent allocation stacks, allocation volume, footprint
   peak, malloc fragmentation, CPU and state request frequency separately.

A fixed warm workload should plateau. Stable live bytes with a larger footprint
suggest allocator retention/fragmentation or native resources; growing persistent
allocations need ownership/lifecycle investigation. A passing build or a smaller
single RSS sample is not end-to-end memory acceptance.
