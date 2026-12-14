# Bot Channels (Telegram, Discord, Slack, Feishu)

Current contract, verified against `crates/bot-connector`, `crates/bots`, `crates/app-server/src/channels.rs`, `crates/cli/src/main.rs`, and `crates/ui`.

Canban connects Layer 1 Bots ([Two-Layer Architecture](product/bot-and-task-bot.md)) to four external messaging platforms—**Telegram**, **Discord**, **Slack**, and **Feishu**—using **outbound-only transports**. No public webhook URL, reverse proxy, TLS certificate, or router port forwarding is required; `canband` initiates all connections outbound from your host.

## Architecture & transport overview

Each enabled channel account runs inside `canband`'s background channel poller (`AppServer::start_channel_poller`) using a per-account cached `ChannelTransport` (`crates/bot-connector`). Persistent WebSocket transports retain session/resume state (Discord Gateway resume URL + sequence, Slack Socket Mode WebSocket, Feishu Long-Connection WebSocket + cached `tenant_access_token`) across poll iterations and automatically invalidate whenever credentials or bot identity change.

| Platform | Crate Module | Inbound Transport | Outbound Transport | Identity Probe (`get_me`) | Max Chunk Size |
| --- | --- | --- | --- | --- | --- |
| **Telegram** | `crates/bot-connector/src/telegram.rs` | Long polling (`getUpdates`, `timeout <= 30s`) | HTTPS Bot API (`sendMessage`) | `POST /bot<token>/getMe` | 3,500 UTF-16 Markdown budget / 4,096 UTF-16 hard limit |
| **Discord** | `crates/bot-connector/src/discord.rs` | Gateway WebSocket (`wss://gateway.discord.gg/?v=10&encoding=json`, intents `37377`) | REST API v10 (`POST /channels/{id}/messages`) | `GET /api/v10/users/@me` | 2,000 Unicode chars (`DISCORD_MAX_CHARS`) |
| **Slack** | `crates/bot-connector/src/slack.rs` | Socket Mode WebSocket (`apps.connections.open` with `xapp-...`) | Web API (`chat.postMessage` with `xoxb-...`) | `POST /api/auth.test` | 3,900 Unicode chars (`SLACK_MAX_CHARS`) |
| **Feishu** | `crates/bot-connector/src/feishu.rs` | Long-Connection WebSocket (`/callback/ws/endpoint`, proto3 `pbbp2.Frame`, `im.message.receive_v1`) | Open API (`/open-apis/im/v1/messages` & `/reply`) | `GET /open-apis/bot/v3/info` | 3,500 Unicode chars (`FEISHU_MAX_CHARS`) |

### Inbound routing & outbound delivery flow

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

> **Delivery behavior note:** Outbound replies are delivered **on turn completion** (`AppServer::deliver_channel_outbound_reply`, triggered when an ACP Bot turn finishes in `acp_runtime.rs` or when an owner replies in a channel thread via `chat.rs`). Live token-by-token `editMessage` streaming previews are **not** wired yet—while `ChannelTransport::edit_message` and `stream_edit_interval_ms` (`1200 ms`) exist at the transport/DTO layer, production delivery sends the completed response in chunked messages.

---

## Step-by-step platform setup

Accounts can be added and verified from:
- **Desktop:** **Settings → Channels** (`crates/ui/src/channels_settings.rs`) or **Chats → Bot Settings → Channels** (`crates/ui/src/chats/bot_drawer.rs`)
- **Mobile / Web App:** **Settings → Channels** (`crates/ui/src/mobile/channels.rs`) or **Bot Settings → Channels** (`crates/ui/src/mobile/bots.rs`)
- **RPC:** `channel.account.verify` and `channel.account.create`

All four platforms support non-mutating **Verify** (`get_me`) before saving credentials.

### 1. Telegram

1. Open Telegram and start a chat with `@BotFather`.
2. Run `/newbot`, choose a display name and a username ending in `bot`, and copy the **Bot Token** (`123456:ABC-...`).
3. *(Optional, required for group ambient context or `always` trigger)* Run `/setprivacy` in `@BotFather`, select your bot, and choose **Disable** so Telegram delivers non-mention group messages to the bot. Without disabling privacy mode, Telegram only delivers `@bot` mentions, replies to the bot, and `/commands` in groups.
4. In Canban, open **Settings → Channels** (or **Bot Settings → Channels**), select **Telegram**, paste the **Bot Token**, click **Verify**, and save.
5. *(Optional)* Add your numeric Telegram user ID to `owner_user_ids` (or send a DM and approve the pairing code with **Approve as Owner** / `canban pairing approve <CODE> --as-owner`).

**Platform behavior details:**
- **Formatting & fallback:** Markdown is chunked at a **3,500 UTF-16 code-unit** budget *before* converting to Telegram HTML (`markdown_to_telegram_html`), preserving fenced code blocks across splits. If HTML escaping pushes a chunk over Telegram's **4,096 UTF-16** limit—or if Telegram returns a `can't parse entities` error—Canban automatically falls back to plain-text UTF-16 chunking without dropping the reply.
- **Forum topics:** Supergroup forum topics (`message_thread_id`) are parsed as `topic_id`, can be bound to specific Bots (`kind: "topic"`), and outbound replies preserve `message_thread_id`.
- **Mentions & replies:** Both `@bot_username` mentions and direct replies to the bot's messages satisfy `mention_only` group triggers.

### 2. Discord

1. Open the [Discord Developer Portal](https://discord.com/developers/applications) and click **New Application**.
2. Go to **Bot** in the left sidebar and copy (or reset and copy) the **Bot Token**.
3. **Mandatory:** Under **Bot → Privileged Gateway Intents**, enable **Message Content Intent** and save changes.
   - Canban identifies with intents bitmask **`37377`** = `GUILDS (1 << 0) | GUILD_MESSAGES (1 << 9) | DIRECT_MESSAGES (1 << 12) | MESSAGE_CONTENT (1 << 15)`. If **Message Content Intent** is not enabled, Discord closes the Gateway with close code **`4014`** (`Disallowed intent(s)`).
4. Go to **OAuth2 → URL Generator**:
   - Under **Scopes**, check **`bot`**.
   - Under **Bot Permissions**, check **`View Channels`**, **`Send Messages`**, and **`Read Message History`** (plus **`Send Messages in Threads`** if using threads).
   - Open the generated invite URL to add the bot to your Discord server.
5. In Canban, open **Settings → Channels** (or **Bot Settings → Channels**), select **Discord**, paste the **Bot Token**, click **Verify**, and save.

**Platform behavior details:**
- **Chunking:** Outbound messages are split at **2,000 Unicode characters** (`DISCORD_MAX_CHARS`), preferring newline boundaries, and sent as clean Markdown via Discord REST API v10 (`POST /channels/{chat_id}/messages`). The first chunk attaches `message_reference` to reply to the triggering message.
- **Gateway resume:** `DiscordTransport` maintains heartbeats, sequence numbers, and `resume_gateway_url` for seamless Gateway reconnection.

### 3. Slack

Slack requires **two tokens** (an App-Level Token for Socket Mode WebSocket intake and a Bot Token for Web API calls).

1. Open [api.slack.com/apps](https://api.slack.com/apps) and click **Create New App → From scratch**.
2. Enable **Socket Mode**:
   - Go to **Settings → Socket Mode** and toggle **Enable Socket Mode** on.
   - Generate an **App-Level Token** with scope **`connections:write`** and copy the **`xapp-...`** token.
3. Configure **Bot Token Scopes** under **Features → OAuth & Permissions → Scopes → Bot Token Scopes**:
   - `chat:write`
   - `app_mentions:read`
   - `im:history`
   - `channels:history`
   - `groups:history`
   - `mpim:history`
4. Configure **Event Subscriptions** under **Features → Event Subscriptions**:
   - Toggle **Enable Events** on.
   - Under **Subscribe to bot events**, add:
     - `app_mention`
     - `message.im`
     - `message.channels`
     - `message.groups`
   - Click **Save Changes**.
5. Go to **Settings → Install App**, install (or reinstall) the app to your workspace, and copy the **Bot User OAuth Token** (**`xoxb-...`**).
6. In Canban, open **Settings → Channels** (or **Bot Settings → Channels**), select **Slack**, paste both the **Bot Token (`xoxb-...`)** and **App-Level Token (`xapp-...`)**, click **Verify**, and save.
7. Invite the bot to any Slack channel where you want it active (`/invite @YourBot`).

**Platform behavior details:**
- **Chunking:** Outbound messages are split at **3,900 Unicode characters** (`SLACK_MAX_CHARS`, safely under Slack's 4,000-character soft cap) and posted via `chat.postMessage`.
- **Threads:** When replying inside a thread or responding to a message, Canban preserves `thread_ts`.

### 4. Feishu

Feishu uses **App ID + App Secret** with Feishu's **Long Connection** WebSocket mode (no public callback URL needed).

1. Open the [Feishu Open Platform](https://open.feishu.cn/app) and click **Create Custom App**.
2. Under **Add Features**, enable the **Bot** capability.
3. Go to **Credentials & Basic Info** and copy the **App ID** (`cli_...`) and **App Secret**.
4. Under **Permissions & Scopes**, enable the required IM permissions for reading and sending messages (at minimum: `im:message`, `im:message.p2p_msg:readonly`, `im:message.group_at_msg:readonly`, `im:message:send_as_bot`; add `im:message.group_msg` if using ambient buffering or `always` trigger in groups).
5. Go to **Events & Callbacks → Event Configuration**:
   - Choose **Receive events through persistent connection (Long Connection)**.
   - Add the event **`im.message.receive_v1`** (Receive message v2.0).
   - *(Note: Feishu requires a live Long Connection client before letting you save Long Connection mode in some workspaces—add and enable the account in Canban first if the console asks for an active connection.)*
6. Go to **Version Management & Release**, create a version, and **Publish** the app (and approve it in your organization's admin console if required). Unpublished apps cannot receive events or send messages.
7. In Canban, open **Settings → Channels** (or **Bot Settings → Channels**), select **Feishu**, enter the **App ID (`cli_...`)** and **App Secret**, click **Verify**, and save.

**Platform behavior details:**
- **Domain limitation:** `FeishuTransport` defaults to **`https://open.feishu.cn`**. The international Lark domain (`open.larksuite.com`) is **not yet configurable** via UI or RPC.
- **Chunking & replies:** Outbound text messages are split at **3,500 Unicode characters** (`FEISHU_MAX_CHARS`). The first chunk replies directly via `/open-apis/im/v1/messages/{message_id}/reply`; subsequent chunks post to `/open-apis/im/v1/messages?receive_id_type=chat_id`.
- **Token lifecycle:** `tenant_access_token` is fetched automatically via `/open-apis/auth/v3/tenant_access_token/internal`, cached in memory, and refreshed 120 seconds before expiry (or invalidated immediately on auth errors).

---

## Security & routing model

### Vault credential storage & redaction

- Channel secrets are encrypted at rest in Canban's SQLite Vault (`crates/storage/src/vault.rs`, `XChaCha20Poly1305` backed by `vault.key`) under `namespace = "channel_account"` with keys:
  - `bot_token` (Telegram, Discord, Slack)
  - `app_token` (Slack `xapp-...`)
  - `app_secret` (Feishu)
- **No environment variables:** Channel credentials are never read from or exported to environment variables.
- **Strict redaction:** `ChannelAccountSummary` (`crates/bots/src/channel_dto.rs`), snapshots, RPC responses, and transport error messages never expose raw credentials—only redacted hints (`token_hint`, `app_token_hint`, `app_secret_hint`) and non-secret IDs (`app_id`, `bot_user_id`, `bot_username`). Loaded secrets are wrapped in `Zeroizing<String>` in memory.

### Multi-bot binding precedence

When an inbound message arrives, `resolve_binding` (`crates/bot-connector/src/router.rs`) selects the target Bot and effective `ChannelPolicyConfig` using **most-specific-wins** precedence:

```text
Topic (4) > Group (3) > Direct (2) > Account (1) > account.default_bot_id (fallback)
```

- Disabled bindings (`enabled: false`) are ignored.
- If a winning binding defines `policy_override`, that policy replaces the account-level `policy`; otherwise the account-level `policy` applies.
- Ties at the same specificity tier break deterministically by binding `id`.

### Anti-bot-loop guard

Before any pairing check, ambient buffering, or dispatch, `evaluate_inbound` enforces the anti-bot-loop guard:

- If `event.sender_is_bot` is `true` and (`policy.max_bot_hops == 0` or `event.bot_hop_count >= policy.max_bot_hops`), the event is immediately dropped (`reason: "bot_loop_guard"`).
- Default: `DEFAULT_MAX_BOT_HOPS = 2`.

### Trust levels (`TrustedOwner` vs `UntrustedExternal`)

- **Owner check:** A sender is `SourceTrust::TrustedOwner` **only** if `event.sender_user_id` is in `policy.owner_user_ids`.
- **Hard security invariant:** Every non-Owner sender (including allowlisted users and paired peers) **always** receives `SourceTrust::UntrustedExternal`.
- **Cross-bot routing protection:** `RoutingRules::strict()` (`require_approval_for_untrusted_routing: true` by default in `crates/bots/src/routing.rs`) requires explicit human approval whenever an `UntrustedExternal` turn attempts to route into another Bot (preventing prompt-injection laundering into privileged Bots like `Main`).

### DM policies & thread scopes

| Policy Field | Values | Default | Behavior |
| --- | --- | --- | --- |
| `dm_policy` | `pairing`, `allowlist`, `open`, `disabled` | `pairing` | Controls non-Owner DMs. Owners always bypass `dm_policy`. |
| `dm_scope` | `unified_main`, `per_peer` | `unified_main` | Controls thread selection for **Owner** DMs: `unified_main` routes into the Bot's canonical thread (`thread:bot:<bot_id>`), while `per_peer` isolates into `thread:channel:<account_id>:<bot_id>:<chat_id>`. |

> **Hard isolation invariant:** Non-Owner DMs **always** route to an isolated per-peer thread (`thread:channel:<account_id>:<bot_id>:<chat_id>`) regardless of `dm_scope`. They never share history with the Bot's `unified_main` thread.

### Group policies & ambient buffer

| Policy Field | Values | Default | Behavior |
| --- | --- | --- | --- |
| `group_policy` | `allowlist`, `open` | `allowlist` | In `allowlist` mode, `chat_id` must be listed in `allowlisted_group_ids`. |
| `group_sender_policy` | `owner_only`, `allowlist`, `everyone_untrusted` | `owner_only` | Controls which senders inside an allowed group can trigger or buffer messages. |
| `group_trigger` | `mention_only`, `always` | `mention_only` | In `mention_only` mode, only `@bot` mentions or replies to the bot dispatch a turn. |
| `ambient_buffer_limit` | integer (`>= 0`) | `20` | Unmentioned group messages from authorized senders are stored in a bounded per-chat/topic ring buffer (without invoking the LLM) and drained as a `[Recent room context]` preamble when the bot is next mentioned. Set `0` to drop unmentioned messages. |

Group and forum topic conversations always route to isolated threads (`thread:channel:<account_id>:<bot_id>:<chat_id>` or `thread:channel:<account_id>:<bot_id>:<chat_id>:<topic_id>`).

---

## DM pairing workflow

When `dm_policy` is `pairing` (the default) and an unknown user DMs your bot:

1. Canban generates a deterministic 6-character code formatted as **`XXXX-XX`** using a 32-character unambiguous uppercase alphabet (`23456789ABCDEFGHJKLMNPQRSTUVWXYZ`, omitting `0/O/1/I`).
2. The code has a **1-hour TTL** (`PAIRING_CODE_TTL_MS = 3_600_000`) and a **60-second reply cooldown** (`PAIRING_REPLY_COOLDOWN_MS = 60_000`) per `(account_id, peer_user_id)` so repeated DMs do not spam pairing prompts.
3. The bot replies to the peer with the code, and Canban opens a `channel_pairing` action in **Needs You** as well as in **Settings → Channels** and **Bot Settings → Channels**.
4. Approve or reject the request via UI or CLI:

```sh
# List pending and recent pairing requests
canban pairing list
canban pairing list --account <ACCOUNT_ID>

# Approve as allowlisted peer (UntrustedExternal, isolated per-peer thread)
canban pairing approve ABCD-EF
canban pairing approve ABCD-EF --account <ACCOUNT_ID>

# Approve as TrustedOwner (adds peer to owner_user_ids)
canban pairing approve ABCD-EF --as-owner

# Reject a pending pairing request
canban pairing reject ABCD-EF
```

Hyphens in the code are optional when running CLI commands. Approving adds the peer's user ID to `allowlisted_user_ids` (or `owner_user_ids` with `--as-owner`), resolves the matching `channel_pairing` PendingAction, and sends `"Pairing approved. You can message this bot now."` back to the peer.

---

## JSON-RPC reference

All channel operations are exposed via `AppServer::call` (`crates/app-server/src/commands.rs`, `crates/app-server/src/channels.rs`):

| Method | Purpose | Key Parameters |
| --- | --- | --- |
| `channel.account.list` | List all configured channel accounts (redacted hints only) | *(none)* |
| `channel.account.verify` | Non-mutating credential probe (`get_me`) | `platform`, `token` (or `bot_token`), `app_token`, `app_id`, `app_secret` |
| `channel.account.create` | Create account, store secrets in Vault, optional `verify` (default `true`) | `platform`, `name`, credentials, `default_bot_id`, `policy`, `owner_user_ids`, `enabled`, `verify` |
| `channel.account.update` | Update name, policy, enabled flag, default bot, or rotate secrets | `account_id` (or `id`), optional fields & credentials |
| `channel.account.delete` | Delete account and purge its Vault secrets | `account_id` (or `id`) |
| `channel.account.test` | Probe stored Vault credentials and refresh `status` / `bot_username` | `account_id` (or `id`) |
| `channel.binding.list` | List channel-to-Bot routing bindings | optional `account_id`, `bot_id` |
| `channel.binding.upsert` | Create or update a routing binding (`account`, `direct`, `group`, `topic`) | `account_id`, `bot_id`, `kind`, optional `id`, `chat_id`, `topic_id`, `chat_title`, `policy_override`, `enabled` |
| `channel.binding.delete` | Remove a routing binding | `binding_id` (or `id`) |
| `channel.pairing.list` | Expire stale pairings and list pairing requests | optional `account_id`, `status`, `limit` (default `100`) |
| `channel.pairing.approve` | Approve a pending pairing by `pairing_id` or `code` | `pairing_id` or `code`, optional `account_id`, `as_owner` |
| `channel.pairing.reject` | Reject a pending pairing by `pairing_id` or `code` | `pairing_id` or `code`, optional `account_id` |

---

## Troubleshooting

| Symptom / Error | Likely Cause | Fix |
| --- | --- | --- |
| **Discord** status `auth_error` with `Discord gateway closed (4014)` | **Message Content Intent** is disabled in the Discord Developer Portal (Canban requests intents `37377`). | Go to **Developer Portal → Bot → Privileged Gateway Intents**, enable **Message Content Intent**, save, and click **Test** in Canban. |
| **Discord** bot connects but cannot read or reply in a channel | Missing OAuth2 permissions or channel overrides. | Re-invite the bot with `View Channels`, `Send Messages`, and `Read Message History`, and verify channel-level role overrides. |
| **Telegram** bot ignores unmentioned group messages (ambient buffer empty or `group_trigger: always` never fires) | Telegram Bot Privacy Mode is enabled by default. | Message `@BotFather` → `/setprivacy` → select your bot → **Disable**, then remove and re-add the bot to the group if needed. |
| **Telegram** long or complex Markdown replies appear as plain text | HTML escaping exceeded 4,096 UTF-16 units or Telegram returned `can't parse entities`. | Expected safe fallback: Canban automatically retries without `parse_mode` so the reply is never lost. |
| **Slack** `Slack App-Level Token (xapp-...) is required for Socket Mode` or `not_authed` / missing events | Missing `xapp-...` (`connections:write`), missing Bot Token Scopes, or app not reinstalled after changing scopes/events. | Verify both `xoxb-...` and `xapp-...` are saved, confirm all 6 Bot Token Scopes and 4 Event Subscriptions are enabled, and **Reinstall App** to the workspace. |
| **Feishu** fails to receive events or returns auth/permission errors (`99991661`–`99991672`) | App version not published, Long Connection mode not saved, IM permissions missing, or Lark international account used. | Publish a new app version in Feishu Open Platform, verify `im.message.receive_v1` under **Long Connection**, and ensure the app is on `open.feishu.cn` (international `open.larksuite.com` is not yet configurable). |
| Account status shows `rate_limited` (HTTP `429`) | Platform API rate limit hit (Telegram `retry_after`, Discord `429`, Slack `ratelimited`, Feishu `99991400`/`99991403`). | Canban backs off automatically and recovers on subsequent polls. Avoid binding multiple accounts to the same bot token or setting `group_trigger: always` in high-volume rooms. |
| `Pairing request '...' has expired` or `Pending pairing not found for code` | Pairing codes expire after **1 hour** (`3,600,000 ms`). | Ask the peer to send another DM to the bot (after the 60-second cooldown) to generate a fresh `XXXX-XX` code, then approve it. |
