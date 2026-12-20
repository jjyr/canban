# Two-Layer Architecture: Bot & Card / Task Agent

Current contract, locked 2026-12-11: Canban separates conversational orchestration from isolated repository execution into two strict layers — **Layer 1: Bot** and **Layer 2: Card + Task Agent** — unified on ACP (Agent Client Protocol) for all agent execution, with built-in `canban-pty` reserved strictly for manual human shells.

## Architecture overview

```text
Layer 1: Bot (Orchestration & Chat)
  - Main Bot + optional user-created Custom Bots (no auto-created per-project Bot)
  - Working dir: ~/.canban/bots/<bot_id>/
  - Pure chat, schedules, cross-project planning, and delegation via Cards
  - Inline Card embeds in Chat: status + jump entry only
          │
          │ delegates work via Card creation / updates
          ▼
Layer 2: Card + Task Agent (Isolated Execution)
  - Task === Card
  - 1 Card = 1 managed Git worktree/branch + 1 Task Conversation (`thread:card:<id>`)
  - Task Agent is the live ACP executor for both Workflow `Develop` and interactive `Backlog`
  - Directly steerable via Queue + `chat.steer`, resumable by ACP `session_id`
```

## Layer 1: Bot

- **Explicit Bot roster (`Main` + Custom Bots):** Every host starts with a single built-in `Main` Bot. Users may create optional Custom Bots with tailored personas, models, or schedules. Canban **never** auto-creates per-project Bots when adding or opening a Project.
- **Dedicated isolated working directory:** Every Bot runs in its own `~/.canban/bots/<bot_id>/` working directory for Bot-scoped scratchpads, memory, and configuration — never inside a Project's primary Git checkout or a Card worktree.
- **Orchestration & delegation only:** A Bot handles free-form chat, cross-project reasoning, scheduled briefings/checks, and task delegation by creating or updating Cards on Project Boards. Concrete repository edits, branch changes, and delivery flows belong to Layer 2 (`Card + Task Agent`).
- **Inline Card embeds are status + entry only:** When a Bot creates or references a Card in Chat, the inline embed renders compact live status (Card number, title, stage, active status, diff/PR summary) and a direct entry action (**Open Task** / **Open Card**). It never embeds a full Card editor, Diff viewer, or duplicate Task Conversation transcript inside the Bot chat feed.
- **External Bot Channels:** Layer 1 Bots can bind to external messaging platforms (Telegram, Discord, Slack, and Feishu) over outbound-only transports with Vault-encrypted credentials, deterministic routing precedence, DM pairing, and strict `TrustedOwner` vs `UntrustedExternal` isolation. See [Bot Channels](../bot-channels.md).

## Layer 2: Card + Task Agent

- **`Task === Card`:** Every unit of repository work — whether triggered by a human on the Board, delegated by a Bot, or ingested from a GitHub Issue — is represented as a single Card.
- **1 Card = 1 worktree/branch + 1 Task Conversation:** Each active Card owns one managed Git worktree and branch alongside one canonical Task Conversation ACP thread (`thread:card:<id>`). All agent execution, tool calls, timeline reports, and human feedback for that task converge on this single thread.
- **Unified live ACP executor:** The Card's **Task Agent** is the live ACP executor for both:
  - **Automated Workflow steps** (such as `Develop`, `Review`, or custom `agent` workflow steps using default runtime, explicit `bot`, or explicit `runtime`), and
  - **Interactive `Backlog` / ad-hoc Card turns** (default replies and Bot-only `@<bot-slug>` mentions).
  Workflow agent steps and interactive `agent.open` turns share the same ACP execution substrate; legacy PTY-based agent execution, PTY-agent reclaim, `Card.assignee`, and built-in role identities (`developer`/`reviewer`/`planner`/`merger`) are retired.
- **Speaker attribution & Bot-only `@` mentions:**
  - Default Task Conversation turns run on the host's `default_acp_agent` and project the fixed sender label **`Task Agent`** on both Desktop and Mobile (never `@developer`, `@codex`, or a raw runtime handle).
  - `@` autocomplete and Task Conversation routing recognize **enabled Bots only** (`@<bot-slug>`). Addressing a Bot routes that turn to the Bot and displays the Bot's display name (with no `@` prefix). Mentioning `@codex`, `@agy`, `@claude`, or legacy role names in message text stays plain text and does not switch runtimes or alter sender attribution.
- **Passive references on Tasks (Option 1):** Task titles, bodies, and comments treat `@<bot-slug>` and other `@` tokens as passive references only. Creating, updating, or commenting on a Task never enqueues `Question` rows or spawns background ACP turns.
- **Direct steering & deterministic resume:** While the Task Agent is actively streaming or running a workflow step, users can enqueue follow-up instructions or steer it in-flight via the composer Queue and `chat.steer`. Subsequent turns or restarts resume the same provider conversation deterministically by its persisted ACP `session_id`.

## Workbench & Git boundaries

### Chats Workbench (`Cards / Board | Files | Diff | >_ Shell`)

In the desktop `Chats` view, the collapsible right-hand Workbench separates Bot-delegated task visibility from Project-level inspection:

- **`Cards / Board` tab:** Lists the active Bot's created and active Cards with live change summaries, quick Diff inspection, and **Open Task** navigation into Layer 2.
- **`Files | Diff | >_ Shell` tabs:** Remain consistently **Project-level** (scoped to the selected Project root directory). Selecting or hovering a Card embed in Chat does **not** silently rebind `Files`, `Diff`, or `>_ Shell` to a Card worktree — Card-worktree diffs and shells live inside the Card workspace itself.

### Built-in `canban-pty` for manual `>_ Shell`

- **Embedded `canban-pty` runtime:** Canban embeds its own `openpty`-backed `canban-pty` (`libghostty-vt`) runtime directly inside `canband`, with zero external PTY daemon required.
- **Strictly manual human terminal operations:** `>_ Shell` (in the Project Workbench or a Card's `Shell` tab) is exclusively for ad-hoc human shell commands (running tests, inspecting git state, debugging). Agents never run inside `>_ Shell` PTYs; 100% of agent execution runs over ACP.

## Cross-platform alignment

- **Desktop:** 42pt top chrome (with global `Hosts` pill), collapsible `Machine -> General + Projects` sidebar, and collapsible Right Workbench (`Tasks | Diff | Files | >_`).
- **Mobile Web App (PWA) & iOS:** 3-tab root bar (`Chats | Board | Settings`, with `Schedules` pushed inside `Settings`). Opening a Task pushes the Task workspace (`Conversation | Diff | Shell` on native iOS; `Conversation | Diff` on WebUI/PWA) switched via the top `SegmentedControl` with no competing outer horizontal carousel. All clients consume incremental `chat.delta` patches, coalesced reconnects, and FIFO chat outbox delivery.
