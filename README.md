<h1 align="center">
  <a href="https://canban.dev"><img src="crates/ui/assets/app-icon.svg" alt="Canban" width="56" valign="middle" /></a> Canban
</h1>

<p align="center">
  <strong>Chat with bots, turn work into Kanban tasks, and ship code from isolated worktrees across your machines.</strong><br/>
  A fast, local-first desktop and mobile web workspace for AI coding agents (<code>agy</code>, <code>codex</code>, <code>pi</code>, and more) — built in Rust with zero Electron and zero cloud accounts.
</p>

<p align="center">
  <a href="https://github.com/jjyr/canban/releases"><img src="https://img.shields.io/github/v/release/jjyr/canban?label=release" alt="Latest release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jjyr/canban" alt="Apache-2.0 License" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Mobile%20Web%20App-blue" alt="macOS, Linux, and Mobile Web App" />
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="Built with Rust" />
</p>

<p align="center">
  <a href="#installation"><strong>Quick Install</strong></a> · <a href="https://canban.dev"><strong>canban.dev</strong></a> · <a href="https://canban.dev/docs/"><strong>Docs</strong></a>
  <br/>
  <sub><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a></sub>
</p>

---

## Features

### Bot Chats &amp; Messaging Channels

Chat with built-in or custom bots across all your machines and projects from one sidebar, or message them from **Telegram, Discord, Slack, and Feishu** without exposing any public webhooks. Every task runs in its own conversation with a collapsible brief and a structured outcome report. [Channel Setup Docs →](https://canban.dev/docs/bots-and-channels/)

<p align="center">
  <img src="website/screenshots/daily-briefing.webp" alt="Canban Bot Chats with project sidebar, Task Outcome Report, and Right Workbench" width="100%" />
</p>

### Kanban Board &amp; Isolated Worktrees

Turn any idea, chat, or GitHub issue into a tracked `Backlog → Develop → Review` task. Each task gets its own isolated Git worktree so multiple coding agents (`agy`, `codex`, `pi`, and custom engines) can work in parallel without stepping on each other.

<p align="center">
  <img src="website/screenshots/board.webp" alt="Canban Kanban board organizing Backlog, Develop, and Review tasks across projects" width="100%" />
</p>

### Built-in Diff Review, File Editor &amp; Shell

Review branch diffs, leave inline comments for your agent, edit files, or open a native terminal (`>_`) inside any task's worktree—right beside your conversation without switching apps.

<p align="center">
  <img src="website/screenshots/git-review.webp" alt="Canban built-in Git Review showing commit history, changed files, and inline diff review" width="100%" />
</p>

<p align="center">
  <img src="website/screenshots/terminals.webp" alt="Canban built-in native Shell inside the Right Workbench" width="100%" />
</p>

### Workflows, Schedules &amp; Merge Queue

Automate repeatable delivery with local YAML workflows—edited visually or as code—combining coding agents, shell checks, cron schedules, and an automated merge queue. [Workflow Docs →](https://canban.dev/docs/workflows/)

<p align="center">
  <img src="website/screenshots/workflows.webp" alt="Canban Workflows Visual Studio showing Backlog, Develop, and Review automation stages" width="100%" />
</p>

### Multi-Machine &amp; Mobile Web App

Connect remote Linux development machines directly over end-to-end encrypted links (works seamlessly with **Tailscale** or **SSH**) and browse all your machines in one workspace. On your phone, open the self-hosted **Mobile Web App** from **iOS Safari** or **Android Chrome**—no app store required. [Remote Hosts Docs →](https://canban.dev/docs/remote-hosts/)

<p align="center">
  <img src="website/screenshots/mobile-inbox.webp" alt="Canban Mobile Web App Bot Chats and Task updates" width="31%" />
  &nbsp;
  <img src="website/screenshots/mobile-board.webp" alt="Canban Mobile Web App Kanban Board" width="31%" />
  &nbsp;
  <img src="website/screenshots/mobile-terminal.webp" alt="Canban Mobile Web App Diff and Shell view" width="31%" />
</p>

## Privacy &amp; Security

- **Local-first, zero telemetry**: No cloud account, no analytics, and no tracking. Boards, tasks, workflows, and logs stay on your own machines.
- **Encrypted secrets**: Workflow secrets, messaging channel tokens, and Cloudflare Tunnel tokens are encrypted at rest locally and never stored in plaintext.
- **Direct end-to-end encryption**: Connections between your desktop, remote Linux hosts, and mobile web app are encrypted directly with no relay servers.
- **Simulation-tested reliability**: Sync, workflows, channels, and UI state are continuously verified with deterministic simulation testing (`mise run sim`).

See [Privacy &amp; Security Docs →](https://canban.dev/docs/#privacy-security) for cryptographic details.

## Installation

Install on **macOS 13+** (Apple Silicon) or **Linux Desktop** (`x86_64` / `arm64`):

```bash
curl -fsSL https://canban.dev/install.sh | bash
```

Install on a headless Linux server (no GUI required):

```bash
curl -fsSL https://canban.dev/install.sh | bash -s -- --headless
```

### Mobile Web App (iOS Safari &amp; Android Chrome)

Start the built-in web gateway and scan the QR code from your phone (works locally, over **Tailscale Serve**, or via an optional **Cloudflare Named Tunnel** HTTPS hostname—both can run simultaneously—and supports **Add to Home Screen**; see [Cloudflare Tunnel Guide](docs/mobile-web.md#3-cloudflare-named-tunnel-mobile-webui)):

```bash
canban web start
canban web pair
```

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

# Build and install Canban
mise run install-app

# Run an isolated local development instance (and stop it cleanly)
mise run dev
mise run dev-stop

# Run the Deterministic Simulation Testing (DST) suite
mise run sim
```

</details>

## Acknowledgements

Canban builds on these open-source projects (full attributions in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)):

- **[NSH](https://github.com/longbridge/nsh)** — Native macOS and Linux Rust UI framework
- **[Ghostty](https://github.com/ghostty-org/ghostty)** — `libghostty-vt` terminal emulation engine
- **[Sheprd](https://github.com/sheprd-labs/sheprd)** — Terminal VT and subscription patterns
- **[iTerm2-Color-Schemes](https://github.com/mbadolato/iTerm2-Color-Schemes)** — Built-in terminal color palettes
- **[Lucide](https://lucide.dev)**, **[Lobe Icons](https://github.com/lobehub/lobe-icons)**, **[Primer Octicons](https://github.com/primer/octicons)** — UI and provider icons

## License

Copyright 2026 JJy \<jjyruby@gmail.com\>.

Licensed under the [Apache License, Version 2.0](LICENSE).
