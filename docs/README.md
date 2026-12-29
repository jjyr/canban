# Canban Documentation

Canban is a Kanban-centered engineering workbench built in Rust: a standalone `AppServer` (`canban serve` / remote `canband`) owns SQLite persistence, the Workflow Engine, Scheduler, 100% ACP agent execution, and embedded `canban-pty` (`libghostty-vt`), serving a native NSH Desktop UI (`canban-ui`), a Mobile Web App PWA (`canban-web` / `canban-web-app`), `canban-ios`, and the `canban` CLI.

Code and public APIs are the single source of truth. `docs/` keeps only the core invariant guides below.

## Code-of-Truth Pointers

- **Workflow YAML schema (`CURRENT`):** [`crates/workflow-engine/src/migrations.rs`](../crates/workflow-engine/src/migrations.rs)
- **Desktop ↔ AppServer API (`DESKTOP_API`):** [`crates/updater/src/lib.rs`](../crates/updater/src/lib.rs)
- **SQLite schema (`CURRENT`):** [`crates/storage/src/migrations.rs`](../crates/storage/src/migrations.rs)
- **UI Kit primitives & semantic tokens:** [`crates/ui-kit/src/lib.rs`](../crates/ui-kit/src/lib.rs)
- **Workspace crates & NSH pin:** [`Cargo.toml`](../Cargo.toml)

## Core Guides

| Document | Scope |
| --- | --- |
| [Architecture](architecture.md) | Crate boundaries, `~/.canban/` ownership, acyclic dependency rule, bounded `Snapshot` & write-receipt contracts |
| [Bot Autopilot](autopilot.md) | Per-project autonomous queue execution, Desktop & Mobile controls, card cap inheritance, debounce/circuit breakers, RPCs & MCP tools |
| [UI Architecture](ui-architecture.md) | `canban-ui-kit` API as UI source of truth, hard UI invariants, element budgets, `ui-snap` visual loop, NSH workarounds |
| [Development Guide](development.md) | Naming, Apache-2.0 license, deterministic `Clock`/`canban-exec` rules, branch-scoped `dev` isolation, release pointers |
| [Deterministic Simulation Testing (DST)](dst.md) | Turmoil-backed `canban-sim` architecture, failpoints, `InvariantOracle`, regression corpus, and CI gates |

## Core Commands

```sh
# Format + compile check
mise run check

# Format + UI consistency lint + Clippy (-D warnings)
mise run lint

# Deterministic Light + Dark PNG snapshots (Desktop NSH + Mobile WebUI)
mise run ui-snap

# Deterministic Simulation Testing (primary verification harness)
cargo run --release --locked -p canban-sim --bin canban-sim -- corpus --jobs 4 --seed-timeout 60
cargo run --release --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage --seed-timeout 60
cargo run --release --locked -p canban-sim --bin canban-sim -- random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --seed-timeout 60 --assert-coverage

# Isolated branch-scoped dev instance (never touches ~/.canban)
mise run dev
mise run dev-stop

# Retained unit tests (regression check only; do not add new unit tests)
mise run test

# Install / release
mise run install-app
mise run release
```
