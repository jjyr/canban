---
name: canban-dst-loop
description: >-
  Unified multi-round Run-Observe-Harden loop for Canban covering Deterministic
  Simulation Testing (DST), Desktop Native UI, Mobile WebUI, Async Optimism &
  3s-30s WAN Resilience, Multi-Platform Channels (Telegram/Discord/Slack/Feishu),
  and End-to-End Product Flows. Combines SHA-cached baselines, adaptive read-only
  discovery, disjoint share worktrees with Sabotage proofs, incremental two-phase
  independent Red-Team review (@red-team-impl + @red-team-dst), persistent
  >= 9.0/10 evaluation with hard caps, and zero-polling process observation.
---

# Canban DST & Full-Stack Polish Loop (`canban-dst-loop`)

Repo-concrete, multi-round improvement loop for Canban built on `dst-improve`, `dst-triage`, `dst-fix`, `dst-verify`, `dst-feedback`, and `cua-driver`. Every round anchors changes in real runtime evidence across `crates/sim`, Desktop Native UI (`crates/ui`, `crates/ui-kit`), Mobile WebUI (`crates/web`, `crates/web-app`), Async/Multi-Host Client (`crates/client`, `crates/types`), and Product Flows / External Channels / CLI (`crates/app-server`, `crates/bots`, `crates/bot-connector`, `crates/cli`, `crates/updater`).

Read [references/gates-and-budgets.md](references/gates-and-budgets.md) for exact verified commands, telemetry redlines, hotspot ownership rules, and hardened pitfalls.

---

## Objectives & Priority Ladder

Rank every finding, workstream, and trade-off strictly in this order:

1. **Safety & Correctness**: Zero crashes/panics, SQLite/durability/RYW/at-most-once integrity, secret redaction, WASM isolation, and zero regressions on retained tests or `canban-sim` corpus.
2. **Production Wiring Fidelity & Anti-Theater**: Drive real `AppServer`, `client`, `presenter::CommittedWrites`, `SnapshotIndex`, ACP, and channel code paths in `crates/sim`; eliminate dead/vacuous faults (`armed > 0 && fired == 0`) and fake shortcuts.
3. **Adversarial & WAN Realism**: Enforce 1-RTT non-blocking fast-path under 3,000ms–30,000ms virtual `SimNet` RTT, multi-host routing parity, flaky reconnects, partitions, and multi-platform channel security/dedup (Telegram, Discord, Slack, Feishu).
4. **UI Craft, Ergonomics & Memory/Render Hygiene**: Desktop LRU bounds, `<= 512 KiB` `Snapshot` ceiling, zero hover layout jitter, flat hierarchy (1px hairlines, no nested borders, no explanatory copy), Mobile `>= 44×44px` touch targets, `0` 390px overflow, `<= 3.5 MB` Brotli WASM, and `0` interaction Long Tasks `> 100ms`.
5. **Coverage Breadth & DST Performance**: Close `cold_top_10` / zero-hit probes and reduce wall-clock simulation time without ever weakening invariants or shrinking random search spaces.

---

## Configurable Parameters (Confirm or Default)

- `max_rounds`: default **`5`** (auto-converges early after **2 consecutive clean rounds** with `>= 9.0 / 10` across all active tracks and `0` Hard Cap violations, `0` P0 gaps, `0` Holdout failures, and `0` vacuous faults / `never!` violations).
- `tracks`: **`all | dst | desktop | mobile | product`** (default **`all`**).
- `allow_prod_fixes`: default **`false`** (harness/gate/oracle/UI-polish work proceeds directly; any confirmed `PROD_BUG` from DST stops for explicit user approval of its `dst-fix` Patch Contract before patching production backend/sync logic). Set **`true`** only when explicitly authorized upfront (still strictly gated by read-only `dst-triage` -> `dst-fix` Patch Contract -> Sabotage RED->GREEN -> `crates/sim/corpus/regressions.txt` lock-in).
- `optimize_dst_perf`: default **`true`**.
- `enable_process_observer`: default **`true`**.
- `auto_push`: default **`false`** (commit verified rounds locally on the target branch; push only when explicitly requested).
- `tmp_root` & `CARGO_TARGET_DIR`: external paths outside the repository, e.g. `TMP_ROOT="${TMPDIR:-/tmp}/canban-dst-loop"` and `CARGO_TARGET_DIR="${TMPDIR:-/tmp}/canban-dst-target"` (scoped to Cargo/DST commands; unset via `env -u CARGO_TARGET_DIR` for `mise run build-web-wasm`, `mise run dev`, and `eval_desktop_ui.py --launch-dev` — see [references/gates-and-budgets.md](references/gates-and-budgets.md)). Never store run logs, screenshots, or build caches inside the repo.

---

## Quota-Aware Model Tiering & Zero-Polling Process Observer

- **`r<N>-process-observer` (`enable_process_observer: true`)**: At round start in `/swarm`, spawn one strictly read-only `r<N>-process-observer` that immediately parks via `swarm_wait(since=<head>, mentions_only=True)` (zero polling cost). Once Step 4 verification approves, wake `@r<N>-process-observer` to audit board history and `swarm(action="status")` for critical-path latency, idle handoffs, stalled workers, and redundant slow rebuilds (`build-web-wasm` / `build-binaries`), write `$TMP_ROOT/round-<N>/process_observer_report.md`, and post a concise **Process Optimization** summary.
- **Quota-Aware Model Tiering**: When primary model quota is constrained (`< 25%`), pin read-only observer or log/screenshot collection workers to a lighter/alternate model and reserve primary quota for implementation, `@red-team-impl`, `@red-team-dst`, and `@evaluator`.

---

## Core Loop: Step 0 -> Step 5 (Per Round `r<N>`)

### Step 0: External State, SHA-Cached Baseline & Conditional Random Probe

1. **Initialize external state**: Create `$TMP_ROOT/round-<N>/` and export shared `CARGO_TARGET_DIR` for Cargo/DST commands (unset via `env -u CARGO_TARGET_DIR` for `build-web-wasm`, `mise run dev`, and `eval_desktop_ui.py --launch-dev`). Strip inherited `HC_*` and `CANBAN_*` env vars before any isolated dev/eval/sim launch (never touch `~/.canban` or live Herdr core).
2. **SHA-cached Fixed Baseline**: Record `<base_rev>` and its code-tree SHA (ignoring docs/skill-only edits). If round `r<N-1>` Step 5 already captured the exact Fixed Baseline (`canban-sim` corpus/run/chaos + active UI harness reports) on the identical code-tree SHA, reuse those artifacts instead of paying for a duplicate baseline run.
3. **Run missing baselines** (for active `tracks` using commands in [references/gates-and-budgets.md](references/gates-and-budgets.md)):
   - **DST**: `canban-sim` Fixed Baseline (`corpus`, `run --seeds 1 --assert-coverage`, `random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --assert-coverage`) with `--report-json` under `$TMP_ROOT/round-<N>/`.
   - **Mobile**: `node .agents/skills/canban-dst-loop/scripts/eval_mobile_webui.mjs --out-dir "$TMP_ROOT/round-<N>/mobile-baseline"` (pass `--canban-bin` / `--wasm-path` if using an externally built `canban` binary).
   - **Desktop**: `env -u CARGO_TARGET_DIR python3 .agents/skills/canban-dst-loop/scripts/eval_desktop_ui.py --out-dir "$TMP_ROOT/round-<N>/desktop-baseline" --launch-dev` (plus `cua-driver` Accessibility Tree/interactive audit when `desktop` is active).
4. **Conditional Step 0 random probe**: Run an extra bounded random chaos probe in Step 0 **only** on Round 1 or after a failure/regression when a Dynamic Discovery worker will mine fresh signals. Skip on clean follow-up rounds and rely on Step 4's Fresh Holdout Random Sweep.
5. **Mandatory triage on any failure**: Route any failing DST seed immediately through strictly read-only `dst-triage` to classify `NON_DETERMINISTIC_LEAK`, `HARNESS_FAKE_BUG`, `OVERSTRICT_ORACLE`, or `PROD_BUG`, honoring the `allow_prod_fixes` approval gate.

### Step 1: Adaptive Read-Only Multi-Source Discovery

Size discovery to the round (all workers read-only, `workspace: "inherit"`, reports written under `$TMP_ROOT/round-<N>/`):

- **Full Mode** (Round 1, or after any Step 0 failure/regression): fan out parallel read-only auditors across active tracks:
  - **DST Coverage, Fidelity, Adversarial & Perf**: Parse `canban-sim` JSON reports (`vacuous_faults`, `never_violations`, `cold_top_10`, `highlights`, slow seeds) and audit `crates/sim` against production state machines, 3s–30s WAN RTT, ACP payload dedup, 512 KiB `Snapshot` bounds, and recent git history (`dst-feedback`).
  - **Desktop & Mobile UI**: Inspect baseline screenshots, `report.json`, and `cua-driver` traces for flat hierarchy, zero hover layout jitter, Desktop LRU bounds (`crates/ui/src/chats/state.rs`), keyboard/focus ergonomics, Mobile `44×44px` targets, 390px overflow, WASM size/ETag, and Long Tasks.
  - **End-to-End Product Flows & External Channels**: Walk real user journeys across Desktop, Mobile, CLI, Updater (`DESKTOP_API` / workflow migrations), and Multi-Platform Channels (`Telegram`, `Discord`, `Slack`, `Feishu` — pairing, mention triggers, chunking/escaping, dedup, token scrubbing).
  - **Mutation & Optimism Audit**: Audit interactive writes in `crates/ui/src/` and `crates/client/src/` for `t = 0ms` `InFlightMutations`, `CommittedWrites` handoff/reconcile, rollback + visible failure notification, and 1-RTT multi-host routing.
- **Focused Mode** (clean follow-up rounds): omit redundant auditors; target only open `Pre-Existing Watchlist` items, evaluator feedback from `r<N-1>`, and newly landed commits.

Synthesize a deduplicated **P0 / P1 / P2** roadmap and kill all read-only discovery workers once their reports are posted.

### Step 2: ROI Ranking, Orthogonal Partitioning & Contract Freeze

1. Select the top **`1..3` orthogonal P0/P1 tracks** using the Priority Ladder above.
2. **Enforce disjoint file ownership**: Give every track an explicit file allowlist. Consult the **High-Contention Hotspot File List** in [references/gates-and-budgets.md](references/gates-and-budgets.md) so no two parallel tracks touch the same hotspot; serialize shared append-only files (`crates/sim/corpus/regressions.txt`, central scenario/coverage registries) to one designated track or post-merge integration.
3. **Freeze cross-stream contracts upfront**: State exact coverage property names, RPC/event shapes, `DESKTOP_API` or migration requirements, and scoped test filters in every brief.

### Step 3: Isolated Execution & Production Sabotage Proof

- **Multi-track**: Spawn each editing worker with `workspace: "share"` sharing `CARGO_TARGET_DIR`. **Never kill a `share` worker before its branch is merged.**
- **Single-track fast-path**: When only 1 coherent track (or a Red-Team remediation fix) is needed, execute on an isolated integration branch `integration-r<N>` (never directly on the target branch).

Before posting `[done]`, every implementation worker MUST:
1. Obey its file allowlist, `AGENTS.md` (zero new `#[test]` / `#[tokio::test]` unit tests, strictly English-only copy/docs, flat UI hierarchy, zero wall-clock sleeps), and the `allow_prod_fixes` boundary.
2. Run **scoped fast local checks** (targeted `canban-sim run --scenario <name> --assert-coverage`, same-seed double-run determinism check, `mise run check`, `wasm32` check if web touched) and include the exact scoped commands in `[done]`.
3. Provide **Before-fix RED -> After-fix GREEN** (for triaged bugs) AND a **1–2 line Production Sabotage RED -> GREEN proof** (reverted cleanly before commit) proving every new/hardened DST gate or oracle actually catches the target defect.

### Step 4: Incremental Two-Phase Red-Team Verification & Persistent Evaluation

**Never allow an author to self-certify, and never run slow WASM/Holdout builds before Phase 1 passes.**

1. **Phase 1 — Incremental Fast Static Diff Audit (`< 60s` per track)**:
   - Immediately as EACH track posts `[done]` (do not wait for slower sibling tracks), run strictly read-only **`@red-team-impl`** (races, leaked `InFlightMutations`/timers/signals, multi-host owner leaks, secret scrubbing, WASM isolation, flat-UI compliance, allowlist, zero new unit tests) and **`@red-team-dst`** (falsifiability of Sabotage proof, zero wall-clock leaks, host-scoped parity oracles, `vacuous_faults == 0`, `--assert-coverage` honesty).
   - If any blocking finding exists, return **only** the deduplicated blockers to that track immediately.
2. **Phase 2 — Single Combined Heavy Verification on `integration-r<N>`**:
   - Merge all Phase-1-passing tracks onto isolated candidate `integration-r<N>` (keeping worker branches intact until Phase 2 passes).
   - Run **one upfront build** of `canban-sim` (and `mise run build-web-wasm` only if Mobile/Web files changed), then execute **in parallel** with distinct output paths under `$TMP_ROOT/round-<N>/verify/`:
     - Fast/Platform gates (`mise run check`, `mise run lint`, `wasm32` check, `canban-bot-connector` isolation check, `mise run test -- -E 'package(canban-ui)'`),
     - `canban-sim` **Fixed Baseline** (`corpus`, `run --assert-coverage`, `chaos --master-seed 2026 --assert-coverage`),
     - `canban-sim` **Fresh Holdout Random Sweep** (fresh `--master-seed` never used in prior rounds),
     - Active UI evaluation harnesses (`eval_mobile_webui.mjs`, `eval_desktop_ui.py --launch-dev`, `cua-driver`, always tearing down via `mise run dev-stop`).
   - Hand baseline vs candidate artifacts (screenshots, JSON metrics, `canban-sim` reports, Red-Team verdicts) to **one persistent read-only `@evaluator`** reused across rounds (`Baseline -> r1 -> r2 -> Final`) to score active rubrics (`>= 9.0 / 10`) and enforce every **Hard Objective Cap**.
3. **Bounded Repair & Watchlist**:
   - Cap repair-and-reverify at **2 rounds** (at most 1 Holdout re-run per round). Route only deduplicated blockers back to the responsible track; stop and report `BLOCKED` if blockers remain after repair round 2.
   - Triage and lock unrelated pre-existing cross-subsystem failures into `crates/sim/corpus/regressions.txt` and carry remaining non-blocking items to the next round's `Pre-Existing Watchlist`.

### Step 5: Comparison, Clean Promotion, Observer Wake & Convergence

1. **Before/After Comparison**: Confirm `0` Fixed Baseline & Fresh Holdout failures, `0` vacuous faults / `never!` violations, `0` Hard Cap violations, improved or non-regressed metrics/wall time, and every confirmed bug seed locked in `crates/sim/corpus/regressions.txt`.
2. **Promote ONLY the exact verified tree**: Fast-forward/promote the verified `integration-r<N>` tree to the target branch (rebase & re-verify if the target moved), commit locally (push only if `auto_push: true`), and only then clean up finished round workers/worktrees (keeping any swarm `monitor` alive).
3. **Wake `@r<N>-process-observer`** (if enabled) to audit the round and record process/skill refinements.
4. **Converge or Loop**: Stop when **2 consecutive rounds** meet convergence (`>= 9.0 / 10` on active tracks, `0` Hard Caps, `0` P0 gaps, `0` Holdout/vacuous failures) or `max_rounds` is reached. Deliver a **5-section Final Report**:
   1. Added/Hardened Coverage, Fidelity & Adversarial Scenarios
   2. Fixed Bugs, UI/Product Polish & Perf Optimizations (with Sabotage proofs & locked corpus seeds)
   3. Before vs After Metrics & Evaluator Score Table
   4. Process Observer Findings
   5. Remaining `Pre-Existing Watchlist`

---

## 10-Point Scoring Rubrics & Hard Objective Caps

Score each active dimension `0.0–10.0` (equal weight; arithmetic mean). Apply all triggered Hard Caps before computing the final score. Anchors: `5–6` Functional Baseline, `7–8` Solid Production, `9` Crafted / Ship-Ready, `10` Reference Standard.

- **Mobile WebUI (5 × 20%)**: (1) Bundle/Wire/Boot (`<= 3.5 MB` br, Brotli/Gzip, `ETag`/`304`), (2) Responsiveness & Fluidity (INP, `0` Long Tasks `> 100ms`, scroll FPS/retention), (3) Touch & Mobile Ergonomics (`>= 44×44px`, `0` 390px overflow, safe-area/sheet dismiss), (4) Visual Craft & Flat Hierarchy (1px hairlines, zero nested borders/explanatory copy), (5) Stability & Resource Hygiene (`0` errors/panics, bounded DOM/WASM memory under 10× nav stress).
- **Desktop Native UI (5 × 20%)**: (1) Visual Craft & Flat Hierarchy (42pt chrome, 240px sidebar, fixed-dark controls + 17 named Terminal palettes, zero nested borders/explanatory copy), (2) Navigation & Keyboard Ergonomics (`Cmd+K`/`I`/`J`/`\`, `Escape`, wide-screen sidebar stability), (3) Responsiveness, Hover Stability & Memory Hygiene (cache-first thread switch, zero hover layout jitter, bounded LRU caches), (4) Accessibility & Component Consistency (`cua-driver` tree labels/roles, truncation/empty/error states), (5) Runtime Integrity & Build Hygiene (`mise run check`/`lint`, `canban-ui` retained tests).
- **Product Flows, Async/WAN Resilience, Channels & DST (5 × 20%)**: (1) Async Optimism & Failure Clarity (`t = 0ms` `InFlightMutations`, `CommittedWrites` quiescence drain, rollback + visible failure notice), (2) Multi-Host & 3s–30s WAN Resilience (1-RTT fast-path, strict host routing, live offline countdown + `Retry now`, halted auth remediation), (3) End-to-End Flows & Desktop/Mobile Parity (zero dead ends, unified Bot/Channel/Card/Workbench flows), (4) Multi-Platform Channels (Telegram/Discord/Slack/Feishu protocol, dedup, chunking, escaping, secret scrubbing) & CLI/Updater Hygiene (`DESKTOP_API`, migrations), (5) DST Coverage & Falsifiability (`corpus` + `run --assert-coverage` + Fixed & Fresh Holdout `chaos --assert-coverage`, ACP payload dedup, `<= 512 KiB` `Snapshot` cap, Sabotage-verified).

### Hard Objective Caps (All Tracks)

| Objective Condition | Mandatory Cap / Outcome |
|---|---|
| Any crash, panic, console/page error, `mise run check`/`lint` failure, retained `canban-ui` test regression, or `canban-sim` Fixed/Holdout failure | **AUTOMATIC FAIL (NO-GO)** |
| Any new `#[test]` or `#[tokio::test]` unit test added without explicit user request | **AUTOMATIC FAIL (NO-GO)** |
| WASM Brotli wire size `> 3.5 MB`, `ETag`/`304` broken, or `canban-bot-connector` linked into `canban-web-app` | **AUTOMATIC FAIL (NO-GO)** |
| Server `Snapshot` serialized JSON `> 512 KiB`, ACP payload dedup broken, or Desktop chat LRU cache unbounded | **AUTOMATIC FAIL (NO-GO)** |
| Any multi-host fast-path RPC blocking `>= 2 RTT` at 3s–30s virtual RTT, misrouting across hosts, or leaking `CommittedWrites` at quiescence | **AUTOMATIC FAIL (NO-GO)** |
| Any fixed product defect or channel protocol/dedup rule NOT locked in `crates/sim` with `--assert-coverage` & `@red-team-dst PASS` | **AUTOMATIC FAIL (NO-GO)** |
| Any visible Mobile interactive target `< 44×44px` (`< 43.5px` W or H) or 390px horizontal overflow (`scrollWidth > clientWidth`) | Cap **Touch & Mobile Ergonomics `<= 8.0`** |
| Any Mobile interaction Long Task `> 100ms` (`interactionCountOver100ms > 0`) | Cap **Responsiveness & Fluidity `<= 7.5`** |
| Any interactive write lacking `t = 0ms` optimistic feedback OR lacking rollback + visible failure notice | Cap **Async Optimism & Failure Clarity `<= 7.5`** |
| Any Desktop hover layout jitter (`ui_hover_stability`), broken core shortcut (`Cmd+K`/`I`/`J`/`\`, `Escape`), or wide-screen workbench collapsing sidebar | Cap **Desktop Navigation / Hover Stability `<= 7.5`** |
| Any nested border, duplicate header below 42pt chrome, explanatory UI copy, or non-English product copy | Cap **Visual Craft & Flat Hierarchy `<= 8.0`** |

---

## Hard Guardrails

- **Zero new unit tests**: Never add `#[test]` or `#[tokio::test]` anywhere unless explicitly asked by the user; lock every contract and regression in `crates/sim`.
- **Strict English-only**: All product UI copy, docs, prompts, and skill files must be strictly English-only.
- **Strict isolation**: Never touch `~/.canban` or live Herdr core (`hc server stop`/`restart`). Strip `HC_*`/`CANBAN_*`, use isolated `--home` / `XDG_*`, and always run `mise run dev-stop`.
- **Zero repo pollution**: Keep all logs, reports, screenshots, and `CARGO_TARGET_DIR` outside the repo under `$TMP_ROOT`.
- **No autonomous install or push**: Never run `mise run install-app` or `git push` unless explicitly requested (`auto_push: true`).
- **Clean swarm shutdown**: Merge verified `share` branches before killing workers; kill discovery and finished round workers cleanly (keep any swarm `monitor` alive).

---

## Ready-to-Paste Invocation Templates

### Full-Stack Loop (`tracks: all`)
```text
/goal Run `canban-dst-loop` (`.agents/skills/canban-dst-loop/SKILL.md`) with `tracks: all`, `max_rounds: 5`, `allow_prod_fixes: false`, `optimize_dst_perf: true`, `enable_process_observer: true`, `auto_push: false`.
Follow Step 0 -> Step 5 strictly: SHA-cached Fixed Baseline, adaptive read-only discovery, disjoint `share` worktrees with Sabotage RED->GREEN proofs, incremental two-phase Red-Team review (`@red-team-impl` + `@red-team-dst`), single combined parallel heavy verification (Fixed + Fresh Holdout `canban-sim`, WASM/Mobile/Desktop eval harnesses), persistent `@evaluator` (`>= 9.0/10` + 0 Hard Caps), and `@r<N>-process-observer` audit. Respect all Hard Guardrails.
```

### DST-Only Hardening & Perf Loop (`tracks: dst`)
```text
/goal Run `canban-dst-loop` (`.agents/skills/canban-dst-loop/SKILL.md`) with `tracks: dst`, `max_rounds: 3`, `allow_prod_fixes: false`, `optimize_dst_perf: true`, `enable_process_observer: true`, `auto_push: false`.
Focus Step 1–Step 5 on `crates/sim` coverage (`cold_top_10`, `vacuous_faults`), real production wiring fidelity (ACP payload dedup, 512 KiB `Snapshot` ceiling, `CommittedWrites` quiescence, 3s–30s WAN RTT, Multi-Platform Channels TG/Discord/Slack/Feishu), Sabotage proofs, and Fresh Holdout Random Sweeps.
```

### UI Polish Loop (`tracks: desktop` or `tracks: mobile`)
```text
/goal Run `canban-dst-loop` (`.agents/skills/canban-dst-loop/SKILL.md`) with `tracks: desktop` (or `mobile`), `max_rounds: 3`, `allow_prod_fixes: false`, `enable_process_observer: true`, `auto_push: false`.
Use the bundled eval harness (`scripts/eval_desktop_ui.py` or `scripts/eval_mobile_webui.mjs`), enforce Phase 1 Red-Team `PASS` before slow builds, lock every UI/async regression into `crates/sim`, and iterate with a single persistent `@evaluator` until `>= 9.0/10` with 0 Hard Cap violations.
```
