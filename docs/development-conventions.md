# Development Conventions

Cross-cutting engineering rules for the Canban Rust workspace.

## Scope and Application Operations

- Read the current feature contract before extending behavior, and keep all product UI copy, docs, prompts, and skills strictly in English.
- **Command Palette parity:** Every user-executable UI operation across global chrome, Chats, Board, Task, Diff & Review, Git, Schedules, Insights, and Settings should dispatch the same intent and eligibility checks whether triggered by pointer, shortcut, menu, or Command Palette (`Command+/` / `/` / `Command+O` with `>`).
- **Read vs Execute separation:** Navigation, list selection, and Back/Forward restore context without launching, resuming, retrying, merging, or approving work.
- **Distinct state dimensions:** Keep workflow stage, execution outcome, runtime status, connection health, and human approval gates strictly separate. Neither PTY exit nor idle output substitutes for an explicit completion report, and reading a notification never approves a human gate.
- **Bounded `Snapshot` & non-blocking RPCs:** Keep `Snapshot` (`app.state`) bounded to active projections (`card_summaries`, `reminders`, `sound_event_ids`); serve unbounded histories via paginated or on-demand RPCs (`timeline.list`, `insights.events`). Judge cache freshness by request start time, canonicalize external polls before diffing, and return hydratable write receipts (including updated `revision`) from mutation RPCs without waiting for a full workspace refresh.
- **Process execution & isolation:** Route all local CLI probing and child process launches through `crates/exec` (`std::process::Command::new` is disallowed by `clippy.toml`). Isolate updater-spawned processes in their own process group (`process_group(0)`) and kill entire process groups on timeout.

## Agent RPC and CLI Design

RPC and CLI are Agent-first: default to concise summaries and trustworthy write receipts. AppServer owns filtering, field selection, and pagination; CLI maps `--fields` / `--full` to RPC and controls formatting (`--human`) without expanding content. See [Agent Response Contract](agent-response-contract.md).

## Cargo Package Names and Directory Layout

Cargo packages use the `canban-` prefix; directories under `crates/` and source filenames omit it (e.g., `crates/scheduler/Cargo.toml` declares `name = "canban-scheduler"` with `src/timers.rs`). See the full crate table in [Canban Architecture](architecture.md#crate-boundaries).

```toml
# Root Cargo.toml
[workspace.package]
license = "Apache-2.0"

[workspace.dependencies]
canban-scheduler = { path = "crates/scheduler" }
```

```toml
# crates/scheduler/Cargo.toml
[package]
name = "canban-scheduler"
license.workspace = true
```

The CLI binary is `canban`; the desktop binary is `canban-ui`.

## UI Architecture and Component Development

Follow [UI Architecture](ui-architecture.md):
- Keep generic tokens, motion primitives, and styled controls in `canban-ui-kit` (zero AppServer, persistence, or domain dependencies). Keep product components, presenters, and screens in `canban-ui`.
- **No explanatory UI copy** and **flat hierarchy, no nested borders** (use 1px hairline dividers on the canvas).
- Verify UI components and end-to-end flows in an isolated `mise run dev` / `mise run dev-stop` instance; compilation alone is not acceptance.
- Keep the main thread free of synchronous heavy system/Git/snapshot work and retain heavy stateful subtrees across navigation.

## Time-Dependent Logic and Deterministic Testing

Canban follows two testing rules ([AGENTS.md](../AGENTS.md)): **do not write new `#[test]` / `#[tokio::test]` unit tests** unless explicitly requested, and apply **DST-first verification** ([DST Architecture](dst.md)) by wiring new capabilities, state transitions, backend-coupled UI projections, and bug reproductions directly into `crates/sim` (scenarios, `chaos` ops, injectable `Failpoints`/fault seams, oracle invariants, and `crates/sim/corpus/regressions.txt`). Keep existing retained tests passing unless intentionally retired or replaced by DST coverage.

Keep time-based state transitions deterministic and decoupled from OS scheduling and wall-clock sleeps:
- **Explicit `now` / `Clock` for pure state machines:** Express timeouts, debounce/coalesce windows, grace periods, retry backoff, and cooldowns with explicit `now` or an injected `Clock` rather than stray `SystemTime::now()` / `Utc::now()` calls.
- **No wall-clock races in tests:** Never rely on short wall-clock `sleep`s to prove event propagation or absence; use virtual-time advancement or explicit synchronization primitives.
- **Wait for complete post-conditions:** Wait for both state mutation and observable side effects rather than wall-clock proxies.
- **Scoped seams over global mutable statics:** Inject per-instance `Clock`, `IdGen`, `CommandRunner`, `StorageFaultInjector`, and `Failpoints` rather than process-global mutable statics (which break parallel `canban-sim random --jobs N`).

## Verification and Git Hooks

- `mise run check`: `cargo fmt --all -- --check` + `cargo check --workspace --all-targets --locked`.
- `mise run lint`: `cargo fmt --all -- --check` + `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- `mise run test`: runs retained `cargo nextest run --workspace` tests (always keep `--workspace` when filtering with `-E 'package(...)'` to avoid feature-graph rebuilds).
- `canban-sim`: run `corpus`, `run --seeds 1 --assert-coverage`, and `random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --assert-coverage`.
- Git hooks (`mise exec -- hk install --mise` via `hk.pkl`): `pre-commit` runs `mise run check`; `pre-push` runs `mise run lint` (both skip doc-only commits).
- **Strict isolation:** Always use `mise run dev` / `mise run dev-stop` or disposable temporary homes for testing; never touch `~/.canban`. See [Development Startup & Isolation](development-startup.md).

## Database, Workflow Migrations, and Compatibility

- **SQLite migrations:** Paired transactional `up` / `down` steps; see [Releases & Updates](updates.md#migration-authoring-rules).
- **Workflow YAML migrations:** Increment `migrations::CURRENT` (currently `14`) and append a sequential `Migration` step in `crates/workflow-engine/src/migrations.rs`. Authoring, compilation, and Studio UI target `CURRENT` only.
- **`DESKTOP_API`:** Increment `DESKTOP_API` in `crates/updater/src/lib.rs` whenever UI ↔ `AppServer` compatibility changes (RPCs, `Snapshot`/events, or compiled Workflow YAML capabilities).

## License

Canban is licensed under Apache-2.0 (`Copyright 2026 JJy <jjyruby@gmail.com>`, root [LICENSE](../LICENSE)). Workspace packages inherit `license.workspace = true`. Retain original third-party notices when importing external code or assets.
