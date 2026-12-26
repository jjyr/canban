---
name: canban-red-team
description: >-
  Two-stage adversarial Red-Team gate for Canban covering Pre-Code Design
  (Architecture & Product Coherence + Apple-Level UX & Visual Review) and
  Pre-Merge Implementation & Visual Verification (code diff audit, rendered
  Light/Dark + Desktop/Mobile PNG inspection via `mise run ui-snap`, and DST /
  mechanical gates). Activate for non-trivial features, multi-module
  architecture changes, and any UI/UX changes.
---

# Canban Two-Stage Adversarial Red-Team (`canban-red-team`)

Lightweight, mandatory adversarial quality gate for non-trivial features, cross-crate architecture changes, and any UI/UX work in Canban.

## Scope & Separation from `canban-dst-loop`

- **`canban-red-team`** (this skill): General feature, architecture, and UI/UX two-stage adversarial gate — catches design drift, contract violations, and visual defects before code is written and before a branch merges.
- **`canban-dst-loop`** (`.agents/skills/canban-dst-loop/SKILL.md`): Multi-round autonomous Run-Observe-Harden loop for DST coverage, WAN resilience, sabotage proofs, Fresh Holdout chaos sweeps, and persistent rubric scoring.

Use `canban-red-team` for feature/UI/architecture PRs and branches; use `canban-dst-loop` for iterative DST and full-stack hardening campaigns. Never duplicate `canban-dst-loop` holdout machinery here.

---

## Stage 1 — Pre-Code Design Red-Team

Run before editing code on any non-trivial feature, multi-module change, or UI/UX change. Two independent read-only reviewers challenge the proposal against `AGENTS.md` and `docs/ui-architecture.md` and return concise **BLOCKING** vs **ADVISORY** findings. Do not start coding until all Stage 1 blockers are resolved.

### 1.1 Architecture & Product Coherence Red-Team (`rt-arch`)

Audit the design for:

- **Zero duplication & crate boundaries**: Reuse existing `canban-xxx` crates, `UiBackend` projections, RPCs, and `canban-ui-kit` primitives; keep `crates/ui-kit` strictly domain-free (zero domain, SQLite, or AppServer dependencies).
- **Core product & runtime invariants**:
  - No contradiction with Two-Layer Bot/Task orchestration or Workflow Engine semantics.
  - Keep `Snapshot` (`app.state`) bounded (paginated/on-demand RPCs for histories/timelines) and canonicalize external polls before diffing.
  - Keep mutation RPCs non-blocking: return a hydratable write receipt (with Card `revision`) and pair with optimistic UI projections.
  - Route all local CLI probing and child processes through `crates/exec` (never `std::process::Command::new`).
  - Keep all time/ID/fault boundaries deterministic and simulation-ready (injected `Clock`, `IdGen`, per-instance `Failpoints`, zero process-global mutable statics, zero stray wall-clock calls) and plan `crates/sim` coverage (scenarios, `chaos` ops, oracles).
- **Security, isolation & compatibility**:
  - Strict isolation: never touch `~/.canban`; redact secrets; preserve WASM isolation (`canban-web-app` must never pull `canban-bot-connector`).
  - Plan `DESKTOP_API` bumps (`crates/updater/src/lib.rs`) for any UI ↔ `AppServer` contract change and sequential `Document.schema` migrations (`crates/workflow-engine/src/migrations.rs`) for Workflow YAML changes.

### 1.2 Apple-Level UX & Visual Red-Team (`rt-visual-ux`)

Apply a **subtractive** design review — justify every pixel, control, and surface; cut anything redundant before writing code:

- **Element budgets**:
  - **At most 1 open drawer per pane**: Enforce mutual exclusion with `DisclosureState<K>` (`canban-ui-kit::disclosure_drawer`).
  - **2-line KPI cap**: Keep summary metrics compact (`KpiItem` / `kpi_strip`, max 2 lines per KPI item).
  - **2px semantic accent rail**: Use `accent_rail_row(Tone)` for status/attention emphasis with independent semantics (never overload one color or badge with stage, execution state, and attention).
- **Zero explanatory UI copy**: Strictly English-only. Show data, state, and actions directly — never render instructional sentences, rule explanations, or meta-captions explaining how a UI element works.
- **Flat hierarchy & token discipline**: Place lists, tables, and reports directly on the canvas separated by 1px `BORDER_SUBTLE` hairlines (`HairlineTable`, `ToolbarStrip`, `EmptyState`, `SplitActionButton`). Zero nested borders (never bordered boxes inside bordered boxes). Use `crates/ui-kit/src/tokens.rs` exclusively.
- **Unified chrome & Desktop + Mobile parity**: Preserve the unified 42pt top bar, narrow reactive `Memo` granularity (`batch(|| ...)`), reduced-motion compliance, and parity across Desktop NSH (`canban-ui`) and Mobile WebUI (`canban-web-app`, `>= 44×44px` touch targets, zero 390px overflow).

---

## Stage 2 — Pre-Merge Implementation & Visual Red-Team

Run on the finished branch diff before merging. Authors never self-certify.

### 2.1 Code Diff Audit

Inspect `git diff` against every hard rule:

- **Zero new unit tests**: Reject any newly added `#[test]` or `#[tokio::test]` anywhere in the workspace (backend, UI, CLI, or tooling) unless explicitly requested by the user.
- **Determinism & runtime safety**: Reject stray `SystemTime::now()` / `Utc::now()` / wall-clock sleeps in core runtime/sync crates, `std::process::Command::new`, and process-global mutable statics.
- **`canban-ui-kit` purity & UI consistency**: Confirm `crates/ui-kit` remains domain-free and `scripts/lint-ui-consistency.py` (run inside `mise run lint`) passes with zero hardcoded `Color::rgb`/`rgba`/`hex` literals and zero new raw `.rounded(px(...))`, `.border_width(`, or `.border_1()` drift. Ratchet `scripts/ui-lint-baseline.json` downward (`--update-baseline`) when violations are removed.
- **Copy & scope hygiene**: Verify all touched UI copy, docs, and skills are strictly English-only with zero explanatory UI prose and zero unrelated diff noise.

### 2.2 Visual PNG Loop (Mandatory for Any UI Change)

**Never review or approve UI changes from source code alone.**

1. Capture deterministic Light + Dark PNGs in an isolated temporary directory (never touching `~/.canban`):
   ```bash
   mise run ui-snap                                              # all Desktop + Mobile pages
   mise run ui-snap --page board,ui-kit-gallery --theme both     # scoped fast iteration
   ```
   Available pages: Desktop (`board`, `task-proof`, `diff-review`, `insights`, `workflow-studio`, `chats`, `ui-kit-gallery`) and Mobile (`mobile-diff`, `mobile-insights`).
2. **Inspect every affected rendered PNG via `read_file`** across **Light + Dark** and **Desktop + Mobile** variants:
   - Check contrast, alignment, spacing, clipping/truncation, flat hairline separation (no nested borders), 2px accent rail semantics, 2-line KPI cap, drawer mutual exclusion, and zero explanatory copy.
   - If any visual defect appears, fix it, re-run `mise run ui-snap`, and re-inspect the updated PNGs via `read_file` before approving.
3. For interactive flows (navigation, drawers, drag/drop, mutations, live streaming), also verify in an isolated `mise run dev` / `mise run dev-stop` instance.

### 2.3 DST & Mechanical Gates

Every branch must exit cleanly on all applicable gates before merge:

```bash
mise run check
mise run lint
# Run when crates/ui, crates/sync, or crates/web-app changed:
mise run lint-wasm
# Run when website/docs metadata changed:
mise run test-website
# Mandatory DST gates:
cargo run --locked -p canban-sim --bin canban-sim -- corpus --jobs 4 --seed-timeout 60
cargo run --locked -p canban-sim --bin canban-sim -- run --seeds 1 --assert-coverage --seed-timeout 60
cargo run --locked -p canban-sim --bin canban-sim -- random --scenario chaos --seeds 12 --jobs 4 --master-seed 2026 --assert-coverage
# Retained-test regression gate (no new unit tests):
mise run test
```

## Verdict Protocol

Each reviewer posts a structured verdict:

- **`APPROVED`**: Zero blocking findings; all Stage 1 design invariants or Stage 2 diff, PNG visual checks, and mechanical/DST gates verified.
- **`CHANGES_REQUESTED`**: Numbered list of blocking findings with exact file/line or PNG path references and concrete remediation criteria. Re-verify only the remediated items plus affected PNGs/gates.
