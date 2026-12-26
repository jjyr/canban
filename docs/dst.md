# Deterministic Simulation Testing (DST)

`canban-sim` (`crates/sim/`) is Canban's primary verification harness under the workspace's DST-first / no-new-unit-tests policy ([`AGENTS.md`](../AGENTS.md)). It runs full-stack, multi-host deterministic simulations of real `AppServer` instances, SQLite WAL databases, `Noise_XX` E2EE transport, `canban-client::MultiHostClient`, workflow/scheduler/ACP/PTY/GitHub/Bot-Channel logic, and `canban-ui` Shadow UI Projection Oracles inside single-threaded [`turmoil`](https://github.com/tokio-rs/turmoil) stepped via `sim.step()`.

## Simulation Architecture & OS-Boundary Seams

`turmoil` is confined strictly to `crates/sim`. Every simulated `AppServer` runs with `ServerRuntimeEnv { inline_workers: true, .. }` behind seed-driven seams:

- **Network & transport faults:** `CountingHostConnector` wrapping `FaultyTurmoilConnector` and `FaultyStream` over `turmoil::net` (mandatory `Noise_XX` via `DeterministicNoiseRng`, plus `framed_local_transport` for local restart recovery). Injects partitions, one-way drops, hold/release, latency, 1-byte chunking, RST/EOF, timed bidirectional half-open blackholes past the 45s `app.subscribe` keepalive, and server/client crashes or bounces.
- **Per-instance dual-write failpoints (`canban_types::Failpoints`):** Scoped per server/client (`None` overhead in production via `Failpoints::check_opt`) across ACP/PTY, GitHub, merge-batch, Bot Channel, and client `.outbox.json` write windows, with Armed-vs-Fired telemetry mirrored into `CoverageTracker`.
- **SQLite storage faults (`StorageFaultInjector`):** Injects `SQLITE_BUSY` on `BEGIN IMMEDIATE` and `SQLITE_IOERR_WRITE` on WAL `COMMIT`, across `FsDurability::NoSync` and `FsDurability::Full`.
- **Virtual clock & deterministic entropy:** Instance-scoped `TurmoilClock` (`Arc<dyn canban_types::Clock>`) with optional skew/jumps/drift, deterministic `IdGen` (entity IDs + DST Vault keys/nonces), and `DeterministicNoiseRng`.
- **Fail-closed subprocess seam (`SimExec`):** Routes all `canban_exec::CommandRunner` calls to in-process `SimGitRepo` fixtures and deterministic handlers—zero real OS child processes. Unexpected binaries fail closed, increment `exec.blocked_command`, and fail `--assert-coverage`.
- **External simulators:** `SimTailscaleVerifier` (`WhoIs`, `?pk=` pinning, key rotation -> `KeyMismatch`, `ApiMismatch`), `SimGitHub` (REST pagination, ETag `304`, `403`/`429`/`500`/`409`, stale reads), `SimChannelTransport` (Telegram/Discord/Slack/Feishu), and simulated ACP/PTY backends.

## Oracles, Telemetry & Corpus Contract

- **Universal `InvariantOracle` ([`crates/sim/src/oracle/mod.rs`](../crates/sim/src/oracle/mod.rs)):** Checked after every step and at quiescence (`quiesce_natural`):
  - Monotonic `Card.revision`, unique entity IDs, bounded `Snapshot`, multi-entity crash durability, read-your-writes, and at-most-once `request_key` idempotency.
  - Zero background dials in `AuthFailed` / `KeyMismatch`; recursive plaintext secret scanning across snapshots, timelines, wire taps, and `.outbox.json`.
  - Scheduler/workflow bounds (`active_count <= max_agents`, single active run per Task, `waiting_approval => human_gate.is_some()`), notification/reminder parity, and channel protocol invariants.
  - Shadow UI Projection Oracles (`CommittedWrites`, `SnapshotIndex`/`QueueIndex`, column rank order, mounted NSH UI checks) and SQLite `PRAGMA foreign_key_check` + `PRAGMA quick_check`.
- **Swarm `chaos` & shrinker:** Scripted subsystem scenarios plus 6 Swarm `chaos` profiles with automatic prefix binary search + delta-debugging shrinking (`--auto-shrink` / `shrink`).
- **Coverage & negative gates (`--assert-coverage`):** Rejects vacuous faults (`armed > 0 && fired == 0`) and enforces `exec.blocked_command == 0` (`never!` gate).
- **Regression corpus:** Permanent failing-seed regressions live in [`crates/sim/corpus/regressions.txt`](../crates/sim/corpus/regressions.txt) and replay on every CI run. Manual 5-minute chaos soaks run via [`.github/workflows/dst-soak.yml`](../.github/workflows/dst-soak.yml).

## Verification Commands

```sh
# Regression corpus replay
cargo run --release --locked -p canban-sim --bin canban-sim -- corpus --jobs 4 --seed-timeout 60

# CI Gate A: full scripted suite + strict coverage & never! gates
cargo run --release --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage --seed-timeout 60

# CI Gate B: parallel Swarm chaos batch + coverage assertions
cargo run --release --locked -p canban-sim --bin canban-sim -- random \
  --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --seed-timeout 60 --assert-coverage

# Quick local round / seed replay / shrinker / continuous soak
mise run sim
mise run sim -- --seed 42 --scenario chaos --ops 40
cargo run --release --locked -p canban-sim --bin canban-sim -- shrink --seed 42 --ops 40
mise run random-sim
```
