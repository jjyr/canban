# Two-Layer Bot Architecture & External Channels

Canban separates conversational orchestration from isolated repository execution into two strict layers—**Layer 1: Bot** and **Layer 2: Card + Task Agent**—unified on **100% ACP** (Agent Client Protocol), with embedded `canban-pty` reserved strictly for manual human shells. Layer 1 Bots also connect to **Telegram**, **Discord**, **Slack**, and **Feishu** over **outbound-only transports** (zero public webhooks or port forwarding required).

---

## 1. Two-Layer Architecture: Bot & Task Agent

```text
Layer 1: Bot (Orchestration & Chat)
  - Main Bot + optional user-created Custom Bots (no auto-created per-project Bot)
  - Working dir: ~/.canban/bots/<bot_id>/
  - Pure chat, schedules, cross-project planning, and delegation via Tasks (Cards)
  - Inline Task embeds in Chat: status + jump entry only
          |
          | delegates work via Task creation / updates
          v
Layer 2: Task + Task Agent (Isolated Execution)
  - Task === Card
  - 1 Task = 1 managed Git worktree/branch + 1 Task Conversation (`thread:card:<id>`)
  - Task Agent is the live ACP executor for both Workflow `Develop` and interactive `Backlog`
  - Directly steerable via Queue + `chat.steer`, resumable by ACP `session_id`
```

### Layer 1: Bot

- **Explicit Bot roster (`Main` + Custom Bots):** Every host starts with a single built-in `Main` Bot. Users may create optional Custom Bots with tailored personas, models, or schedules. Canban **never** auto-creates per-project Bots.
- **Dedicated isolated working directory:** Every Bot runs in `~/.canban/bots/<bot_id>/`—never inside a Project's primary Git checkout or a Task worktree.
- **Orchestration & delegation only:** Bots handle free-form chat, cross-project reasoning, scheduled briefings, and task delegation via Tasks on Project Boards. Concrete repository edits belong to Layer 2.
- **Status-only inline Task embeds:** Inline Task embeds in Chat show compact live status (number, title, stage, diff/PR summary) and an **Open Task** jump action—never an embedded editor or duplicate transcript.

### Layer 2: Task + Task Agent

- **1 Task = 1 worktree/branch + 1 Task Conversation:** Each active Task owns one managed Git worktree/branch and one canonical ACP thread (`thread:card:<id>`).
- **Unified live ACP executor:** The Task Agent executes both automated Workflow steps (default runtime, explicit `bot`, or explicit `runtime`) and interactive `Backlog` / ad-hoc turns over ACP. Legacy PTY-based agent execution and built-in role identities are retired.
- **Speaker attribution & Bot-only `@` mentions:**
  - Default Task turns run on the host's `default_acp_agent` and display **`Task Agent`** on both Desktop and Mobile.
  - `@` autocomplete and routing recognize **enabled Bots only** (`@<bot-slug>`), displaying the Bot's display name without an `@` prefix. Mentioning runtime names in text stays plain text.
  - Task titles, bodies, and comments treat `@` tokens as passive references only (never enqueuing `Question` rows or spawning background turns).
- **Direct steering & deterministic resume:** Users can steer active runs in-flight via the composer Queue and `chat.steer`; restarts resume deterministically by persisted ACP `session_id`.

### Workbench & Embedded Shell Boundaries

- In Desktop `Chats`, the Right Workbench `Cards / Board` tab lists the active Bot's Tasks, while `Files | Diff | >_ Shell` remain consistently **Project-level** (Task-worktree diffs and shells live inside the Task workspace).
- Embedded `canban-pty` (`libghostty-vt`) powers manual human `>_ Shell` operations only; 100% of AI execution runs over ACP.

---

## 2. External Bot Channels (Telegram, Discord, Slack, Feishu)

Each enabled channel account runs inside `canband`'s background channel poller (`AppServer::start_channel_poller`) using a per-account cached `ChannelTransport` (`crates/bot-connector`). Persistent WebSocket transports retain session/resume state across polls and invalidate when credentials or bot identity change.

| Platform | Crate Module | Inbound Transport | Outbound Transport | Identity Probe (`get_me`) | Max Chunk Size |
| --- | --- | --- | --- | --- | --- |
| **Telegram** | `crates/bot-connector/src/telegram.rs` | Long polling (`getUpdates`, `timeout <= 30s`) | HTTPS Bot API (`sendMessage`) | `POST /bot<token>/getMe` | 3,500 UTF-16 Markdown budget / 4,096 UTF-16 hard limit |
| **Discord** | `crates/bot-connector/src/discord.rs` | Gateway WebSocket (`wss://gateway.discord.gg/?v=10&encoding=json`, intents `37377`) | REST API v10 (`POST /channels/{id}/messages`) | `GET /api/v10/users/@me` | 2,000 Unicode chars (`DISCORD_MAX_CHARS`) |
| **Slack** | `crates/bot-connector/src/slack.rs` | Socket Mode WebSocket (`apps.connections.open` with `xapp-...`) | Web API (`chat.postMessage` with `xoxb-...`) | `POST /api/auth.test` | 3,900 Unicode chars (`SLACK_MAX_CHARS`) |
| **Feishu** | `crates/bot-connector/src/feishu.rs` | Long-Connection WebSocket (`/callback/ws/endpoint`, proto3 `pbbp2.Frame`, `im.message.receive_v1`) | Open API (`/open-apis/im/v1/messages` & `/reply`) | `GET /open-apis/bot/v3/info` | 3,500 Unicode chars (`FEISHU_MAX_CHARS`) |

```mermaid
flowchart LR
    Ext["External Platforms<br/>(Telegram / Discord / Slack / Feishu)"]
    Poller["AppServer Channel Poller<br/>(Outbound-only Transport)"]
    Router["Deterministic Router<br/>evaluate_inbound()"]
    Drop["Drop<br/>(loop guard / disabled / unauthorized)"]
    Ambient["Ambient Buffer<br/>(up to 20 unmentioned msgs)"]
    Pair["DM Pairing Challenge<br/>(XXXX-XX, 1h TTL, 60s cooldown)"]
    Thread["Chat Thread + ACP Turn<br/>(Unified Main or Isolated Channel Thread)"]
    Deliver["Outbound Delivery on Turn Completion<br/>(chunked + platform formatted)"]

    Ext -->|"Long Poll / WebSocket"| Poller
    Poller --> Router
    Router -->|"blocked / bot loop"| Drop
    Router -->|"unmentioned group msg"| Ambient
    Router -->|"unknown DM peer"| Pair
    Pair -->|"reply code"| Ext
    Router -->|"authorized"| Thread
    Ambient -.->|"drained as preamble on next mention"| Thread
    Thread -->|"turn completes"| Deliver
    Deliver -->|"HTTPS REST API"| Ext
```

> **Delivery behavior:** Outbound replies are delivered **on turn completion** (`AppServer::deliver_channel_outbound_reply`) in chunked messages; live token-by-token `editMessage` streaming is not wired yet.

---

## 3. Platform Setup

Add and verify accounts from **Desktop** (`Settings → Channels` or `Chats → Bot Settings → Channels`), **Mobile / Web App** (`Settings → Channels`), or RPC (`channel.account.verify` / `channel.account.create`). All platforms support non-mutating **Verify** (`get_me`) before saving.

### Telegram

1. Message `@BotFather`, run `/newbot`, and copy the **Bot Token** (`123456:ABC-...`).
2. *(Optional, for group ambient context or `always` trigger)* Run `/setprivacy` → select your bot → **Disable**.
3. Add the **Bot Token** in Canban, click **Verify**, and save. Optionally add your numeric user ID to `owner_user_ids` or pair with `--as-owner`.
- **Details:** Markdown chunks at 3,500 UTF-16 units before Telegram HTML conversion (4,096 UTF-16 hard limit), falling back safely to plain text on `can't parse entities`. Forum topics (`message_thread_id`) map to `topic_id`.

### Discord

1. In the [Discord Developer Portal](https://discord.com/developers/applications), create an application and copy the **Bot Token**.
2. **Mandatory:** Under **Bot → Privileged Gateway Intents**, enable **Message Content Intent** (Canban requests intents `37377`; without it, Discord closes with **`4014`**).
3. Under **OAuth2 → URL Generator**, select scope `bot` and permissions `View Channels`, `Send Messages`, `Read Message History` (plus `Send Messages in Threads`), and invite the bot to your server.
4. Add the **Bot Token** in Canban, click **Verify**, and save.
- **Details:** Chunks at 2,000 Unicode chars via REST v10, attaching `message_reference` on the first chunk; `DiscordTransport` maintains heartbeats and `resume_gateway_url`.

### Slack

1. In [api.slack.com/apps](https://api.slack.com/apps), create an app from scratch and enable **Settings → Socket Mode**; generate an **App-Level Token** (`xapp-...`) with scope `connections:write`.
2. Under **OAuth & Permissions → Bot Token Scopes**, add `chat:write`, `app_mentions:read`, `im:history`, `channels:history`, `groups:history`, `mpim:history`.
3. Under **Event Subscriptions**, enable events and subscribe to `app_mention`, `message.im`, `message.channels`, `message.groups`.
4. Install the app to your workspace, copy the **Bot Token (`xoxb-...`)**, add both tokens in Canban, verify, save, and `/invite @YourBot` to target channels.
- **Details:** Chunks at 3,900 Unicode chars via `chat.postMessage` and preserves `thread_ts`.

### Feishu

1. In [Feishu Open Platform](https://open.feishu.cn/app), create a Custom App, enable **Bot**, and copy **App ID (`cli_...`)** and **App Secret**.
2. Grant IM permissions (`im:message`, `im:message.p2p_msg:readonly`, `im:message.group_at_msg:readonly`, `im:message:send_as_bot`; plus `im:message.group_msg` for ambient/always group modes).
3. Under **Events & Callbacks**, choose **Long Connection** and add **`im.message.receive_v1`** (enable the account in Canban first if the console requires an active client).
4. **Publish** an app version, then add credentials in Canban, verify, and save.
- **Details:** Defaults to `https://open.feishu.cn` (international `open.larksuite.com` is not yet configurable). Chunks at 3,500 chars; refreshes `tenant_access_token` 120s before expiry.

---

## 4. Security, Routing & DM Pairing

- **Vault credential storage & redaction:** Secrets (`bot_token`, `app_token`, `app_secret`) are encrypted at rest in SQLite Vault (`XChaCha20-Poly1305`, `namespace = "channel_account"`), never read from env vars, wrapped in `Zeroizing<String>` in memory, and redacted to hints in all DTOs/RPCs.
- **Multi-bot binding precedence:** `Topic (4) > Group (3) > Direct (2) > Account (1) > account.default_bot_id`, ignoring disabled bindings and breaking ties deterministically by binding `id`.
- **Anti-bot-loop guard:** Drops bot-authored events when `max_bot_hops == 0` or `bot_hop_count >= max_bot_hops` (default `2`).
- **Trust & isolation invariants:** Only `policy.owner_user_ids` receive `SourceTrust::TrustedOwner`; all other senders receive `SourceTrust::UntrustedExternal` and **always** route to isolated per-peer threads (`thread:channel:<account_id>:<bot_id>:<chat_id>`), never `unified_main`. `RoutingRules::strict()` requires human approval before an `UntrustedExternal` turn routes to another Bot.
- **DM & group policies:** Defaults: `dm_policy: pairing`, `dm_scope: unified_main` (owners only), `group_policy: allowlist`, `group_sender_policy: owner_only`, `group_trigger: mention_only`, `ambient_buffer_limit: 20` (unmentioned group messages buffered without LLM invocation and drained as `[Recent room context]` on next mention).

### DM Pairing Workflow & CLI

Unknown DM senders under `dm_policy: pairing` receive a 6-character **`XXXX-XX`** code (1-hour TTL, 60-second reply cooldown) and open a `channel_pairing` action in **Needs You** and **Settings → Channels**:

```sh
canban pairing list [--account <ACCOUNT_ID>]
canban pairing approve ABCD-EF [--account <ACCOUNT_ID>] [--as-owner]
canban pairing reject ABCD-EF
```

### Channel JSON-RPC Reference

| Method | Purpose |
| --- | --- |
| `channel.account.{list,verify,create,update,delete,test}` | List redacted accounts, probe credentials (`get_me`), manage Vault-backed accounts |
| `channel.binding.{list,upsert,delete}` | Manage `account` / `direct` / `group` / `topic` Bot routing bindings |
| `channel.pairing.{list,approve,reject}` | List, approve (`as_owner` optional), or reject DM pairing requests |

### Troubleshooting

| Symptom | Cause & Fix |
| --- | --- |
| Discord `4014` (`auth_error`) | Enable **Message Content Intent** in Developer Portal → Bot → Privileged Gateway Intents, save, and click **Test**. |
| Telegram ignores unmentioned group messages | Disable privacy mode via `@BotFather` → `/setprivacy` → **Disable**. |
| Telegram long reply appears plain text | Expected safe fallback when HTML exceeds 4,096 UTF-16 units or triggers `can't parse entities`. |
| Slack `not_authed` / missing events | Save both `xoxb-...` and `xapp-...` (`connections:write`), confirm all 6 scopes and 4 events, and **Reinstall App**. |
| Feishu auth/permission errors (`99991661`–`99991672`) | Publish the app version, verify `im.message.receive_v1` under Long Connection, and confirm `open.feishu.cn`. |
| `rate_limited` (HTTP `429`) | Automatic backoff; avoid binding duplicate accounts to one token or `group_trigger: always` in busy rooms. |
| Pairing code expired | Codes expire after 1 hour; have the peer send a fresh DM after the 60s cooldown. |
