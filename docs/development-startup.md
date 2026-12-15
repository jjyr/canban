# Development Instances, Startup, and Isolation

Branch-scoped development startup isolates every Git checkout and branch into its own Canban home, bundle identity, and AppServer process so development never touches an installed `~/.canban` home.

## Start and Stop

Run these commands from the target Git checkout:

```sh
mise run dev
mise run dev-stop
```

`mise run run` uses the same entry point as `dev`. Starting builds the UI, CLI, and updater binaries and launches the selected instance in the background. Stopping builds nothing. Repeating `mise run dev` gracefully replaces that instance's UI and AppServer while preserving its data. Repeating `mise run dev-stop` succeeds idempotently when the instance is already stopped.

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

The generated bundle embeds `Contents/Resources/dev-instance.json` (macOS) or `share/dev-instance.json` (Linux), binding both its UI and CLI to that home and application identity. Launching a generated Dev bundle directly does not require shell environment variables. A missing or relocated binding is rejected rather than falling back to `~/.canban`; re-run `mise run dev` to regenerate the bundle. Standard `.local/Canban.app` (macOS) and `.local/canban` (Linux) builds remain installable release artifacts and are not branch-bound Dev Apps.

## Switching Branches and Selecting a Custom Home

Switching Git branches selects a different instance without stopping the previous branch. Stop a specific branch or all instances belonging to the current checkout:

```sh
mise run dev-stop -- --branch feature/editor
mise run dev-stop -- --all
```

`--all` enumerates only instances recorded under the current checkout, leaving other checkouts and installed applications untouched. It ignores environment home overrides and cannot be combined with `--home`.

To use a custom development home, pass the same selection to start and stop:

```sh
CANBAN_HOME=/absolute/path/dev-a mise run dev
CANBAN_HOME=/absolute/path/dev-a mise run dev-stop
# Equivalent explicit flag:
mise run dev -- --home /absolute/path/dev-a
mise run dev-stop -- --home /absolute/path/dev-a
```

Selection rules:
- `--home` takes precedence over `CANBAN_HOME`; either overrides branch selection.
- `--branch` cannot be combined with `--home` or `CANBAN_HOME`.
- Detached `HEAD` uses `detached-<commit>` as its branch label.
- The installed `~/.canban` path (including any symlink resolving to it) is always refused by development commands.
- Unix domain socket paths must fit native `sun_path` limits (`104` bytes on macOS, `108` bytes on Linux); long checkout paths fail with an actionable error suggesting a shorter explicit `--home`.
- On Linux, executable identity in `server.json` and `ui.json` resolves `/proc/<pid>/exe` (stripping any `" (deleted)"` suffix) to avoid 15-character `comm` truncation.

## Home Ownership and Isolation Rules

One Canban home owns one SQLite database, `app.sock`, `server.lock`, `server-id`, configuration, and update journal:

- Compatible UI clients may share one AppServer, but independent writers must never target the same home. Use separate homes for concurrently developed versions.
- Home-scoped controller ownership (`.dev-owner.json` / `.dev-control.lock`) prevents different checkouts from managing the same explicit home.
- `CANBAN_ENDPOINT` is attach-only: development management commands reject it, and bound Dev Apps refuse endpoint overrides that would escape their instance.
- Normal installed `Canban.app` builds retain standard `CANBAN_HOME` / `~/.canban` resolution.
- When running isolated tests or DST suites, always use disposable temporary homes and isolated `XDG_STATE_HOME` / `XDG_CONFIG_HOME` paths, never touching `~/.canban`.

## Ownership and Shutdown Sequence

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

Stop runs only the shutdown half. Before signalling a UI or shutting down a service, the controller verifies the recorded launch time, full command, executable path, PID, and responding AppServer's home/PID. Stale/reused PIDs or unrecorded services are never terminated, and no global process-name kill is used. `app.shutdown` re-checks `expected_pid` on the server side. Successful stop removes only process records; databases, configs, and bundles remain intact.

Desktop translates `SIGTERM`/`SIGINT` into normal quit, flushing pending drafts before releasing its process record. Finder-launched bound Dev Apps write the same process records and can be stopped through `mise run dev-stop`.

## Startup Gate, Updates, and Compatibility

Desktop startup runs a bootstrap gate (`ui::startup::Bootstrap`) before mounting the main workspace:
1. Connects to or starts `AppServer` (`AppClient::connect_or_start`).
2. Connection or home-binding errors render the startup error panel (**Retry** / **Quit**) without opening SQLite.
3. Compatibility is checked against `DESKTOP_API` (and published release versions when present):
   - **Older local backend (installed App)**: offers **Update backend** using the installed App's own binaries (migrating pending schema if needed, with no download or downgrade).
   - **Newer backend**: permits entry with a newer-App notice.
   - **Bound Dev Apps & explicit endpoints**: disable channel release discovery and installation in AppServer (including manual check/install RPCs). Rebuild with `mise run dev` to update a dev instance.

Intentional `CANBAN_UPDATE_*` fixture variables are preserved, while inherited agent/session/endpoint bindings are stripped from child environments. See [Updates and Backend Activation](updates.md) for the release-check and activation contract.

### Known Remaining Isolation Gaps

- **Generic attached-client identity/negotiation**: Managed dev startup verifies its exact PID, home, and build metadata, while generic remote attachment still relies on `DESKTOP_API` / release ordering rather than binding an expected `server-id` and negotiating a compatibility range.
- **Multi-client service upgrade coordination**: Backend activation currently coordinates its initiating UI window; coordinating all connected clients across a shared-service upgrade remains tracked for future work in the updater coordinator.

## Verification

```sh
mise run test-dev
mise run test-package
mise run acceptance-dev
# Optional native window inspection:
mise run acceptance-dev -- --native
```

Selection and packaging tests cover checkout/branch identity, sanitization collisions, detached `HEAD`, explicit homes, installed-home refusal, socket path limits, child environment scrubbing, and signed Dev App assembly. The acceptance suite exercises concurrent branches/checkouts, restart/stop, `--branch`, `--all`, home overrides, foreign-process refusal, and disabled updates using disposable checkouts and homes.
