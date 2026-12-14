<h1 align="center">
  <a href="https://canban.dev/zh/"><img src="crates/ui/assets/app-icon.svg" alt="Canban" width="56" valign="middle" /></a> Canban
</h1>

<p align="center">
  <strong>与机器人对话，将工作转化为看板任务，在多台机器的隔离 Worktree 中高效交付代码。</strong><br/>
  轻量级、本地优先的 <strong>Rust + NSH + <code>libghostty-vt</code></strong> 工作台，面向 <strong>100% ACP 编程 Agent</strong>（<code>agy</code>、<code>codex</code>、<code>pi</code> 及自定义 ACP 运行时）——零 Electron，支持多平台机器人频道、统一右侧工作台、按任务隔离的 Git Worktree 审查，以及自托管移动端 Web App（PWA）。
</p>

<p align="center">
  <a href="https://github.com/jjyr/canban/releases"><img src="https://img.shields.io/github/v/release/jjyr/canban?label=release" alt="最新版本" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jjyr/canban" alt="Apache-2.0 协议" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Mobile%20Web%20App%20(PWA)-blue" alt="支持 macOS、Linux 与移动端 Web App (PWA)" />
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="使用 Rust 构建" />
</p>

<p align="center">
  <a href="#安装"><strong>快速安装</strong></a> · <a href="https://canban.dev/zh/"><strong>canban.dev</strong></a> · <a href="https://canban.dev/zh/docs/"><strong>文档</strong></a>
  <br/>
  <sub><a href="README.md">English</a> · <strong>简体中文</strong></sub>
</p>

---

## 为什么选择 Canban？

- **随时随地与机器人对话**：在 Canban 单一可折叠的 240px `Machine -> Project` 侧边栏（`⌘\`）中与无角色限制的 `@bot` / `@engine` 助手协作，或通过纯出站连接的 **Telegram、Discord、Slack 与飞书（Feishu）**频道远程沟通——令牌由本地 Vault 加密存储，支持私信配对码（`XXXX-XX`）。
- **将工作转化为看板任务（Task）**：将任意对话或需求提升为结构化的 `Backlog → Develop → Review` **任务（Task）**，自带隔离 Git Worktree、行内 `#N` 任务对话、可折叠 **Task Start Summary** 与结构化 **Outcome Report**。
- **100% ACP 执行与统一右侧工作台**：原生通过 ACP 运行 `agy`、`codex`、`pi` 及自定义 ACP 运行时，支持独立的模型（Model）选择、按模型推理强度（Effort）检测、Agy 双模型 Orchestrator 与统一执行模式（Execution Mode）。在单一**统一右侧工作台**（`[Tasks | Diff | Files | >_]`，`⌘J`）中查看任务、Diff、文件与内嵌 `canban-pty`（`libghostty-vt`）手动 Shell。
- **原生 Rust、多机协同与移动端 Web App（PWA）**：零 Electron、无需云账号，基于本地 SQLite WAL 与强制 `Noise_XX` 端到端加密的远程 Linux `canband` 主机直连，并提供由 `canband` 自托管的 Brotli 压缩 WASM PWA，全面支持 iOS Safari 与 Android Chrome。

## 核心功能

### 机器人对话、任务结果报告与统一右侧工作台

在单一可折叠的 240px `Machine -> Project` 侧边栏（`⌘\`）中统一浏览所有机器、项目、机器人、频道徽章与行内 `#N` 任务对话。每条任务流均提供可折叠的 **Task Start Summary** 与结构化 **Outcome Report**，并搭配**统一右侧工作台**（`[Tasks | Diff | Files | >_]`，`⌘J`），彻底告别层层堆叠的抽屉弹窗。

<p align="center">
  <img src="docs/assets/daily-briefing.webp" alt="Canban 机器人对话界面：可折叠 Machine 到 Project 侧边栏、任务结果报告与统一右侧工作台" width="100%" />
</p>

### 看板与隔离任务 Worktree

围绕本地及远程主机上的任意目录或 Git 仓库构建简洁的 `Backlog → Develop → Review` 看板。将 Markdown 任务说明、截图、`#N` 任务关联、GitHub Issue/PR 链接以及无角色限制的 `@bot` / `@engine` 讨论与独立任务 Git Worktree 集中在一处。

<p align="center">
  <img src="docs/assets/board.webp" alt="Canban 看板界面：跨本地与远程项目管理 Backlog、Develop 与 Review 列任务" width="100%" />
</p>

### 100% ACP 运行时与内嵌工作台 Shell（`>_`）

所有 Agent 均通过 **100% ACP** 协议执行（支持 `agy`、`codex`、`pi` 及 `crates/runtimes/src/catalog.rs` 中的自定义 ACP 运行时），提供分离的模型选择、按模型 Effort 能力检测、Agy 双模型 Orchestrator（独立 Planner + Worker）与统一执行模式。当你需要直接在任务 Worktree 中敲命令时，在右侧工作台切换至 `>_ Shell` 标签页即可——由内嵌 `canban-pty`（`libghostty-vt`）驱动，无需安装任何外部 PTY 守护进程。[文档 →](https://canban.dev/zh/docs/agents/)

<p align="center">
  <img src="docs/assets/terminals.webp" alt="Canban 统一右侧工作台手动 Shell：由内嵌 canban-pty 与 libghostty-vt 驱动" width="100%" />
</p>

### 独立 Worktree 与行内 Diff 审查

无需切出应用打开外部编辑器，直接在右侧工作台（`Diff` 与 `Files` 标签页）查看提交历史、浏览文件并审查任务隔离 Worktree 的代码改动。支持在变更代码行上直接添加行内评审意见，一键发回 `@bot` 继续修改。[文档 →](https://canban.dev/zh/docs/)

<p align="center">
  <img src="docs/assets/git-review.webp" alt="Canban 右侧工作台内置 Git 审查：展示提交历史、变更文件列表与行内 Diff 审查" width="100%" />
</p>

### 可编程工作流（`schema: 14`）、FIFO 合并队列与定时任务

通过可视化编排或源码模式编写类 GitHub Actions 的本地 YAML 工作流（`schema: 14`）——串联 Shell 脚本、ACP Agent 步骤、Cron 定时任务、`XChaCha20-Poly1305` 本地加密密钥库与串行 **FIFO Queue Merge**（`_merge_queue`）。[文档 →](https://canban.dev/zh/docs/workflows/)

<p align="center">
  <img src="docs/assets/workflows.webp" alt="Canban 工作流 Visual Studio：展示 schema 14 Backlog、Develop、Review 自动化阶段与 FIFO 合并队列" width="100%" />
</p>

### 多平台机器人频道（纯出站连接）

通过 `crates/bot-connector` 将任意 Canban 机器人绑定至外部聊天平台——**无需公网 Webhook**、**无需明文环境变量**（所有令牌均加密保存在本地 Vault 中）：

- **Telegram**：长轮询连接（`getUpdates`）。
- **Discord**：Gateway WebSocket（开启 Message Content Intent）。
- **Slack**：Socket Mode（`xapp-` 应用级令牌 + `xoxb-` 机器人令牌）。
- **飞书（Feishu）**：长连接模式（`open.feishu.cn` WebSocket）。
- **私信配对与回合完成回复**：陌生私信会收到 6 位配对码（`XXXX-XX`），通过 `canban pairing list|approve|reject` 审批放行；回复在 Agent 回合完成后整条发送。[文档 →](https://canban.dev/zh/docs/bots-and-channels/)

### 多机 E2E 直连与确定性仿真测试（DST）

- **多机直连端到端加密（`canband`）**：把高负载编译和过夜 Agent 任务交给远程 Linux `canband` 主机，全程强制 `Noise_XX` 端到端加密 `yamux/1` TCP 直连、零中转服务器——可选配合 **Tailscale**（`WhoIs` 同账号自动认证）或 **SSH**，并支持离线三方同步（`canban-sync`）。[文档 →](https://canban.dev/zh/docs/remote-hosts/)
- **确定性仿真测试（`canban-sim`）**：后端状态机、多机 `Noise_XX` 同步、多平台机器人频道、桌面 UI 投影与移动端 Web App（PWA）均在确定性故障注入与 3s–30s 弱网混沌下持续验证（`mise run sim`）。

## 隐私与安全

- **零资料收集**：无云账号、无遥测、无埋点统计，不收集任何使用数据。你的看板、任务、工作流与密钥全部留在你自己的设备本地 SQLite WAL 中。
- **Vault 静态加密（`XChaCha20-Poly1305`）**：工作流密钥与机器人频道令牌均使用本机独立 256 位 `vault.key`（`0600`）静态加密存储，绝不写入明文环境变量或快照。
- **无中转、全程端到端加密（E2E）**：桌面端与远程 `canband` 主机之间点对点直连，强制 `Noise_XX` 端到端加密与 X25519 主机公钥固定——可选配合 **Tailscale** 或 **SSH**。

更多加密协议细节请参阅 [隐私与安全文档 →](https://canban.dev/zh/docs/#privacy-security)。

## 安装

在 **macOS 13+**（Apple Silicon）或 **Linux 桌面版**（`x86_64` / `arm64`）上一键安装：

```bash
curl -fsSL https://canban.dev/install.sh | bash
```

在无桌面的远程 Linux 服务器上安装 `canband`：

```bash
curl -fsSL https://canban.dev/install.sh | bash -s -- --headless
```

开箱即用，直接配合 `git` 与现有的 ACP 编程 Agent（`agy`、`codex`、`pi` 及自定义 ACP 运行时），无需安装额外外部 PTY 守护进程。

### 移动端 Web App（PWA）— iOS Safari 与 Android Chrome

Canban 直接由 `canband` 自托管提供 Brotli 压缩的 **WASM Progressive Web App（PWA）**（默认端口 `7421`）——无需应用商店、无需侧载 APK、无云端中转：

```bash
# 启动本地 Web App 网关（默认端口 7421）并生成二维码配对码
canban webui
canban webui pair
```

使用 **iOS Safari** 或 **Android Chrome** 扫码（或通过 **Tailscale Serve HTTPS** 访问）并**添加到主屏幕**，即可在手机上随时管理机器人对话、看板任务、Diff 与手动 Shell——内置面向离线及 3s–30s 弱网环境的异步乐观更新。

<p align="center">
  <img src="docs/assets/mobile-inbox.webp" alt="Canban 移动端 Web App (PWA) 机器人对话与任务动态" width="31%" />
  &nbsp;
  <img src="docs/assets/mobile-board.webp" alt="Canban 移动端 Web App (PWA) 看板：按阶段浏览活跃任务与独立 Worktree 分支" width="31%" />
  &nbsp;
  <img src="docs/assets/mobile-terminal.webp" alt="Canban 移动端 Web App (PWA) 工作台 Shell 与 Diff 视图" width="31%" />
</p>

<details>
<summary><strong>Linux 运行库要求、本地开发与从源码构建</strong></summary>

<br/>

**Linux 桌面版运行库依赖**：
- 已安装 GTK4 与 GStreamer 运行库（`libgtk-4-1` / `gtk4` + `gstreamer`）

**从源码构建**（需安装 `mise` 与系统构建依赖）：

- **macOS**：`brew install librsvg`
- **Ubuntu / Debian**：`sudo apt install pkg-config libgtk-4-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev librsvg2-bin zstd`
- **Arch Linux**：`sudo pacman -S pkgconf gtk4 gstreamer gst-plugins-base librsvg zstd`
- **Fedora**：`sudo dnf install pkgconf-pkg-config gtk4-devel gstreamer1-devel gstreamer1-plugins-base-devel librsvg2-tools zstd`

```bash
git clone https://github.com/jjyr/canban.git && cd canban

# 构建并安装 Canban.app
mise run install-app

# 启动独立隔离的本地开发实例（以及安全停止）
mise run dev
mise run dev-stop

# 运行确定性仿真测试（DST）套件
mise run sim
```

</details>

## 相关软件与致谢

Canban 基于以下开源项目构建（完整归属与许可证见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)）：

- **[Sheprd](https://github.com/sheprd-labs/sheprd)** - 终端 VT 与订阅交互实践参考
- **[NSH](https://github.com/longbridge/nsh)** - 原生 macOS 与 Linux Rust UI 框架
- **[Ghostty](https://github.com/ghostty-org/ghostty)** - 为内嵌 `canban-pty` 提供 `libghostty-vt` 终端解析与渲染内核
- **[iTerm2-Color-Schemes](https://github.com/mbadolato/iTerm2-Color-Schemes)** - 内置终端配色方案
- **[Lucide](https://lucide.dev)**、**[Lobe Icons](https://github.com/lobehub/lobe-icons)**、**[Primer Octicons](https://github.com/primer/octicons)** - UI 与模型/服务商图标

## 开源协议

Copyright 2026 JJy \<jjyruby@gmail.com\>.

本项目基于 [Apache License, Version 2.0](LICENSE) 开源。
