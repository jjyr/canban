# Multi-Host Daemons, Unified Client & Offline Sync

This contract defines how Canban clients connect simultaneously to a local `AppServer` (`canban serve`) and one or more remote `canband` instances (such as an always-on Linux server over Tailscale or SSH), how `canban-client` unifies Desktop, Mobile, and CLI access, and how `canban-sync` provides offline editing and 3-way reconciliation across all platforms.

---

## 1. Product Goals & System Architecture

1. **Offline-resilient autonomous progression:** Each host runs a self-contained `canband` daemon with 100% ACP agent execution and built-in `canban-pty` (`libghostty-vt`), owning its own SQLite WAL database, Projects, Tasks, Workflow Engine, Scheduler, and Git worktrees. When the user's laptop sleeps or goes offline, remote `canband` hosts continue advancing Tasks, collecting Agent reports, running Queue Merge, and polling linked GitHub repositories.
2. **Simultaneous multi-host client:** `Canban.app` connects to `This Mac` (`local`) and configured remote hosts concurrently. Local Projects remain live when offline; remote Projects seamlessly stream updates and surface unread/action badges as soon as connectivity returns.
3. **Tailscale-first direct data plane with SSH bootstrap/fallback:** JSON-RPC calls, `app.subscribe` push streams, and live manual Shell byte streams share a **single persistent TCP connection encrypted end-to-end with `Noise_XX_25519_ChaChaPoly_BLAKE2s`**, multiplexed with `yamux/1` (`transport.mux`), and authenticated by **Noise X25519 client public keys** (via single-use `pair_...` codes, SSH pairing, or Tailscale `WhoIs` auto-auth). SSH is used for one-click remote bootstrap/pairing/upgrades and as a managed Unix-socket tunnel fallback.
4. **First-class Linux daemon & Diagnostics:** Remote `canband` runs headlessly on Linux (`x86_64` and `aarch64`) as well as macOS, with `systemd --user` (+ linger) service installation and an integrated **Settings → Diagnostics** page.

### Unified Client Layering (`canban-client`)

All clients—Desktop UI (macOS/Linux), Mobile (`canban-ios` and Mobile Web App PWA via `canban-web` / `canban-web-app`), and CLI (`canban`)—consume a single **`canban-client`** layer built directly on **`canban-transport`** and **`canban-sync`**:

```text
  Desktop UI (macOS/Linux)    Mobile (PWA / canban-ios)        CLI (`canban`)
              \                             |                        /
               v                            v                       v
                         canban-client (single client core)
        +--------------------------------------------------------------+
        |  SingleHostSession   (lightweight handshake + RPC for CLI)   |
        |  MultiHostClient     (routing, push, merge, outbox, pairing) |
        +--------------------------------------------------------------+
                                            |
                       HostConnector + HostStore + ClientCapabilities
                                            |
                                            v
                         canban-transport (pure wire layer)
        Noise_XX E2EE · pubkey / pair_... / Tailscale WhoIs auth · yamux/1 mux · PTY relay
```

- **`HostConnector`** abstracts turning a `HostTransport` (`Tcp`, `Local`, `Ssh`) into a `ClientTransport` plus an optional lifecycle `Lease`: `TcpConnector` is built-in on all platforms, while `LocalUnixConnector` (`local-daemon` feature) and `SshConnector` (`ssh` feature) live behind desktop/CLI Cargo features. Mobile builds compile with `--no-default-features` and stay free of `canban-app-server`, `rusqlite`, `canban-exec`, and `canban-updater`.
- **Single implementation:** Once a `ClientTransport` is established, `app.ping` + `app.state` handshake, `server_id` verification, `app.subscribe` push + polling fallback, `Snapshot`/`RuntimeState` merging, entity-host routing, `RemotePtyTransport`, and `canban-sync` offline outbox/read-cache/3-way conflict resolution all run through `MultiHostClient`. Short-lived CLI commands use `SingleHostSession` for millisecond startup. Runtime `ClientCapabilities` (`local_host`, `ssh`, `local_tailscale_discovery`, `self_update`) drive UI feature visibility without scattering `#[cfg]` branches.

---

## 2. Daemon Network Listener, Security & Pairing (`canban serve`)

- **Local Unix socket preserved:** `canban serve` always binds `<home>/app.sock` (`0600`) for local CLI and local Agent callbacks without requiring a token.
- **Persistent listener configuration (`<home>/config/server.json`):**
  ```json
  {
    "tailscale": true,
    "port": 7680,
    "listen": null,
    "trust_tailscale_self": true
  }
  ```
  `canban serve --tailscale [--port 7680]` or `canban serve --listen <ip>:<port>` persists or overrides the TCP listener so service restarts (`systemd --user` / `launchd`) retain reachability. `trust_tailscale_self` defaults to `true`.
- **Mandatory `Noise_XX` E2EE (`canban-transport::noise`):**
  - Every TCP connection starts with the 4-byte wire preface `CBN1` followed by a `Noise_XX_25519_ChaChaPoly_BLAKE2s` mutual handshake (`snow`, pure Rust). Legacy plaintext JSON-RPC (`{...}`) clients receive a JSON-RPC `-32002` upgrade error and are closed immediately (zero silent plaintext downgrade).
  - Each `canband` persists a static X25519 server keypair in `<home>/noise.key` (`0600`), and each client persists a static X25519 keypair in `<data_dir>/client_noise.key` (`0600`, or via `CredentialStore`).
  - **Strict host-key pinning:** Non-Tailscale TCP endpoints **must** include a 32-byte server public key (`?pk=<base64url>`) in the pairing URI / `SavedHost`. The client verifies the server's static key after Noise Message 2 and **before** Message 3, aborting on mismatch (`HostConnectionState::KeyMismatch`, halting retries with zero dials) without revealing client identity or consuming a pairing code. Tailscale addresses allow first-time `WhoIs` TOFU (`server_pubkey: None`) and pin the learned `server_pubkey` into `hosts.json`.
- **Pure public-key authentication (`authorized_devices.json`, `pair_...`, and Tailscale WhoIs):**
  1. **Authorized device key (`TcpAuthMode::Key`):** `client_pubkey` is present in `<home>/authorized_devices.json` (`0600`).
  2. **Single-use pairing code (`TcpAuthMode::PairingCode("pair_...")`):** A valid 5-minute code from `<home>/pairing_codes.json` (`0600`) is consumed once and atomically registers `client_pubkey` into `authorized_devices.json`.
  3. **Tailscale WhoIs same-account auto-auth (`TcpAuthMode::Tailscale`, default enabled):** `SystemTailscaleVerifier` verifies the source IP is in Tailscale CGNAT/ULA ranges (`100.64.0.0/10` / `fd7a:115c:a1e0::/48`), checks matching personal `UserID` from `tailscale status --json` and `tailscale whois --json <peer_addr>`, and strictly rejects tagged nodes, unauthorized machines, and sharee nodes.
- **Single-connection `yamux/1` multiplexing & live revocation:** Connected TCP clients run `yamux/1` inside `NoiseStream` for concurrent JSON-RPC, `app.subscribe` push streams, and Shell PTY relays. Calling `device.revoke` (`canban device revoke <id>` or `Settings → Hosts → Revoke`) immediately kicks that device's active session via `RevocationBus`.
- **On-demand Tailnet discovery (`host.discover_canban`):** Probes linked hosts and online same-`UserID` Tailscale peers on demand (never background-polled; up to 16 workers, 1.5s timeout).
- **CLI pairing, device & service commands:**
  - `canban pair [--port 7680] [--client-pubkey <b64>] [--device-name <name>] [--json]`
  - `canban device {list | invite | authorize --pubkey <b64> --name <name> | revoke <id>}`
  - `canban service install [--tailscale] [--port 7680]` / `canban service status`

---

## 3. Client Routing, State Machine & Offline Snapshot Cache

Connection events retain their host identity in a client-side `HostEvent` envelope without changing AppServer RPC payloads. Status transitions (`Connecting`, `Offline`, `Updating`, `ApiMismatch`, `KeyMismatch`, `AuthFailed`) update host status only; only a transition from not connected to `Connected` emits that host's `resync` (never invalidating another host's Git reads). Incompatible daemon probes back off for 30 seconds unless the user explicitly reconnects.

`MultiHostClient` persists configured hosts via `HostStore` (`<local-home>/config/hosts.json` on desktop; iOS Keychain / `FileCredentialStore` on mobile):
- **Host entries:** Built-in `local` (`<local-home>/app.sock`) plus remote hosts over `Transport::Tcp { addr, server_pubkey }` or desktop `Transport::Ssh { target, remote_home }`.
- **Loopback / duplicate-authority guard:** Checks `server_id` from `app.ping` against `local` and existing hosts to prevent accidental self-connections or cloned-home collisions.
- **Daemon updates:** Triggering `update.daemon` transitions the host to `Updating`, guards duplicate calls, extends RPC read timeout to 20 minutes for downloads, and polls bounded post-restart reconnection (`ApiMismatch` → `Updating` → `Connected`).
- **Host-tagged entities & O(1) routing:** `Project`, `Card`, `TerminalEntry`, `WorkflowRun`, `WorkflowSource`, `WorkflowRevision`, `ManagedWorktree`, `ConfigurationSession`, and `MergeBatch` carry `host_id` (`"local"` by default, stamped on remote merge). Raw entity IDs stay unchanged; operations route by explicit `host_id` → entity ownership (`entity_hosts`) → active Project's `host_id` → `local`.
- **Git & GitHub scope:** Git (`Diff & Review`) runs on the selected Project/Card's owning `canband`. GitHub account settings bind to `local`, while remote `canband` hosts use their own `gh` CLI account or synced credentials for 24/7 Issue/PR intake.

---

## 4. Offline Editing & 3-Way Synchronization (`canban-sync`)

When a desktop or mobile client loses connectivity to a remote `canband` daemon, cached Boards, Tasks, and Chats remain editable via `crates/sync` (`canban-sync`). Mutations queue in a persistent per-host outbox (`<local-home>/cache/hosts/<host_id>.outbox.json`, hard cap **500** ops, crash-safe `InFlight` recovery) and synchronize automatically on reconnect.

### Offline Operation Matrix

| Operation | Offline behavior | Reconnect / sync behavior |
| --- | --- | --- |
| Create Task (`CreateCard`) | Allowed; client chooses validated ID (`id`) and projects `number: 0` (`Local`) with `Not synced` badge | Replayed in order; client-chosen ID preserved and server assigns real Task `number` |
| Edit Task `title` / `body` (`UpdateCard`) | Allowed; updates local projection and queues pre-edit `base` (`title`/`body`) | Replayed in order; field-level 3-way auto-merge if disjoint; conflict view if same field changed |
| Add comment (`AddComment`) | Allowed; queued with validated client-chosen comment `id` (`pending: true`, synthetic seq `u64::MAX`) | Replayed in order; server event replaces synthetic comment |
| Send Chat message (`ChatSend`) | Allowed; queued and projected optimistically into the active Chat thread | Replayed in order via `chat.send` |
| Resolve Chat / Inbox action (`ActionResolve`) | Allowed; queued and projected optimistically | Replayed via `action.resolve`; stale/rejected actions surface in Sync errors |
| Move Task to target stage (`MoveCard`) | Allowed; moves optimistically in local Board cache | Applied once toward recorded target stage |
| Resolve / Archive Task (`ResolveCard`) | Allowed; resolves optimistically from cached state | Applied once on reconnect; server rejection surfaces in Sync errors |
| Sync Global Env & Secrets (`SyncGlobalEnv`) | Allowed; enqueues pointer-only sync op (zero secrets written to `.outbox.json`) | Reads latest local DB rows inside `Noise_XX` transport and calls `env.global.sync` |
| Human approval/rejection gates & Delivery | **Disabled online-only** | Available immediately on `Connected` |
| Interactive Workbench / Mobile `Shell` input | **Disabled online-only**; last screen stays visible read-only | Live PTY reattaches on `Connected` |
| Live Git Diff | **Read-only cached patch** (`timeline.list`, `git.compare`, `review.preview`, `git.file_lines`) | Prefetches active Tasks' first `timeline.list` page on `Connected` |

### Outbox Replay, Conflict Resolution & Cache Bounds

- **Optimistic projection & idempotency:** `MultiHostClient::merged_snapshot()` applies pending outbox overlays onto a cloned snapshot (leaving `<host_id>.json` clean) and updates `pending_sync` marks (`Pending` / `Conflict` / `Failed`). Replay runs sequentially (FIFO, blocking only Tasks with unresolved conflicts/failures) using `request_key` idempotency (`operations` table) and optional client-chosen `id` parameters on `card.create` / `comment.add`.
- **3-way field reconciliation:**
  - **Disjoint fields auto-merge:** If server `revision` advanced on different fields (e.g., `stage` changed while client edited `body`), the client rebases onto the new `revision` and retries automatically.
  - **Same-field conflicts:** Opens a comparison view in the Sync screen with `[Use server]`, `[Use mine]`, and `[Edit merged]`.
  - **Rejected moves / archives:** Surfaces the server reason with `[Retry]` and `[Discard]`.
- **Global & Task indicators:** Top banner shows `Offline · Cached · N pending`, `Syncing N…`, or `N conflicts`; unsynced Tasks display a pending badge (`☁̸ Local`).
- **Offline cache bounds:** Snapshots cache under `<local-home>/cache/hosts/<host_id>.json`; `ReadCache` under `<local-home>/cache/hosts/<host_id>/reads/` enforces a **64 MiB LRU byte budget** per host (`DEFAULT_READ_CACHE_BUDGET_BYTES`) for timelines and recently viewed Git Diffs without embedding histories into `Snapshot`.

---

## 5. Multi-Host Environment Variables & Global Secrets Replication

1. **Per-host local layers vs replicated global layer:** Project environment variables & secrets live per-host in that host's SQLite `env_entries` and `vault_entries` (encrypted with `<CANBAN_HOME>/vault.key`). Only **Global Environment & Secrets** (`Settings → App → Environment & Secrets`) replicates across remote `canband` hosts via the explicit **Sync to hosts** button.
2. **Transport confidentiality:** `env.save` and `env.global.sync` transmit directly inside the `Noise_XX` AEAD stream; recipients encrypt secrets at rest under their local `<CANBAN_HOME>/vault.key` (`XChaCha20-Poly1305`).
3. **Pointer-only outbox replication (`MutationKind::SyncGlobalEnv`):** Each remote host tracks `cache/hosts/<host_id>/global-env-sync.json` against the local DB's deterministic global-env fingerprint (including `deleted=1` tombstones). Clicking **Sync to hosts** enqueues a pointer-only `SyncGlobalEnv` op per enabled remote host—**zero secrets are written to `.outbox.json` or disk caches**. During drain, the sender reads active rows and tombstones in one SQLite transaction, sends `env.global.sync`, and resolves conflicts via Last-Write-Wins (`updated_at`).

---

## 6. Desktop UI & `Settings → Diagnostics`

- **Top-chrome `Hosts` pill & popover:** Displays `🟢 N Hosts` (or `🟡` on reconnect/API mismatch, `⚪` when offline) with per-host transport/RTT, active Agent count, inline recovery (`Reconnect`, `Update daemon`, `Open Terminal`, `Configure…`), `+ Connect machine…`, and `Diagnostics →`.
- **`Connect a Machine` wizard:** Supports **Tailscale** (`tailscale status --json`, automatic `ts_auto` WhoIs or SSH pairing/bootstrap), **SSH Host** (`~/.ssh/config` or `user@host`, **Install & Start via SSH**), and **Manual URL / Pairing URI** (`canban://<host:port>?pk=<server_pubkey>#pair_...` or bare Tailscale address).
- **Split `Settings`:** Separates **App** (`Theme & support`, `Terminal`, `Hosts`, `Diagnostics`, `Updates`) from **Host Settings** (`[ Target: This Mac ▾ ]`: `Agent scheduling`, `Agents & Runtimes`, `Runtime & Storage`).
- **`Settings → Diagnostics`:** Inspects Transport & Latency, Canban Service & Storage (`systemd --user` + linger / `launchd`, SQLite WAL sizes, `DESKTOP_API`), PTY & ACP Runtime availability, Execution Toolchain (`git`, `python3`, `tailscale`, `cloudflared`), and live `server.log` / `updater.log` via `diagnostics.status` and `diagnostics.logs`.

## Verification

Multi-host `Noise_XX` auth/pinning/revocation, offline queueing, read-cache fallback, FIFO replay, 3-way disjoint auto-merge, same-field conflict resolution, torn `.outbox.json` recovery, and global env sync are verified continuously in `canban-sim` (`remote_faults`, `multi_client_sync`, `transport_auth`, `client_pages`, `env_sync`, `chaos`). See [DST Architecture](dst.md).
