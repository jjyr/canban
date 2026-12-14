---
name: product-polish
description: End-to-end full-stack product polish workflow for Canban (Desktop Native UI, Mobile WebUI, Async Optimistic UX & 3s-30s WAN Resilience, End-to-End Product Flows & External Channels, CLI/Update Hygiene, and DST Lock-In) using isolated evaluation harnesses (Playwright + cua-driver + canban-sim), disjoint swarm waves, dual Red-Team review (@red-team-impl + @red-team-dst), persistent >= 9.0/10 scoring with hard caps, and a final @retro-auditor retrospective.
---

# Canban Product Polish Skill (Full-Stack: UI + Async Resilience + Flows + Channels + CLI + DST)

Use this skill to run structured, high-signal product quality, UX, resilience, and performance optimization loops across Canban:
- **Mobile WebUI** (`crates/web`, `crates/web-app`, `crates/ui/src/mobile`)
- **Desktop Native UI** (`crates/ui`, `crates/ui-kit`, `examples/gallery`)
- **Async Optimism, Multi-Host Routing & 3s–30s WAN Resilience** (`crates/client`, `crates/types`, `crates/ui/src/presenter`, `crates/ui/src/hosts.rs`)
- **End-to-End Product Flows, External Channels & CLI/Update Hygiene** (`crates/app-server`, `crates/bots`, `crates/bot-connector`, `crates/cli`, `crates/updater`)
- **Deterministic Simulation Testing (DST) Lock-In** (`crates/sim`)

All skill instructions, UI copy, docs, and scripts must remain strictly **English-only**. Do **not** add new `#[test]` or `#[tokio::test]` unit tests (follow `AGENTS.md`: keep existing tests green and wire every product contract and regression into `crates/sim` DST).

---

## Multi-Track Architecture

Select one track or run multiple tracks in parallel with strict disjoint file ownership:

### Track A — Mobile WebUI
- **Evaluation harness (bundled — never rewrite from scratch)**:
  ```bash
  node .agents/skills/product-polish/scripts/eval_mobile_webui.mjs --out-dir <out-dir>
  ```
  - Spawns an isolated temporary `canban serve` + `canban web start` (strips `HC_*`/`CANBAN_*`, uses temp `--home`, always kills child processes in `finally`).
  - Seeds realistic workspace data (project, 18 cards, bots, 24+ chat messages, schedule) and authenticates a paired session.
  - Emulates **iPhone 15 Pro (`390×844 @3x`, touch, iOS Safari UA, `4×` CPU throttle)** in Playwright.
  - Captures 7 view screenshots (`01_chats.png` through `07_settings.png`), audits all visible `44×44px` touch targets and `scrollWidth <= clientWidth` horizontal overflow, measures cold boot, INP / Long Tasks, scroll FPS, scroll retention, sheet Escape/backdrop dismiss, 10× rapid-navigation stress memory/DOM growth, and WASM Brotli/Gzip + ETag/304 wire metrics.
  - Supports `--canban-bin` / `CANBAN_BIN`, `--wasm-path` / `WASM_PATH`, `--out-dir` / `OUT_DIR`, `--repo-root` / `REPO_ROOT`, `--chrome-path` / `CHROME_EXECUTABLE_PATH`, `--cpu-throttle` / `CPU_THROTTLE`.
- **Fast compile gate** (run before Red-Team & slow WASM build):
  ```bash
  RUSTFLAGS='--cfg getrandom_backend="custom"' cargo check -p canban-web-app --target wasm32-unknown-unknown --locked
  mise run check
  ```
- **WASM isolation check**: `canban-web-app` must NEVER link `canban-bot-connector` or native OS crates.
- **Release WASM bundle build** (run only after fast checks + Red-Team `PASS`):
  ```bash
  mise run build-web-wasm
  ```
  Produces `target/wasm32-unknown-unknown/wasm-release/canban_web.wasm` (`wasm-opt -Oz`) and `canban_web.wasm.br` (`brotli -q 11`) served with Brotli/Gzip negotiation and `ETag` / `304 Not Modified`.

### Track B — Desktop Native UI
- **Evaluation harness (bundled — never rewrite from scratch)**:
  ```bash
  python3 .agents/skills/product-polish/scripts/eval_desktop_ui.py --out-dir <out-dir>
  ```
  - Runs `caffeinate -d -i` scoped to the run on macOS to prevent `screen_locked` (and always terminates `caffeinate` and gallery child processes in `finally`; supports `--no-caffeinate`).
  - Strips inherited `HC_*` and `CANBAN_*` env vars (never touches `~/.canban`), launches deterministic `CANBAN_GALLERY_SCENE` scenes (including `workbench-open` and `theme-popover`), captures PNG screenshots via `cua-driver`, optionally audits a live isolated `CanbanDev` window (`--dev-app-id`) via `cua-driver`, records any `degraded_reason` honestly, and writes `<out-dir>/report.json`.
  - Supports `--out-dir`, `--gallery-bin`, `--scenes`, `--dev-app-id`, `--no-caffeinate`.
- **Isolated app & gallery verification**:
  - Launch isolated dev instance with `mise run dev` and always tear down with `mise run dev-stop` (never touch `~/.canban` or live Herdr core).
  - Verify shared components via `mise run gallery` (`examples/gallery`) using fixed-dark native controls + the 17 named Terminal palettes (`Canban` default + 16 additional palettes per `docs/ui-architecture.md:136`; compare e.g. `Canban` vs `Nord`; there is no System/Light/Dark selector).
- **Automated GUI inspection (`cua-driver`)**:
  - Load the `cua-driver` skill to inspect the native Accessibility Tree, capture screenshots of key screens (`Chats`, `Board`, `Card`, `Git`, `Schedules`, `Insights`, `Settings`, `Quick Open`, `Activity & Notifications`, `Right Workbench`), and exercise real keyboard shortcuts (`Cmd+K`, `Cmd+I`, `Cmd+J`, `Cmd+\`, `Cmd+[`/`]`, `Escape`), clicks, drag/drop, and modals.
- **Guardrails**:
  ```bash
  mise run check && mise run lint
  mise run test -- -E 'package(canban-ui)'
  ```

### Track C — Perceived Performance, Async Optimism & 3s–30s WAN Resilience
- **Two-Layer Client Write Overlay (`crates/ui/src/presenter/submission.rs`)**:
  - **Layer 1 (`InFlightMutations`, `t = 0ms`)**: Every interactive mutation (Cards: archive/restore/remove/move/resolve/reopen/hold/assign; Conversations: create/rename/archive/delete/send/mark_read; Needs-You: `action.resolve`; Bots/Channels/Schedules/Mobile Terminals) MUST register in `InFlightMutations` at `t = 0ms`, show immediate optimistic projection or per-entity pending visual cue, and guard against double-click re-entrancy (`is_entity_pending_untracked`).
  - **Layer 2 (`CommittedWrites`, `t = RTT`)**: On RPC receipt, hand off seamlessly from `InFlightMutations` -> `CommittedWrites` until background snapshot catch-up so mid-RTT stale polls NEVER flicker or revert UI state.
  - **Explicit Rollback + Failure Notification**: On RPC error, immediately clear the in-flight entry (reverting cleanly to authoritative snapshot) AND emit a visible failure notification (`ui.notify_error` / `operation_error`) so users never mistakenly believe a failed command succeeded.
- **Multi-Host Fast-Path & Extreme WAN Latency (3,000ms–30,000ms RTT)**:
  - Interactive remote RPCs (`chat.thread.create/update/delete`, `chat.mark_read`, `card.*`, `action.resolve`) MUST complete in **1 RTT** via non-blocking fast-path (`wake_host` asynchronously; never block returning on `refresh_host_now_async()`).
  - Switching to already-initialized conversations MUST render cached messages immediately and fetch incrementally (`after_sequence`).
  - Offline remote hosts MUST expose `HostSummary.next_retry_at` and display live countdowns (`Offline · Retry in Ns` -> `Reconnecting…`) with `Retry now`, while halted states (`AuthFailed` / `KeyMismatch`) display clear remediation without fake countdowns.

### Track D — End-to-End Product Flows, External Channels & CLI/Update Hygiene
- **Real User Journeys (Desktop + Mobile Parity)**:
  - Audit full workflows end-to-end instead of isolated screens:
    1. Create custom Bot -> Bind Telegram channel -> Approve/Reject pairing -> Send & receive DM/Group messages (with mention trigger, UTF-16 chunking, HTML escaping, and non-owner isolation).
    2. Create General or Project Conversation (local & remote `devpc`) -> Send messages & dispatch Cards -> View reactive Card Embeds -> Rename / Archive / Delete (including recovery when a thread fails to load).
    3. Board & Card lifecycle -> Move / Resolve / Reopen / Archive / Quick-Merge / Right Workbench Git Diff & Shell without collapsing the left sidebar on wide screens.
    4. Offline queue -> Send multiple messages while disconnected -> Reconnect -> Verify contiguous FIFO flush with zero duplicates.
- **CLI, Packaging & Update Hygiene**:
  - Verify CLI subcommands (`canban channel ...`, `canban serve`, `canban web`, `canban pair`, etc.) return crisp, actionable output and non-zero exit codes on invalid input.
  - Verify `DESKTOP_API` bumps in `crates/updater/src/lib.rs` and sequential workflow migrations in `crates/workflow-engine/src/migrations.rs` whenever contracts change.
  - Never run `mise run install-app` or `git push` autonomously inside a `/goal`.

### Track E — DST Lock-In (`crates/sim`)
Every product contract, latency budget, optimistic overlay, channel security rule, and bug fix MUST be locked in `crates/sim` using virtual `SimClock` + `SimNet` (3,000ms–30,000ms extreme WAN RTT costs zero wall-clock time):
```bash
cargo run --locked -p canban-sim --bin canban-sim -- corpus --jobs 4
cargo run --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage
cargo run --locked -p canban-sim --bin canban-sim -- random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --assert-coverage
```

---

## 4-Stage Execution Protocol

Every product polish run follows these 4 stages in order. Never skip Stage 2's dual Red-Team gates or Stage 4's `@retro-auditor`.

### Stage 1 — Multi-Angle Read-Only Baseline Audit
1. Capture the baseline before editing any source file:
   - **Mobile**: run `node .agents/skills/product-polish/scripts/eval_mobile_webui.mjs --out-dir <baseline-dir>`.
   - **Desktop**: run `python3 .agents/skills/product-polish/scripts/eval_desktop_ui.py --out-dir <baseline-dir>` and (when auditing live interactive flows) launch isolated `mise run dev` to capture baseline screenshots + Accessibility Tree snapshots via `cua-driver`.
   - **DST Baseline**: run `canban-sim corpus --jobs 4` and note current coverage properties.
2. Fan out **parallel read-only auditors** (`workspace: "inherit"`):
   - **UI Auditors**:
     - Mobile: `@wasm-auditor` (bundle size, Brotli/Gzip/ETag, WASM memory/panics), `@ux-auditor` (7 screenshots, `44×44px` touch targets, 390px overflow, flat hierarchy, sheet ergonomics), `@perf-auditor` (INP, Long Tasks, scroll FPS/retention, signal subscriptions).
     - Desktop: `@layout-auditor` (42-point unified chrome, unified 240px sidebar, flat hierarchy, zero nested borders, zero explanatory copy), `@interaction-auditor` (keyboard shortcuts, focus handoff, modals, workbench panes via `cua-driver`), `@state-perf-auditor` (snapshot bounds, reactive re-renders, draft/scroll/PTY preservation).
   - **Product & System Auditors (mandatory for full Product Polish)**:
     - **`@journey-auditor`**: Walks end-to-end user journeys across Desktop, Mobile, External Channels (Telegram), and CLI looking for dead ends, buried primary controls, legacy sheets, and desktop/mobile feature gaps.
     - **`@mutation-auditor`**: Audits every write RPC in `crates/ui/src/` and `crates/client/src/` for `t = 0ms` optimistic feedback (`InFlightMutations`), `CommittedWrites` coverage, rollback + visible failure notification, and non-blocking multi-host routing.
     - **`@dst-gap-auditor`**: Inspects `crates/sim` to determine why baseline defects escaped DST and specifies exact scenarios, 3s–30s WAN RTT probes, TTFF/latency/parity oracles, and `--assert-coverage` tags to add.
3. Synthesize findings into a single prioritized backlog split into P0 / P1 / P2 waves with explicit disjoint file ownership.

### Stage 2 — Disjoint Wave Implementation + Dual Red-Team Gates
Execute changes in prioritized waves:
- **Wave P0**: Crashes, disposed-signal panics, multi-host misrouting / blocking full-snapshot RPCs, dead-end product flows, WASM isolation/bundle/ETag regressions, broken `InFlightMutations` / silent write failures, architectural violations (`ui.snapshot.with` inside `dynamic(...)`).
- **Wave P1**: Touch target `<44×44px` fixes, 390px overflow, flat hierarchy (no nested borders / no explanatory copy), keyboard/focus handoff, offline reconnect countdowns, external channel UX & CLI polish.
- **Wave P2**: List windowing/virtualization, scroll retention, micro-polish, spacing/contrast refinements, DST chaos/latency-budget expansion.

**Mandatory Wave Rules**:
1. **Disjoint file ownership**: Spawn each editing worker with `workspace: "share"` and a strict non-overlapping file allowlist. Merge back cleanly (prefer fast-forward / linear history).
2. **Fast checks BEFORE slow builds**:
   - Mobile: `RUSTFLAGS='--cfg getrandom_backend="custom"' cargo check -p canban-web-app --target wasm32-unknown-unknown --locked && mise run check`
   - Desktop / Backend: `mise run check && mise run lint && mise run test -- -E 'package(canban-ui)'`
3. **Dual Independent Red-Team Review Gates BEFORE `mise run build-web-wasm` / full eval**:
   - **`@red-team-impl` (read-only)**: Audits implementation diffs (`git diff --cached` or commit range) for races, leaked `InFlightMutations`, timer/signal leaks, multi-host routing/owner leaks, token masking/scrubbing, WASM isolation, and flat-UI compliance. Must return `VERDICT: PASS` (zero unresolved `MUST-FIX`).
   - **`@red-team-dst` (read-only)**: Audits `crates/sim` diffs for **falsifiability** (would removing the fast-path, breaking 0ms optimistic projection, dropping failure notices, or exceeding chaos latency budgets actually fail DST?), zero wall-clock sleeps / `SystemTime::now()`, strict multi-host `entity_hosts` scoping in parity oracles, and `--assert-coverage` enforcement. Must return `VERDICT: PASS`.

### Stage 3 — Persistent Independent Evaluator Subagent (`>= 9.0 / 10` Exit Gate)
1. Spawn **one persistent Evaluator subagent** (`@evaluator`, read-only) and **reuse the exact same subagent instance** across rounds (Baseline -> Round 1 -> Round 2 -> Final).
2. On every round, hand `@evaluator`:
   - Baseline vs current screenshots (Desktop + Mobile side-by-side).
   - Baseline vs current JSON metrics (`report.json` for Mobile & Desktop), `@mutation-auditor` gap closure status, and full `canban-sim` (`corpus`, `run --assert-coverage`, `chaos --assert-coverage`) results.
3. `@evaluator` scores all applicable rubrics and enforces every **Hard Objective Cap** below.
4. **Exit condition**: Overall weighted score **`>= 9.0 / 10`** across every active track, **zero Hard Cap violations**, and zero unresolved `MUST-FIX` findings. If below `9.0`, feed `@evaluator`'s ranked defect list directly into the next Stage 2 wave.

### Stage 4 — Dedicated `@retro-auditor` (Process Retrospective Agent)
Right before emitting `<!-- GOAL_COMPLETE -->`, launch a dedicated read-only `@retro-auditor` agent to inspect the run's execution trace:
- **Metrics to audit**:
  - Total wave count, worker churn, and stalled-worker recoveries.
  - Redundant slow rebuilds (`build-web-wasm` or `build-binaries` triggered before Red-Team `PASS`).
  - Recurring `@red-team-impl` vs `@red-team-dst` `MUST-FIX` defect classes.
  - Evaluator score delta per round (`baseline -> round N -> final`) and highest-ROI wave.
  - DST coverage delta (`required properties` before vs after).
- **Output**: Concise retrospective with concrete updates for:
  1. Next `/goal` prompt constraints/pre-checks.
  2. `.agents/skills/product-polish/SKILL.md` & evaluation harness scripts.

---

## Deterministic 10-Point Scoring Rubrics & Hard Objective Caps

Score each dimension on a `0.0–10.0` scale (equal weight per dimension; overall score = arithmetic mean). Apply every triggered Hard Cap before computing the final score.

### Score Anchors (All Dimensions)
- **`5–6` (Functional Baseline)**: Happy path works, but rough edges, slow remote actions, buried controls, or missed edge cases are visible.
- **`7–8` (Solid Production)**: Clean and usable with minor friction (slight jitter, secondary ergonomic gaps, or partial optimistic coverage).
- **`9` (Crafted / Ship-Ready)**: Crisp, cohesive, instant-feeling even under 3s–30s WAN latency, resilient across stress & chaos DST, and consistent across Desktop, Mobile, Channels, and CLI.
- **`10` (Reference Standard)**: Indistinguishable from a flagship product across every screen, user journey, failure mode, and stress metric.

### Track A — Mobile WebUI Rubric (5 × 20%)
1. **Bundle, Wire & Boot (20%)**: Brotli/Gzip negotiation, `ETag`/`304`, WASM wire size (`<= 3.5 MB` br), cold-boot time to hydrated interactive frame.
2. **Responsiveness & Fluidity (20%)**: Tap-to-paint latency (INP), interaction Long Tasks under 4× CPU throttle, Board & Chat scroll FPS, scroll retention across tab switches.
3. **Touch & Mobile Ergonomics (20%)**: `>= 44×44px` hit targets across all 7 screens, zero 390px horizontal overflow, safe-area/keyboard insets, smooth sheet presentation, Escape + backdrop dismiss.
4. **Visual Craft & Flat Hierarchy (20%)**: Crisp typography, contrast, 1px hairline dividers, zero nested borders, zero text overlap/clipping, English-only copy, no explanatory UI copy.
5. **Stability & Resource Hygiene (20%)**: Zero console/page errors or WASM panics, bounded DOM nodes and WASM linear memory after 10× rapid-navigation stress test.

### Track B — Desktop Native UI Rubric (5 × 20%)
1. **Visual Craft & Flat Hierarchy (20%)**: Unified 42-point chrome stability, unified 240px sidebar, 1px hairlines, zero nested borders, zero explanatory UI copy, fixed-dark native controls + named Terminal palette parity in Gallery and App.
2. **Navigation & Keyboard Ergonomics (20%)**: `Cmd+K` Quick Open, `Cmd+I` Activity popover, `Cmd+J` Right Workbench focus handoff (without collapsing left sidebar on wide windows), `Cmd+\` sidebar toggle, Back/Forward history, Escape dismissal, dual-pane resizing.
3. **Responsiveness & State Fidelity (20%)**: Instant cache-first conversation switching, preserved drafts/scroll/selection, single active Workbench `>_` Shell PTY without spurious remounts.
4. **Accessibility & Component Consistency (20%)**: Clean `cua-driver` Accessibility Tree labels/roles, truncation with full-value disclosure, proper empty/loading/error states.
5. **Runtime Integrity & Build Hygiene (20%)**: Zero panics/crashes, `mise run check` + `mise run lint` clean, existing `canban-ui` presenter tests green.

### Track C + D + E — Product Flow, Async Resilience, Channels & DST Rubric (5 × 20%)
1. **Async Optimism & Failure Clarity (20%)**: `t = 0ms` feedback (`InFlightMutations`) across all interactive writes, zero mid-RTT flicker (`CommittedWrites`), automatic rollback + visible failure notification (`notify_error` / `operation_error`) on error.
2. **Multi-Host & Extreme WAN Resilience (20%)**: 1-RTT non-blocking fast-path under 3,000ms–30,000ms simulated RTT, zero cross-host misrouting, live offline reconnect countdown (`Retry in Ns` / `Reconnecting…` + `Retry now`), zero stuck pending states.
3. **End-to-End Product Flows & Feature Parity (20%)**: Zero dead ends or buried core controls across Desktop & Mobile (e.g., 3-tab Bot Settings + unified Mobile BotSettings with Channel Bindings, hover Archive icon on conversations, always-closable error states).
4. **External Channels & CLI / Update Hygiene (20%)**: Telegram/channel bind, pairing approve/reject, mention triggers, UTF-16 chunking + HTML escaping, token masking/scrubbing, clean CLI ergonomics, `DESKTOP_API` / migration hygiene.
5. **DST Coverage & Falsifiability (20%)**: `canban-sim` `corpus`, `run --assert-coverage`, and `chaos --seeds 12 --assert-coverage` all green, 3s–30s WAN RTT & chaos latency-budget oracles enforced, and `@red-team-dst` `VERDICT: PASS`.

### Hard Objective Caps (All Tracks)
| Objective Condition | Mandatory Cap / Outcome |
|---|---|
| Any crash, panic, console/page error, clippy/fmt failure, `canban-ui` test regression, or `canban-sim` failure | **AUTOMATIC FAIL (NO-GO)** |
| WASM Brotli wire size `> 3.5 MB`, `ETag`/`304` broken, or `canban-bot-connector` linked into `canban-web-app` | **AUTOMATIC FAIL (NO-GO)** |
| Any multi-host fast-path RPC blocking on synchronous full snapshot sync (`>= 2 RTT` at 3s–30s virtual RTT) or misrouting across hosts | **AUTOMATIC FAIL (NO-GO)** |
| Any fixed product defect NOT locked in `crates/sim` with `--assert-coverage` & `@red-team-dst PASS` | **AUTOMATIC FAIL (NO-GO)** |
| Any visible Mobile interactive element `< 44×44px` (`< 43.5px` W or H) or horizontal overflow (`scrollWidth > clientWidth`) | Cap **Touch & Mobile Ergonomics `<= 8.0`** |
| Any Mobile interaction Long Task `> 100ms` (`interactionCountOver100ms > 0`) | Cap **Responsiveness & Fluidity `<= 7.5`** |
| Any interactive write lacking `t = 0ms` optimistic feedback OR lacking rollback + visible failure notification | Cap **Async Optimism & Failure Clarity `<= 7.5`** |
| Any dead-end / unreachable core product capability or Desktop/Mobile parity gap (e.g. missing Channel Bindings or unclosable conversation) | Cap **End-to-End Product Flows `<= 7.5`** |
| Any broken core Desktop shortcut (`Cmd+K`/`I`/`J`/`\`, `Escape`), focus trap, or wide-screen workbench collapsing left sidebar | Cap **Navigation & Keyboard Ergonomics `<= 7.5`** |
| Any nested border, duplicate header below 42pt chrome, explanatory UI copy, or overlap/clipping | Cap **Visual Craft & Flat Hierarchy `<= 8.0`** |

---

## Hardened Pitfalls (Learned from Real Canban Runs)

Respect every rule below during implementation and Red-Team review:

1. **Strict Isolation Always**: Never touch `~/.canban` or the user's live Herdr core (`hc server stop`/`restart`). Strip inherited `HC_*` and `CANBAN_*` env vars, use `--home <tmp>`, and set isolated `HC_SESSION`, `HC_SOCKET`, `XDG_STATE_HOME`, and `XDG_CONFIG_HOME`. Always kill temporary `canban` processes in `finally` / `mise run dev-stop`.
2. **Two-Layer Write Overlay (`InFlightMutations` + `CommittedWrites`)**: Never mutate `ui.snapshot` directly without registering in `InFlightMutations` (otherwise mid-RTT polls revert the UI), and never add an RPC to `submission::immediate()` without implementing `CommittedWrites::record()` / `overlay()` / `reconcile()`. Always pair rollback with a visible failure notification (`ui.notify_error`).
3. **Per-Item Pending Subscriptions**: Never call `ui.is_entity_pending(&id)` inside an outer list `dynamic(...)` (such as `sidebar_body`); scope it to a per-row `computed` so unrelated card/schedule mutations never rebuild the whole sidebar.
4. **Multi-Host Fast-Path & `acknowledged_owners` Hygiene**: Register `chat.thread.create` in `acknowledged_owners` + `entity_hosts` BEFORE `qualify_remote_response`, resolve `thread_id` BEFORE `active_project_id` in `resolve_target_host`, and remove deleted thread IDs from `acknowledged_owners` on `chat.thread.delete` success.
5. **3,000ms–30,000ms Virtual WAN RTT in DST**: Always test remote fast-path & reconnect behavior under 3s–30s virtual `SimNet` RTT; `SimClock` makes 30s virtual RTT run in `< 1s` wall-clock time while catching real-world Tailscale/WAN bugs.
6. **Strict Host-Scoped Multi-Host Parity in DST**: Never map unqualified entity IDs (`split_qualified_host_id(id) == None`) to `true` in multi-host parity oracles; always match against `merged.entity_hosts.get(id).map(String::as_str).unwrap_or("local") == client_host_id`.
7. **Live Timers & Signal Cleanup**: Scope 1s reconnect countdown timers (`set_interval`) strictly to offline hosts with `next_retry_at.is_some()`, always attach `cleanup(move || drop(timer))`, and use `try_get` / `try_set` / `try_with` in all async/timer closures. Never show a countdown for halted states (`AuthFailed` / `KeyMismatch`).
8. **Web Layout & Modal Geometry**: Respect `nsh.js` `placeContent` padding, `.nsh-modal` scrim/detent dismiss geometry, and `visualViewport` zoom guard (`vv.scale <= 1.01`).
9. **Never Call `ui.snapshot.with(...)` Inside `dynamic(...)`**: Project narrow memoized fields or derived signals; keep `dynamic_blocks_do_not_directly_track_full_snapshot_or_runtime_clock` green.
10. **Decouple `mise run install-app` from `/goal` & Zero New Unit Tests**: Never run `mise run install-app` or `git push` inside an autonomous `/goal`, and never add new `#[test]` / `#[tokio::test]` unit tests (validate via `crates/sim` DST + existing retained tests).

---

## Ready-to-Paste `/goal` Prompt Templates

### Template 1 — Full Product Polish (`/goal`, Recommended)
```text
/goal Polish Canban end-to-end (Desktop Native UI, Mobile WebUI, Async Optimistic UX & 3s-30s WAN Resilience, Product Flows & External Channels, CLI/Update Hygiene, and DST Lock-In) to >= 9.0/10 using the `product-polish` skill (`.agents/skills/product-polish/SKILL.md`).

Execution requirements:
1. Stage 1 (Full Baseline): Run `node .agents/skills/product-polish/scripts/eval_mobile_webui.mjs --out-dir <tmp>/mobile-baseline` AND `python3 .agents/skills/product-polish/scripts/eval_desktop_ui.py --out-dir <tmp>/desktop-baseline` (plus isolated `mise run dev` / `mise run gallery` via `cua-driver`). Fan out read-only UI auditors (`@wasm-auditor`, `@ux-auditor`, `@perf-auditor`, `@layout-auditor`, `@interaction-auditor`, `@state-perf-auditor`) AND Product/System auditors (`@journey-auditor`, `@mutation-auditor`, `@dst-gap-auditor`) to produce a ranked P0/P1/P2 backlog with disjoint file ownership.
2. Stage 2 (Waves + Dual Red-Team): Implement P0 -> P1 -> P2 in parallel `workspace: "share"` workers with strict non-overlapping file lists. Run fast checks (`RUSTFLAGS='--cfg getrandom_backend="custom"' cargo check --locked -p canban-web-app --target wasm32-unknown-unknown`, `mise run check`, `mise run lint`, `mise run test -- -E 'package(canban-ui)'`) and pass BOTH independent read-only `@red-team-impl` AND `@red-team-dst` reviews (`VERDICT: PASS`) BEFORE running `mise run build-web-wasm` or full eval passes.
3. Stage 3 (Persistent Evaluator Gate): Reuse one persistent `@evaluator` subagent across rounds scoring Mobile WebUI, Desktop Native UI, and Product Flow / Async Resilience / DST against all 10-point rubrics and Hard Objective Caps (including 0ms TTFF, rollback + failure notices, 1-RTT 3s-30s WAN fast-path, and full `canban-sim` `corpus` + `run --assert-coverage` + `chaos --seeds 12 --assert-coverage`). Exit only when all active tracks reach >= 9.0/10 with zero Hard Cap violations and `mise run dev-stop` has cleaned up.
4. Stage 4 (Retrospective): Before emitting `<!-- GOAL_COMPLETE -->`, launch read-only `@retro-auditor` to audit wave efficiency, redundant rebuilds, `@red-team-impl` vs `@red-team-dst` catches, score deltas, and DST coverage delta, and fold concrete improvements back into `.agents/skills/product-polish/SKILL.md`.

Guardrails: Strictly English-only UI/docs/scripts, zero new unit tests, flat hierarchy (no nested borders, no explanatory UI copy), strict isolation (never touch `~/.canban` or live Herdr core), do NOT run `mise run install-app` or `git push`.
```

### Template 2 — Mobile WebUI Polish (`/goal`)
```text
/goal Polish Canban Mobile WebUI to >= 9.0/10 using the `product-polish` skill (`.agents/skills/product-polish/SKILL.md`, Track A + Track C/E).

Execution requirements:
1. Stage 1 (Baseline): Run `node .agents/skills/product-polish/scripts/eval_mobile_webui.mjs --out-dir <tmp>/baseline` and spawn parallel read-only `@wasm-auditor`, `@ux-auditor`, `@perf-auditor`, and `@mutation-auditor` workers to produce a P0/P1/P2 backlog.
2. Stage 2 (Waves + Dual Red-Team): Implement P0 -> P1 -> P2 with disjoint file ownership (`workspace: "share"`). Before running `mise run build-web-wasm`, run `RUSTFLAGS='--cfg getrandom_backend="custom"' cargo check -p canban-web-app --target wasm32-unknown-unknown --locked && mise run check` and pass independent read-only `@red-team-impl` (+ `@red-team-dst` for DST changes) with `PASS`.
3. Stage 3 (Evaluator Gate): Reuse a single persistent `@evaluator` subagent comparing baseline vs current screenshots and `report.json` against Track A + Hard Objective Caps (0 errors/panics, WASM wire <= 3.5 MB, 0 touch targets < 44x44px, 0 390px horizontal overflow, 0 interaction Long Tasks > 100ms). Iterate until >= 9.0/10 with zero Hard Cap violations.
4. Stage 4 (Retrospective): Before emitting `<!-- GOAL_COMPLETE -->`, launch read-only `@retro-auditor` and report concrete improvements for the next `/goal` prompt and `.agents/skills/product-polish/SKILL.md`.

Guardrails: English-only, zero new unit tests, strict isolation (`--home <tmp>`, strip `HC_*`/`CANBAN_*`), do NOT run `mise run install-app` or `git push`.
```

### Template 3 — Desktop Native UI Polish (`/goal`)
```text
/goal Polish Canban Desktop Native UI to >= 9.0/10 using the `product-polish` skill (`.agents/skills/product-polish/SKILL.md`, Track B + Track C/E).

Execution requirements:
1. Stage 1 (Baseline): Run `python3 .agents/skills/product-polish/scripts/eval_desktop_ui.py --out-dir <tmp>/baseline` (with isolated `mise run dev` and `mise run gallery`), capture baseline screenshots and Accessibility Tree snapshots via `cua-driver`, and run parallel read-only `@layout-auditor`, `@interaction-auditor`, `@state-perf-auditor`, and `@mutation-auditor` workers to build a P0/P1/P2 backlog.
2. Stage 2 (Waves + Dual Red-Team): Implement P0 -> P1 -> P2 with disjoint file ownership (`workspace: "share"`). Verify `mise run check && mise run lint`, `mise run test -- -E 'package(canban-ui)'`, and pass independent read-only `@red-team-impl` (+ `@red-team-dst` for DST changes) with `PASS` before running full `canban-sim` + `cua-driver` evaluation.
3. Stage 3 (Evaluator Gate): Reuse a single persistent `@evaluator` subagent comparing baseline vs current screenshots, `cua-driver` traces, and `canban-sim` gates against Track B + Hard Objective Caps. Iterate until >= 9.0/10 with zero Hard Cap violations. Always run `mise run dev-stop`.
4. Stage 4 (Retrospective): Before emitting `<!-- GOAL_COMPLETE -->`, launch read-only `@retro-auditor` and report concrete improvements for the next `/goal` prompt and `.agents/skills/product-polish/SKILL.md`.

Guardrails: English-only, zero new unit tests, flat hierarchy (no nested borders, no explanatory UI copy), strict isolation (never touch `~/.canban` or live Herdr core), do NOT run `mise run install-app` or `git push`.
```
