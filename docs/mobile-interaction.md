# Mobile interaction design (iOS and Android)

Status: Active contract (reconciled 2026-12-10). Shared mobile UI (`crates/ui/src/mobile/`), streamlined 3-Tab (`Chats | Board | Settings`) navigation, Robot (ACP/Bot) Chats, Card detail (`Conversation | Diff | Shell`), iOS/Android shells, offline sync outbox, Noise_XX E2EE, Tailscale WhoIs auto-auth, and on-demand Tailnet discovery are implemented. Public app-store distribution and physical-device validation are tracked separately; see [implementation.md](implementation.md).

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
  - `nav_stack` / `nav_page` providing system navigation headers, iOS edge swipe-back, and Android predictive back.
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
| Platform dialogs and switches | `nsh_base::alert_dialog` + Canban tactile `mobile_segmented_control` / `switch` | Consistent across iOS, Android, and Gallery |

## Single-address pairing & transport security

Desktop, CLI (`canban pair`), and mobile share a unified single-address pairing URI while also accepting bare Tailscale addresses:

```text
canban://<host:port>?pk=<server_pubkey>[&sid=<server_id>&name=<hostname>]#pair_<code...>
```

- **Mandatory `Noise_XX_25519_ChaChaPoly_BLAKE2s` E2EE:** All JSON-RPC calls, secrets, `app.subscribe` streams, and `herdr.connect` Shell streams travel inside Noise AEAD transport ciphertexts (`CBN1` wire preface). Legacy `🔒` / `⚠ Not Tailscale` transport warning badges are removed.
- **Host-key pinning:** Non-Tailscale TCP URIs require `?pk=<base64url>` and abort before Noise Message 3 on mismatch (`HostConnectionState::KeyMismatch`). Tailscale endpoints accept bare addresses for first-time `WhoIs` TOFU and pin `server_pubkey` in `hosts.json`.
- **Zero-QR Tailscale same-account sign-in & on-demand Tailnet discovery:** Bare Tailscale addresses (`host.ts.net`, `100.x.y.z`, `canban://host.ts.net`) authenticate via `tailscale whois --json` (`trust_tailscale_self: true`). After first-host pairing—and on demand from **Settings → Discover on Tailnet**—`host.discover_canban` surfaces reachable Tailnet Canban hosts for one-tap **Join** / **Join All**.

## Gallery regression scenes

Phone-viewport (`390×844` and `412×915`) regression scenes in [examples/gallery/mobile.rs](../examples/gallery/mobile.rs) cover production `canban-ui` mobile screens:

1. `mobile-chats`: `Chats` root tab with Main & Custom Bots, actionable items, and streaming ACP thread view.
2. `mobile-board`: Stage pills, hairline Card rows with Assignee/PR/status metadata, and horizontal `carousel` pager.
3. `mobile-card-conversation`: Pushed Card `nav_page`, `SegmentedControl` (`Conversation | Diff | Shell`), Workflow Retry / approval banner, Edit action, Timeline, and `@agent` capsule composer.
4. `mobile-diff`: Borderless single-column unified diff with file selector pills, line-wrap toggle, and sticky `Return for Rework` / `Deliver…` bar.
5. `mobile-terminal`: Portable manual `Shell` view with accessory key bar (`Esc`, `Tab`, `Ctrl`, arrows, `^C`, `⤢`) and header Interrupt/Fullscreen controls.
6. `mobile-settings`: Hairline `Schedules` entry, `Hosts`, `Preferences` (`Theme`, `Daily Cutoff`), and `Sync` sections.
7. `mobile-pairing`: Single-address pairing confirmation with Noise host-key fingerprint and live reachability probe.
8. `mobile-sync-conflicts`: Offline sync queue and field-level conflict resolution sheet.
9. `mobile-offline-states`: Offline/queued banner and pending sync indicators.
