#!/usr/bin/env python3
"""Zero-dependency WebAssembly binary export trimmer.

Parses a `.wasm` module and removes specified entries from Section 7 (Export
section), updating the export vector count and Section 7 LEB128 payload size
while leaving all other sections byte-for-byte intact.

Running this immediately before `wasm-opt -Oz --dce --remove-unused-module-elements`
lets Binaryen dead-strip unreachable feature gates (e.g., `nsh_feature_shader` /
`naga`, `nsh_feature_woff` / `wuff`, `nsh_feature_imagesize` / `imagesize`).
"""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path

WASM_MAGIC = b"\x00asm"
WASM_VERSION_1 = b"\x01\x00\x00\x00"
EXPORT_SECTION_ID = 7

DEFAULT_STRIP_EXPORTS = (
    "nsh_feature_shader",
    "nsh_feature_woff",
    "nsh_feature_imagesize",
)


def read_uleb128(buf: bytes | memoryview, pos: int) -> tuple[int, int]:
    result = 0
    shift = 0
    end = len(buf)
    while True:
        if pos >= end:
            raise ValueError(f"Truncated ULEB128 at byte offset {pos}")
        byte = buf[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if (byte & 0x80) == 0:
            return result, pos
        shift += 7
        if shift > 35:
            raise ValueError(f"Oversized ULEB128 at byte offset {pos}")


def encode_uleb128(value: int) -> bytes:
    if value < 0:
        raise ValueError(f"ULEB128 requires non-negative integer, got {value}")
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value != 0:
            byte |= 0x80
        out.append(byte)
        if value == 0:
            return bytes(out)


def trim_export_section(payload: bytes, strip_names: set[str]) -> tuple[bytes, list[str]]:
    count, pos = read_uleb128(payload, 0)
    kept: list[bytes] = []
    removed: list[str] = []

    for _ in range(count):
        entry_start = pos
        name_len, pos = read_uleb128(payload, pos)
        name_end = pos + name_len
        if name_end > len(payload):
            raise ValueError("Truncated export name in Section 7")
        name = payload[pos:name_end].decode("utf-8")
        pos = name_end
        if pos >= len(payload):
            raise ValueError("Truncated export kind in Section 7")
        _kind = payload[pos]
        pos += 1
        _index, pos = read_uleb128(payload, pos)

        if name in strip_names:
            removed.append(name)
        else:
            kept.append(payload[entry_start:pos])

    if pos != len(payload):
        raise ValueError(
            f"Trailing {len(payload) - pos} unexpected bytes in Export section"
        )

    new_payload = encode_uleb128(len(kept)) + b"".join(kept)
    return new_payload, removed


def trim_wasm_bytes(data: bytes, strip_names: set[str]) -> tuple[bytes, list[str]]:
    if len(data) < 8 or data[:4] != WASM_MAGIC or data[4:8] != WASM_VERSION_1:
        raise ValueError("Input is not a valid WebAssembly v1 binary module")

    out = bytearray(data[:8])
    pos = 8
    total = len(data)
    removed_all: list[str] = []

    while pos < total:
        sec_start = pos
        sec_id = data[pos]
        pos += 1
        sec_size, payload_start = read_uleb128(data, pos)
        payload_end = payload_start + sec_size
        if payload_end > total:
            raise ValueError(
                f"Section {sec_id} at offset {sec_start} extends past EOF"
            )

        if sec_id == EXPORT_SECTION_ID:
            new_payload, removed = trim_export_section(
                data[payload_start:payload_end], strip_names
            )
            removed_all.extend(removed)
            out.append(EXPORT_SECTION_ID)
            out.extend(encode_uleb128(len(new_payload)))
            out.extend(new_payload)
        else:
            out.extend(data[sec_start:payload_end])

        pos = payload_end

    return bytes(out), removed_all


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Strip unused export entries from a WebAssembly binary."
    )
    parser.add_argument("wasm_path", type=Path, help="Path to the .wasm binary")
    parser.add_argument(
        "--strip",
        action="append",
        dest="strip",
        help="Export name to strip (repeatable; defaults to unused nsh_feature_* gates)",
    )
    args = parser.parse_args(argv)

    wasm_path: Path = args.wasm_path
    if not wasm_path.is_file():
        print(f"ERROR: wasm file not found: {wasm_path}", file=sys.stderr)
        return 1

    strip_names = set(args.strip) if args.strip else set(DEFAULT_STRIP_EXPORTS)
    original = wasm_path.read_bytes()
    trimmed, removed = trim_wasm_bytes(original, strip_names)

    if trimmed != original:
        tmp_path = wasm_path.with_suffix(wasm_path.suffix + ".trim.tmp")
        tmp_path.write_bytes(trimmed)
        os.replace(tmp_path, wasm_path)

    print(
        f"trim-wasm-exports: {wasm_path} removed={removed} "
        f"({len(original):,} B -> {len(trimmed):,} B)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
