# Development Conventions, Startup, and Isolation

Cross-cutting engineering rules and branch-scoped development startup for the Canban Rust workspace.

## Scope and Application Operations

- Read the current feature contract before extending behavior, and keep all product UI copy, docs, prompts, and skills strictly in English.
- **Command Palette parity:** Every user-executable UI operation across global chrome, Chats, Board, Task, Diff & Review, Git, Schedules, Insights, and Settings should dispatch the same intent and eligibility checks whether triggered by pointer, shortcut, menu, or Command Palette (`Command+/` / `/` / `Command+O` with `>`).
- **Read vs Execute separation:** Navigation, list selection, and Back/Forward restore context without launching, resuming, retrying, merging, or approving work.
- **Distinct state dimensions:** Keep workflow stage, execution outcome, runtime status, connection health, and human approval gates strictly separate. Neither PTY exit nor idle output substitutes for an explicit completion report, and reading a notification never approves a human gate.
- **Bounded `Snapshot` & non-blocking RPCs:** Keep `Snapshot` (`app.state`) bounded to active projections (`card_summaries`, `reminders`, `sound_event_ids`); serve unbounded histories via paginated or on-demand RPCs (`timeline.list`, `insights.events`). Judge cache freshness by request start time, canonicalize external polls before diffing, and return hydratable write receipts (including updated `revision`) from mutation RPCs without waiting for a full workspace refresh.
- **Process execution & isolation:** Route all local CLI probing and child process launches through `crates/exec` (`std::process::Command::new` is disallowed by `clippy.toml`). Isolate updater-spawned processes in their own process group (`process_group(0)`) and kill entire process groups on timeout.
- **Agent RPC and CLI design:** Default to concise summaries and trustworthy write receipts; AppServer owns filtering, field selection, and pagination (`--human` only pretty-prints). See [Agent Response Contract](agent-response-contract.md).

## Cargo Package Names, UI Rules & License

Cargo packages use the `canban-` prefix; directories under `crates/` and source filenames omit it (e.g., `crates/scheduler/Cargo.toml` declares `name = "canban-scheduler"` with `src/timers.rs`). See the full crate table in [Canban Architecture](architecture.md#crate-boundaries). The CLI binary is `canban`; the desktop binary is `canban-ui`.

UI development follows [UI Architecture](ui-architecture.md):
- Keep generic tokens, motion primitives, and styled controls in `canban-ui-kit` (zero AppServer, persistence, or domain dependencies). Keep product components, presenters, and screens in `canban-ui`.
- **No explanatory UI copy** and **flat hierarchy, no nested borders** (use 1px hairline dividers on the canvas).
- Verify UI components and end-to-end flows in an isolated `mise run dev` / `mise run dev-stop` instance; compilation alone is not acceptance.
- Keep the main thread free of synchronous heavy system/Git/snapshot work and retain heavy stateful subtrees across navigation.

Canban is licensed under Apache-2.0 (`Copyright 2026 JJy <jjyruby@gmail.com>`, root [LICENSE](../LICENSE)). Workspace packages inherit `license.workspace = true`. Retain original third-party notices when importing external code or assets.

## Time-Dependent Logic and Deterministic Testing

Canban follows two testing rules ([AGENTS.md](../AGENTS.md)): **do not write new `#[test]` / `#[tokio::test]` unit tests** unless explicitly requested, and apply **DST-first verification** ([DST Architecture](dst.md)) by wiring new capabilities, state transitions, backend-coupled UI projections, and bug reproductions directly into `crates/sim` (scenarios, `chaos` ops, injectable `Failpoints`/fault seams, oracle invariants, and `crates/sim/corpus/regressions.txt`). Keep existing retained tests passing unless intentionally retired or replaced by DST coverage.

Keep time-based state transitions deterministic and decoupled from OS scheduling and wall-clock sleeps:
- **Explicit `now` / `Clock` for pure state machines:** Express timeouts, debounce/coalesce windows, grace periods, retry backoff, and cooldowns with explicit `now` or an injected `Clock` rather than stray `SystemTime::now()` / `Utc::now()` calls.
- **No wall-clock races in tests:** Never rely on short wall-clock `sleep`s to prove event propagation or absence; use virtual-time advancement or explicit synchronization primitives.
- **Wait for complete post-conditions:** Wait for both state mutation and observable side effects rather than wall-clock proxies.
- **Scoped seams over global mutable statics:** Inject per-instance `Clock`, `IdGen`, `CommandRunner`, `StorageFaultInjector`, and `Failpoints` rather than process-global mutable statics (which break parallel `canban-sim random --jobs N`).

## Database, Workflow Migrations, and Compatibility

- **SQLite migrations:** Paired transactional `up` / `down` steps; see [Releases & Updates](updates.md#migration-authoring-rules).
- **Workflow YAML migrations:** Increment `migrations::CURRENT` (currently `15`) and append a sequential `Migration` step in `crates/workflow-engine/src/migrations.rs`. Authoring, compilation, and Studio UI target `CURRENT` only.
- **`DESKTOP_API`:** Increment `DESKTOP_API` in `crates/updater/src/lib.rs` whenever UI ↔ `AppServer` compatibility changes (RPCs, `Snapshot`/events, or compiled Workflow YAML capabilities).

## Verification and Git Hooks

- `mise run check`: `cargo fmt --all -- --check` + `cargo check --workspace --all-targets --locked`.
- `mise run lint`: `cargo fmt --all -- --check` + `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- `mise run test`: runs retained `cargo nextest run --workspace` tests (always keep `--workspace` when filtering with `-E 'package(...)'` to avoid feature-graph rebuilds).
- `canban-sim`: run `corpus`, `run --seeds 1 --assert-coverage`, and `random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --assert-coverage`.
- Git hooks (`mise exec -- hk install --mise` via `hk.pkl`): `pre-commit` runs `mise run check`; `pre-push` runs `mise run lint` (both skip doc-only commits).

## Development Instances, Startup, and Isolation

Branch-scoped development startup isolates every Git checkout and branch into its own Canban home, bundle identity, and AppServer process so development never touches an installed `~/.canban` home.

### Start and Stop

```sh
mise run dev
mise run dev-stop
```

`mise run run` uses the same entry point as `dev`. Starting builds the UI, CLI, and updater binaries and launches the selected instance in the background. Stopping builds nothing. Repeating `mise run dev` gracefully replaces that instance's UI and AppServer while preserving its data. Repeating `mise run dev-stop` succeeds idempotently when already stopped.

By default, an instance is keyed by the canonical checkout path and current Git branch. Branch names are sanitized for display and paired with a hash of the original name so `feature/editor` and `feature-editor` never collide. Different checkouts and worktrees receive distinct application identities.

```text
<checkout>/.local/dev/<branch-label>-<hash>/
  instance.json             checkout, branch, home, and application binding
  control.lock              serializes start/stop for this instance
  ui.json / server.json     PID, launch time, command, and executable records
  ui.lock                   one UI process per instance
  CanbanDev.app/            macOS: unique signed bundle and application ID
  CanbanDev/                Linux: bundle directory (`bin/`, `bundle.json`, `share/dev-instance.json`)
  home/
    canban.sqlite
    app.sock
    server.lock
    .dev-owner.json         checkout/controller ownership
    .dev-control.lock       coordinates controllers using this home
    config/
    server.log / ui.log
    updates/
```

The generated bundle embeds `Contents/Resources/dev-instance.json` (macOS) or `share/dev-instance.json` (Linux), binding both its UI and CLI to that home and application identity. A missing or relocated binding is rejected rather than falling back to `~/.canban`; re-run `mise run dev` to regenerate the bundle. Standard `.local/Canban.app` (macOS) and `.local/canban` (Linux) builds remain installable release artifacts and are not branch-bound Dev Apps.

### Switching Branches and Selecting a Custom Home

Switching Git branches selects a different instance without stopping the previous branch. Stop a specific branch or all instances belonging to the current checkout:

```sh
mise run dev-stop -- --branch feature/editor
mise run dev-stop -- --all
```

`--all` enumerates only instances recorded under the current checkout, leaving other checkouts and installed applications untouched. To use a custom development home, pass the same selection to start and stop:

```sh
CANBAN_HOME=/absolute/path/dev-a mise run dev
CANBAN_HOME=/absolute/path/dev-a mise run dev-stop
# Equivalent explicit flag:
mise run dev -- --home /absolute/path/dev-a
mise run dev-stop -- --home /absolute/path/dev-a
```

Selection rules:
- `--home` takes precedence over `CANBAN_HOME`; either overrides branch selection. `--branch` cannot be combined with `--home` or `CANBAN_HOME`.
- Detached `HEAD` uses `detached-<commit>` as its branch label.
- The installed `~/.canban` path (including any symlink resolving to it) is always refused by development commands.
- Unix domain socket paths must fit native `sun_path` limits (`104` bytes on macOS, `108` bytes on Linux); long checkout paths fail with an actionable error suggesting a shorter explicit `--home`.
- On Linux, executable identity in `server.json` and `ui.json` resolves `/proc/<pid>/exe` (stripping any `" (deleted)"` suffix) to avoid 15-character `comm` truncation.

### Home Ownership, Isolation, and Shutdown Sequence

One Canban home owns one SQLite database, `app.sock`, `server.lock`, `server-id`, configuration, and update journal:
- Compatible UI clients may share one AppServer, but independent writers must never target the same home.
- Home-scoped controller ownership (`.dev-owner.json` / `.dev-control.lock`) prevents different checkouts from managing the same explicit home.
- `CANBAN_ENDPOINT` is attach-only: development management commands reject it, and bound Dev Apps refuse endpoint overrides that would escape their instance.
- When running isolated tests or DST suites, always use disposable temporary homes and isolated `XDG_STATE_HOME` / `XDG_CONFIG_HOME` paths, never touching `~/.canban`.

```text
select checkout + branch (or explicit home)
  -> acquire instance/home controller locks
  -> validate recorded processes and current socket owner
  -> request normal UI quit and flush pending drafts
  -> app.shutdown(expected_pid) -> wait for server.lock release
  -> package the matching instance bundle
  -> start AppServer -> verify PID/home/build/update policy
  -> start UI -> wait for rendered-frame readiness record
```

Before signalling a UI or shutting down a service, the controller verifies recorded launch time, full command, executable path, PID, and responding AppServer's home/PID. Stale/reused PIDs or unrecorded services are never terminated, and no global process-name kill is used. `app.shutdown` re-checks `expected_pid` on the server side. Successful stop removes only process records; databases, configs, and bundles remain intact.

### Startup Gate, Updates, and Compatibility

Desktop startup runs a bootstrap gate (`ui::startup::Bootstrap`) before mounting the main workspace:
1. Connects to or starts `AppServer`.
2. Connection or home-binding errors render the startup error panel (**Retry** / **Quit**) without opening SQLite.
3. Compatibility is checked against `DESKTOP_API` (and published release versions when present):
   - **Older local backend (installed App):** offers **Update backend** using the installed App's own binaries (migrating pending schema if needed, with no download or downgrade).
   - **Newer backend:** permits entry with a newer-App notice.
   - **Bound Dev Apps & explicit endpoints:** disable channel release discovery and installation in AppServer. Rebuild with `mise run dev` to update a dev instance.

Intentional `CANBAN_UPDATE_*` fixture variables are preserved, while inherited agent/session/endpoint bindings are stripped from child environments. See [Releases & Updates](updates.md) for the release-check and activation contract.

### Dev Startup Verification

```sh
mise run test-dev
mise run test-package
mise run acceptance-dev
# Optional native window inspection:
mise run acceptance-dev -- --native
```
