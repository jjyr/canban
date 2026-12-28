#!/usr/bin/env python3
"""Mechanical UI-consistency lint guardrail for `crates/ui/src`.

Enforces:
1. Zero hardcoded `Color::rgb` / `Color::rgba` / `Color::hex` literals in `crates/ui/src`.
2. Zero new raw `.rounded(px(<numeric>))` calls beyond the per-file shrinking baseline
   (`scripts/ui-lint-baseline.json`). Use `RADIUS_SM` / `RADIUS_MD` / `RADIUS` tokens instead.
3. Zero new `.border_width(` or `.border_1()` drift beyond the per-file shrinking baseline
   to protect flat 1px hairline hierarchy.
4. Zero explicit button handlers (`action`, `compact_action`, `chrome_button`,
   `chrome_button_disabled`, `icon_button`, `.on_press`, `.on_press_down`) whose body bumps
   `draft_submit.<field>.update(...)` (such as `draft_submit.task_submit` or
   `draft_submit.card_submit`). Explicit buttons must call form submit helpers directly instead
   of routing through global keyboard/command-palette intent signals.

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
RE_BUTTON_HANDLER = re.compile(
    r"(?P<name>(?:\b(?:action|compact_action|chrome_button|chrome_button_disabled|icon_button)|\.on_press(?:_down)?))\s*\("
)
RE_DRAFT_SUBMIT_UPDATE = re.compile(
    r"\bdraft_submit\.(?:"
    r"(?!editor_focus\b)[A-Za-z_][A-Za-z0-9_]*\s*\.update"
    r"|[A-Za-z0-9_]*_submit\s*\.(?:update|set|try_set)"
    r")\s*\("
)
RE_CHAR_LITERAL = re.compile(
    r"b?'(?:\\(?:[nrt\\'\"0]|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\})|[^'\\\n])'"
)


def strip_comments_and_strings(text: str) -> str:
    """Replace Rust comments and string/char literals with spaces, preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)
    block_depth = 0
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if block_depth > 0:
            if ch == "/" and nxt == "*":
                block_depth += 1
                out.append("  ")
                i += 2
            elif ch == "*" and nxt == "/":
                block_depth -= 1
                out.append("  ")
                i += 2
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
            continue
        if ch == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and nxt == "*":
            block_depth = 1
            out.append("  ")
            i += 2
            continue
        # Raw string literal: r"...", r#"..."#, br#"..."#
        if (ch == "r" or (ch == "b" and nxt == "r")) and (
            i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")
        ):
            j = i + (2 if ch == "b" else 1)
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                out.append(" " * (j - i + 1))
                i = j + 1
                closing = '"' + ("#" * hashes)
                end_idx = text.find(closing, i)
                if end_idx == -1:
                    end_idx = n
                else:
                    end_idx += len(closing)
                for k in range(i, end_idx):
                    out.append("\n" if text[k] == "\n" else " ")
                i = end_idx
                continue
        # Char / byte-char literal: 'c', '\'', '\\', '\xNN', '\u{...}', b'...'
        # (never matches Rust lifetimes like 'a or 'static).
        if (ch == "'" or (ch == "b" and nxt == "'")) and (
            ch == "'" or i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")
        ):
            cm = RE_CHAR_LITERAL.match(text, i)
            if cm is not None:
                out.append(" " * (cm.end() - i))
                i = cm.end()
                continue
        if ch == '"':
            out.append(" ")
            i += 1
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    out.append("\n" if text[i + 1] == "\n" else "  ")
                    i += 2
                    continue
                if c == '"':
                    out.append(" ")
                    i += 1
                    break
                out.append("\n" if c == "\n" else " ")
                i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def find_matching_paren(text: str, open_idx: int) -> int:
    """Return index of matching ')' for '(' at open_idx, or -1 if unmatched."""
    depth = 0
    for idx in range(open_idx, len(text)):
        c = text[idx]
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
            if depth == 0:
                return idx
    return -1


def scan_button_draft_submit_violations(text: str) -> list[tuple[int, str, str]]:
    """Detect explicit button handlers whose multiline argument body bumps draft_submit.<field>.update(...)."""
    cleaned = strip_comments_and_strings(text)
    violations: list[tuple[int, str, str]] = []
    seen_spans: set[tuple[int, str]] = set()
    for m in RE_BUTTON_HANDLER.finditer(cleaned):
        # Skip function declarations like `fn action(...)`.
        prefix = cleaned[max(0, m.start() - 16) : m.start()].rstrip()
        if prefix.endswith("fn"):
            continue
        open_idx = m.end() - 1
        close_idx = find_matching_paren(cleaned, open_idx)
        if close_idx == -1:
            continue
        body = cleaned[open_idx : close_idx + 1]
        for sub in RE_DRAFT_SUBMIT_UPDATE.finditer(body):
            abs_pos = open_idx + sub.start()
            line_no = cleaned.count("\n", 0, abs_pos) + 1
            expr = sub.group(0).rstrip("(").strip()
            key = (line_no, expr)
            if key in seen_spans:
                continue
            seen_spans.add(key)
            violations.append((line_no, m.group("name").lstrip("."), expr))
    return violations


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
    button_submit_violations: list[tuple[str, int, str, str]] = []
    for rs_file in sorted(UI_SRC.rglob("*.rs")):
        rel = rs_file.relative_to(ROOT).as_posix()
        for line_no, handler_name, expr in scan_button_draft_submit_violations(
            rs_file.read_text(encoding="utf-8")
        ):
            button_submit_violations.append((rel, line_no, handler_name, expr))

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

    for rel, line_no, handler_name, expr in button_submit_violations:
        failures.append(
            f"{rel}:{line_no}: explicit button handler `{handler_name}(...)` must not bump "
            f"`{expr}(...)` (call the form submit helper directly instead of routing through "
            "global draft_submit intent)"
        )

    if failures:
        print("UI consistency lint failed:", file=sys.stderr)
        for line in failures:
            print(f"  - {line}", file=sys.stderr)
        return 1

    print(
        f"UI consistency lint passed ({len(current)} files scanned, "
        f"0 hardcoded colors, 0 button draft_submit bumps, 0 budget regressions)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
