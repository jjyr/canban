# Deterministic Simulation Testing (DST)

`canban-sim` (`crates/sim/`) is Canban's primary verification harness under the workspace's DST-first / no-new-unit-tests policy ([`AGENTS.md`](../AGENTS.md)). It runs full-stack, multi-host deterministic simulations of real `AppServer` instances, SQLite WAL databases, `Noise_XX` E2EE transport, `canban-client::MultiHostClient`, workflow/scheduler/ACP/PTY/GitHub/Bot-Channel logic, and `canban-ui` Shadow UI Projection Oracles inside single-threaded [`turmoil`](https://github.com/tokio-rs/turmoil) stepped via `sim.step()`.

## Simulation Architecture & OS-Boundary Seams

`turmoil` is confined strictly to `crates/sim`. Every simulated `AppServer` runs with `ServerRuntimeEnv { inline_workers: true, .. }` behind seed-driven seams:

- **Network, transport & process-freeze faults:** `CountingHostConnector` wrapping `FaultyTurmoilConnector` and `FaultyStream` over `turmoil::net` (mandatory `Noise_XX` via `DeterministicNoiseRng`, plus `framed_local_transport` for local restart recovery). Injects partitions, one-way drops, hold/release, latency, 1-byte chunking, RST/EOF, timed bidirectional half-open blackholes past the 45s `app.subscribe` keepalive, server/client crashes or bounces, and SIGSTOP/GC-pause process freezes via `freeze_host` / `unfreeze_host` (verified alongside **Partial-Core Liveness** so healthy hosts keep making progress while one remote host is frozen or partitioned).
- **Per-instance dual-write failpoints (`canban_types::Failpoints`):** Scoped per server/client (`None` overhead in production via `Failpoints::check_opt`) across ACP/PTY, GitHub, merge-batch, Bot Channel, and client `.outbox.json` write windows, with Armed-vs-Fired telemetry mirrored into `CoverageTracker`.
- **SQLite storage fault realism (`StorageFaultInjector`):** Injects `SQLITE_BUSY` on `BEGIN IMMEDIATE`, `SQLITE_IOERR_WRITE` on WAL `COMMIT`, deterministic `SlowIo { delay_ms }` virtual-clock stalls, and power-loss WAL truncation/restarts (`crash_server_with_wal_truncate`) across `FsDurability::NoSync` and `FsDurability::Full`. Logical database equivalence across crashes and upgrades is checked with `storage_canonical_digest`.
- **Virtual clock & zero-float deterministic entropy:** Instance-scoped `TurmoilClock` (`Arc<dyn canban_types::Clock>`) with optional skew/jumps/drift, deterministic `IdGen` (entity IDs + DST Vault keys/nonces), `DeterministicNoiseRng`, and zero-float integer `Prng` / `Ratio` (`crates/sim/src/prng.rs`) for cross-architecture reproducibility.
- **Fail-closed subprocess seam (`SimExec`):** Routes all `canban_exec::CommandRunner` calls to in-process `SimGitRepo` fixtures and deterministic handlers—zero real OS child processes. Unexpected binaries fail closed, increment `exec.blocked_command`, and fail `--assert-coverage`.
- **External simulators:** `SimTailscaleVerifier` (`WhoIs`, `?pk=` pinning, key rotation -> `KeyMismatch`, `ApiMismatch`), `SimGitHub` (REST pagination, ETag `304`, `403`/`429`/`500`/`409`, stale reads), `SimChannelTransport` (Telegram/Discord/Slack/Feishu), and simulated ACP/PTY backends.

## Production Invariants, Traceability & Diagnostics

- **Production-embedded `dst_assert!` (`dst-assert` feature):** `canban-sync` and `canban-client` enforce internal state-machine invariants (outbox FSM transitions, connection-drop cleanup, read-cache consistency) when `dst-assert` is enabled by `canban-sim`, paired with a **quiescence resource-leak gate** that fails if connections, tasks, or buffers remain leaked after recovery.
- **Production-to-DST `dst_mark!` traceability (`dst-marks` feature):** Production defensive branches emit zero-overhead `dst_mark!` probes compiled in only under `canban-types/dst-marks`. Scenarios assert branch reachability and non-reachability with `expect_hit` / `expect_not_hit`.
- **Head+Tail trace retention & VOPR cluster timeline (`EventTrace`):** Retains both the initial setup prefix and the latest failure tail alongside a compact VOPR-style multi-host cluster state timeline for rapid root-cause diagnosis without unbounded memory growth.
- **Structured context-aware chaos error classifier (`ChaosErrContext`):** Classifies RPC and sync errors against live fault state (active partition, freeze, bounce, rate limit, or virtual-time grace window) instead of permissive substring matching, surfacing unexpected errors immediately.

## Oracles, Scenarios, Fuzzing & Perf Mode

- **Universal `InvariantOracle` ([`crates/sim/src/oracle/mod.rs`](../crates/sim/src/oracle/mod.rs)):** Checked after every step and at quiescence (`quiesce_natural`):
  - Monotonic `Card.revision`, unique entity IDs, bounded `Snapshot`, multi-entity crash durability, read-your-writes, and at-most-once `request_key` idempotency.
  - Zero background dials in `AuthFailed` / `KeyMismatch`; recursive plaintext secret scanning across snapshots, timelines, wire taps, and `.outbox.json`.
  - Scheduler/workflow bounds (`active_count <= max_agents`, single active run per Task, `waiting_approval => human_gate.is_some()`), notification/reminder parity, and channel protocol invariants.
  - Shadow UI Projection Oracles (`CommittedWrites`, `SnapshotIndex`/`QueueIndex`, column rank order, mounted NSH UI checks) and SQLite `PRAGMA foreign_key_check`, `PRAGMA quick_check`, and `storage_canonical_digest`.
- **Exhaustive FSM & upgrade scenarios:**
  - `exhaustive_fsm` uses `Exhaustigen` (`crates/sim/src/exhaustigen.rs`) to systematically enumerate bounded outbox/sync state-machine transition sequences.
  - `upgrade_migration` verifies multi-version Workflow YAML schema migrations, SQLite upgrades across `crash_server_with_wal_truncate` + `storage_canonical_digest`, and `DESKTOP_API` compatibility handling.
- **Swarm `chaos`, `ContinuousSwarm` & shrinker:** Scripted subsystem scenarios plus Swarm `chaos` profiles—including the zero-float `Ratio`-driven `ContinuousSwarm` sub-profile with burst/idle `IdleStretch` cadence—and automatic prefix binary search + delta-debugging shrinking (`--auto-shrink` / `shrink`).
- **Deterministic Perf Mode (`canban-sim perf --assert-budgets`):** Runs a fixed, fault-free multi-host workload over fixed virtual RTT and emits deterministic metrics (`virtual_elapsed_ms`, `app_state_calls_total`, `wire_frames_total`, `wire_bytes_total`, `dial_count_total`, `max_snapshot_bytes`, `budgets_passed`) with hard budget enforcement.
- **Coverage & negative gates (`--assert-coverage`):** Rejects vacuous faults (`armed > 0 && fired == 0`) and enforces `exec.blocked_command == 0` (`never!` gate).
- **Regression corpus & Nightly 30-min Soak CI:** Permanent failing-seed regressions live in [`crates/sim/corpus/regressions.txt`](../crates/sim/corpus/regressions.txt) and replay on every CI run. [`.github/workflows/dst-soak.yml`](../.github/workflows/dst-soak.yml) runs nightly at `03:00 UTC` (30-minute chaos soak, or 5 minutes by default on manual `workflow_dispatch`) across Corpus, Gate A, Perf Mode (`--assert-budgets`), and Chaos Soak, reporting perf metrics, soak throughput (`seeds/min`), and `cold_top_10` coverage in the step summary and automated failure issues.

## Verification Commands

```sh
# Regression corpus replay
cargo run --release --locked -p canban-sim --bin canban-sim -- corpus --jobs 4 --seed-timeout 60

# CI Gate A: full scripted suite + strict coverage & never! gates
cargo run --release --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage --seed-timeout 60

# Deterministic Perf Mode with budget assertions
cargo run --release --locked -p canban-sim --bin canban-sim -- perf --assert-budgets

# CI Gate B: parallel Swarm chaos batch + coverage assertions
cargo run --release --locked -p canban-sim --bin canban-sim -- random \
  --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --seed-timeout 60 --assert-coverage

# Quick local round / seed replay / shrinker / continuous soak
mise run sim
mise run sim -- --seed 42 --scenario chaos --ops 40
cargo run --release --locked -p canban-sim --bin canban-sim -- shrink --seed 42 --ops 40
mise run random-sim
```

## Real-Process Fault Calibration (`vortex-lite`)

To calibrate in-process DST against real OS process, socket, and SQLite WAL behavior (inspired by TigerBeetle's `vortex.zig`), [`scripts/vortex-lite.py`](../scripts/vortex-lite.py) drives a real compiled `canban` AppServer binary in a completely isolated temporary home through a local TCP fault-injecting proxy (latency + pre-forward and mid-response TCP resets), OS process freeze/thaw (`SIGSTOP` / `SIGCONT`), and abrupt crash/restart (`SIGKILL`). After recovery, it verifies every acknowledged project, card, edit, note, and comment via live read RPCs and runs `PRAGMA quick_check` and `PRAGMA foreign_key_check` on the on-disk `canban.sqlite`.

```sh
# Build/discover `canban` and run real-process black-box fault calibration
mise run vortex-lite

# Or invoke directly with explicit binary, seed, op count, and JSON report
python3 scripts/vortex-lite.py --bin target/debug/canban --seed 2026 --ops 12 --report-json /tmp/vortex-report.json
```
