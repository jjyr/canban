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

Repo-concrete, multi-round improvement loop for Canban built on `dst-improve`, `dst-triage`, `dst-fix`, `dst-verify`, `dst-feedback`, and `cua-driver`. Every round anchors changes in real runtime evidence across `crates/sim`, Desktop Native UI (`crates/ui`, `crates/ui-kit`), Mobile WebUI (`crates/web`, `crates/web-app`, `crates/ui/src/web_sync.rs`, `crates/ui/src/web_engine.rs`, `crates/ui/src/backend_web.rs`), Sync & Transport (`crates/sync` `Outbox`/`ReadCache`, `crates/transport` `mux`/`noise`/framed local & remote streams), Async/Multi-Host Client (`crates/client`, `crates/types`), and Product Flows / External Channels / CLI (`crates/app-server`, `crates/bots`, `crates/bot-connector`, `crates/cli`, `crates/updater`).

Read [references/gates-and-budgets.md](references/gates-and-budgets.md) for exact verified commands, telemetry redlines, hotspot ownership rules, and hardened pitfalls.

---

## Objectives & Priority Ladder

Rank every finding, workstream, and trade-off strictly in this order:

1. **Safety & Correctness**: Zero crashes/panics, SQLite/durability/RYW/at-most-once integrity, secret redaction, WASM isolation, and zero regressions on retained tests or `canban-sim` corpus.
2. **Production Wiring Fidelity & Anti-Theater**: Drive real `AppServer`, `client`, `crates/sync`, `WebSyncEngine`, `crates/transport` (framed Turmoil TCP), `CommittedWrites`, `SnapshotIndex`, ACP, and channel paths in `crates/sim`; enforce Zero Network-Bypass, real Turmoil WAN topology, positive wire-telemetry counts, and zero vacuous faults ([§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)).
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
- `tmp_root` & `CARGO_TARGET_DIR`: pick the non-tmpfs candidate among `/var/tmp` and `"$HOME/.cache"` with **maximum `avail_gb`** (`>= 20 GiB`, fallback `${TMPDIR:-/tmp}`); assign reusable persistent worker slots `canban-dst-target-slot-{1,2}` across rounds when `avail_gb >= 80` (cleaned at final loop exit; enable `RUSTC_WRAPPER=sccache` if installed) and unset via `env -u CARGO_TARGET_DIR` for repo-local `target/` commands ([§1](references/gates-and-budgets.md#1-external-state-max-free-space-tmpdir-build-caches--checkpoint-continuity)). Never store artifacts or build caches inside the repo.

---

## Quota-Aware Model Tiering & Zero-Polling Process Observer

- **`r<N>-process-observer` (`enable_process_observer: true`)**: At round start in `/swarm`, spawn one strictly read-only `r<N>-process-observer` that immediately parks via `swarm_wait(since=<head>, mentions_only=True)` (zero polling cost). Once Step 4 verification approves, wake `@r<N>-process-observer` to audit board history and `swarm(action="status")` for critical-path latency, idle handoffs, stalled workers, and redundant slow rebuilds (`build-web-wasm` / `build-binaries`), write `$TMP_ROOT/round-<N>/process_observer_report.md`, and post a concise **Process Optimization** summary.
- **Quota-Aware Model Tiering**: When primary model quota is constrained (`< 25%`), pin read-only observer or log/screenshot collection workers to a lighter/alternate model and reserve primary quota for implementation, `@red-team-impl`, `@red-team-dst`, and `@evaluator`.

---

## Core Loop: Step 0 -> Step 5 (Per Round `r<N>`)

### Step 0: External State, Host Preflight, SHA-Cached Baseline & Conditional Random Probe

1. **Initialize external state, host preflight & checkpoint**: Run [§1](references/gates-and-budgets.md#1-external-state-max-free-space-tmpdir-build-caches--checkpoint-continuity) (`BASE_TMP` max-free-space selector, `$TMP_ROOT/round-<N>/`, coordinator `CARGO_TARGET_DIR`, `checkpoint.md`, strip `HC_*`/`CANBAN_*`) and the **Host Capability Preflight** (`uname -s`, `cua-driver`, `playwright` in [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--linuxheadless-preflight)). When live-UI tooling is absent on headless Linux, record unavailable harnesses as `N/A (headless Linux)` in `checkpoint.md` (not a Hard Cap failure) and enforce UI parity via mounted-UI DST + Dual-Target WASM Clippy `-D warnings` + `canban-ui` retained tests. Update `checkpoint.md` after every Step/Phase for seamless resume.
2. **SHA-cached Fixed Baseline**: Record `<base_rev>` and its code-tree SHA (ignoring docs/skill-only edits). Reuse `r<N-1>` Step 5 Fixed Baseline artifacts when the code-tree SHA is identical.
3. **Run missing baselines** (for active `tracks`, commands in [§3](references/gates-and-budgets.md#3-dst-gates--holdout-budgets-canban-sim) & [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--linuxheadless-preflight)):
   - **DST**: Compute `SIM_JOBS=$(( ($(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8) / 2) ))` clamped to `4..=8` (e.g., `8` on 16-core hosts, `4` on 8-core hosts) and run `corpus --jobs "$SIM_JOBS"`, `run --seeds 1 --jobs "$SIM_JOBS" --assert-coverage`, and `random --scenario chaos --seeds 12 --jobs "$SIM_JOBS" --master-seed 2026 --assert-coverage` with `--report-json` under `$TMP_ROOT/round-<N>/`.
   - **Mobile / Desktop**: run `eval_mobile_webui.mjs` / `eval_desktop_ui.py --launch-dev` + `cua-driver` when host tooling is present; otherwise record `N/A (headless Linux)` per Step 0.1.
4. **Conditional Step 0 random probe**: Run an extra bounded random chaos probe **only** on Round 1 or after a failure/regression when Discovery mines fresh signals; skip on clean follow-up rounds and rely on Step 4 Fresh Holdout.
5. **Mandatory triage on any failure**: Route any failing DST seed immediately through read-only `dst-triage` (`NON_DETERMINISTIC_LEAK`, `HARNESS_FAKE_BUG`, `OVERSTRICT_ORACLE`, or `PROD_BUG`), honoring `allow_prod_fixes`.

### Step 1: Adaptive Read-Only Multi-Source Discovery

Size discovery to the round (all workers read-only, `workspace: "inherit"`, reports written under `$TMP_ROOT/round-<N>/`):

- **Full Mode** (Round 1, or after any Step 0 failure/regression): fan out parallel read-only auditors across active tracks:
  - **DST Coverage, Fidelity, Adversarial & Perf**: Parse `canban-sim` JSON reports (`vacuous_faults`, `never_violations`, `cold_top_10`, `highlights`, `successful_seeds[*].elapsed_secs`) and run the §5 mechanical scans in [references/gates-and-budgets.md](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines) for Zero Network-Bypass & real Turmoil WAN topology, third-party/runtime determinism leaks, and mandatory oracle/fault coverage (`WireDedupAudit`, Bidirectional Deep Quiescent Parity, `RemoteHostReboot`, warm-session continuity vs `evict_live_session`, 3s–30s WAN RTT, 512 KiB `Snapshot` bounds, and recent git history via `dst-feedback`).
  - **Desktop & Mobile UI**: Inspect baseline screenshots, `report.json`, and `cua-driver` traces (or mounted-UI DST reports on headless Linux) for flat hierarchy, zero hover layout jitter, Desktop LRU bounds (`crates/ui/src/chats/state.rs`), keyboard/focus ergonomics, Mobile `44×44px` targets, 390px overflow, WASM size/ETag, and Long Tasks.
  - **End-to-End Product Flows & External Channels**: Walk real user journeys across Desktop, Mobile, CLI, Updater (`DESKTOP_API` / workflow migrations), and Multi-Platform Channels (`Telegram`, `Discord`, `Slack`, `Feishu` — pairing, mention triggers, chunking/escaping, dedup, token scrubbing).
  - **Mutation, Optimism & Mounted-UI Stream Lifecycle Audit**: Audit interactive writes in `crates/ui/src/`, `crates/client/src/`, and `crates/sync/src/` for `t = 0ms` `InFlightMutations`, `CommittedWrites` handoff/reconcile, rollback + visible failure notice, 1-RTT multi-host routing, and mounted reactive UI stream-fault coverage (`multihost_ui_interaction` Phases 9–10 in [§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)).
- **Focused Mode** (clean follow-up rounds): omit redundant auditors; target only open `Pre-Existing Watchlist` items, evaluator feedback from `r<N-1>`, and newly landed commits.
- **Mandatory DST-Contract Pre-Check**: Before proposing any P0/P1 behavioral or UI change, every discovery auditor MUST grep `crates/sim/src/scenarios/` and `crates/sync/src/` to confirm the proposal does not contradict an intentional existing contract (e.g., offline `action.resolve` outbox queueing).

Synthesize a deduplicated **P0 / P1 / P2** roadmap and kill all read-only discovery workers once their reports are posted.

### Step 2: ROI Ranking, Orthogonal Partitioning & Contract Freeze

1. Select the top **`1..3` orthogonal P0/P1 tracks** using the Priority Ladder above.
2. **Enforce disjoint file ownership**: Give every track an explicit file allowlist. Consult the **High-Contention Hotspot File List** in [references/gates-and-budgets.md](references/gates-and-budgets.md) so no two parallel tracks touch the same hotspot; serialize shared append-only files (`crates/sim/corpus/regressions.txt`, central scenario/coverage registries) to one designated track or post-merge integration.
3. **Freeze cross-stream contracts upfront**: State exact coverage property names, RPC/event shapes, `DESKTOP_API` or migration requirements, and scoped test filters in every brief.

### Step 3: Isolated Execution & Production Sabotage Proof

- **Multi-track**: Spawn each editing worker with `workspace: "share"`. When `avail_gb >= 80`, assign each concurrent `share` worker a reusable persistent slot `CARGO_TARGET_DIR="${BASE_TMP}/canban-dst-target-slot-<K>"` (e.g., `slot-1`, `slot-2`, kept warm across rounds and cleaned only at final loop exit) to eliminate `.cargo-lock` contention and `debug/canban-sim` overwrite races, reserving shared `${BASE_TMP}/canban-dst-target` for coordinator Step 0 / Phase 2 builds (enable `RUSTC_WRAPPER=sccache` when available; see [§1](references/gates-and-budgets.md#1-external-state-max-free-space-tmpdir-build-caches--checkpoint-continuity)). **Never kill a `share` worker before its branch is merged.**
- **Single-track fast-path**: When only 1 coherent track (or a Red-Team remediation fix) is needed, execute on an isolated integration branch `integration-r<N>` (never directly on the target branch).

Before posting `[done]`, every implementation worker MUST:
1. Obey its file allowlist, `AGENTS.md` (zero new `#[test]` / `#[tokio::test]` unit tests, strictly English-only copy/docs, flat UI hierarchy, zero wall-clock sleeps), and the `allow_prod_fixes` boundary.
2. Run **scoped fast local checks** (targeted `canban-sim run --scenario <name> --assert-coverage`, same-seed double-run determinism check, `mise run check`, and `mise run lint-wasm` per [§2](references/gates-and-budgets.md#2-fast-compile-platform-wasm--lint-gates) whenever `crates/ui`, `crates/sync`, or `crates/web-app` change) and include the exact scoped commands in `[done]`.
3. Provide **Before-fix RED -> After-fix GREEN** (for triaged bugs) AND a **Sabotage RED -> GREEN proof** (reverted cleanly before commit):
   - For new/hardened DST gates or oracles: a 1–2 line Production Sabotage RED -> GREEN proof showing the gate catches the target defect.
   - **Reverse-Revert Sabotage Proof (Anti-Gaming Gate)** for every bug-fix DST regression (same-track or split DST track): temporarily revert the production fix, run the exact new DST scenario, and quote the exact target invariant failure output (never a compile error or unrelated timeout) before restoring cleanly.
   - **Paired Wave Pattern**: When a production fix and its DST regression are split across sequential waves, execute **Prod-Fix -> Phase 1 Red-Team -> DST-Regression (with Reverse-Revert Sabotage against the landed fix) -> Phase 1 Red-Team**.

### Step 4: Incremental Two-Phase Red-Team Verification & Persistent Evaluation

**Never allow an author to self-certify, and never run slow WASM/Holdout builds before Phase 1 passes.**

1. **Phase 1 — Incremental Fast Static Diff Audit (`< 60s` per track)**:
   - Immediately as EACH track posts `[done]` (do not wait for slower sibling tracks), run strictly read-only **`@red-team-impl`** (races, leaked `InFlightMutations`/timers/signals, `RefCell` borrows across reactive/WASM callbacks, multi-host owner leaks, `evict_live_session` on destructive teardowns, secret scrubbing, WASM isolation, flat-UI compliance, allowlist, zero new unit tests) and **`@red-team-dst`** (Zero Network-Bypass grep, real Turmoil WAN topology, positive `WireDedupAudit`/`WebWireLog` frame counts, falsifiability of Sabotage & Reverse-Revert Sabotage proofs — rejecting vacuous passes under prod-fix revert, chaos op weight duplication/starvation, static contract mismatches like hardcoded topics instead of `AppClient::map_push_event_topic`, zero wall-clock/`spawn_blocking` leaks, host-scoped & WebUI bidirectional parity oracles, `vacuous_faults == 0`, `--assert-coverage` honesty).
   - If any blocking finding exists, return **only** the deduplicated blockers to that track immediately.
2. **Phase 1.5 — Lightweight Integration Red-Team Audit (Multi-Track Merges)**:
   - Whenever `>= 2` parallel tracks merge onto `integration-r<N>`, run a fast read-only integration diff audit **before** launching slow Phase 2 WASM/Holdout sweeps to catch merge-resolution bugs, cross-track contract drift, or duplicate chaos op weights.
   - **Zero-Conflict Disjoint Waiver**: Skip Phase 1.5 and proceed directly to Phase 2 when every merged track already passed Phase 1 (`@red-team-impl` + `@red-team-dst`), all track allowlists are strictly file-disjoint with zero merge conflicts, and any integration glue commit is at most a `<= 5`-line append-only coverage-registry / `regressions.txt` update (no logic or chaos-weight edits).
3. **Phase 2 — Single Combined Heavy Verification on `integration-r<N>`**:
   - Merge all Phase-1-passing tracks onto isolated candidate `integration-r<N>` (keeping worker branches intact until Phase 2 passes).
   - **Run static gates sequentially before `canban-sim` suites** (never overlap CPU-heavy Cargo/Clippy builds with `canban-sim`): execute [§2](references/gates-and-budgets.md#2-fast-compile-platform-wasm--lint-gates) (`mise run check`, `mise run lint` under the Host-OS Lint Triage Rule, `mise run lint-wasm` for Dual-Target WASM Clippy `-D warnings` + `canban-bot-connector` isolation, and `canban-ui` retained tests), then run **one upfront build** of `canban-sim` (and `mise run build-web-wasm` only if Mobile/Web files changed).
   - Next, compute `SIM_JOBS=$(( ($(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8) / 2) ))` clamped to `4..=8` and run `canban-sim` suites with distinct output paths under `$TMP_ROOT/round-<N>/verify/`:
     - `canban-sim` **Fixed Baseline** (`corpus --jobs "$SIM_JOBS"`, `run --seeds 1 --jobs "$SIM_JOBS" --assert-coverage`, `chaos --master-seed 2026 --jobs "$SIM_JOBS" --assert-coverage`),
     - `canban-sim` **Fresh Holdout Random Sweep** (fresh `--master-seed`, `--jobs "$SIM_JOBS"`; Default Tier strictly `< 36` seeds `--seeds 24..32`, or Deep Tier `--seeds 48` on `$SIM_REL_BIN`), followed by the **Cross-Report JSON Gate** ([§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)) across ALL `verify/*.json` reports and the **Heavy-Seed (`> 10s`) Double-Run Determinism Gate** ([§3](references/gates-and-budgets.md#3-dst-gates--holdout-budgets-canban-sim)) for every seed with `successful_seeds[*].elapsed_secs > 10.0`,
     - Active UI evaluation harnesses (`eval_mobile_webui.mjs` standalone without CPU load, `eval_desktop_ui.py --launch-dev`, `cua-driver`, tearing down via `mise run dev-stop`; on headless Linux record `N/A (headless Linux)` per Step 0.1 & [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--linuxheadless-preflight)).
   - Hand baseline vs candidate artifacts to **one persistent read-only `@evaluator`** reused across rounds (`Baseline -> r1 -> r2 -> Final`) to score active rubrics (`>= 9.0 / 10`) and enforce every **Hard Objective Cap**.
4. **Bounded Repair, Pre-Existing Holdout `PROD_BUG` Rule & Watchlist**:
   - Cap repair-and-reverify at **2 rounds** (at most 1 Holdout re-run per round); route only deduplicated blockers to the responsible track and report `BLOCKED` if blockers remain after repair round 2.
   - **Pre-Existing Holdout `PROD_BUG` Rule**: Triage any failing Fresh Holdout seed via read-only `dst-triage` and replay it on `<base_rev>`. If it reproduces identically on `<base_rev>` as an unrelated pre-existing `PROD_BUG` under `allow_prod_fixes: false`, log the seed, replay command, and root cause to `Pre-Existing Watchlist` without blocking promotion of verified round changes. **NEVER append an unfixed failing seed to `crates/sim/corpus/regressions.txt`** (which breaks `canban-sim corpus`); lock a seed into `regressions.txt` only once its fix lands. Carry other non-blocking items (including untouched host-OS lints) to `Pre-Existing Watchlist` and update `checkpoint.md`.

### Step 5: Comparison, Clean Promotion, Observer Wake & Convergence

1. **Before/After Comparison & Concise Headless-Linux Scoring**: Confirm the Cross-Report JSON Gate ([§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)) passes across all `verify/*.json` reports (`0` failures/`missing_required`/vacuous faults/`never!` violations, excluding Step 4.4 Watchlist-logged pre-existing Holdout `PROD_BUG`s under `allow_prod_fixes: false`), `0` Hard Cap violations, non-regressed metrics/wall time, and only **fixed** bug seeds locked in `crates/sim/corpus/regressions.txt`. On headless Linux where live Desktop/Mobile harnesses are recorded as `N/A (headless Linux)` per Step 0.1, score only the active **Product Flows, Async/WAN Resilience, Channels & DST** 5-dimension rubric (arithmetic mean `>= 9.0 / 10`), reporting Desktop/Mobile UI rows concisely as `N/A (headless Linux — verified via mounted-UI DST + WASM Clippy + canban-ui retained tests)` without extrapolating unmeasured browser/visual sub-scores. **Write this concise 5-dimension rubric score block (`>= 9.0 / 10` arithmetic mean, per-dimension scores, Hard Cap verdict, and `N/A (headless Linux)` UI rows) directly into `$TMP_ROOT/round-<N>/checkpoint.md`** so multi-round convergence is persistently auditable.
2. **Promote ONLY the exact verified tree**: Fast-forward/promote the verified `integration-r<N>` tree to the target branch (rebase & re-verify if the target moved), commit locally (push only if `auto_push: true`), and only then clean up finished round workers and worktrees (keep persistent `canban-dst-target-slot-{1,2}` caches warm across intermediate rounds and delete them at final loop exit; keep any swarm `monitor` alive).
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
- **Product Flows, Async/WAN Resilience, Channels & DST (5 × 20%)**: (1) Async Optimism, Stream Lifecycle & Terminal Liveness (`t = 0ms` `InFlightMutations`, `CommittedWrites` quiescence drain, rollback + visible failure notice, `RecvError::Lagged`/`delta_log` recovery, zero stuck `"Writing…"`/pending indicators), (2) Multi-Host, Remote Reboot & 3s–30s WAN Resilience (1-RTT fast-path, strict host routing, full remote OS reboot & warm-session continuity, live offline countdown + `Retry now`, halted auth remediation), (3) End-to-End Flows & Desktop/Mobile/WebUI Bidirectional Parity (zero dead ends, unified Bot/Channel/Card/Workbench flows), (4) Multi-Platform Channels (Telegram/Discord/Slack/Feishu protocol, dedup, chunking, escaping, secret scrubbing) & CLI/Updater Hygiene (`DESKTOP_API`, migrations), (5) DST Coverage, Wiring Fidelity & Falsifiability (`corpus` + `run --assert-coverage` + Fixed & Fresh Holdout `chaos --assert-coverage`, Zero Network-Bypass, `WireDedupAudit::assert_all_clean()`, `<= 512 KiB` `Snapshot` cap, Reverse-Revert Sabotage verified).

### Hard Objective Caps (All Tracks)

| Objective Condition | Mandatory Cap / Outcome |
|---|---|
| Any crash, panic, console/page error, `mise run check`/`lint` failure (subject to Host-OS Lint Triage in [§2](references/gates-and-budgets.md#2-fast-compile-platform-wasm--lint-gates)), retained `canban-ui` test regression, or `canban-sim` Fixed/Holdout failure (excluding Step 4.4 Watchlist-logged pre-existing Holdout `PROD_BUG`s proven on `<base_rev>` under `allow_prod_fixes: false`; missing live-UI tooling on headless Linux is `N/A (headless Linux)` per [§4](references/gates-and-budgets.md#4-isolated-ui-evaluation-harnesses--linuxheadless-preflight)) | **AUTOMATIC FAIL (NO-GO)** |
| Any new `#[test]` or `#[tokio::test]` unit test added without explicit user request | **AUTOMATIC FAIL (NO-GO)** |
| WASM Brotli wire size `> 3.5 MB`, `ETag`/`304` broken, or `canban-bot-connector` linked into `canban-web-app` | **AUTOMATIC FAIL (NO-GO)** |
| Any new or touched user-facing RPC, HTTP/WS request, or peer-forward call in `crates/sim` violating Zero Network-Bypass or software-faking WAN latency/offline instead of real Turmoil topology (canonical rules & exclusions in [§5](references/gates-and-budgets.md#5-coverage-fidelity-protocol-memory--perf-redlines)) | **AUTOMATIC FAIL (NO-GO)** |
| Any `WireDedupAudit::assert_all_clean()` violation (`ChatDelta`, `FullMessage`, `StateChanged`, `list_rpc`, `app.state`, or 304 `if_none_match` reuse), ACP payload dedup regression, server `Snapshot` serialized JSON `> 512 KiB`, or unbounded Desktop chat LRU cache | **AUTOMATIC FAIL (NO-GO)** |
| Any transient UI indicator (`"Writing…"`, spinner, pending badge, `InFlightMutations`/`CommittedWrites`) stuck active after server turn settlement + quiescent resync on Desktop, Mobile, or WebUI | **AUTOMATIC FAIL (NO-GO)** |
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
