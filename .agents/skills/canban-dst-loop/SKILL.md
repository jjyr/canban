---
name: canban-dst-loop
description: >-
  Unified multi-round Run-Observe-Harden loop for Canban covering Deterministic
  Simulation Testing (DST), Desktop Native UI, Mobile WebUI, Async Optimism &
  3s-30s WAN Resilience, Multi-Platform Channels (Telegram/Discord/Slack/Feishu),
  and End-to-End Product Flows. Combines run-namespaced SHA-cached baselines,
  adaptive read-only discovery, disjoint worktrees with Sabotage proofs,
  incremental two-phase independent Red-Team review (@red-team-impl + @red-team-dst),
  persistent >= 9.0/10 evaluation with hard caps, and optional process observation.
---

# Canban DST & Full-Stack Polish Loop (`canban-dst-loop`)

Repo-concrete, multi-round improvement loop for Canban built on `dst-improve`, `dst-triage`, `dst-fix`, `dst-verify`, `dst-feedback`, `ui-snap`, and `cua-driver`. Every round anchors changes in real runtime evidence across `crates/sim`, Desktop Native UI (`crates/ui`, `crates/ui-kit`), Mobile WebUI (`crates/web`, `crates/web-app`, `crates/ui/src/web_sync.rs`, `crates/ui/src/web_engine.rs`, `crates/ui/src/backend_web.rs`), Sync & Transport (`crates/sync`, `crates/transport`), Async/Multi-Host Client (`crates/client`, `crates/types`), and Product Flows / External Channels / CLI (`crates/app-server`, `crates/bots`, `crates/bot-connector`, `crates/cli`, `crates/updater`).

Read [references/gates-and-budgets.md](references/gates-and-budgets.md) for all verified shell commands, env/cache setup, telemetry redlines, hotspot ownership rules, and hardened pitfalls.

---

## Objectives & Priority Ladder

Rank every finding, workstream, and trade-off strictly in this order:

1. **Safety & Correctness**: Zero crashes/panics, SQLite/durability/RYW/at-most-once integrity, secret redaction, WASM isolation, and zero regressions on retained tests or `canban-sim` corpus.
2. **Production Wiring Fidelity & Anti-Theater**: Drive real `AppServer`, `client`, `crates/sync`, `WebSyncEngine`, `crates/transport`, `CommittedWrites`, `SnapshotIndex`, ACP, and channel paths in `crates/sim`; enforce Zero Network-Bypass, real Turmoil WAN topology, positive wire-telemetry counts, and zero vacuous faults ([§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)).
3. **Adversarial & WAN Realism**: Enforce 1-RTT non-blocking fast-path under 3,000ms–30,000ms virtual `SimNet` RTT, multi-host routing parity, flaky reconnects, partitions, remote OS reboots, and multi-platform channel security/dedup (Telegram, Discord, Slack, Feishu).
4. **UI Craft, Ergonomics & Memory/Render Hygiene**: Desktop LRU bounds, `<= 512 KiB` `Snapshot` ceiling, zero hover layout jitter, flat hierarchy (1px hairlines, no nested borders, no explanatory copy), Mobile `>= 44×44px` touch targets, `0` 390px overflow, `<= 3.5 MB` Brotli WASM, `0` interaction Long Tasks `> 100ms`, and `mise run ui-snap` PNG verification on every UI change.
5. **Coverage Breadth & DST Performance**: Close `cold_top_10` / zero-hit probes and reduce wall-clock simulation time without ever weakening invariants or shrinking random search spaces.

---

## Configurable Parameters & Execution Modes

### Parameters (Confirm or Default)

- `max_rounds`: default **`5`** (converges early after **2 consecutive clean rounds** with `>= 9.0 / 10` across active tracks and `0` Hard Cap violations, `0` P0 gaps, `0` Holdout failures, and `0` vacuous faults / `never!` violations).
- `tracks`: **`all | dst | desktop | mobile | product`** (default **`all`**).
- `allow_prod_fixes`: default **`false`** (harness/gate/oracle/UI-polish work proceeds directly; any confirmed `PROD_BUG` stops for explicit user approval of its `dst-fix` Patch Contract before patching production logic). Set **`true`** only when explicitly authorized (still strictly gated by read-only `dst-triage` -> `dst-fix` Patch Contract -> Reverse-Revert Sabotage RED->GREEN -> `crates/sim/corpus/regressions.txt` lock-in).
- `optimize_dst_perf`: default **`true`**.
- `enable_process_observer`: default **`true`** in `/swarm` mode, **`false`** in Direct mode.
- `auto_push`: default **`false`** (commit verified rounds locally; push only when explicitly requested).

### Execution Mode (Swarm vs Direct Invocation)

| Capability | `/swarm` Mode | Direct Mode (`/canban-dst-loop` without `/swarm`) |
|---|---|---|
| Read-only Discovery, `@red-team-*`, `@evaluator` | `swarm` read-only workers (`workspace: "inherit"`) | `invoke_subagent` (`TypeName: "research"`) |
| Isolated Editing | `swarm` workers (`workspace: "share"`) with persistent `slot-{1,2}` `CARGO_TARGET_DIR` ([§1](references/gates-and-budgets.md#1-external-state-run-namespacing-build-caches--checkpoint-continuity)) | Single-track `integration-r<N>` branch or `git worktree add` |
| Process Observer | Spawn `r<N>-process-observer` parked on `swarm_wait(since=<head>, mentions_only=True)`; wake after Step 4 | Disabled (`enable_process_observer: false`); coordinator logs brief process notes in Final Report |
| Quota-Aware Tiering | Pin observer/log collectors to lighter model when primary quota `< 25%` | Use `Model: "flash"` for read-only log scans when quota is constrained |

---

## Core Loop: Step 0 -> Step 5 (Per Round `r<N>`)

### Step 0: External State, Host Preflight, SHA-Cached Baseline & Conditional Probe

1. **Initialize run-namespaced external state & Host Capability Preflight**: Run [§1](references/gates-and-budgets.md#1-external-state-run-namespacing-build-caches--checkpoint-continuity) (`BASE_TMP` max-free-space selector, `$RUN_ROOT/round-<N>/`, coordinator `CARGO_TARGET_DIR`, `checkpoint.md`, strip `HC_*`/`CANBAN_*`) and [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--host-capability-preflight) (`HOST_OS`, `gtk4-broadwayd`, Playwright including `~/.cache/canban-playwright`, `cua-driver`). Record any unavailable live harness as `N/A (<reason>)` in `checkpoint.md` (not a Hard Cap failure) and enforce UI parity via `mise run ui-snap` (when `gtk4-broadwayd` or macOS is present), mounted-UI DST, Dual-Target WASM Clippy `-D warnings`, and `canban-ui` retained tests. Update `checkpoint.md` after every Step/Phase.
2. **SHA-cached Fixed Baseline**: Record `<base_rev>` and its code-tree SHA (`git rev-parse HEAD:crates`). Reuse `r<N-1>` Step 5 Fixed Baseline artifacts when the code-tree SHA is identical.
3. **Run missing baselines** (for active `tracks`, commands in [§3](references/gates-and-budgets.md#3-dst-gates--holdout-budgets-canban-sim) & [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--host-capability-preflight)):
   - **DST**: Run `corpus`, `run --seeds 1 --assert-coverage`, and `random --scenario chaos --seeds 12 --master-seed 2026 --assert-coverage` with `--jobs "$SIM_JOBS"` and `--report-json` under `$RUN_ROOT/round-<N>/dst-baseline/`.
   - **UI**: Run `mise run ui-snap` (visual baseline when UI track is active and host supports Desktop/Mobile rendering), `eval_mobile_webui.mjs` / `mise run test-webui-chat` when Playwright is available, and `eval_desktop_ui.py --launch-dev` when `cua-driver` is available.
4. **Conditional Step 0 random probe**: Run an extra bounded random chaos probe **only** on Round 1 or after a failure/regression; skip on clean follow-up rounds and rely on Step 4 Fresh Holdout.
5. **Mandatory triage on any failure**: Route any failing DST seed immediately through read-only `dst-triage` (`NON_DETERMINISTIC_LEAK`, `HARNESS_FAKE_BUG`, `OVERSTRICT_ORACLE`, or `PROD_BUG`), honoring `allow_prod_fixes`.

### Step 1: Adaptive Read-Only Multi-Source Discovery

Size discovery to the round (all auditors strictly read-only; reports under `$RUN_ROOT/round-<N>/`):

- **Full Mode** (Round 1, or after any Step 0 failure/regression): fan out parallel read-only auditors across active tracks:
  - **DST Coverage, Fidelity, Adversarial & Perf**: Parse `canban-sim` JSON reports (`vacuous_faults`, `never_violations`, `cold_top_10`, `highlights`, slowest seeds) and run [§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines) mechanical scans (Zero Network-Bypass, determinism leaks, mandatory oracle/fault coverage, recent git history via `dst-feedback`).
  - **Desktop & Mobile UI**: Inspect baseline `ui-snap` PNGs (`read_file`), `report.json`, and `cua-driver` / mounted-UI DST reports for flat hierarchy, hover stability, LRU bounds, keyboard/focus ergonomics, Mobile `44×44px` targets, 390px overflow, WASM size/ETag, and Long Tasks.
  - **End-to-End Product Flows, Channels & Mutation Lifecycle**: Walk Desktop/Mobile/CLI/Updater (`DESKTOP_API` / workflow migrations), Multi-Platform Channels (`Telegram`/`Discord`/`Slack`/`Feishu`), and interactive write overlays (`InFlightMutations`, `CommittedWrites`, rollback + failure notice, 1-RTT multi-host routing, mounted UI stream-fault recovery).
- **Focused Mode** (clean follow-up rounds): omit redundant auditors; target only open `Pre-Existing Watchlist` items, `@evaluator` feedback from `r<N-1>`, and newly landed commits.
- **Mandatory DST-Contract Pre-Check**: Before proposing any P0/P1 behavioral or UI change, grep `crates/sim/src/scenarios/` and `crates/sync/src/` to confirm the proposal does not contradict an intentional existing contract.

Synthesize a deduplicated **P0 / P1 / P2** roadmap and shut down read-only discovery workers once posted.

### Step 2: ROI Ranking, Orthogonal Partitioning & Contract Freeze

1. Select the top **`1..3` orthogonal P0/P1 tracks** using the Priority Ladder.
2. **Enforce disjoint file ownership**: Give every track an explicit file allowlist using the **Hotspot Table** in [§6](references/gates-and-budgets.md#6-high-contention-hotspot-files--ownership-rules); serialize append-only files (`crates/sim/corpus/regressions.txt`, `crates/sim/src/bin/canban-sim.rs`) to one designated owner or post-merge integration.
3. **Freeze cross-stream contracts upfront**: State exact coverage property names, RPC/event shapes, `DESKTOP_API`/migration requirements, and scoped test filters in every brief.

### Step 3: Isolated Execution & Sabotage Proof

- **Multi-track**: Run concurrent editors in isolated worktrees (`workspace: "share"` or `git worktree add`) with persistent `canban-dst-target-slot-{1,2}` when `avail_gb >= 80` ([§1](references/gates-and-budgets.md#1-external-state-run-namespacing-build-caches--checkpoint-continuity)). **Never kill a `share` worker before its branch is merged.**
- **Single-track fast-path**: Execute on an isolated `integration-r<N>` branch (never directly on the target branch).

Before marking a track done, every implementation MUST:
1. Obey its file allowlist, `AGENTS.md` (zero new `#[test]` / `#[tokio::test]` unit tests, strictly English-only copy/docs, flat UI hierarchy, zero wall-clock sleeps), and `allow_prod_fixes`.
2. Run **scoped fast local checks** (targeted `canban-sim run --scenario <name> --assert-coverage`, same-seed double-run determinism check, `mise run check`, and `mise run lint-wasm` per [§2](references/gates-and-budgets.md#2-fast-compile-platform-wasm--lint-gates) whenever `crates/ui`, `crates/sync`, or `crates/web-app` change).
3. Provide **Before-fix RED -> After-fix GREEN** (for triaged bugs) AND a **Sabotage RED -> GREEN proof** (reverted cleanly before commit):
   - For new/hardened DST gates or wiring: a 1–2 line Production Sabotage RED -> GREEN proof showing the gate catches the target defect.
   - **Reverse-Revert Sabotage Proof (Anti-Gaming Gate)** for every bug-fix DST regression: temporarily revert the production fix, run the exact DST scenario, quote the exact target invariant failure (never a compile error or unrelated timeout), and restore cleanly.

### Step 4: Incremental Two-Phase Red-Team Verification & Persistent Evaluation

**Never allow an author to self-certify, and never run slow WASM/Holdout builds before Phase 1 passes.**

1. **Phase 1 — Incremental Fast Static Diff Audit (`< 60s` per track)**:
   - Immediately as each track finishes, run strictly read-only **`@red-team-impl`** (races, leaked `InFlightMutations`/timers/signals, `RefCell` borrows across reactive/WASM callbacks, multi-host owner leaks, `evict_live_session` on destructive teardowns, secret scrubbing, WASM isolation, flat-UI compliance, allowlist, zero new unit tests) and **`@red-team-dst`** (Zero Network-Bypass grep, real Turmoil WAN topology, positive wire-telemetry counts, falsifiability of Sabotage / Reverse-Revert proofs, chaos op weight duplication/starvation, zero wall-clock/`spawn_blocking` leaks, bidirectional parity oracles, `vacuous_faults == 0`, `--assert-coverage` honesty).
   - Return **only** deduplicated blockers immediately if either reviewer blocks.
2. **Phase 1.5 — Lightweight Integration Red-Team Audit (Multi-Track Merges)**:
   - When `>= 2` parallel tracks merge onto `integration-r<N>`, run a fast read-only integration diff audit before Phase 2. **Waiver**: skip Phase 1.5 if every track passed Phase 1, allowlists are strictly file-disjoint with zero merge conflicts, and integration glue is at most a `<= 5`-line append-only registry/`regressions.txt` update.
3. **Phase 2 — Single Combined Heavy Verification on `integration-r<N>`**:
   - Merge all Phase-1-passing tracks onto `integration-r<N>` (keeping worker branches intact until Phase 2 passes).
   - **Run static gates sequentially before `canban-sim` suites** ([§2](references/gates-and-budgets.md#2-fast-compile-platform-wasm--lint-gates): `mise run check`, `mise run lint` under Host-OS Lint Triage, `mise run lint-wasm`, `canban-ui` retained tests), then run **one upfront build** of `canban-sim` (and `mise run build-web-wasm` only if Mobile/Web files changed).
   - Run `canban-sim` suites with distinct output paths under `$RUN_ROOT/round-<N>/verify/` ([§3](references/gates-and-budgets.md#3-dst-gates--holdout-budgets-canban-sim)):
     - **Fixed Baseline** (`corpus`, `run --seeds 1 --assert-coverage`, `chaos --master-seed 2026 --assert-coverage`),
     - **Fresh Holdout Random Sweep** (fresh `--master-seed`; Default Tier or Deep Tier per [§3](references/gates-and-budgets.md#3-dst-gates--holdout-budgets-canban-sim)), followed by the **Cross-Report JSON Gate** ([§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)) and the **Scoped Heavy-Seed Determinism Gate** ([§3](references/gates-and-budgets.md#3-dst-gates--holdout-budgets-canban-sim)),
     - **Optional Real-Process Calibration**: run `mise run vortex-lite` on Deep Tier / durability-touching rounds (SQLite/storage/AppServer/transport changes),
     - **UI Verification**: on any UI change, run `mise run ui-snap` and inspect Light/Dark + Desktop/Mobile PNGs via `read_file` (`AGENTS.md` mandate); run `eval_mobile_webui.mjs` / `mise run test-webui-chat` standalone (no concurrent CPU load) and `eval_desktop_ui.py --launch-dev` when host tooling is available (tearing down via `mise run dev-stop`).
   - Hand baseline vs candidate artifacts to **one persistent read-only `@evaluator`** reused across rounds (`Baseline -> r1 -> r2 -> Final`) to score active rubrics (`>= 9.0 / 10`) and enforce every **Hard Objective Cap**.
4. **Bounded Repair, Pre-Existing Holdout `PROD_BUG` Rule & Watchlist**:
   - Cap repair-and-reverify at **2 rounds** (at most 1 Holdout re-run per round); report `BLOCKED` if blockers remain after repair round 2.
   - **Pre-Existing Holdout `PROD_BUG` Rule**: Triage any failing Fresh Holdout seed via read-only `dst-triage` and replay it on `<base_rev>`. If it reproduces identically on `<base_rev>` as an unrelated pre-existing `PROD_BUG` under `allow_prod_fixes: false`, log the seed, replay command, and root cause to `Pre-Existing Watchlist` without blocking promotion. **NEVER append an unfixed failing seed to `crates/sim/corpus/regressions.txt`**; lock a seed only once its fix lands.

### Step 5: Comparison, Clean Promotion, Observer Wake & Convergence

1. **Before/After Comparison & Checkpoint Score Block**: Confirm the Cross-Report JSON Gate passes across all `verify/*.json` reports (excluding Step 4.4 Watchlist-logged pre-existing Holdout `PROD_BUG`s), `0` Hard Cap violations, non-regressed metrics/wall time, and only fixed bug seeds locked in `regressions.txt`. When live Desktop/Mobile harnesses are `N/A`, score only the active **Product Flows, Async/WAN Resilience, Channels & DST** 5-dimension rubric (`>= 9.0 / 10`), reporting unavailable UI rows concisely as `N/A (<reason>)` without extrapolating unmeasured browser/visual sub-scores. Write this score block directly into `$RUN_ROOT/round-<N>/checkpoint.md`.
2. **Promote ONLY the exact verified tree**: Fast-forward/promote verified `integration-r<N>` to the target branch (rebase & re-verify if target moved), commit locally (push only if `auto_push: true`), and clean up finished round workers/worktrees (keep `canban-dst-target-slot-{1,2}` warm across rounds and delete at final loop exit; keep any swarm `monitor` alive).
3. **Wake `@r<N>-process-observer`** (in `/swarm` mode) to audit critical-path latency, stalls, and redundant rebuilds.
4. **Converge or Loop**: Stop after **2 consecutive clean rounds** meeting convergence or when `max_rounds` is reached. Deliver a **5-section Final Report**:
   1. Added/Hardened Coverage, Fidelity & Adversarial Scenarios
   2. Fixed Bugs, UI/Product Polish & Perf Optimizations (with Sabotage proofs & locked corpus seeds)
   3. Before vs After Metrics & Evaluator Score Table
   4. Process Observer / Process Notes
   5. Remaining `Pre-Existing Watchlist`

---

## 10-Point Scoring Rubrics & Hard Objective Caps

Score each active dimension `0.0–10.0` (equal weight; arithmetic mean). Apply all triggered Hard Caps before computing the final score. Anchors: `5–6` Functional Baseline, `7–8` Solid Production, `9` Crafted / Ship-Ready, `10` Reference Standard.

- **Mobile WebUI (5 × 20%)**: (1) Bundle/Wire/Boot (`<= 3.5 MB` br, Brotli/Gzip, `ETag`/`304`), (2) Responsiveness & Fluidity (INP, `0` Long Tasks `> 100ms`, scroll FPS/retention), (3) Touch & Mobile Ergonomics (`>= 44×44px`, `0` 390px overflow, safe-area/sheet dismiss), (4) Visual Craft & Flat Hierarchy (`ui-snap` PNG verified, 1px hairlines, zero nested borders/explanatory copy), (5) Stability & Resource Hygiene (`0` errors/panics, `test-webui-chat` green, bounded DOM/WASM memory).
- **Desktop Native UI (5 × 20%)**: (1) Visual Craft & Flat Hierarchy (`ui-snap` PNG verified, 42pt chrome, 240px sidebar, fixed-dark controls + 17 named Terminal palettes, zero nested borders/explanatory copy), (2) Navigation & Keyboard Ergonomics (`Cmd+K`/`I`/`J`/`\`, `Escape`, wide-screen sidebar stability), (3) Responsiveness, Hover Stability & Memory Hygiene (cache-first thread switch, zero hover layout jitter, bounded LRU caches), (4) Accessibility & Component Consistency (`cua-driver` tree labels/roles, truncation/empty/error states), (5) Runtime Integrity & Build Hygiene (`mise run check`/`lint`, `canban-ui` retained tests).
- **Product Flows, Async/WAN Resilience, Channels & DST (5 × 20%)**: (1) Async Optimism, Stream Lifecycle & Terminal Liveness (`t = 0ms` `InFlightMutations`, `CommittedWrites` quiescence drain, rollback + visible failure notice, `RecvError::Lagged`/`delta_log` recovery, zero stuck `"Writing…"`/pending indicators), (2) Multi-Host, Remote Reboot & 3s–30s WAN Resilience (1-RTT fast-path, strict host routing, full remote OS reboot & warm-session continuity, live offline countdown + `Retry now`, halted auth remediation), (3) End-to-End Flows & Desktop/Mobile/WebUI Bidirectional Parity (zero dead ends, unified Bot/Channel/Card/Workbench flows), (4) Multi-Platform Channels (Telegram/Discord/Slack/Feishu protocol, dedup, chunking, escaping, secret scrubbing) & CLI/Updater Hygiene (`DESKTOP_API`, migrations), (5) DST Coverage, Wiring Fidelity & Falsifiability (`corpus` + `run --assert-coverage` + Fixed & Fresh Holdout `chaos --assert-coverage`, Zero Network-Bypass, `WireDedupAudit::assert_all_clean()`, `<= 512 KiB` `Snapshot` cap, Reverse-Revert Sabotage verified).

### Hard Objective Caps (All Tracks)

| Objective Condition | Mandatory Cap / Outcome |
|---|---|
| Any crash, panic, console/page error, `mise run check`/`lint` failure (subject to Host-OS Lint Triage in [§2](references/gates-and-budgets.md#2-fast-compile-platform-wasm--lint-gates)), retained `canban-ui` test regression, or `canban-sim` Fixed/Holdout failure (excluding Step 4.4 Watchlist-logged pre-existing Holdout `PROD_BUG`s proven on `<base_rev>` under `allow_prod_fixes: false`; unavailable live harnesses recorded as `N/A` per [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--host-capability-preflight)) | **AUTOMATIC FAIL (NO-GO)** |
| Any new `#[test]` or `#[tokio::test]` unit test added without explicit user request | **AUTOMATIC FAIL (NO-GO)** |
| WASM Brotli wire size `> 3.5 MB`, `ETag`/`304` broken, or `canban-bot-connector` linked into `canban-web-app` | **AUTOMATIC FAIL (NO-GO)** |
| Any new or touched user-facing RPC, HTTP/WS request, or peer-forward call in `crates/sim` violating Zero Network-Bypass or software-faking WAN latency/offline instead of real Turmoil topology ([§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)) | **AUTOMATIC FAIL (NO-GO)** |
| Any `WireDedupAudit::assert_all_clean()` violation, ACP payload dedup regression, server `Snapshot` serialized JSON `> 512 KiB`, or unbounded Desktop chat LRU cache | **AUTOMATIC FAIL (NO-GO)** |
| Any transient UI indicator (`"Writing…"`, spinner, pending badge, `InFlightMutations`/`CommittedWrites`) stuck active after server turn settlement + quiescent resync | **AUTOMATIC FAIL (NO-GO)** |
| Any multi-host fast-path RPC blocking `>= 2 RTT` at 3s–30s virtual RTT, misrouting across hosts, or leaking `CommittedWrites` at quiescence | **AUTOMATIC FAIL (NO-GO)** |
| Any fixed product defect or channel protocol/dedup rule NOT locked in `crates/sim` with `--assert-coverage` & `@red-team-dst PASS` | **AUTOMATIC FAIL (NO-GO)** |
| Any UI change merged without `mise run ui-snap` PNG inspection (`read_file`) when host rendering (`gtk4-broadwayd` / macOS) is available | **AUTOMATIC FAIL (NO-GO)** |
| Any visible Mobile interactive target `< 44×44px` (`< 43.5px` W or H) or 390px horizontal overflow (`scrollWidth > clientWidth`) | Cap **Touch & Mobile Ergonomics `<= 8.0`** |
| Any Mobile interaction Long Task `> 100ms` (`interactionCountOver100ms > 0`) | Cap **Responsiveness & Fluidity `<= 7.5`** |
| Any interactive write lacking `t = 0ms` optimistic feedback OR lacking rollback + visible failure notice | Cap **Async Optimism & Failure Clarity `<= 7.5`** |
| Any Desktop hover layout jitter (`ui_hover_stability`), broken core shortcut (`Cmd+K`/`I`/`J`/`\`, `Escape`), or wide-screen workbench collapsing sidebar | Cap **Desktop Navigation / Hover Stability `<= 7.5`** |
| Any nested border, duplicate header below 42pt chrome, explanatory UI copy, or non-English product copy | Cap **Visual Craft & Flat Hierarchy `<= 8.0`** |

---

## Hard Guardrails

- **Zero new unit tests**: Never add `#[test]` or `#[tokio::test]` anywhere unless explicitly asked; lock every contract and regression in `crates/sim`.
- **Strict English-only**: All product UI copy, docs, prompts, and skill files must be strictly English-only.
- **Strict isolation**: Never touch `~/.canban` or live Herdr core (`hc server stop`/`restart`). Strip `HC_*`/`CANBAN_*`, use isolated `--home` / `XDG_*`, and always run `mise run dev-stop`.
- **Zero repo pollution**: Keep all logs, reports, screenshots, and `CARGO_TARGET_DIR` outside the repo under `$RUN_ROOT` / `$BASE_TMP`.
- **No autonomous install or push**: Never run `mise run install-app` or `git push` unless explicitly requested (`auto_push: true`).
- **Clean shutdown**: Merge verified `share` branches before killing workers; clean up discovery/round workers and worktrees cleanly (keep any swarm `monitor` alive).

---

## Ready-to-Paste Invocation Templates

### Full-Stack Loop (`tracks: all`)
```text
/goal Run `canban-dst-loop` (`.agents/skills/canban-dst-loop/SKILL.md`) with `tracks: all`, `max_rounds: 5`, `allow_prod_fixes: false`, `optimize_dst_perf: true`, `auto_push: false`.
Follow Step 0 -> Step 5 strictly: run-namespaced SHA-cached Fixed Baseline, adaptive read-only discovery, disjoint worktrees with Sabotage RED->GREEN proofs, incremental two-phase Red-Team review (`@red-team-impl` + `@red-team-dst`), sequential static gates + single combined heavy verification (Fixed + Fresh Holdout `canban-sim`, `mise run ui-snap` on UI changes, Mobile/Desktop eval harnesses), and persistent `@evaluator` (`>= 9.0/10` + 0 Hard Caps). Respect all Hard Guardrails.
```

### DST-Only Hardening & Perf Loop (`tracks: dst`)
```text
/goal Run `canban-dst-loop` (`.agents/skills/canban-dst-loop/SKILL.md`) with `tracks: dst`, `max_rounds: 3`, `allow_prod_fixes: false`, `optimize_dst_perf: true`, `auto_push: false`.
Focus Step 1–Step 5 on `crates/sim` coverage (`cold_top_10`, `vacuous_faults`), real production wiring fidelity (Zero Network-Bypass, ACP payload dedup, 512 KiB `Snapshot` ceiling, `CommittedWrites` quiescence, 3s–30s WAN RTT, Multi-Platform Channels TG/Discord/Slack/Feishu), Sabotage proofs, and Fresh Holdout Random Sweeps.
```

### UI Polish Loop (`tracks: desktop` or `tracks: mobile`)
```text
/goal Run `canban-dst-loop` (`.agents/skills/canban-dst-loop/SKILL.md`) with `tracks: desktop` (or `mobile`), `max_rounds: 3`, `allow_prod_fixes: false`, `auto_push: false`.
Use `mise run ui-snap` (Light/Dark PNG inspection via `read_file`), `mise run test-webui-chat`, and the bundled eval harnesses (`.agents/skills/canban-dst-loop/scripts/eval_desktop_ui.py` or `.agents/skills/canban-dst-loop/scripts/eval_mobile_webui.mjs`), enforce Phase 1 Red-Team `PASS` before slow builds, lock every UI/async regression into `crates/sim`, and iterate with a single persistent `@evaluator` until `>= 9.0/10` with 0 Hard Cap violations.
```
