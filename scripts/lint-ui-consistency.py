#!/usr/bin/env python3
"""Mechanical UI-consistency lint guardrail for `crates/ui/src`.

Enforces:
1. Zero hardcoded `Color::rgb` / `Color::rgba` / `Color::hex` literals in `crates/ui/src`.
2. Zero new raw `.rounded(px(<numeric>))` calls beyond the per-file shrinking baseline
   (`scripts/ui-lint-baseline.json`). Use `RADIUS_SM` / `RADIUS_MD` / `RADIUS` tokens instead.
3. Zero new `.border_width(` or `.border_1()` drift beyond the per-file shrinking baseline
   to protect flat 1px hairline hierarchy.

Run `--update-baseline` after reducing violations to ratchet budgets downward.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
UI_SRC = ROOT / "crates" / "ui" / "src"
BASELINE_PATH = ROOT / "scripts" / "ui-lint-baseline.json"

RE_HARDCODED_COLOR = re.compile(r"\bColor::(?:rgb|rgba|hex)\s*\(")
RE_RAW_ROUNDED = re.compile(r"\.rounded\(\s*px\(\s*[0-9]+(?:\.[0-9]*)?\s*\)\s*\)")
RE_BORDER_WIDTH = re.compile(r"\.border_width\s*\(")
RE_BORDER_1 = re.compile(r"\.border_1\s*\(\s*\)")


def strip_line_comment(line: str) -> str:
    idx = line.find("//")
    return line if idx == -1 else line[:idx]


def scan_file(path: Path) -> dict[str, int]:
    hardcoded_color = 0
    raw_rounded = 0
    border_width = 0
    border_1 = 0
    in_block_comment = False
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line
        if in_block_comment:
            end = line.find("*/")
            if end == -1:
                continue
            line = line[end + 2 :]
            in_block_comment = False
        while "/*" in line:
            start = line.find("/*")
            end = line.find("*/", start + 2)
            if end == -1:
                line = line[:start]
                in_block_comment = True
                break
            line = line[:start] + line[end + 2 :]
        code = strip_line_comment(line)
        hardcoded_color += len(RE_HARDCODED_COLOR.findall(code))
        raw_rounded += len(RE_RAW_ROUNDED.findall(code))
        border_width += len(RE_BORDER_WIDTH.findall(code))
        border_1 += len(RE_BORDER_1.findall(code))
    return {
        "hardcoded_color": hardcoded_color,
        "raw_rounded": raw_rounded,
        "border_width": border_width,
        "border_1": border_1,
    }


def collect_metrics() -> dict[str, dict[str, int]]:
    metrics: dict[str, dict[str, int]] = {}
    for rs_file in sorted(UI_SRC.rglob("*.rs")):
        rel = rs_file.relative_to(ROOT).as_posix()
        metrics[rel] = scan_file(rs_file)
    return metrics


def main() -> int:
    parser = argparse.ArgumentParser(description="Canban UI consistency lint gate")
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="Write current per-file budgets to scripts/ui-lint-baseline.json",
    )
    args = parser.parse_args()

    if not UI_SRC.is_dir():
        print(f"error: missing UI source directory: {UI_SRC}", file=sys.stderr)
        return 2

    current = collect_metrics()

    if args.update_baseline:
        baseline = {
            "files": {
                rel: {
                    "raw_rounded": m["raw_rounded"],
                    "border_width": m["border_width"],
                    "border_1": m["border_1"],
                }
                for rel, m in current.items()
                if m["raw_rounded"] > 0 or m["border_width"] > 0 or m["border_1"] > 0
            }
        }
        BASELINE_PATH.write_text(
            json.dumps(baseline, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        print(f"Updated {BASELINE_PATH.relative_to(ROOT)} ({len(baseline['files'])} files tracked).")
        return 0

    if not BASELINE_PATH.is_file():
        print(
            f"error: missing baseline file {BASELINE_PATH.relative_to(ROOT)}; "
            "run with --update-baseline first",
            file=sys.stderr,
        )
        return 2

    baseline_data = json.loads(BASELINE_PATH.read_text(encoding="utf-8"))
    baseline_files: dict[str, dict[str, int]] = baseline_data.get("files", {})

    failures: list[str] = []
    for rel, m in current.items():
        if m["hardcoded_color"] > 0:
            failures.append(
                f"{rel}: found {m['hardcoded_color']} hardcoded Color::rgb/rgba/hex call(s) "
                "(must use canban_ui_kit::tokens::*)"
            )
        budget = baseline_files.get(rel, {})
        for metric, label in (
            ("raw_rounded", "raw `.rounded(px(<num>))` (use RADIUS_SM/RADIUS_MD/RADIUS)"),
            ("border_width", "raw `.border_width(...)`"),
            ("border_1", "`.border_1()` (prefer flat 1px hairline dividers / ui-kit primitives)"),
        ):
            allowed = int(budget.get(metric, 0))
            actual = m[metric]
            if actual > allowed:
                failures.append(
                    f"{rel}: {label} increased from baseline {allowed} to {actual} "
                    f"(+{actual - allowed})"
                )

    if failures:
        print("UI consistency lint failed:", file=sys.stderr)
        for line in failures:
            print(f"  - {line}", file=sys.stderr)
        return 1

    print(
        f"UI consistency lint passed ({len(current)} files scanned, "
        f"0 hardcoded colors, 0 budget regressions)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
