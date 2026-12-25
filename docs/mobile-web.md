# Mobile Web App (PWA), iOS Interaction & Cloudflare Tunnel

Canban Mobile runs as a **Mobile Web App (PWA)** served by `canban-web` / `canban-web-app` (WebAssembly) alongside native `canban-ios` host bindings. Both share `canban-client`, the 3-tab (`Chats | Board | Settings`) navigation, 100% ACP Bot Chats, Task detail (`Conversation | Diff | Shell`), offline sync outbox, `Noise_XX` E2EE, Tailscale `WhoIs` auto-auth, and optional **Cloudflare Named Tunnel** HTTPS exposure.

---

## 1. Mobile Scope & Navigation

Full mobile client connected to remote `canband` daemons over `Noise_XX` end-to-end encrypted TCP (or via the self-hosted Mobile WebUI gateway on `127.0.0.1:7421`):

- **Chats** (default tab): 100% ACP Bot conversations and unified actionable items (`Needs you`, unread `Chats`, Main & Custom Bots, streaming ACP feed, status + jump Task embeds, inline action cards, and **Bot Settings** including per-Bot external **Channels** bindings and pending DM pairings).
- **Board**: Pinned stage pills, horizontally swipeable stage pager (`Carousel`), flat hairline Task rows aligned with desktop `CardTile` hierarchy, Task creation, and searchable Project switching.
- **Task workspace** with **`Conversation | Diff | Shell`** (`Conversation | Diff` on WebUI/PWA) switched via the top `SegmentedControl` (giving `Diff` and `Shell` exclusive horizontal scroll ownership):
  - **`Conversation`**: Task context, Timeline, Workflow Retry / approval controls, Edit Task sheet, and Bot `@<bot-slug>` mention composer.
  - **`Diff`**: Borderless single-column unified Git Diff with file selector pills, line-wrap toggle, and `Return for rework` / `Deliver…`.
  - **`Shell`**: Portable manual human shell PTY (`canban-terminal` over `nsh_base::term` + `GhosttyEmulator`) strictly for ad-hoc human terminal operations, with accessory key bar (`Esc`, `Tab`, `Ctrl`, arrows, `^C`, `⤢`) and Interrupt/Fullscreen controls.
- **Settings**: Flat hairline **`Schedules`** entry, **`Channels`** (managing Telegram, Discord, Slack, and Feishu accounts plus DM pairing approvals; see [Bots & Channels](bots-and-channels.md)), `Hosts`, `Preferences` (`Theme`, `Daily Cutoff`), and `Sync` queue/conflict resolution + Diagnostics.
- **Offline editing:** Cached Boards, Tasks, and Chats remain editable offline via `canban-sync`; see [Multi-Host & Offline Sync](multi-host-and-sync.md#4-offline-editing--3-way-synchronization-canban-sync).

### Visual Style & Gesture Hierarchy

Aligned with [UI Architecture](ui-architecture.md):
- **Flat hierarchy, no nested borders** (`1px` `BORDER` hairlines on `BACKGROUND`; borderless `SURFACE` containers with subtle left accent bars for decision cards and code/diff blocks) and **no explanatory UI copy**.
- **Single horizontal gesture owner per screen:** Bottom 3-tab bar (`Chats | Board | Settings`, no outer horizontal pager); horizontal `carousel` on Board; top `SegmentedControl` inside Task workspace so horizontal gestures belong exclusively to `Diff` scrolling and `Shell`.

| Desktop concept | Mobile component / behavior | Notes |
| --- | --- | --- |
| Left-rail `Chats` (Main & Bots) | `Chats` root tab (`TabBar` + actionable/unread badge) | 100% ACP Bot conversations & inline action resolution |
| Left-rail `Schedules` | Pushed `Schedules` view inside **`Settings`** | Toggle On/Off, run now, inspect recent runs |
| Task + Right Workbench (`Diff`, `>_` Shell) | `SegmentedControl` inside pushed Task `nav_page` | Switches **`Conversation \| Diff \| Shell`** (`Shell` is manual human terminal only) |
| Multi-column Board | Scrollable stage pills + hairline Task rows in `carousel` | Horizontal swipe switches stage column |
| Context menu / column drag | `on_long_press` + `haptic` + `context_menu` -> `Move to…` | Reliable on narrow viewports |
| Manual list reload | `pull_refresh_scroll` (`UIRefreshControl` on iOS) | Background sync updates lists in place |
| `@<bot-slug>` mention in composer | `@` button toggling quick Bot mention pill bar | Enabled Bots only |
| Manual Shell PTY | `canban-terminal` portable renderer (`GhosttyEmulator`) | 1-RTT fast-attach + `zstd-s2c` compression; accessory bar + pinch zoom |

## 2. Single-Address Pairing & Transport Security

Desktop, CLI (`canban pair`), and mobile share a unified pairing URI while also accepting bare Tailscale addresses:

```text
canban://<host:port>?pk=<server_pubkey>[&sid=<server_id>&name=<hostname>]#pair_<code...>
```

- **Mandatory `Noise_XX_25519_ChaChaPoly_BLAKE2s` E2EE** (`CBN1` wire preface) with strict `?pk=` host-key pinning on non-Tailscale TCP endpoints and first-time `WhoIs` TOFU pinning on Tailscale endpoints.
- **Zero-QR Tailscale same-account sign-in & on-demand discovery:** Bare Tailscale addresses (`host.ts.net`, `100.x.y.z`) authenticate via `tailscale whois --json` (`trust_tailscale_self: true`). **Settings → Discover on Tailnet** invokes `host.discover_canban` for one-tap **Join** / **Join All**.

---

## 3. Cloudflare Named Tunnel (Mobile WebUI)

Canban's Mobile WebUI gateway listens on loopback (`127.0.0.1:7421` by default). Enabling an optional **Cloudflare Named Tunnel** (`cloudflared`) exposes the Mobile Web App over your own HTTPS hostname without opening router ports, managing TLS certificates, or installing Tailscale on your phone.

### Prerequisites

Install `cloudflared` on the machine running Canban (`Canban.app` or headless `canband`):
- **macOS:** `brew install cloudflared`
- **Linux:** Install Cloudflare's official `cloudflared` package (`.deb` / `.rpm`) or standalone binary and ensure `cloudflared` is in `PATH`.

> **Do not run `cloudflared service install`:** Canban spawns, monitors, and terminates the `cloudflared` child process automatically whenever the Mobile WebUI gateway starts or stops.

### Setup Steps

1. **Create a Named Tunnel in Cloudflare Zero Trust:**
   - Open [Cloudflare Zero Trust](https://one.dash.cloudflare.com/) → **Networks → Tunnels → Create a tunnel** → **Cloudflared**.
   - Copy the **Tunnel Token** (only the token string itself).
   - Under **Public Hostname**, add a route (e.g., `canban.yourdomain.com`) pointing to `HTTP` → `127.0.0.1:7421` (matching Canban's Mobile WebUI port).
2. **Configure Canban:**
   - **Desktop Settings:** Open **Settings → Hosts → Mobile WebUI**, enable **Cloudflare Tunnel**, enter your **Public URL** (`https://canban.yourdomain.com`) and **Tunnel Token**, click **Save**, then generate a pairing QR code / link and tap **Add to Home Screen** on your phone.
   - **Headless CLI:** Supply the token via `CANBAN_CF_TUNNEL_TOKEN` (or `--cloudflare-token-env <VAR>`):
     ```sh
     export CANBAN_CF_TUNNEL_TOKEN="<your-tunnel-token>"
     canban web start --cloudflare-tunnel --cloudflare-url https://canban.yourdomain.com
     # In a second terminal:
     canban web pair
     ```
     `canban web pair` automatically selects the active Cloudflare Tunnel HTTPS URL (or Tailscale Serve HTTPS URL when Cloudflare Tunnel is off).
3. **Add Cloudflare Access (Strongly Recommended):**
   - In Cloudflare Zero Trust → **Access → Applications → Add an application → Self-hosted**, bind `canban.yourdomain.com` to an **Allow** policy restricted to your identity (e.g., email OTP or GitHub) so unauthenticated traffic is blocked at Cloudflare's edge.

### Coexistence with Tailscale Serve & Security Model

Cloudflare Named Tunnel and **Tailscale Serve** are independent and can run **simultaneously**, both forwarding TLS-terminated requests to `127.0.0.1:7421`.

- **Vault-encrypted token & env-only injection:** The Tunnel Token is encrypted at rest in SQLite Vault (`XChaCha20-Poly1305`, keyed by `<CANBAN_HOME>/vault.key`) and passed to `cloudflared` strictly via `TUNNEL_TOKEN`. It is never written to plaintext JSON (`web_server.json`), CLI arguments, or RPC responses.
- **Default-deny & explicit pairing:** Unpaired visitors cannot view Projects, Tasks, Chats, or Diffs (and unauthenticated checks omit the host machine name). Pairing requires a one-time **8-character code** (10-minute TTL) rate-limited per IP via `CF-Connecting-IP` plus a global brute-force cap.
- **Origin, HTTPS & cookie boundaries:** Requests validate `Origin` and `CF-Visitor` / `X-Forwarded-Proto`, sessions use 256-bit `HttpOnly; Secure; SameSite=Lax` cookies, and the gateway enforces a strict RPC allowlist blocking shell, terminal, file, device, and admin methods.

### Diagnostics & Troubleshooting

- **Check `cloudflared`:** Inspect **Settings → Diagnostics** to verify `cloudflared` discovery and version.
- **502 Bad Gateway:** Ensure Cloudflare's Public Hostname Service URL (`http://127.0.0.1:<port>`) matches Canban's Mobile WebUI port (default `7421`).
- **Do not cache `/api/*`:** Keep Cloudflare's default caching or add a **Bypass cache** rule for `/api/*` so pairing, cookies, RPCs, and SSE streams are never cached.
- **Avoid duplicate connectors / auth errors:** Never run `cloudflared service install` with the same token. If Cloudflare rejects a revoked/malformed token, Canban stops reconnecting and surfaces an error until a valid token is saved.

## Verification

Mobile UI projections, offline outbox replay, Cloudflare Tunnel / WebUI gateway security, and mounted mobile shell flows are verified in `canban-sim` (`client_pages`, `remote_faults`, `chaos`) and live PWA / iOS runs. See [DST Architecture](dst.md).
