# Mobile Interaction Design (Mobile Web App PWA & iOS)

Status: Active contract. Canban Mobile runs as a **Mobile Web App (PWA)** served by `canban-web` / `canban-web-app` (WebAssembly) alongside native `canban-ios` host bindings, sharing the streamlined 3-Tab (`Chats | Board | Settings`) navigation, 100% ACP Bot Chats, Task detail (`Conversation | Diff | Shell`), offline sync outbox, `Noise_XX` E2EE, Tailscale `WhoIs` auto-auth, and on-demand Tailnet discovery. See [Implementation Status](implementation.md).

## Scope

Full mobile client connected to remote `canband` daemons over Noise_XX end-to-end encrypted TCP (Tailscale or pinned private TCP):

- **Chats** (default tab) powered by 100% Robot (ACP/Bot) conversations and unified actionable items (`Needs you`, unread `Chats`, Main & Custom Bots, streaming ACP feed, status + jump Card embeds, inline action cards, and **Bot Settings** including per-Bot external **Channels** bindings and pending DM pairings).
- **Board** with pinned stage pills, horizontally swipeable stage pager (`Carousel`), flat hairline Card rows aligned with desktop `CardTile` hierarchy, Card creation with Agent Assignee selection, and searchable Project switching.
- **Card workspace** with **`Conversation | Diff | Shell`** switched via the top `SegmentedControl` (giving `Diff` and `Shell` exclusive horizontal scroll ownership):
  - **`Conversation`**: Task/context, Timeline, Workflow Retry / approval controls, Edit Card sheet, and `@agent` quick-mention composer (100% Robot ACP/Bot execution).
  - **`Diff`**: Borderless single-column unified Git Diff with file selector pills, line-wrap toggle, and `Return for rework` / `Deliver…`.
  - **`Shell`**: Portable manual human shell PTY (`canban-terminal` over `nsh_base::term` + `GhosttyEmulator`) strictly for ad-hoc human terminal operations, with accessory key bar (`Esc`, `Tab`, `Ctrl`, arrows, `^C`, `⤢`) and Interrupt/Fullscreen controls.
- **Settings** with flat hairline **`Schedules`** entry (pushing the configured Schedules & recent runs view), **`Channels`** (managing Telegram, Discord, Slack, and Feishu accounts plus global DM pairing approvals in both native Mobile and the Mobile Web App; see [Bot Channels](bot-channels.md)), `Hosts`, `Preferences` (device-local `Theme` and `Daily Cutoff`), and `Sync` queue/conflict resolution + Diagnostics.
- **Offline Board, Card, and Chat editing** across all stages; see [Offline editing and synchronization](offline-sync.md).
- **Single-address pairing** with Noise_XX E2EE, pinned host public keys (`?pk=<base64url>`), Tailscale WhoIs auto-auth, and on-demand Tailnet discovery.

## Visual style and gesture hierarchy

Canban Mobile uses a **Linear Mobile × Desktop Editorial** hybrid native style aligned with [UI architecture](ui-architecture.md):

- **Flat hierarchy, no nested borders:** Lists sit directly on `BACKGROUND` separated by `1px` `BORDER` hairlines; focused decision cards, active alerts, and code/diff blocks use borderless `SURFACE` containers with subtle left accent bars where urgency matters.
- **No explanatory UI copy:** Show state, data, and actions directly without instructional captions or static gesture manuals.
- **System outer chrome** via `nsh_core::mobile` and `nsh_base`:
  - Bottom **3-tab `TabBar` (`Chats`, `Board`, `Settings`)** with native `Chats` badge reflecting actionable/unread count. `Schedules` is accessed inside `Settings` (no dedicated `Terminals` or `Inbox` root tab).
  - `nav_stack` / `nav_page` providing system navigation headers and edge swipe-back.
  - `Sheet` with `SheetDetent` stops (`Medium`, `Large`) and `keyboard_lift`.
  - Native `AlertDialog` and unified Canban tactile `mobile_segmented_control` / `switch` controls.
- **Single horizontal gesture owner per screen** (zero competing horizontal gestures):
  - **Root navigation:** Bottom 3-tab bar (`Chats | Board | Settings`; tap to switch, no outer horizontal tab pager).
  - **Board:** Full-page horizontal `carousel` switching between Project stages.
  - **Card workspace:** Top `SegmentedControl` switches **`Conversation | Diff | Shell`** without an outer horizontal `carousel`, so horizontal gestures belong exclusively to `Diff` code scrolling and the `Shell` accessory bar.

## NSH component mapping

| Desktop concept | Mobile component / behavior | Notes |
| --- | --- | --- |
| Left-rail `Chats` (Main & Bots) | `Chats` root tab (`TabBar` + actionable/unread badge) | 100% Robot (ACP/Bot) conversations & inline action resolution |
| Left-rail `Schedules` | Pushed `Schedules` view inside **`Settings`** | View configured schedules, toggle On/Off, run now, inspect recent runs |
| Card + right-hand Workbench (`Diff`, `>_` Shell) | `SegmentedControl` inside pushed Card `nav_page` | Switches **`Conversation \| Diff \| Shell`** (`Shell` is manual human terminal only) |
| Multi-column Board | Scrollable stage pills + hairline Card rows in `carousel` | Horizontal swipe switches stage column |
| Right-click context menu | `on_long_press` + `haptic` + `context_menu` | No hover states on touch |
| Manual list reload | `pull_refresh_scroll` (`UIRefreshControl` on iOS) | Only the list pulled by the user shows refresh feedback. Background sync updates the lists in place. |
| Drag Card across columns | Long-press `context_menu` -> `Move to…` | Reliable on narrow viewports |
| `@agent` mention in Card composer | `@` button toggling quick `@profile` pill bar above composer | Zero-typing agent mentions |
| Manual Shell PTY | `canban-terminal` portable renderer (`nsh_base::term` + `GhosttyEmulator`) | 1-RTT fast-attach + `zstd-s2c` stream compression; accessory bar + pinch zoom |
| Platform dialogs and switches | `nsh_base::alert_dialog` + Canban tactile `mobile_segmented_control` / `switch` | Consistent across Mobile Web App (PWA) and iOS |

## Single-address pairing & transport security

Desktop, CLI (`canban pair`), and mobile share a unified single-address pairing URI while also accepting bare Tailscale addresses:

```text
canban://<host:port>?pk=<server_pubkey>[&sid=<server_id>&name=<hostname>]#pair_<code...>
```

- **Mandatory `Noise_XX_25519_ChaChaPoly_BLAKE2s` E2EE:** All JSON-RPC calls, secrets, `app.subscribe` streams, and Shell PTY streams travel inside Noise AEAD transport ciphertexts (`CBN1` wire preface).
- **Host-key pinning:** Non-Tailscale TCP URIs require `?pk=<base64url>` and abort before Noise Message 3 on mismatch (`HostConnectionState::KeyMismatch`). Tailscale endpoints accept bare addresses for first-time `WhoIs` TOFU and pin `server_pubkey` in `hosts.json`.
- **Zero-QR Tailscale same-account sign-in & on-demand Tailnet discovery:** Bare Tailscale addresses (`host.ts.net`, `100.x.y.z`, `canban://host.ts.net`) authenticate via `tailscale whois --json` (`trust_tailscale_self: true`). After first-host pairing—and on demand from **Settings → Discover on Tailnet**—`host.discover_canban` surfaces reachable Tailnet Canban hosts for one-tap **Join** / **Join All**.
- **Mobile Web App (PWA) HTTPS exposure (Tailscale Serve & Cloudflare Named Tunnel):** The self-hosted Mobile Web App (`127.0.0.1:7421`) supports optional **Cloudflare Named Tunnel** (`cloudflared`) HTTPS exposure alongside **Tailscale Serve** (both can run simultaneously). Tunnel tokens are encrypted at rest in SQLite Vault (`XChaCha20-Poly1305`) and passed via `TUNNEL_TOKEN` only; pairing requires a one-time 8-character code (10-minute TTL) protected by `CF-Connecting-IP` rate limiting, `Origin` / `CF-Visitor` validation, `HttpOnly; Secure; SameSite=Lax` cookies, strict RPC allowlisting, and optional **Cloudflare Access** edge authentication. See [Cloudflare Tunnel](cloudflare-tunnel.md).

## Verification

Mobile UI projections, offline outbox replay, and mounted mobile shell flows are verified in `canban-sim` (`client_pages`, `remote_faults`, `chaos`) and live PWA / iOS runs. See [DST Architecture](dst.md).
