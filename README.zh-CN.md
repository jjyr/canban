<h1 align="center">
  <a href="https://canban.dev/zh/"><img src="crates/ui/assets/app-icon.svg" alt="Canban" width="56" valign="middle" /></a> Canban
</h1>

<p align="center">
  <strong>和 Bot 对话，将想法转成看板任务，并在跨机器的隔离 Worktree 中并行交付代码。</strong><br/>
  一款轻快、本地优先的桌面与移动端 Web 工作台，面向 AI 编程 Agent（<code>agy</code>、<code>codex</code>、<code>pi</code> 等）——纯 Rust 原生构建，无 Electron，无云端账号锁定。
</p>

<p align="center">
  <a href="https://github.com/jjyr/canban/releases"><img src="https://img.shields.io/github/v/release/jjyr/canban?label=release" alt="最新版本" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jjyr/canban" alt="Apache-2.0 协议" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Mobile%20Web%20App-blue" alt="macOS、Linux 与 Mobile Web App" />
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="Built with Rust" />
</p>

<p align="center">
  <a href="#安装"><strong>快速安装</strong></a> · <a href="https://canban.dev/zh/"><strong>canban.dev</strong></a> · <a href="https://canban.dev/zh/docs/"><strong>文档</strong></a>
  <br/>
  <sub><a href="README.md">English</a> · <strong>简体中文</strong></sub>
</p>

---

## 核心功能

### Bot 对话与多平台消息接入

在一个侧边栏里和内置或自定义 Bot 对话、管理多台机器和项目，也可以直接从 **Telegram、Discord、Slack、飞书** 远程派活（无需配置公网 Webhook）。每个任务都有独立会话，自动展示启动摘要和结构化结果汇报。[Channel 配置文档 →](https://canban.dev/zh/docs/bots-and-channels/)

<p align="center">
  <img src="website/screenshots/daily-briefing.webp" alt="Canban Bot 对话、任务结果汇报与右侧工作台" width="100%" />
</p>

### 看板任务与隔离 Worktree

把想法、对话或 GitHub Issue 转成清晰的 `Backlog → Develop → Review` 任务。每个任务自动分配独立的 Git worktree，多个编程 Agent（`agy`、`codex`、`pi` 及自定义引擎）可并行开发，互不干扰。

<p align="center">
  <img src="website/screenshots/board.webp" alt="Canban 看板跨项目组织 Backlog、Develop 与 Review 任务" width="100%" />
</p>

### 内置 Diff 评审、文件编辑与原生终端

在任务右侧直接查看分支 Diff、写行内评审意见发回给 Agent、编辑文件，或随时打开内置原生终端（`>_`）进入对应 worktree 手动操作，无需来回切换应用。

<p align="center">
  <img src="website/screenshots/git-review.webp" alt="Canban 内置 Git Review 提交记录与行内 Diff 评审" width="100%" />
</p>

<p align="center">
  <img src="website/screenshots/terminals.webp" alt="Canban 右侧工作台内置原生终端 Shell" width="100%" />
</p>

### 工作流、定时任务与自动合并队列

通过可视化界面或本地 YAML 编排可复用的交付流程，串联编程 Agent、脚本检查、定时调度以及自动合并队列。[工作流文档 →](https://canban.dev/zh/docs/workflows/)

<p align="center">
  <img src="website/screenshots/workflows.webp" alt="Canban 工作流可视化编辑器展示自动化交付阶段" width="100%" />
</p>

### 跨机器直连与移动端 Web App

端到端加密直连远程 Linux 开发机（原生配合 **Tailscale** 或 **SSH**），在一个界面里统筹所有机器上的项目。手机端无需应用商店，直接用 **iOS Safari** 或 **Android Chrome** 打开自托管的 **Mobile Web App** 即可随时处理对话、看板与 Diff。[远程主机文档 →](https://canban.dev/zh/docs/remote-hosts/)

<p align="center">
  <img src="website/screenshots/mobile-inbox.webp" alt="Canban Mobile Web App Bot 对话与任务动态" width="31%" />
  &nbsp;
  <img src="website/screenshots/mobile-board.webp" alt="Canban Mobile Web App 看板视图" width="31%" />
  &nbsp;
  <img src="website/screenshots/mobile-terminal.webp" alt="Canban Mobile Web App Diff 与终端视图" width="31%" />
</p>

## 隐私与安全

- **本地优先，零遥测**：无需云端账号，不采集统计或使用数据，看板、任务、工作流与日志全部留在你自己的机器上。
- **凭证本地加密**：工作流密钥、外部消息平台 Token 与 Cloudflare Tunnel Token 均在本地加密落盘，不以明文存储。
- **点对点端到端加密**：桌面端、远程 Linux 主机与移动端 Web App 之间直接加密通信，无任何中转服务器。
- **确定性仿真测试保障**：同步、工作流、消息渠道与 UI 状态均由确定性仿真测试持续验证（`mise run sim`）。

加密协议细节见 [隐私与安全文档 →](https://canban.dev/zh/docs/#privacy-security)。

## 安装

在 **macOS 13+**（Apple Silicon）或 **Linux 桌面版**（`x86_64` / `arm64`）一键安装：

```bash
curl -fsSL https://canban.dev/install.sh | bash
```

在无桌面环境的 Linux 服务器上安装（无需 GUI）：

```bash
curl -fsSL https://canban.dev/install.sh | bash -s -- --headless
```

### 移动端 Web App（iOS Safari &amp; Android Chrome）

启动内置 Web 网关并在手机扫码配对（支持局域网、**Tailscale Serve** 或可选的 **Cloudflare Named Tunnel** HTTPS 域名——两者可同时运行——并支持「添加到主屏幕」；详见 [Cloudflare Tunnel 配置文档](docs/mobile-web.md#3-cloudflare-named-tunnel-mobile-webui)）：

```bash
canban web start
canban web pair
```

<details>
<summary><strong>Linux 运行时依赖、本地开发与源码构建</strong></summary>

<br/>

**Linux 桌面运行时依赖**：
- GTK4 与 GStreamer（`libgtk-4-1` / `gtk4` + `gstreamer`）

**从源码构建**（需安装 `mise` 与平台编译依赖）：

- **macOS**：`brew install librsvg`
- **Ubuntu / Debian**：`sudo apt install pkg-config libgtk-4-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev librsvg2-bin zstd`
- **Arch Linux**：`sudo pacman -S pkgconf gtk4 gstreamer gst-plugins-base librsvg zstd`
- **Fedora**：`sudo dnf install pkgconf-pkg-config gtk4-devel gstreamer1-devel gstreamer1-plugins-base-devel librsvg2-tools zstd`

```bash
git clone https://github.com/jjyr/canban.git && cd canban

# 构建并安装 Canban
mise run install-app

# 启动隔离的本地开发实例（及安全停止）
mise run dev
mise run dev-stop

# 运行确定性仿真测试（DST）套件
mise run sim
```

</details>

## 致谢

Canban 基于以下优秀开源项目构建（完整许可声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)）：

- **[NSH](https://github.com/longbridge/nsh)** — 原生 macOS / Linux Rust UI 框架
- **[Ghostty](https://github.com/ghostty-org/ghostty)** — `libghostty-vt` 终端仿真引擎
- **[Sheprd](https://github.com/sheprd-labs/sheprd)** — 终端 VT 与订阅模式参考
- **[iTerm2-Color-Schemes](https://github.com/mbadolato/iTerm2-Color-Schemes)** — 内置终端配色方案
- **[Lucide](https://lucide.dev)**、**[Lobe Icons](https://github.com/lobehub/lobe-icons)**、**[Primer Octicons](https://github.com/primer/octicons)** — UI 与图标素材

## 许可协议

Copyright 2026 JJy \<jjyruby@gmail.com\>.

基于 [Apache License, Version 2.0](LICENSE) 开源。
