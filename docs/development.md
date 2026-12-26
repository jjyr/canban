# Development Guide

Cross-cutting engineering conventions, deterministic runtime rules, and branch-scoped development isolation.

## Naming, Licensing & Core Contracts

- **Crate layout & naming:** Cargo packages use `canban-<name>` in `crates/<name>/` (omitting `canban-` in module/file names). CLI binary is `canban`; desktop binary is `canban-ui`.
- **License:** Apache-2.0 (`Copyright 2026 JJy <jjyruby@gmail.com>`, root [`LICENSE`](../LICENSE)). Workspace crates inherit `license.workspace = true`; preserve third-party notices.
- **English-only:** Keep all product UI copy, docs, prompts, and skills strictly in English. Get explicit user approval before modifying prompts.
- **Command Palette & Read/Execute separation:** Every user-executable action shares one intent/eligibility path across pointer, shortcut, menu, and Command Palette. Navigation and selection never implicitly launch, resume, merge, or approve work.
- **Subprocess boundary (`canban-exec`):** Route all local CLI probing and child process launches through `crates/exec` (`std::process::Command::new` is disallowed by `clippy.toml`). Isolate updater-spawned processes in `process_group(0)` and kill the group on timeout.
- **Agent-first CLI & RPC:** Default to concise summaries, explicit `--fields`/`--full` expansion (`--human` only pretty-prints), keyset pagination, and idempotent `request_key` write receipts (source of truth: [`crates/cli/src/main.rs`](../crates/cli/src/main.rs), [`crates/app-server/src/commands.rs`](../crates/app-server/src/commands.rs)).
- **Schema & API compatibility:**
  - SQLite migrations: paired transactional `up` / `down` steps in [`crates/storage/src/migrations.rs`](../crates/storage/src/migrations.rs).
  - Workflow YAML migrations: sequential upgrades in [`crates/workflow-engine/src/migrations.rs`](../crates/workflow-engine/src/migrations.rs); runtime/UI target `CURRENT` only.
  - `DESKTOP_API`: bump in [`crates/updater/src/lib.rs`](../crates/updater/src/lib.rs) whenever UI ↔ `AppServer` compatibility changes.

## Time-Dependent Logic and Deterministic Testing

Per [`AGENTS.md`](../AGENTS.md): **do not write new `#[test]` / `#[tokio::test]` unit tests** unless explicitly requested. Verify new capabilities, state transitions, and bug fixes through Deterministic Simulation Testing in `crates/sim` ([DST guide](dst.md)) and record failing chaos seeds in `crates/sim/corpus/regressions.txt`.

- **Explicit `now` / `Clock`:** Express timeouts, backoff, debounce, cooldowns, and grace periods with explicit `now` or an injected `Clock`—never stray `SystemTime::now()`, `Utc::now()`, or wall-clock sleeps in core runtime/sync crates.
- **Scoped seams, zero global mutable statics:** Inject per-instance `Clock`, `IdGen`, `CommandRunner`, `StorageFaultInjector`, and `Failpoints` so parallel `canban-sim random --jobs N` stays isolated and deterministic.
- **Complete post-conditions:** Wait for both state mutation and observable side effects via virtual time or explicit synchronization, never wall-clock delays.

## Development Instances, Startup, and Isolation

Never touch `~/.canban` during development, testing, snapshots, or DST runs. Use isolated temporary homes (`XDG_STATE_HOME` / `XDG_CONFIG_HOME`) or branch-scoped dev instances managed by [`scripts/dev.py`](../scripts/dev.py):

```sh
mise run dev                             # start/replace current branch's isolated instance
mise run dev-stop                        # stop current branch's instance (idempotent)
mise run dev-stop -- --branch <name>     # stop a specific branch instance
mise run dev-stop -- --all               # stop all instances for this checkout
mise run dev -- --home /abs/path/dev-a   # explicit dev home (or CANBAN_HOME=...)
mise run dev-stop -- --home /abs/path/dev-a
```

Isolation guarantees:
- Each checkout + Git branch gets its own `<checkout>/.local/dev/<branch-label>-<hash>/` home (`canban.sqlite`, `app.sock`, `server.lock`, `CanbanDev.app` / `CanbanDev/`). Bundles embed `dev-instance.json`; missing/relocated bindings fail closed instead of falling back to `~/.canban`.
- `--home` overrides `CANBAN_HOME`, which overrides branch selection (`--branch` cannot combine with either). Any path resolving to `~/.canban` is refused. `CANBAN_ENDPOINT` is attach-only and rejected by dev management commands.
- Unix domain socket paths must fit OS `sun_path` limits (104 bytes macOS, 108 bytes Linux); use a shorter `--home` if a checkout path is too long.
- Shutdown validates recorded PID, launch time, command, and executable path (`/proc/<pid>/exe` on Linux) and verifies `expected_pid` on `app.shutdown`—never using global process-name kills.
- Desktop startup runs `ui::startup::Bootstrap` to check `DESKTOP_API` compatibility; bound Dev Apps disable channel release discovery (`mise run dev` rebuilds them).

## Verification, Install & Release Pointers

- `mise run check` — `cargo fmt --check` + `cargo check --workspace --all-targets --locked`
- `mise run lint` — `cargo fmt --check` + `scripts/lint-ui-consistency.py` + `cargo clippy --workspace --all-targets --locked -- -D warnings`
- `mise run ui-snap` — deterministic Desktop NSH + Mobile WebUI Light/Dark PNG capture (`scripts/ui-snap.py`)
- `mise run test` — retained nextest suite (keep `--workspace` when filtering with `-E 'package(...)'`)
- `mise run test-dev` / `mise run test-package` / `mise run acceptance-dev` — dev startup & packaging checks
- `mise run install-app` — build release & install local app (`scripts/install-app.py`)
- `mise run release` — dispatch GitHub Release (`scripts/release.py`)
- Git hooks (`hk.pkl`): `mise exec -- hk install --mise` (`pre-commit` runs `check`; `pre-push` runs `lint`).
