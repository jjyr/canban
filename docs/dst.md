# Deterministic Simulation Testing (DST)

Canban's `canban-sim` crate (`crates/sim/`) is the primary verification harness under the workspace's DST-first / no-new-unit-tests policy ([`AGENTS.md`](../AGENTS.md#no-new-unit-tests)). It runs full-stack, multi-host deterministic simulations of `AppServer`, SQLite storage fault handling, per-instance dual-write crash failpoints, the `schema: 15` workflow engine, cross-subsystem scheduler contention, cron schedules, ACP agent sessions & Merge Agent batch delivery, embedded PTY script execution, client Git, GitHub PR delivery & sync, Bot Channels (Telegram/Discord/Slack/Feishu), comments/tags/drafts, durable event subscriptions, insights & activity tracking, notifications/reminders, environment/secret sync, `Noise_XX` E2EE transport auth, `canban-client::MultiHostClient`, and real backend-coupled UI projections (`canban-ui` Shadow UI Projection Oracles) inside a single-threaded [`turmoil`](https://github.com/tokio-rs/turmoil) simulation stepped deterministically via `sim.step()`.

## Architecture and OS-Boundary Abstractions

The simulation boundary pushes up to `canban-client::MultiHostClient` running across 1..N real `AppServer` instances backed by real SQLite databases, intercepting every external OS boundary behind deterministic, seed-driven seams:

1. **Deterministic Network, Stream, Framed Local & Storage Faults (`turmoil` + `TurmoilConnector` + `FaultyStream` + `StorageFaultInjector` + `Failpoints`)**:
   - `turmoil` is confined strictly to `crates/sim`.
   - Each simulated `AppServer` runs inside a Turmoil host with `ServerRuntimeEnv { inline_workers: true, .. }` so RPC handling, delivery workers, runtime observation, cron schedule evaluation, and GitHub sync execute deterministically inside Turmoil's per-host `current_thread` runtime.
   - `MultiHostClient` instances connect through `CountingHostConnector` wrapping `FaultyTurmoilConnector` and `FaultyStream` over `turmoil::net` with mandatory `Noise_XX` E2EE (`DeterministicNoiseRng`).
   - **Framed Local Transport (`SimWorldConfig::framed_local_transport`)**: Binds a simulated local framed JSON-RPC listener serving `AppServer::serve_local_stream` over `turmoil::net`, exercising framed local restart recovery across `bounce_server("local")`.
   - **Network & Half-Open Blackhole Faults**: Deterministic link partitions, one-way drops, hold/release, per-link latency/fail rates, 1-byte chunking, read/write RST, clean EOF truncation, stalls, timed bidirectional **half-open blackhole** stalls past the 45-second `app.subscribe` keepalive timeout, and abrupt `crash_server` / `stop_server_graceful` / `bounce_server` / `crash_client` / `bounce_client`.
   - **Per-Instance Dual-Write Crash Failpoints (`canban_types::Failpoints`)**: Scoped per server (`world.failpoints(host)`) and per client (`world.client_failpoints(client)`) with zero production overhead (`None` via `Failpoints::check_opt`) and automatic Armed-vs-Fired telemetry mirroring into `CoverageTracker` (including ACP/PTY launch & send windows, GitHub PR write windows, post-push merge-batch windows, Bot Channel poll/offset/send windows, and torn `.outbox.json` writes).
   - **SQLite Storage Fault Injection (`StorageFaultInjector`)**: Injects `SQLITE_BUSY` on `BEGIN IMMEDIATE` and `SQLITE_IOERR_WRITE` on WAL `COMMIT`, plus configurable `FsDurability::NoSync` vs `FsDurability::Full` (`PRAGMA synchronous = FULL`).
2. **Instance-Scoped Virtual Clock & Deterministic Entropy (`TurmoilClock`, `IdGen`, Deterministic Vault & Noise RNG)**:
   - Wall-clock timestamps, LWW env timestamps, reminder/recovery windows, viewer presence leases, and idle reclaim deadlines use an instance-scoped `Arc<dyn canban_types::Clock>` (`TurmoilClock`) with optional per-host clock skew, jumps, and drift.
   - `IdGen` drives deterministic entity IDs and DST `XChaCha20-Poly1305` Vault keys/nonces (production uses `OsRng`); `DeterministicNoiseRng` drives `Noise_XX` handshakes.
3. **Fail-Closed Subprocess Seam (`SimExec` / `canban_exec::CommandRunner`)**:
   - All CLI probing and subprocess execution inside simulated servers routes through `SimExec`, backed by in-process `SimGitRepo` fixtures and deterministic script handlers with **zero real OS child processes spawned**. Any unexpected OS binary fails closed, records `exec.blocked_command`, and is rejected by the `never!` coverage gate.
4. **External Service Simulators (`SimTailscaleVerifier`, `SimGitHub`, `SimChannelTransport`, Simulated ACP/PTY Backends)**:
   - **`SimTailscaleVerifier`**: Controls per-peer Tailscale `WhoIs` identity acceptance/rejection, `?pk=` pinning, server key rotation -> `KeyMismatch` zero-dial halting, and `ApiMismatch` detection.
   - **`SimGitHub`**: Full in-memory GitHub REST API simulator with collaborator lists, issues, PRs, reviews/comments, CI check runs, `Link: rel="next"` pagination, ETag `304`, rate limits (`403`/`429`), transient `500`/`409` faults, stale/laggy reads, and request counters.
   - **`SimChannelTransport`**: Multi-platform simulator for Telegram, Discord, Slack, and Feishu verifying protocol invariants, offset crash recovery, DM scope isolation, and binding precedence.

## Universal Invariant Oracle

`InvariantOracle` (`crates/sim/src/oracle.rs`) checks safety and liveness properties after every step (`check_step_invariants`) and at quiescence (`check_quiescent_invariants`):

- **Data, Revision & Multi-Entity Durability**: Monotonic `Card.revision`, unique entity IDs across servers and `merged_snapshot()`, `entity_hosts` integrity, bounded snapshot projections, and committed-write durability across crashes/bounces for Tasks, Comments, Global Env entries, `WorkflowRun`s, `MergeBatch`es, and `ScheduledRun`s.
- **Read-Your-Writes & Monotonic Reads (`oracle.read_your_writes_checked`)**: Neither live client views nor authoritative server snapshots ever regress below an observed/acknowledged revision floor or drop committed Tasks.
- **At-Most-Once Idempotency (`oracle.at_most_once_checked`)**: Mutating RPC `request_key` attempts across retries, SQLite faults, failpoints, and bounces execute `<= 1` time always and `== 1` time once acknowledged.
- **AuthFailed / KeyMismatch Zero-Dials Liveness**: Remote hosts in `AuthFailed` or `KeyMismatch` issue **0** background dial attempts until explicitly re-paired.
- **Notifications, Reminders & Bot Channels**: Monotonic `CardRead.sequence`, exact `snap.reminders` parity, zero stale reminders on archived/removed Tasks, unique `sound_event_ids`, and `check_channel_protocol_invariants`.
- **Security & Secret Hygiene**: Recursive plaintext secret scanning across server snapshots, timelines, wire taps, and client `.outbox.json` files on disk.
- **Scheduler, Runtime & Workflow Integrity**: `active_count <= max_agents`, exclusive bindings, single active workflow run per Task, and `waiting_approval => human_gate.is_some()`.
- **Shadow UI Projection Oracles**: Continuously drive real `canban-ui` projection models (`CommittedWrites`, `SnapshotIndex`/`QueueIndex`, `overview`, `quick_merge`, column rank ordering, timeline pagination, and mounted NSH UI regression checks) against live simulated snapshots.
- **Quiescence, SQLite Integrity & Crash Recovery**: Unassisted `quiesce_natural` recovery, zero remaining outbox items, full client-to-server convergence, `PRAGMA foreign_key_check` + `PRAGMA quick_check` on every SQLite database, and post-bounce startup recovery.

## Scenarios and Chaos Fuzzing

`canban-sim` ships focused scripted scenarios covering every subsystem plus a **Swarm-Testing randomized `chaos` generator** with deterministic shrinking (`chaos::shrink` / `--auto-shrink`):
- Core workflow & automation (`card_automation`, `workflow_faults`, `workspaces_delivery`, `schedules_and_budget`, `scheduler_cross_contention`)
- Multi-host, transport, sync & auth (`remote_faults`, `multi_client_sync`, `transport_auth`, `client_pages`, `project_import_export`, `env_sync`)
- GitHub, review, events & notifications (`github_sync`, `review_and_events`, `notifications`)
- Sessions, reclaim, Bot Channels & mounted UI (`sessions_and_adoption`, `reclaim`, `ui_hover_stability`, `ui_perf_async`, channel protocol suites)
- **`chaos`**: Cycles across 6 Swarm sub-profiles (`DeliveryAndStorage`, `WorkflowAndSchedule`, `AuthMultiClientBlackhole`, `SessionsMentionReclaimClock`, `BundleGitHubPartition`, `FullMix`) with weighted operations, dual-write failpoints, SQLite faults, network partitions/half-open blackholes, `Noise_XX` key/auth faults, Shadow UI oracles, and automatic prefix binary search + delta-debugging shrinking.

## Telemetry, Corpus, and Coverage Gates

- **Armed vs Fired Fault Telemetry**: `CoverageTracker` records `armed` and `fired` counts for every injected fault. Any vacuous fault (`armed > 0 && fired == 0`) fails `--assert-coverage`.
- **`never!` Negative Gate**: `exec.blocked_command == 0` is enforced on every `--assert-coverage` run so unexpected OS subprocess leaks fail CI immediately.
- **Regression Corpus (`crates/sim/corpus/regressions.txt`)**: Permanent failing-seed regressions replay in parallel via `canban-sim corpus --jobs 4 --seed-timeout 60` in CI on both macOS and Linux.
- **Structured JSON Reports & Soak**: `run`, `random`, and `corpus` support `--report-json <path>`. [`.github/workflows/dst-soak.yml`](../.github/workflows/dst-soak.yml) can be dispatched manually for a 5-minute chaos soak, filing an English GitHub Issue via [`scripts/dst-soak-issue.py`](../scripts/dst-soak-issue.py) on failure.

## Commands & CI Gate

```bash
# Run one complete deterministic simulation round
mise run sim

# CI Gate A: full suite with strict property coverage assertions, zero vacuous faults, and `never!` gate
cargo run --release --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage --seed-timeout 60

# CI Gate B: parallel Swarm-Testing chaos batch with coverage assertions
cargo run --release --locked -p canban-sim --bin canban-sim -- random \
  --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --seed-timeout 60 --assert-coverage

# Replay permanent regression seeds from crates/sim/corpus/regressions.txt
cargo run --release --locked -p canban-sim --bin canban-sim -- corpus --jobs 4 --seed-timeout 60

# Replay a specific seed / scenario deterministically
mise run sim -- --seed 42 --scenario chaos --ops 40

# Shrink a failing chaos seed down to a minimal reproducing op sequence
cargo run --release --locked -p canban-sim --bin canban-sim -- shrink --seed 42 --ops 40

# Continuously run random-seed DST until Ctrl-C
mise run random-sim
```

### DST-First & Retained Unit Test Boundary

Per [`AGENTS.md`](../AGENTS.md#no-new-unit-tests), new features and bug fixes are verified in `crates/sim` rather than adding new `#[test]` / `#[tokio::test]` unit tests. Retained unit tests remain small and focused on pure unit-level invariants (wire/protocol codecs, YAML/SQLite migrations, pure parsers/calculators, static determinism/architecture guards, and isolated UI-kit/terminal helpers). Real OS subprocesses (`git`, live providers) and native desktop rendering/signing are verified via `mise run dev`, `mise run test-package`, and `mise run test-integration`. See [Multi-Host & Offline Sync](multi-host-and-sync.md) for live transport setup.
