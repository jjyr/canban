# Canban DST & Full-Stack Gates, Budgets, Redlines & Hotspots

Concrete commands, budgets, telemetry redlines, and file-ownership rules for `canban-dst-loop`. Every path, crate name, and CLI flag below is grounded in `mise.toml`, `crates/sim/src/bin/canban-sim.rs`, and `crates/sim/src/oracle.rs`.

---

## 1. External State, Shared Build Cache & Upfront Build

Keep all temporary artifacts and Cargo/DST build caches outside the repository so parallel `share` worktrees share compiled dependencies without polluting `git status`:

```bash
export TMP_ROOT="${TMPDIR:-/tmp}/canban-dst-loop"
export CARGO_TARGET_DIR="${TMPDIR:-/tmp}/canban-dst-target"
export CANBAN_UPDATES_DISABLED=1
export CANBAN_GH_BIN=/usr/bin/false
mkdir -p "$TMP_ROOT" "$CARGO_TARGET_DIR"
```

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

Run these **before** slow `mise run build-web-wasm` or full Holdout/UI eval passes:

```bash
# Workspace format + compile check
mise run check

# Workspace format + Clippy (-D warnings, enforces no std::process::Command::new)
mise run lint

# Fast WASM compile gate (Mobile WebUI)
RUSTFLAGS='--cfg getrandom_backend="custom"' \
  cargo check -p canban-web-app --target wasm32-unknown-unknown --locked

# WASM isolation check: canban-web-app MUST NOT link canban-bot-connector (must exit 0)
! cargo tree -p canban-web-app --target wasm32-unknown-unknown --locked | grep -q 'canban-bot-connector'

# Retained UI presenter/projection tests (do NOT add new unit tests)
mise run test -- -E 'package(canban-ui)'
```

**Release WASM bundle build** (run **only** after Phase 1 `@red-team-impl` + `@red-team-dst` return `PASS` and Mobile/Web files changed):

```bash
env -u CARGO_TARGET_DIR mise run build-web-wasm
# Outputs (repo-local target/, required by wasm-opt/brotli and scripts/package.py):
#   target/wasm32-unknown-unknown/wasm-release/canban_web.wasm
#   target/wasm32-unknown-unknown/wasm-release/canban_web.wasm.br
```

---

## 3. DST Gates & Holdout Budgets (`canban-sim`)

### Fixed Baseline (Pinned, SHA-Cacheable)

```bash
OUT="$TMP_ROOT/round-${ROUND}/dst-baseline"
mkdir -p "$OUT"

"$SIM_BIN" corpus --jobs 4 \
  --trace-dir "$OUT/traces" \
  --report-json "$OUT/corpus.json"

"$SIM_BIN" run --seeds 1 --assert-coverage \
  --trace-dir "$OUT/traces" \
  --report-json "$OUT/run.json"

"$SIM_BIN" random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --assert-coverage \
  --trace-dir "$OUT/traces" \
  --report-json "$OUT/chaos-fixed.json"
```

### Fresh Holdout Random Sweep (Phase 2 Verification)

Always pick a **fresh** `--master-seed` never used in prior rounds (e.g., `$(date +%s)` recorded in the round report). Run in parallel with Fixed Baseline using distinct `--trace-dir` and `--report-json` paths:

- **Default Tier** (standard rounds):
  ```bash
  "$SIM_BIN" random --scenario chaos --seeds 24 --jobs 4 --ops 50 \
    --master-seed "$HOLDOUT_SEED" --seed-timeout 60 --auto-shrink --assert-coverage \
    --trace-dir "$OUT/holdout-traces" \
    --report-json "$OUT/holdout.json"
  ```
- **Deep Tier** (`PROD_BUG` fixes or final convergence round, using `$SIM_REL_BIN`):
  ```bash
  "$SIM_REL_BIN" random --scenario all --seeds 60 --jobs 4 --ops 60 \
    --master-seed "$HOLDOUT_SEED" --seed-timeout 60 --auto-shrink --assert-coverage \
    --trace-dir "$OUT/holdout-deep-traces" \
    --report-json "$OUT/holdout-deep.json"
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

---

## 4. Isolated UI Evaluation Harnesses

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

1. **`canban-sim` JSON Telemetry (`--report-json`)**:
   - `failed == 0`, `timed_out == 0`, `coverage.coverage_gate_passed == true`.
   - `coverage.never_gate_passed == true` and `coverage.never_violations == []` (e.g. `exec.blocked_command == 0`).
   - `coverage.vacuous_faults == []` (zero `armed > 0 && fired == 0` theater faults).
   - Non-zero `coverage.highlights` (`delivery_batch_entered`, `shell_executed`, `read_your_writes_checked`, `at_most_once_checked`, `committed_durability_checked`, `natural_quiesce_recovered`) on full/chaos runs; track `cold_top_10` across rounds.
2. **ACP Payload Dedup**: `check_acp_payload_invariants` (`oracle.acp_payload_invariants_checked`) enforces wire payload deduplication and incremental warm-turn payloads across ACP lifecycles (`acp_lifecycle_recovery`, `workflow_bot_acp_execution`).
3. **512 KiB `Snapshot` Ceiling**: `MAX_SIM_SNAPSHOT_JSON_BYTES = 512 * 1024` in `crates/sim/src/oracle.rs` — every live server `Snapshot` serialized JSON must stay `<= 512 KiB`; never embed unbounded timelines/histories in `app.state`.
4. **`CommittedWrites` Quiescence Drain**: `shadow_ui_writes` (`canban_ui::presenter::CommittedWrites`) must preserve monotonic `Card.revision` across mid-RTT polls, reconcile cleanly to empty at quiescence, and match `SnapshotIndex::reuse_or_build` generation reuse parity.
5. **Desktop LRU Memory Bounds** (`crates/ui/src/chats/state.rs`):
   - `DESKTOP_CHAT_CACHE_MAX_THREADS = 24`
   - `DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD = 300`
   - `DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES = 256`
   - `evict_chat_thread_cache_lru` must keep cached thread maps and expanded UI maps strictly bounded.
6. **Desktop Hover Stability**: `ui_hover_stability` must remain green (zero layout jitter or hover-state loss on Inbox, utility chips, and schedule controls during unrelated runtime updates).
7. **3s–30s Virtual WAN RTT**: `InteractiveLatencyBudgetOracle` (`oracle.interactive_latency_budget_checked`) enforces 1-RTT non-blocking fast-path receipts under 3,000ms–30,000ms virtual `SimNet` RTT (`multihost_chat_fastpath`, `ui_perf_async`, `chaos`).
8. **Multi-Platform Channels (Telegram, Discord, Slack, Feishu)**: `channel_telegram_lifecycle`, `channel_security_and_formatting`, and `channel_multiplatform_and_acp_mode` enforce pairing approve/reject, mention triggers, per-platform wire limits & `parse_mode` (Telegram `<= 4096` UTF-16 balanced HTML or plain fallback; Discord `<= 2000`, Slack `<= 3900`, Feishu `<= 3500` chars with `parse_mode == None`), zero secret leakage, and zero duplicate outbound non-edit delivery (`check_channel_protocol_invariants` / `oracle.channel_protocol_invariants_checked`, `channel.protocol_and_dedup_verified`, and `Channel Outbound Telemetry`).
9. **Valid vs Invalid DST Perf Optimizations**:
   - **Valid**: Single upfront build + shared `CARGO_TARGET_DIR`, parallel `--jobs` sweeps, eliminating redundant SQLite/JSON clones in hot oracle loops, faster shrinker pruning, cutting duplicate baseline runs via code-tree SHA caching.
   - **Invalid (FORBIDDEN)**: Lowering `--seeds`/`--ops`, weakening oracle assertions, skipping `--assert-coverage`, relaxing latency/size budgets, or bypassing real production wiring with mocks.

---

## 6. High-Contention Hotspot Files & Ownership Rules

Never assign two parallel `share` tracks to edit the same file below. Serialize edits to shared registries/corpus files into a single designated track or the post-merge integration step:

| Hotspot File | Contention Reason | Ownership Rule |
|---|---|---|
| `crates/ui/src/presenter.rs` | Core UI state & write-overlay hub | Max 1 track per round |
| `crates/ui/src/presenter/submission.rs` | `InFlightMutations` & `CommittedWrites` | Pair with `presenter.rs` owner |
| `crates/ui/src/chats/state.rs` | Desktop chat cache, LRU eviction & streaming | Max 1 track per round |
| `crates/ui/src/rail.rs` | Sidebar layout, per-item signals & hover state | Max 1 track per round |
| `crates/sim/src/oracle.rs` | Universal invariant oracle (5.5k+ lines) | Max 1 DST track per round |
| `crates/sim/src/world.rs` | `SimWorld` topology, `SimClock`, `SimNet`, fakes | Max 1 DST track per round |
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
