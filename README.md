<h1 align="center">
  <a href="https://canban.dev"><img src="crates/ui/assets/app-icon.svg" alt="Canban" width="56" valign="middle" /></a> Canban
</h1>

<p align="center">
  <strong>Chat with bots, turn work into Kanban tasks, and ship code from isolated worktrees across your machines.</strong><br/>
  A lightweight, local-first <strong>Rust + NSH + <code>libghostty-vt</code></strong> workbench for <strong>100% ACP coding agents</strong> (<code>agy</code>, <code>codex</code>, <code>pi</code>, and custom ACP runtimes) — zero Electron, multi-platform Bot Channels, a Unified Right Workbench, per-task Git worktree review, and a self-hosted Mobile Web App (PWA).
</p>

<p align="center">
  <a href="https://github.com/jjyr/canban/releases"><img src="https://img.shields.io/github/v/release/jjyr/canban?label=release" alt="Latest release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jjyr/canban" alt="Apache-2.0 License" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Mobile%20Web%20App%20(PWA)-blue" alt="macOS, Linux, and Mobile Web App (PWA)" />
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="Built with Rust" />
</p>

<p align="center">
  <a href="#installation"><strong>Quick Install</strong></a> · <a href="https://canban.dev"><strong>canban.dev</strong></a> · <a href="https://canban.dev/docs/"><strong>Docs</strong></a>
  <br/>
  <sub><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a></sub>
</p>

---

## Why Canban?

- **Chat with bots everywhere**: Converse with role-free `@bot` / `@engine` assistants inside Canban's single collapsible 240px `Machine -> Project` sidebar (`⌘\`) or remotely through outbound-only **Telegram, Discord, Slack, and Feishu** channels — with Vault-encrypted tokens and DM pairing (`XXXX-XX`).
- **Turn work into Kanban Tasks**: Promote any conversation or issue into a structured `Backlog → Develop → Review` **Task** with an isolated Git worktree, inline `#N` Task conversations, collapsible **Task Start Summary**, and structured **Outcome Report**.
- **100% ACP execution & Unified Right Workbench**: Run `agy`, `codex`, `pi`, and custom ACP runtimes with separated Model, per-model Effort, Agy dual-model Orchestrator, and unified Execution Mode. Inspect `[Tasks | Diff | Files | >_]` inside one **Unified Right Workbench** (`⌘J`) with an embedded `canban-pty` (`libghostty-vt`) manual shell.
- **Native Rust, multi-machine & Mobile Web App (PWA)**: Zero Electron, zero cloud account, backed by local SQLite WAL and direct `Noise_XX` end-to-end encrypted Linux `canband` hosts, plus a self-hosted Brotli-compressed WASM PWA for iOS Safari and Android Chrome.

## Features

### Bot Chats, Task Outcomes &amp; Unified Right Workbench

Navigate every machine, project, bot, channel badge, and inline `#N` Task conversation from a single collapsible 240px `Machine -> Project` sidebar (`⌘\`). Each Task stream presents a collapsible **Task Start Summary** and structured **Outcome Report**, paired with the **Unified Right Workbench** (`[Tasks | Diff | Files | >_]`, `⌘J`) so you never fight stacked drawers.

<p align="center">
  <img src="docs/assets/daily-briefing.webp" alt="Canban Bot Chats with collapsible Machine to Project sidebar, Task Outcome Report, and Unified Right Workbench" width="100%" />
</p>

### Kanban Board &amp; Isolated Task Worktrees

Organize work around any local directory or Git repo across local and remote machines with a fast `Backlog → Develop → Review` board. Keep Markdown specs, screenshots, `#N` Task references, GitHub Issue/PR links, and role-free `@bot` / `@engine` discussions together with an isolated per-task Git worktree.

<p align="center">
  <img src="docs/assets/board.webp" alt="Canban Kanban board organizing Backlog, Develop, and Review Tasks across local and remote projects" width="100%" />
</p>

### 100% ACP Runtimes &amp; Embedded Workbench Shell (`>_`)

Agents execute over **100% ACP** (`agy`, `codex`, `pi`, and custom ACP runtimes via `crates/runtimes/src/catalog.rs`) with separated Model selection, per-model Effort detection, Agy dual-model Orchestrator (independent Planner + Worker), and unified Execution Mode. When you want direct terminal access inside a Task's worktree, open the `>_ Shell` tab in the Right Workbench — powered by embedded `canban-pty` (`libghostty-vt`) with zero external PTY daemon required. [Docs →](https://canban.dev/docs/agents/)

<p align="center">
  <img src="docs/assets/terminals.webp" alt="Canban Unified Right Workbench manual Shell powered by embedded canban-pty and libghostty-vt" width="100%" />
</p>

### Per-Task Worktrees &amp; Inline Diff Review

Inspect commits, browse files, and review isolated per-task worktree diffs right inside the Right Workbench (`Diff` & `Files` tabs) without switching to an external editor. Leave inline review comments directly on changed lines and route focused revision requests straight back to `@bot`. [Docs →](https://canban.dev/docs/)

<p align="center">
  <img src="docs/assets/git-review.webp" alt="Canban built-in Git Review inside the Right Workbench showing commit history, changed files, and inline diff review" width="100%" />
</p>

### Workflows (`schema: 14`), FIFO Queue Merge &amp; Schedules

Automate Task delivery with GitHub Actions-like local YAML workflows (`schema: 14`) visually or in source mode — combining shell scripts, ACP agent steps, cron schedules, `XChaCha20-Poly1305` Vault secrets, and a serialized **FIFO Queue Merge** (`_merge_queue`). [Docs →](https://canban.dev/docs/workflows/)

<p align="center">
  <img src="docs/assets/workflows.webp" alt="Canban Workflows Visual Studio showing schema 14 Backlog, Develop, and Review automation stages and FIFO Queue Merge" width="100%" />
</p>

### Multi-Platform Bot Channels (Outbound-Only)

Bind any Canban Bot to external messaging platforms via `crates/bot-connector` — with **zero public webhooks** and **zero plaintext env vars** (all tokens encrypted at rest in the local Vault):

- **Telegram**: Long-polling bot connection (`getUpdates`).
- **Discord**: Gateway WebSocket with Message Content Intent.
- **Slack**: Socket Mode (`xapp-` app-level token + `xoxb-` bot token).
- **Feishu**: Long Connection (`open.feishu.cn` WebSocket).
- **DM Pairing & Turn-Complete Replies**: Unknown DMs receive a 6-character pairing code (`XXXX-XX`) approved via `canban pairing list|approve|reject`. Replies are dispatched cleanly on turn completion. [Docs →](https://canban.dev/docs/bots-and-channels/)

### Multi-Machine Direct E2EE &amp; Deterministic Simulation Testing

- **Direct E2EE Multi-Machine (`canband`)**: Offload heavy builds and overnight agent runs to remote Linux `canband` hosts over mandatory `Noise_XX` end-to-end encrypted `yamux/1` TCP with zero relay servers — optionally paired with **Tailscale** (`WhoIs` auto-auth) or **SSH**, plus offline 3-way sync (`canban-sync`). [Docs →](https://canban.dev/docs/remote-hosts/)
- **Deterministic Simulation Testing (`canban-sim`)**: Backend state machines, multi-host `Noise_XX` sync, multi-platform bot channels, desktop UI projections, and the Mobile Web App (PWA) are continuously verified under deterministic fault injection and 3s–30s WAN latency chaos (`mise run sim`).

## Privacy &amp; Security

- **Zero data collection**: No cloud account, no telemetry, no analytics, and no tracking. Your boards, tasks, workflows, and credentials stay on your own machines in local SQLite WAL.
- **Vault-encrypted secrets (`XChaCha20-Poly1305`)**: Workflow secrets and Bot Channel tokens are encrypted at rest under a host-local 256-bit `vault.key` (`0600`) — never stored in plaintext environment variables or snapshots.
- **Direct end-to-end encrypted (no relay servers)**: Desktop and remote `canband` hosts connect directly with mandatory `Noise_XX` E2EE and X25519 host-key pinning — optionally paired with **Tailscale** or **SSH**.

For cryptographic details, see [Privacy &amp; Security Docs →](https://canban.dev/docs/#privacy-security).

## Installation

Install on **macOS 13+** (Apple Silicon) or **Linux Desktop** (`x86_64` / `arm64`) with a single command:

```bash
curl -fsSL https://canban.dev/install.sh | bash
```

For headless Linux `canband` servers (no GTK4/GUI required):

```bash
curl -fsSL https://canban.dev/install.sh | bash -s -- --headless
```

Works out of the box with `git` and your existing ACP coding agents (`agy`, `codex`, `pi`, and custom ACP runtimes). No external PTY daemon setup is required.

### Mobile Web App (PWA) — iOS Safari &amp; Android Chrome

Canban serves a self-hosted, Brotli-compressed **WASM Progressive Web App (PWA)** directly from `canband` (default port `7421`) — no app store, no APK sideloading, and no cloud relay:

```bash
# Start the local Web App gateway (default port 7421) and print a QR pairing code
canban webui
canban webui pair
```

Scan the QR code (or connect over **Tailscale Serve HTTPS**) from **iOS Safari** or **Android Chrome**, tap **Add to Home Screen**, and manage Bot Chats, Kanban Tasks, Diffs, and Manual Shells on the go — built with async optimism for offline and 3s–30s WAN links.

<p align="center">
  <img src="docs/assets/mobile-inbox.webp" alt="Canban Mobile Web App (PWA) Bot Chats and Task updates on mobile" width="31%" />
  &nbsp;
  <img src="docs/assets/mobile-board.webp" alt="Canban Mobile Web App (PWA) Kanban Board showing active Tasks and worktree branches" width="31%" />
  &nbsp;
  <img src="docs/assets/mobile-terminal.webp" alt="Canban Mobile Web App (PWA) Workbench Shell and Diff view" width="31%" />
</p>

<details>
<summary><strong>Linux runtime dependencies, development &amp; building from source</strong></summary>

<br/>

**Linux Desktop Runtime Libraries**:
- GTK4 and GStreamer (`libgtk-4-1` / `gtk4` + `gstreamer`)

**Build from Source** (requires `mise` and platform build dependencies):

- **macOS**: `brew install librsvg`
- **Ubuntu / Debian**: `sudo apt install pkg-config libgtk-4-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev librsvg2-bin zstd`
- **Arch Linux**: `sudo pacman -S pkgconf gtk4 gstreamer gst-plugins-base librsvg zstd`
- **Fedora**: `sudo dnf install pkgconf-pkg-config gtk4-devel gstreamer1-devel gstreamer1-plugins-base-devel librsvg2-tools zstd`

```bash
git clone https://github.com/jjyr/canban.git && cd canban

# Build and install Canban.app
mise run install-app

# Run an isolated local development instance (and stop it cleanly)
mise run dev
mise run dev-stop

# Run the Deterministic Simulation Testing (DST) suite
mise run sim
```

</details>

## Related Software and Acknowledgements

Canban builds on these open-source projects (full attributions in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)):

- **[Sheprd](https://github.com/sheprd-labs/sheprd)** - Terminal VT and subscription patterns
- **[NSH](https://github.com/longbridge/nsh)** - Native macOS and Linux Rust UI framework
- **[Ghostty](https://github.com/ghostty-org/ghostty)** - `libghostty-vt` terminal emulation engine powering embedded `canban-pty`
- **[iTerm2-Color-Schemes](https://github.com/mbadolato/iTerm2-Color-Schemes)** - Built-in terminal color palettes
- **[Lucide](https://lucide.dev)**, **[Lobe Icons](https://github.com/lobehub/lobe-icons)**, **[Primer Octicons](https://github.com/primer/octicons)** - UI and provider icons

## License

Copyright 2026 JJy \<jjyruby@gmail.com\>.

Licensed under the [Apache License, Version 2.0](LICENSE).
