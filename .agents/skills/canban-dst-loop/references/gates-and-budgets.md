# Canban DST & Full-Stack Gates, Budgets, Redlines & Hotspots

Concrete commands, budgets, telemetry redlines, and file-ownership rules for `canban-dst-loop`. Every path, crate name, and CLI flag below is grounded in `mise.toml`, `crates/sim/src/bin/canban-sim.rs`, and `crates/sim/src/oracle.rs`.

---

## 1. External State, Max-Free-Space `TMPDIR`, Build Caches & Checkpoint Continuity

Keep all temporary artifacts and Cargo/DST build caches outside the repository on a **non-tmpfs** filesystem with `>= 20 GiB` free space. Select the non-tmpfs candidate among `/var/tmp` and `"$HOME/.cache"` with the **maximum `avail_gb`** (still requiring `>= 20 GiB`, falling back to `${TMPDIR:-/tmp}`), avoiding both `/tmp` tmpfs `os error 122` and `ENOSPC` on constrained root `/` partitions (e.g., `26 GiB` on `/` vs `387 GiB` on `/home`):

```bash
# Pick the non-tmpfs candidate among $HOME/.cache and /var/tmp with maximum avail_gb (>= 20 GiB)
BASE_TMP=""
BEST_GB=0
for cand in "$HOME/.cache" /var/tmp; do
  mkdir -p "$cand" 2>/dev/null || continue
  read -r fstype avail_gb < <(df -T -BG "$cand" | awk 'NR==2 { gsub(/G$/, "", $5); print $2, $5 }')
  if [ "$fstype" != "tmpfs" ] && [ "${avail_gb:-0}" -ge 20 ] && [ "${avail_gb:-0}" -gt "$BEST_GB" ]; then
    BASE_TMP="$cand"
    BEST_GB="$avail_gb"
  fi
done
BASE_TMP="${BASE_TMP:-${TMPDIR:-/tmp}}"
export TMP_ROOT="${BASE_TMP}/canban-dst-loop"
export CARGO_TARGET_DIR="${BASE_TMP}/canban-dst-target"
export CANBAN_UPDATES_DISABLED=1
export CANBAN_GH_BIN=/usr/bin/false
mkdir -p "$TMP_ROOT" "$CARGO_TARGET_DIR"
```

**Reusable Persistent Worker `CARGO_TARGET_DIR` Slots (`avail_gb >= 80`) & Optional `sccache`**: Reserve the shared `${BASE_TMP}/canban-dst-target` for the coordinator's Step 0 baseline and Step 4 Phase 2 builds. When `BEST_GB >= 80` (`avail_gb >= 80`), assign concurrent `share` implementation workers to reusable persistent slots (`canban-dst-target-slot-1`, `canban-dst-target-slot-2`) across rounds instead of ephemeral per-round/per-worker directories. Reusing slots keeps incremental Cargo artifacts warm between rounds while still eliminating `.cargo-lock` contention and `debug/canban-sim` overwrite races across parallel worktrees; remove slot directories only at final loop exit. Optionally enable `sccache` when installed on the host:

```bash
# Optional sccache check (Step 0 preflight & worker briefs):
if command -v sccache >/dev/null 2>&1; then
  export RUSTC_WRAPPER="$(command -v sccache)"
fi

# Inside each concurrent `share` worker brief (when BEST_GB >= 80; SLOT in 1, 2):
export CARGO_TARGET_DIR="${BASE_TMP}/canban-dst-target-slot-${SLOT}"
mkdir -p "$CARGO_TARGET_DIR"

# Coordinator cleanup at FINAL loop exit (keep slots warm across intermediate rounds):
rm -rf "${BASE_TMP}"/canban-dst-target-slot-*
```

**Checkpoint Continuity (`$TMP_ROOT/round-<N>/checkpoint.md`)**: Initialize at Step 0 and update after every Step/Phase transition with `base_sha`, active track branches/worktrees, Phase 1 / Phase 1.5 Red-Team verdicts, Holdout `--master-seed`, and evaluator scores. On quota switch or mid-run interruption, resume directly from the latest recorded phase without re-running completed gates.

> **Important `CARGO_TARGET_DIR` scoping**: Keep external `CARGO_TARGET_DIR` scoped strictly to Cargo/DST commands (`cargo build/check/tree`, `mise run check/lint/test`, `canban-sim`). Because `mise.toml` (`wasm-opt`/`brotli`) and `scripts/package.py` hardcode repo-local `target/...`, always prefix `env -u CARGO_TARGET_DIR` for `mise run build-web-wasm`, `mise run dev`, and `eval_desktop_ui.py --launch-dev`.

**Avoid Cargo lock contention**: Before launching parallel `canban-sim` sweeps (Fixed Baseline + Fresh Holdout), compile the binary **once** upfront and invoke the built executable directly:

```bash
# Debug binary (matches `mise run sim` / Fixed Baseline)
cargo build --locked -p canban-sim --bin canban-sim
SIM_BIN="$CARGO_TARGET_DIR/debug/canban-sim"

# Release binary (for fast Deep Holdout sweeps)
cargo build --release --locked -p canban-sim --bin canban-sim
SIM_REL_BIN="$CARGO_TARGET_DIR/release/canban-sim"
```

---

## 2. Fast Compile, Platform, WASM & Lint Gates

Run static compile, workspace lint, `mise run lint-wasm`, and retained UI tests **sequentially before** launching `canban-sim` suites, `mise run build-web-wasm`, or UI eval passes — never overlap CPU-heavy Cargo/Clippy builds with `canban-sim` (concurrent Cargo/Clippy compilation inflated `chaos-fixed` per-seed wall time by 28.6% in R3):

```bash
# Workspace format + compile check
mise run check

# Workspace format + Clippy (-D warnings, enforces no std::process::Command::new)
mise run lint

# Single canonical Dual-Target WASM Clippy (-D warnings) + canban-bot-connector isolation check
# (runs wasm32 Clippy on canban-sync, canban-web-app, and canban-ui --features web-client, plus cargo tree isolation)
mise run lint-wasm

# Retained UI presenter/projection tests (do NOT add new unit tests)
mise run test -- -E 'package(canban-ui)'
```

> **Pre-Existing Host-OS Lint Triage Rule**: Every crate touched by the round MUST pass `cargo clippy -p <crate> --all-targets --locked -- -D warnings` with zero warnings. If workspace-wide `mise run lint` fails solely on an untouched, host-OS-specific crate (e.g., Linux-only warnings in `crates/pty/src/local_pty.rs`), verify all touched crates explicitly with `-D warnings` and log the untouched host-OS lint to the `Pre-Existing Watchlist` rather than blocking the round or silently skipping touched crates.

**Release WASM bundle build** (run **only** after Phase 1 `@red-team-impl` + `@red-team-dst` return `PASS` and Mobile/Web files changed):

```bash
env -u CARGO_TARGET_DIR mise run build-web-wasm
# Outputs (repo-local target/, required by wasm-opt/brotli and scripts/package.py):
#   target/wasm32-unknown-unknown/wasm-release/canban_web.wasm
#   target/wasm32-unknown-unknown/wasm-release/canban_web.wasm.br
```

---

## 3. DST Gates & Holdout Budgets (`canban-sim`)

### Worker Concurrency (`SIM_JOBS`)

Compute `SIM_JOBS` as half of available host CPU cores, clamped to `4..=8` (e.g., `8` on 16-core hosts, `4` on 8-core hosts), and pass `--jobs "$SIM_JOBS"` to `corpus`, `run`, `chaos-fixed`, and `holdout`:

```bash
SIM_JOBS=$(( ($(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8) / 2) ))
[ "$SIM_JOBS" -lt 4 ] && SIM_JOBS=4
[ "$SIM_JOBS" -gt 8 ] && SIM_JOBS=8
```

### Fixed Baseline (Pinned, SHA-Cacheable)

```bash
OUT="$TMP_ROOT/round-${ROUND}/dst-baseline"
mkdir -p "$OUT"

"$SIM_BIN" corpus --jobs "$SIM_JOBS" \
  --trace-dir "$OUT/traces" \
  --report-json "$OUT/corpus.json"

# --jobs "$SIM_JOBS" parallelizes all scenarios with LPT scheduling (multihost_ui_interaction starts at t=0)
"$SIM_BIN" run --seeds 1 --jobs "$SIM_JOBS" --assert-coverage \
  --trace-dir "$OUT/traces" \
  --report-json "$OUT/run.json"

"$SIM_BIN" random --scenario chaos --seeds 12 --jobs "$SIM_JOBS" --master-seed 2026 --assert-coverage \
  --trace-dir "$OUT/traces" \
  --report-json "$OUT/chaos-fixed.json"
```

### Fresh Holdout Random Sweep (Phase 2 Verification)

Always pick a **fresh** `--master-seed` never used in prior rounds (e.g., `$(date +%s)` recorded in the round report). Use distinct `--trace-dir` and `--report-json` paths:

- **Default Tier** (standard rounds; keep strictly `< 36` seeds — `--seeds 24` to `32` — so 100%-passing Default sweeps stay on the stable 122-property `CHAOS_RANDOM_REQUIRED_COVERAGE` gate instead of hitting the `passed >= 36` `CHAOS_SWARM_PROFILE_REQUIRED_COVERAGE` boundary):
  ```bash
  "$SIM_BIN" random --scenario chaos --seeds 24 --jobs "$SIM_JOBS" --ops 50 \
    --master-seed "$HOLDOUT_SEED" --seed-timeout 60 --auto-shrink --assert-coverage \
    --trace-dir "$OUT/holdout-traces" \
    --report-json "$OUT/holdout.json"
  ```
- **Deep Tier** (`PROD_BUG` fixes or final convergence round, using `$SIM_REL_BIN`; reserve `--seeds 48` on `$SIM_REL_BIN` to cross `passed >= 36` and enforce all 128 chaos tags including swarm profiles, or `--scenario all --seeds 60` for full mixed sweeps):
  ```bash
  "$SIM_REL_BIN" random --scenario chaos --seeds 48 --jobs "$SIM_JOBS" --ops 60 \
    --master-seed "$HOLDOUT_SEED" --seed-timeout 60 --auto-shrink --assert-coverage \
    --trace-dir "$OUT/holdout-deep-traces" \
    --report-json "$OUT/holdout-deep.json"
  ```

### Heavy-Seed (`> 10s` Wall-Clock) Double-Run Determinism Gate (Phase 2)

Identify every seed with `successful_seeds[*].elapsed_secs > 10.0` in `--report-json` (automatically printed by the Cross-Report JSON Gate script in §5). Any scenario or chaos seed exceeding `10s` wall-clock (where third-party wall-clock timers such as `yamux`-style 10s timeouts or `spawn_blocking` thread-pool jitter can surface) MUST be executed twice with identical arguments and verified for identical pass/fail + coverage telemetry:

```bash
"$SIM_BIN" run --scenario <heavy_scenario> --seed <SEED> --ops <OPS> --report-json "$OUT/det-run1.json"
"$SIM_BIN" run --scenario <heavy_scenario> --seed <SEED> --ops <OPS> --report-json "$OUT/det-run2.json"
# Confirm identical pass/fail outcomes and coverage hit counts across both runs (omit --ops only when the scenario uses default ops)
```

### Scoped Fast Local Checks & Shrinker (Step 3 Worker Loop)

```bash
# Targeted scenario with coverage gate
"$SIM_BIN" run --scenario ui_hover_stability --seed 2026 --assert-coverage
"$SIM_BIN" run --scenario multihost_chat_fastpath --seed 2026 --assert-coverage
"$SIM_BIN" run --scenario channel_multiplatform_and_acp_mode --seed 2026 --assert-coverage

# Exact single-seed replay (matches failure log `Replay:` line)
mise run sim -- --seed <SEED> --scenario chaos --ops <OPS>

# Deterministic prefix + ddmin shrinker for failing chaos seeds
"$SIM_BIN" shrink --seed <SEED> --ops <OPS>
```

**Regression Corpus Format** (`crates/sim/corpus/regressions.txt`):
```text
<scenario> <seed> [ops]  # <concise bug/invariant description>
```
Example: `chaos 9629898903262644374 60 # Conflict resolution must become visible to other clients before strict convergence`
Only append **fixed** bug seeds to `crates/sim/corpus/regressions.txt` — never append an unfixed failing seed (which permanently breaks `canban-sim corpus`).

---

## 4. Isolated UI Evaluation Harnesses & Linux/Headless Preflight

### Step 0 Host Capability Preflight

Before launching live UI harnesses in Step 0 or Step 4, detect host OS and live UI tooling:

```bash
HOST_OS="$(uname -s)"
HAS_CUA="$(command -v cua-driver >/dev/null 2>&1 && echo yes || echo no)"
HAS_PW="$(node -e "const p=process.env.PLAYWRIGHT_PATH||'playwright';try{require.resolve(p);console.log('yes')}catch{console.log('no')}" 2>/dev/null || echo no)"
echo "host_os=$HOST_OS cua_driver=$HAS_CUA playwright=$HAS_PW"
```

- **Headless Linux fallback**: When `cua-driver` or `playwright` is absent on headless Linux, record the unavailable live UI harness(es) as `N/A (headless Linux)` in `$TMP_ROOT/round-<N>/checkpoint.md` (this is **not** a Hard Cap failure) and enforce Desktop/Mobile UI parity via mounted-UI DST scenarios (`multihost_ui_interaction`, `ui_hover_stability`, `subagent_swarm_ui`, `web_flaky_reconnect_and_stream`) + Dual-Target WASM Clippy `-D warnings` + `mise run test -- -E 'package(canban-ui)'`.

### Live UI Evaluation Commands (When Host Tooling Is Present)

Always strip inherited `HC_*` and `CANBAN_*` env vars before launching isolated dev or eval runs (never touch `~/.canban` or live Herdr core):

```bash
# Mobile WebUI evaluation harness (Playwright iPhone 15 Pro 390x844 @3x, 4x CPU throttle)
# Defaults to repo-local target/debug/canban and target/wasm32-unknown-unknown/wasm-release/canban_web.wasm.
# Pass --canban-bin and --wasm-path explicitly when using an externally built `canban` binary:
node .agents/skills/canban-dst-loop/scripts/eval_mobile_webui.mjs \
  --out-dir "$TMP_ROOT/round-${ROUND}/mobile-eval" \
  --canban-bin "$CARGO_TARGET_DIR/debug/canban" \
  --wasm-path target/wasm32-unknown-unknown/wasm-release/canban_web.wasm

# Desktop Native UI evaluation harness (isolated CanbanDev + cua-driver + scoped caffeinate)
env -u CARGO_TARGET_DIR python3 .agents/skills/canban-dst-loop/scripts/eval_desktop_ui.py \
  --out-dir "$TMP_ROOT/round-${ROUND}/desktop-eval" \
  --launch-dev

# Manual isolated dev lifecycle (always unset CARGO_TARGET_DIR and pair dev with dev-stop)
env -u CARGO_TARGET_DIR mise run dev
# ... cua-driver inspection ...
mise run dev-stop
```

---

## 5. Coverage, Fidelity, Protocol, Memory & Perf Redlines

Every Phase 2 verification and `@evaluator` check enforces these concrete redlines:

1. **`canban-sim` JSON Telemetry (`--report-json`) & Mandatory Cross-Report JSON Gate**:
   - `failed == 0`, `timed_out == 0`, `coverage.coverage_gate_passed == true`, `coverage.missing_required == []`.
   - `coverage.never_gate_passed == true` and `coverage.never_violations == []` (e.g. `exec.blocked_command == 0`).
   - `coverage.vacuous_faults == []` (zero `armed > 0 && fired == 0` theater faults; any hit is attributed directly to its triggering seed(s) via `coverage.vacuous_fault_seeds` and `successful_seeds[*].vacuous_faults`).
   - Non-zero `coverage.highlights` (`delivery_batch_entered`, `shell_executed`, `read_your_writes_checked`, `at_most_once_checked`, `committed_durability_checked`, `natural_quiesce_recovered`) on full/chaos runs; track `cold_top_10` across rounds.
   - **Mandatory Cross-Report JSON Gate**: Run this check across **all** `verify/*.json` reports (never inspect reports manually one by one) so missing required properties and vacuous faults (e.g. `verify/corpus.json`) immediately identify the exact triggering seed(s), and every heavy seed (`successful_seeds[*].elapsed_secs > 10.0`) is printed for the §3 Double-Run Determinism Gate:
     ```bash
     python3 - "$OUT"/*.json <<'PY'
     import json, sys
     if len(sys.argv) < 2:
         sys.exit("pass one or more verify/*.json report paths")
     bad = False
     for p in sys.argv[1:]:
         d = json.load(open(p))
         c = d.get("coverage", {})
         miss = c.get("missing_required", [])
         vac = c.get("vacuous_faults", [])
         vac_seeds = c.get("vacuous_fault_seeds", {})
         nev = c.get("never_violations", [])
         heavy = [s for s in d.get("successful_seeds", []) if s.get("elapsed_secs", 0) > 10.0]
         seed_vac = [
             (s.get("scenario"), s.get("seed"), s.get("ops"), s.get("vacuous_faults", []))
             for s in d.get("successful_seeds", [])
             if s.get("vacuous_faults")
         ]
         print(
             f"{p}: passed={d['passed']} failed={d['failed']} timed_out={d['timed_out']} "
             f"cov_ok={c.get('coverage_gate_passed')} never_ok={c.get('never_gate_passed')} "
             f"missing_required={len(miss)} vacuous={vac} never={nev} heavy(>10s)={len(heavy)}"
         )
         if miss:
             print(f"  MISSING_REQUIRED ({len(miss)}): {miss}")
         if vac:
             for fault in vac:
                 print(f"  VACUOUS_FAULT: {fault} -> seeds={vac_seeds.get(fault, [])}")
             for sc, seed, ops, faults in seed_vac:
                 matched = [f for f in faults if f in vac]
                 if matched:
                     print(f"  SEED_VACUOUS: scenario={sc} seed={seed} ops={ops} vacuous_faults={matched}")
         for s in heavy:
             print(f"  HEAVY >10s: scenario={s['scenario']} seed={s['seed']} ops={s['ops']} elapsed={s['elapsed_secs']}s")
         if d["failed"] or d["timed_out"] or not c.get("coverage_gate_passed") or not c.get("never_gate_passed") or miss or vac or nev:
             bad = True
     sys.exit(1 if bad else 0)
     PY
     ```
2. **Zero Network-Bypass & Real Turmoil Wire Fidelity**:
   - Mechanical Step 1 & `@red-team-dst` audit over `crates/sim/src/`:
     ```bash
     rg -n 'server_call\(|oneshot\(|tokio::io::duplex|tokio::net::|std::thread::scope|subscribe_push\(|framed_local_transport:\s*false' crates/sim/src/
     ```
     Every **new or touched** match MUST sit inside an explicitly annotated `[B-ORACLE]`, `[B-SETUP]`, `[B-WORKER]`, `[B-ADMIN]`, `[B-PEER-FAULT]`, or `[B-INTERNAL]` helper; zero unannotated user-facing RPC, HTTP/WS, or peer-forward bypasses.
     - **Documented non-bypass infrastructure exclusions**: `crates/sim/src/bin/canban-sim.rs` (CLI seed pool `std::thread::scope`), `crates/sim/src/acp_fake.rs` (fake ACP stdio `duplex`), `SimWorldConfig::mobile_default` (`framed_local_transport: false`), `#[cfg(test)]` blocks, and `pub fn server_call` definitions/doc comments.
     - **Pre-existing unannotated scenario calls** (outside the round's diff) are logged in Step 1 Discovery / `Pre-Existing Watchlist` for follow-up hardening rather than triggering a false-positive Phase 1 `NO-GO` on unrelated tracks.
   - All WAN latency & offline simulation (`WebUiSimSession::set_wan_latency`, `set_offline`, chaos WAN ops) MUST drive real Turmoil topology (`world.set_link_latency`, `world.partition`, `world.repair`) rather than software-only delay queues or boolean gates.
   - New scenarios and fault paths MUST report positive `WireDedupAudit` / `WebWireLog` frame counts proving traffic traversed the real framed transport & Turmoil wire.
3. **Third-Party & Runtime Determinism Scan**:
   - Mechanical Step 1 scan for stray wall-clock or blocking-pool nondeterminism in runtime/sim-reachable crates & transport deps:
     ```bash
     rg -n 'spawn_blocking|std::time::Instant|web_time::Instant' crates/app-server/src crates/client/src crates/transport/src crates/sync/src crates/sim/src
     ```
     Audit every match to ensure sim-reachable code never depends on real wall-clock timers (`yamux`-style 10s timers) or OS thread-pool scheduling order.
4. **Universal Wire-Level Zero-Duplicate Transmission & ACP Dedup**:
   - `WireDedupAudit::assert_all_clean()` MUST report `0` violations across `ChatDelta`, `FullMessage`, `StateChanged`, `list_rpc`, `app.state`, and `304` `if_none_match` reuse (any violation is `AUTOMATIC FAIL (NO-GO)`).
   - `check_acp_payload_invariants` (`oracle.acp_payload_invariants_checked`) enforces wire payload deduplication and incremental warm-turn payloads across ACP lifecycles (`acp_lifecycle_recovery`, `workflow_bot_acp_execution`).
5. **Bidirectional Deep Quiescent Parity (Desktop, Mobile & WebUI)**:
   - Enforce `assert_host_converged`, `assert_webui_snapshot_converged`, `assert_bots_snapshot_parity`, `assert_chat_messages_content_complete`, and `assert_task_timeline_events_parity` — catching BOTH missing rows and ghost deletions across Desktop, Mobile, AND WebUI (`WebSyncEngine` + `ReadCache`).
6. **Full Remote OS Reboot (`SimWorld::reboot_host` / `remote_host_reboot` / `ChaosOp::RemoteHostReboot`)**:
   - Distinct from AppServer-only `bounce_server`: must wipe `SimHerdr` state + generate a fresh `core_id`, exercise all 3 `AcpDiskSessionSurvival` modes (`Preserve`, `DropSessions`, `RejectLoadUnsupported`) across non-zero downtime, and assert universal reboot invariants (`oracle.reboot_zero_streaming_and_active_acp_checked`, `oracle.reboot_terminal_core_id_checked`, `oracle.reboot_zero_slot_leak_checked`, plus inline `ActionCard` <-> `PendingAction` status parity).
7. **Warm-Session Continuity & Destructive-Teardown Eviction**:
   - Non-destructive `session/cancel` / `chat.steer` MUST preserve warm ACP processes and MCP tokens within bounded virtual settle timeout (zero spurious cold respawn or `server restart`).
   - Destructive lifecycle teardowns (`chief.import`, thread delete/archive, bot delete/disable, `chat.new_context`, merge-batch close) MUST explicitly call `evict_live_session`.
8. **Mounted Reactive UI Stream-Fault & Terminal Liveness (`multihost_ui_interaction` Phases 9–10)**:
   - Verify `broadcast::RecvError::Lagged` (`push_tx` / `MultiHostClient`) -> forced resync recovery, `delta_log` 256-entry rollover & `ReadCache` sequence-gap recovery, non-tail `Streaming` message cursor rewind (`incremental_fetch_cursor` + full-page limit fallback), `AppClient::map_push_event_topic` topic completeness, Desktop split-pane (`other_visible_pane`), and `settled_turns` `schedule:` non-suppression.
   - **Terminal UI Liveness**: Zero transient UI indicators (`"Writing…"`, spinner, pending badge, `InFlightMutations`/`CommittedWrites`) may remain active after server turn settlement + quiescent resync on Desktop, Mobile, or WebUI.
9. **512 KiB `Snapshot` Ceiling**: `MAX_SIM_SNAPSHOT_JSON_BYTES = 512 * 1024` in `crates/sim/src/oracle.rs` — every live server `Snapshot` serialized JSON must stay `<= 512 KiB`; never embed unbounded timelines/histories in `app.state`.
10. **`CommittedWrites` Quiescence Drain**: `shadow_ui_writes` (`canban_ui::presenter::CommittedWrites`) must preserve monotonic `Card.revision` across mid-RTT polls, reconcile cleanly to empty at quiescence, and match `SnapshotIndex::reuse_or_build` generation reuse parity.
11. **Desktop LRU Memory Bounds** (`crates/ui/src/chats/state.rs`):
    - `DESKTOP_CHAT_CACHE_MAX_THREADS = 24`
    - `DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD = 300`
    - `DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES = 256`
    - `evict_chat_thread_cache_lru` must keep cached thread maps and expanded UI maps strictly bounded.
12. **Desktop Hover Stability**: `ui_hover_stability` must remain green (zero layout jitter or hover-state loss on Inbox, utility chips, and schedule controls during unrelated runtime updates).
13. **3s–30s Virtual WAN RTT**: `InteractiveLatencyBudgetOracle` (`oracle.interactive_latency_budget_checked`) enforces 1-RTT non-blocking fast-path receipts under 3,000ms–30,000ms virtual `SimNet` RTT (`multihost_chat_fastpath`, `ui_perf_async`, `chaos`).
14. **Multi-Platform Channels (Telegram, Discord, Slack, Feishu)**: `channel_telegram_lifecycle`, `channel_security_and_formatting`, and `channel_multiplatform_and_acp_mode` enforce pairing approve/reject, mention triggers, per-platform wire limits & `parse_mode` (Telegram `<= 4096` UTF-16 balanced HTML or plain fallback; Discord `<= 2000`, Slack `<= 3900`, Feishu `<= 3500` chars with `parse_mode == None`), zero secret leakage, and zero duplicate outbound non-edit delivery (`check_channel_protocol_invariants` / `oracle.channel_protocol_invariants_checked`, `channel.protocol_and_dedup_verified`, and `Channel Outbound Telemetry`).
15. **Valid vs Invalid DST Perf Optimizations**:
    - **Valid**: Single upfront coordinator build + shared coordinator `CARGO_TARGET_DIR`, reusable persistent per-worker `CARGO_TARGET_DIR` slots (`canban-dst-target-slot-{1,2}`) when `avail_gb >= 80` + optional `sccache`, sequential static-gate separation (no Cargo/Clippy overlap with `canban-sim`), LPT scenario scheduling + parallel `--jobs "$SIM_JOBS"` sweeps (`corpus`, `run`, `random`), eliminating redundant SQLite/JSON clones in hot oracle loops, faster shrinker pruning, cutting duplicate baseline runs via code-tree SHA caching.
    - **Invalid (FORBIDDEN)**: Lowering `--seeds`/`--ops`, weakening oracle assertions, skipping `--assert-coverage`, relaxing latency/size budgets, or bypassing real production wiring with mocks.

---

## 6. High-Contention Hotspot Files & Ownership Rules

Never assign two parallel `share` tracks to edit the same file below. Serialize edits to shared registries/corpus files into a single designated track or the post-merge integration step:

| Hotspot File | Contention Reason | Ownership Rule |
|---|---|---|
| `crates/ui/src/presenter.rs` | Core UI state & write-overlay hub | Max 1 track per round |
| `crates/ui/src/presenter/submission.rs` | `InFlightMutations` & `CommittedWrites` | Pair with `presenter.rs` owner |
| `crates/ui/src/chats/state.rs` | Desktop chat cache, LRU eviction & streaming | Max 1 track per round |
| `crates/ui/src/mobile/chats.rs` | Mobile chat reactive state, `delta_log` & streaming | Max 1 track per round |
| `crates/ui/src/web_engine.rs` | `WebSyncEngine` reactive stream, WS reconnect & delta sync | Max 1 track per round |
| `crates/ui/src/backend_web.rs` | WebUI backend bridge, RPC transport & hydration | Max 1 track per round |
| `crates/ui/src/rail.rs` | Sidebar layout, per-item signals & hover state | Max 1 track per round |
| `crates/app-server/src/acp_runtime.rs` | ACP live session lifecycle, warm continuity & eviction | Max 1 track per round |
| `crates/client/src/multi_host.rs` | Multi-host routing, push fan-out & reconnect | Max 1 track per round |
| `crates/sim/src/oracle.rs` | Universal invariant oracle (5.5k+ lines) | Max 1 DST track per round |
| `crates/sim/src/oracle_bots.rs` | Bot/chat/WebUI bidirectional parity oracles | Max 1 DST track per round |
| `crates/sim/src/world.rs` | `SimWorld` topology, `SimClock`, `SimNet`, `reboot_host`, fakes | Max 1 DST track per round |
| `crates/sim/src/webui_sim.rs` | Mounted WebUI harness (`WebUiSimSession`) & Turmoil WAN | Max 1 DST track per round |
| `crates/sim/src/wire_telemetry.rs` | `WireDedupAudit` & wire-level frame telemetry | Max 1 DST track per round |
| `crates/sim/src/scenarios/multihost_ui_interaction.rs` | Mounted reactive UI & stream-fault Phases 9–10 | Max 1 DST track per round |
| `crates/sim/src/scenarios/chaos.rs` | Randomized swarm chaos ops & weights | Max 1 DST track per round |
| `crates/sim/src/bin/canban-sim.rs` | CLI runner, coverage gates & JSON report schema | Serialize or integration-only |
| `crates/sim/corpus/regressions.txt` | Shared append-only regression seed list | Append during integration only |
| `crates/updater/src/lib.rs` | `DESKTOP_API` compatibility version bump | Single contract owner |
| `crates/workflow-engine/src/migrations.rs` | Sequential Workflow YAML `Document.schema` | Single contract owner |

---

## 7. Hardened Pitfalls (From Real Canban Runs)

1. **Strict Isolation Always**: Strip `HC_*` and `CANBAN_*`, use `--home <tmp>` and isolated `XDG_STATE_HOME` / `XDG_CONFIG_HOME`, never touch `~/.canban` or live Herdr core, and always kill temporary processes / run `mise run dev-stop`.
2. **Two-Layer Write Overlay**: Never mutate `ui.snapshot` directly without registering in `InFlightMutations`, and never add an RPC to `submission::immediate()` without `CommittedWrites::record()` / `overlay()` / `reconcile()`. Always pair rollback with a visible failure notification (`ui.notify_error` / `operation_error`).
3. **Per-Item Pending Subscriptions**: Never call `ui.is_entity_pending(&id)` inside an outer list `dynamic(...)` (e.g. `sidebar_body`); scope it to a per-row `computed` so unrelated mutations never rebuild the whole list.
4. **Never Track Full Snapshot Inside `dynamic(...)`**: Project narrow memoized fields or derived signals; keep `dynamic_blocks_do_not_directly_track_full_snapshot_or_runtime_clock` green.
5. **Multi-Host Fast-Path & `acknowledged_owners`**: Register `chat.thread.create` in `acknowledged_owners` + `entity_hosts` before `qualify_remote_response`, resolve `thread_id` before `active_project_id` in `resolve_target_host`, and remove deleted thread IDs from `acknowledged_owners` on `chat.thread.delete`.
6. **Strict Host-Scoped Multi-Host Parity in DST**: Never map unqualified entity IDs (`split_qualified_host_id(id) == None`) to `true`; always match against `merged.entity_hosts.get(id).map(String::as_str).unwrap_or("local") == client_host_id`.
7. **Live Timers & Disposed-Signal Safety**: Scope 1s reconnect countdown timers strictly to offline hosts with `next_retry_at.is_some()` (never for halted `AuthFailed` / `KeyMismatch`), attach `cleanup(move || drop(handle))` only for owned non-`Stored` handles, and use `try_get` / `try_set` / `try_with` in all async/timer closures. **Never call `Stored::replace`/`set` or `Signal::set`/`update` inside `cleanup(...)`** (in `nsh`, `cleanup` runs after owner slots are disposed and panics on WASM; `Stored<T>` timers drop automatically on owner disposal).
8. **Web Modal & Viewport Geometry**: Respect `nsh.js` `placeContent` padding, `.nsh-modal` scrim/detent dismiss geometry, and `visualViewport` zoom guard (`vv.scale <= 1.01`).
9. **Phase 1 Before Heavy Builds**: Never run `mise run build-web-wasm` or full Holdout sweeps before Phase 1 Red-Team returns `PASS` — avoids multi-minute wasted rebuilds on static blockers.
10. **Isolate Browser Perf Evals from Heavy CPU Loads**: Never run `eval_mobile_webui.mjs` concurrently with `canban-sim --jobs N` or release builds — host CPU contention on top of 4× Playwright CPU throttle inflates interaction Long Tasks artificially. Run `eval_mobile_webui.mjs` standalone for unbiased INP/Long Task metrics.
11. **Never Swallow `RecvError::Lagged`**: Any `broadcast::RecvError::Lagged` on `push_tx` or `MultiHostClient` MUST trigger a forced resync (never silently continue), otherwise mounted UIs miss terminal turn settlements or state transitions.
12. **Non-Tail `Streaming` Cursor Rewind**: Never rewind incremental chat fetches strictly from `highwater - 1` when an earlier (non-tail) message is still `Streaming`; always use `incremental_fetch_cursor` with full-page limit fallback so in-flight non-tail messages settle cleanly.
13. **`settled_turns` & Split-Pane Scope Safety**: Never let `settled_turns` suppress post-settlement `schedule:`/`System` triggers, and never panic on disposed split-pane (`other_visible_pane`) reactive scopes.
14. **No `RefCell` Borrows Across Reactive/WASM Callbacks**: Never hold a `RefCell` `borrow()`/`borrow_mut()` guard across reactive signal updates, closures, or WASM callbacks — clone/extract needed state and drop the guard before invoking callbacks to avoid runtime re-entrancy panics.
