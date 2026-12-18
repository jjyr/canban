#!/usr/bin/env python3
"""Spec-safe JavaScript minifier (comment & whitespace stripper) and Brotli
pre-compressor for `crates/web/assets/nsh.js`.

Zero external dependencies: uses a lexer-aware JavaScript scanner that preserves
single/double-quoted strings, nested template literals (`...${...}...`), and
regular expression literals (`/pattern/flags`) without identifier mangling or
newline deletion (preserving Automatic Semicolon Insertion).
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC_JS = ROOT / "crates/web/assets/nsh.js"
OUT_MIN_JS = ROOT / "crates/web/assets/nsh.min.js"
OUT_MIN_BR = ROOT / "crates/web/assets/nsh.min.js.br"

REGEX_PRECEDING_KEYWORDS = frozenset(
    {
        "return",
        "throw",
        "case",
        "delete",
        "void",
        "typeof",
        "yield",
        "await",
        "in",
        "instanceof",
        "new",
        "of",
        "else",
        "do",
        "export",
        "default",
    }
)

CONTROL_PAREN_KEYWORDS = frozenset({"if", "while", "for", "with"})

IDENT_START = frozenset(
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_$"
)
IDENT_CONT = IDENT_START | frozenset("0123456789")


def is_ident_start(ch: str) -> bool:
    return ch in IDENT_START or ord(ch) >= 128


def is_ident_cont(ch: str) -> bool:
    return ch in IDENT_CONT or ord(ch) >= 128


def minify_js(source: str) -> str:
    """Lexer-aware JS comment & safe whitespace stripper preserving template
    literal contents verbatim (including multiline template indentation)."""
    n = len(source)
    i = 0
    # Emit list of (text, is_literal) tuples so we only trim whitespace outside literals.
    parts: list[tuple[str, bool]] = []

    tpl_brace_stack: list[int] = []
    expect_regex = True
    last_keyword: str | None = None
    paren_is_control: list[bool] = []
    last_sig_char = ""

    def emit_code(text: str) -> None:
        if text:
            parts.append((text, False))

    def emit_lit(text: str) -> None:
        if text:
            parts.append((text, True))

    def read_template_chunk(start: int) -> tuple[int, bool]:
        idx = start
        buf: list[str] = []
        while idx < n:
            ch = source[idx]
            if ch == "\\":
                buf.append(ch)
                idx += 1
                if idx < n:
                    buf.append(source[idx])
                    idx += 1
                continue
            if ch == "`":
                buf.append(ch)
                idx += 1
                emit_lit("".join(buf))
                return idx, False
            if ch == "$" and idx + 1 < n and source[idx + 1] == "{":
                buf.append("${")
                idx += 2
                emit_lit("".join(buf))
                return idx, True
            buf.append(ch)
            idx += 1
        emit_lit("".join(buf))
        return idx, False

    while i < n:
        ch = source[i]

        if ch == "\r":
            if i + 1 < n and source[i + 1] == "\n":
                i += 2
            else:
                i += 1
            emit_code("\n")
            continue
        if ch == "\n":
            i += 1
            emit_code("\n")
            continue

        if ch in (" ", "\t", "\f", "\v"):
            while i < n and source[i] in (" ", "\t", "\f", "\v"):
                i += 1
            emit_code(" ")
            continue

        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            i += 2
            while i < n and source[i] not in ("\n", "\r"):
                i += 1
            continue

        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            i += 2
            has_newline = False
            while i + 1 < n and not (source[i] == "*" and source[i + 1] == "/"):
                if source[i] in ("\n", "\r"):
                    has_newline = True
                i += 1
            i = i + 2 if i + 1 < n else n
            emit_code("\n" if has_newline else " ")
            continue

        if ch in ("'", '"'):
            quote = ch
            start = i
            i += 1
            while i < n:
                c = source[i]
                if c == "\\":
                    i += 2
                    continue
                if c == quote:
                    i += 1
                    break
                i += 1
            emit_lit(source[start:i])
            expect_regex = False
            last_keyword = None
            last_sig_char = quote
            continue

        if ch == "`":
            emit_lit("`")
            i += 1
            i, entered_expr = read_template_chunk(i)
            if entered_expr:
                tpl_brace_stack.append(1)
                expect_regex = True
                last_keyword = None
                last_sig_char = "{"
            else:
                expect_regex = False
                last_keyword = None
                last_sig_char = "`"
            continue

        if ch == "/" and expect_regex:
            start = i
            i += 1
            in_class = False
            while i < n:
                c = source[i]
                if c == "\\":
                    i += 2
                    continue
                if c == "[":
                    in_class = True
                    i += 1
                    continue
                if c == "]" and in_class:
                    in_class = False
                    i += 1
                    continue
                if c == "/" and not in_class:
                    i += 1
                    break
                if c in ("\n", "\r"):
                    break
                i += 1
            while i < n and source[i].isalpha():
                i += 1
            emit_lit(source[start:i])
            expect_regex = False
            last_keyword = None
            last_sig_char = "/"
            continue

        if is_ident_start(ch):
            start = i
            i += 1
            while i < n and is_ident_cont(source[i]):
                i += 1
            word = source[start:i]
            emit_code(word)
            is_prop = last_sig_char == "."
            expect_regex = (not is_prop) and (word in REGEX_PRECEDING_KEYWORDS)
            last_keyword = None if is_prop else word
            last_sig_char = word[-1]
            continue

        if ch.isdigit() or (ch == "." and i + 1 < n and source[i + 1].isdigit()):
            start = i
            i += 1
            while i < n and (
                source[i].isalnum()
                or source[i] in ("_", ".")
                or (source[i] in ("+", "-") and source[i - 1] in ("e", "E"))
            ):
                i += 1
            num = source[start:i]
            emit_code(num)
            expect_regex = False
            last_keyword = None
            last_sig_char = num[-1]
            continue

        if ch == "{":
            if tpl_brace_stack:
                tpl_brace_stack[-1] += 1
            emit_code("{")
            i += 1
            expect_regex = True
            last_keyword = None
            last_sig_char = "{"
            continue

        if ch == "}":
            if tpl_brace_stack:
                tpl_brace_stack[-1] -= 1
                if tpl_brace_stack[-1] == 0:
                    tpl_brace_stack.pop()
                    emit_lit("}")
                    i += 1
                    i, entered_expr = read_template_chunk(i)
                    if entered_expr:
                        tpl_brace_stack.append(1)
                        expect_regex = True
                        last_keyword = None
                        last_sig_char = "{"
                    else:
                        expect_regex = False
                        last_keyword = None
                        last_sig_char = "`"
                    continue
            emit_code("}")
            i += 1
            expect_regex = True
            last_keyword = None
            last_sig_char = "}"
            continue

        if ch == "(":
            paren_is_control.append(last_keyword in CONTROL_PAREN_KEYWORDS)
            emit_code("(")
            i += 1
            expect_regex = True
            last_keyword = None
            last_sig_char = "("
            continue

        if ch == ")":
            is_ctrl = paren_is_control.pop() if paren_is_control else False
            emit_code(")")
            i += 1
            expect_regex = is_ctrl
            last_keyword = None
            last_sig_char = ")"
            continue

        if ch == "]":
            emit_code("]")
            i += 1
            expect_regex = False
            last_keyword = None
            last_sig_char = "]"
            continue

        if ch in ("+", "-") and i + 1 < n and source[i + 1] == ch:
            op = source[i : i + 2]
            emit_code(op)
            i += 2
            expect_regex = False
            last_keyword = None
            last_sig_char = ch
            continue

        emit_code(ch)
        i += 1
        expect_regex = ch != "."
        last_keyword = None
        last_sig_char = ch

    # Collapse redundant spaces and blank lines in non-literal tokens only.
    # Safe punctuation where adjacent spaces can be removed without changing JS semantics:
    # We must keep a space between two identifier/number chars, or `+ +` / `- -` / `/ *` / `/ /`.
    def needs_space(prev: str, nxt: str) -> bool:
        if not prev or not nxt:
            return False
        a = prev[-1]
        b = nxt[0]
        if (is_ident_cont(a) or a in ("#",)) and (is_ident_cont(b) or b in ("#",)):
            return True
        if a == "+" and b == "+":
            return True
        if a == "-" and b == "-":
            return True
        if a == "/" and b in ("/", "*"):
            return True
        if a == "<" and b == "!":
            return True
        if a == "-" and b == ">":
            return True
        # Keep space between `?` and `.` (e.g. `a ? .5 : 1` must not become `a?.5:1`)
        if a == "?" and b == ".":
            return True
        # Keep space between number and `.` (e.g. `1 .toString()` if ever present)
        if a.isdigit() and b == ".":
            return True
        return False

    tokens: list[tuple[str, bool]] = []
    pending_space = False
    pending_newline = False
    for text, is_lit in parts:
        if not is_lit and text == " ":
            pending_space = True
            continue
        if not is_lit and text == "\n":
            pending_newline = True
            pending_space = False
            continue

        if pending_newline:
            if tokens:
                tokens.append(("\n", False))
            pending_newline = False
            pending_space = False
        elif pending_space:
            if tokens and needs_space(tokens[-1][0], text):
                tokens.append((" ", False))
            pending_space = False

        tokens.append((text, is_lit))

    result = "".join(t for t, _ in tokens)
    if result and not result.endswith("\n"):
        result += "\n"
    return result


def main() -> int:
    if not SRC_JS.is_file():
        print(f"ERROR: missing source file {SRC_JS}", file=sys.stderr)
        return 1

    raw = SRC_JS.read_text(encoding="utf-8")
    minified = minify_js(raw)
    OUT_MIN_JS.write_text(minified, encoding="utf-8")

    node_bin = shutil.which("node")
    if node_bin is None:
        print("ERROR: `node` not found in PATH; cannot validate JS syntax", file=sys.stderr)
        return 1

    check = subprocess.run(
        [node_bin, "--check", str(OUT_MIN_JS)],
        capture_output=True,
        text=True,
    )
    if check.returncode != 0:
        print(f"ERROR: node --check failed on {OUT_MIN_JS}:", file=sys.stderr)
        print(check.stderr, file=sys.stderr)
        return check.returncode

    brotli_bin = shutil.which("brotli")
    if brotli_bin is None:
        print("ERROR: `brotli` not found in PATH; cannot precompress nsh.min.js", file=sys.stderr)
        return 1

    br_res = subprocess.run(
        [brotli_bin, "-f", "-q", "11", "-o", str(OUT_MIN_BR), str(OUT_MIN_JS)],
        capture_output=True,
        text=True,
    )
    if br_res.returncode != 0:
        print(f"ERROR: brotli failed: {br_res.stderr}", file=sys.stderr)
        return br_res.returncode

    raw_bytes = SRC_JS.stat().st_size
    min_bytes = OUT_MIN_JS.stat().st_size
    br_bytes = OUT_MIN_BR.stat().st_size
    print(
        f"nsh.js: {raw_bytes:,} B -> nsh.min.js: {min_bytes:,} B "
        f"({min_bytes / 1024:.1f} KiB, -{(1 - min_bytes / raw_bytes) * 100:.1f}%) "
        f"-> nsh.min.js.br: {br_bytes:,} B ({br_bytes / 1024:.1f} KiB)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
