#!/usr/bin/env python3
"""Run the sim-release DST regression/coverage gates and verify cross-arch digest parity."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import tempfile
from typing import Any

DIGEST_SCHEMA_VERSION = 1
_HEX_DIGEST_RE = re.compile(r"^0x[0-9a-fA-F]{16}$")
_REQUIRED_PHASES = ("fuzz", "corpus", "gate_a", "gate_b")


def _strict_nonneg_int(value: Any, field: str, source: str) -> int:
    if type(value) is not int or value < 0:
        raise ValueError(f"{source}: expected non-negative int for {field!r}, got {value!r}")
    return value


def _strict_digest(value: Any, source: str) -> str:
    if not isinstance(value, str) or not _HEX_DIGEST_RE.match(value):
        raise ValueError(f"{source}: invalid 64-bit hex digest {value!r}")
    return value.lower()


def _load_json_dict(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise FileNotFoundError(f"Missing required report file: {path}")
    raw = path.read_text(encoding="utf-8")
    data = json.loads(raw)
    if not isinstance(data, dict):
        raise ValueError(f"{path}: expected JSON object root")
    return data


def _extract_seed_rows(report_path: Path, phase: str) -> list[dict[str, Any]]:
    data = _load_json_dict(report_path)
    source = f"{report_path} ({phase})"
    if phase == "fuzz":
        if data.get("passed") is not True:
            raise ValueError(f"{source}: fuzz report did not pass")
        items = data.get("targets")
        name_key = "target"
    else:
        if _strict_nonneg_int(data.get("failed"), "failed", source) != 0:
            raise ValueError(f"{source}: report contains failed seeds")
        if _strict_nonneg_int(data.get("timed_out"), "timed_out", source) != 0:
            raise ValueError(f"{source}: report contains timed-out seeds")
        items = data.get("successful_seeds")
        name_key = "scenario"

    if not isinstance(items, list) or not items:
        raise ValueError(f"{source}: expected non-empty seed digest list")

    dedup: dict[tuple[str, int, int], str] = {}
    for idx, entry in enumerate(items):
        if not isinstance(entry, dict):
            raise ValueError(f"{source}[{idx}]: expected object")
        name = entry.get(name_key)
        if not isinstance(name, str) or not name.strip():
            raise ValueError(f"{source}[{idx}]: missing non-empty {name_key!r}")
        seed = _strict_nonneg_int(entry.get("seed"), "seed", f"{source}[{idx}]")
        ops = _strict_nonneg_int(entry.get("ops"), "ops", f"{source}[{idx}]")
        digest = _strict_digest(entry.get("digest"), f"{source}[{idx}]")
        key = (name, seed, ops)
        prev = dedup.get(key)
        if prev is not None and prev != digest:
            raise ValueError(
                f"{source}: duplicate key {key} has conflicting digests ({prev} vs {digest})"
            )
        dedup[key] = digest

    return [
        {name_key: name, "seed": seed, "ops": ops, "digest": digest}
        for (name, seed, ops), digest in sorted(dedup.items())
    ]


def build_digest_manifest(artifacts: Path, arch_label: str) -> dict[str, Any]:
    phase_files = {
        "fuzz": artifacts / "fuzz.json",
        "corpus": artifacts / "corpus.json",
        "gate_a": artifacts / "gate-a.json",
        "gate_b": artifacts / "gate-b.json",
    }
    phases: dict[str, list[dict[str, Any]]] = {}
    for phase in _REQUIRED_PHASES:
        phases[phase] = _extract_seed_rows(phase_files[phase], phase)
    return {
        "schema_version": DIGEST_SCHEMA_VERSION,
        "arch": arch_label,
        "phases": phases,
    }


def _validate_manifest(path: Path) -> tuple[str, dict[str, dict[tuple[str, int, int], str]]]:
    data = _load_json_dict(path)
    source = str(path)
    schema = data.get("schema_version")
    if type(schema) is not int or schema != DIGEST_SCHEMA_VERSION:
        raise ValueError(
            f"{source}: unsupported schema_version {schema!r} (expected {DIGEST_SCHEMA_VERSION})"
        )
    arch = data.get("arch")
    if not isinstance(arch, str) or not arch.strip():
        raise ValueError(f"{source}: missing non-empty 'arch' label")
    phases_raw = data.get("phases")
    if not isinstance(phases_raw, dict):
        raise ValueError(f"{source}: missing 'phases' object")

    normalized: dict[str, dict[tuple[str, int, int], str]] = {}
    for phase in _REQUIRED_PHASES:
        rows = phases_raw.get(phase)
        if not isinstance(rows, list) or not rows:
            raise ValueError(f"{source}: phase {phase!r} must be a non-empty list")
        name_key = "target" if phase == "fuzz" else "scenario"
        mapping: dict[tuple[str, int, int], str] = {}
        for idx, entry in enumerate(rows):
            if not isinstance(entry, dict):
                raise ValueError(f"{source}:{phase}[{idx}]: expected object")
            name = entry.get(name_key)
            if not isinstance(name, str) or not name.strip():
                raise ValueError(f"{source}:{phase}[{idx}]: missing non-empty {name_key!r}")
            seed = _strict_nonneg_int(entry.get("seed"), "seed", f"{source}:{phase}[{idx}]")
            ops = _strict_nonneg_int(entry.get("ops"), "ops", f"{source}:{phase}[{idx}]")
            digest = _strict_digest(entry.get("digest"), f"{source}:{phase}[{idx}]")
            key = (name, seed, ops)
            if key in mapping:
                raise ValueError(f"{source}:{phase}: duplicate entry for {key}")
            mapping[key] = digest
        normalized[phase] = mapping
    return arch.strip(), normalized


def _collect_manifest_paths(inputs: list[str]) -> list[Path]:
    paths: list[Path] = []
    for raw in inputs:
        p = Path(raw)
        if p.is_dir():
            found = sorted(child for child in p.rglob("*.json") if child.is_file())
            if not found:
                raise FileNotFoundError(f"No *.json digest manifests found under directory: {p}")
            paths.extend(found)
        elif p.is_file():
            paths.append(p)
        else:
            raise FileNotFoundError(f"Digest manifest path does not exist: {p}")
    return paths


def compare_digest_manifests(inputs: list[str], min_manifests: int = 2) -> int:
    if type(min_manifests) is not int or min_manifests < 2:
        raise ValueError(f"--min-manifests must be an integer >= 2, got {min_manifests!r}")
    manifest_paths = _collect_manifest_paths(inputs)
    if len(manifest_paths) < min_manifests:
        print(
            f"[dst-parity] FAIL: found {len(manifest_paths)} manifest(s), "
            f"need at least {min_manifests}",
            file=sys.stderr,
        )
        return 1

    loaded: list[tuple[str, Path, dict[str, dict[tuple[str, int, int], str]]]] = []
    seen_arches: set[str] = set()
    for path in manifest_paths:
        arch, phases = _validate_manifest(path)
        if arch in seen_arches:
            print(
                f"[dst-parity] FAIL: duplicate architecture manifest label {arch!r} ({path})",
                file=sys.stderr,
            )
            return 1
        seen_arches.add(arch)
        loaded.append((arch, path, phases))

    ref_arch, _ref_path, ref_phases = loaded[0]
    mismatches: list[str] = []
    for arch, _path, phases in loaded[1:]:
        for phase in _REQUIRED_PHASES:
            ref_map = ref_phases[phase]
            cur_map = phases[phase]
            all_keys = sorted(set(ref_map.keys()) | set(cur_map.keys()))
            for key in all_keys:
                name, seed, ops = key
                ref_d = ref_map.get(key)
                cur_d = cur_map.get(key)
                if ref_d != cur_d:
                    mismatches.append(
                        f"phase={phase} name={name} seed={seed} ops={ops}: "
                        f"{ref_arch}={ref_d or 'MISSING'} vs {arch}={cur_d or 'MISSING'}"
                    )

    if mismatches:
        print(
            f"[dst-parity] FAIL: {len(mismatches)} cross-arch digest divergence(s) "
            f"across {len(loaded)} architectures ({', '.join(a for a, _, _ in loaded)}):",
            file=sys.stderr,
        )
        for line in mismatches[:50]:
            print(f"  - {line}", file=sys.stderr)
        if len(mismatches) > 50:
            print(f"  ... and {len(mismatches) - 50} more", file=sys.stderr)
        return 1

    phase_counts = ", ".join(f"{phase}={len(ref_phases[phase])}" for phase in _REQUIRED_PHASES)
    arch_list = ", ".join(arch for arch, _, _ in loaded)
    print(
        f"[dst-parity] PASS: 100% fixed-seed digest parity across {len(loaded)} "
        f"architectures [{arch_list}] ({phase_counts})",
        flush=True,
    )
    return 0


def _default_jobs() -> int:
    return min(4, max(1, os.cpu_count() or 2))


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run Canban sim-release DST gates or verify cross-arch fixed-seed digest parity."
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=None,
        help=(
            "Maximum parallel worker jobs for corpus/gate_a/gate_b "
            "(default: min(4, max(1, os.cpu_count() or 2)))."
        ),
    )
    parser.add_argument(
        "--digest-out",
        type=Path,
        default=None,
        help="Optional path to write canonical fixed-seed digest manifest JSON after DST gates pass.",
    )
    parser.add_argument(
        "--arch-label",
        default=f"{platform.system().lower()}-{platform.machine().lower()}",
        help="Architecture label recorded in --digest-out manifest (e.g. linux-x86_64, linux-aarch64, macos-arm64).",
    )
    parser.add_argument(
        "--compare-digests",
        nargs="+",
        default=None,
        metavar="PATH",
        help="Compare canonical digest manifest JSON files/directories across architectures and fail on any drift.",
    )
    parser.add_argument(
        "--min-manifests",
        type=int,
        default=2,
        help="Minimum number of distinct architecture manifests required by --compare-digests (default: 2).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.compare_digests is not None:
        try:
            return compare_digest_manifests(args.compare_digests, min_manifests=args.min_manifests)
        except Exception as exc:
            print(f"[dst-parity] ERROR: {exc}", file=sys.stderr)
            return 1

    if args.jobs is not None and args.jobs < 1:
        print(f"[dst-ci] ERROR: --jobs must be >= 1, got {args.jobs}", file=sys.stderr)
        return 1
    jobs = str(args.jobs if args.jobs is not None else _default_jobs())

    artifacts = Path(".local/sim-failures").resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="canban-dst-ci-") as temp:
        isolated = Path(temp)
        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(("HC_", "CANBAN_"))
        }
        env.update(
            CANBAN_HOME=str(isolated / "canban"),
            CANBAN_UPDATES_DISABLED="1",
            CANBAN_GH_BIN="/usr/bin/false",
            HC_SESSION="canban-dst-ci",
            HC_SOCKET=str(isolated / "hc.sock"),
            XDG_CONFIG_HOME=str(isolated / "config"),
            XDG_DATA_HOME=str(isolated / "data"),
            XDG_STATE_HOME=str(isolated / "state"),
        )
        command = [
            "cargo", "run", "--profile", "sim-release", "--locked", "-p", "canban-sim", "--bin", "canban-sim", "--",
        ]

        def run(*cmd_args: str, seed_timeout: int = 60) -> None:
            subprocess.run(
                [
                    *command,
                    *cmd_args,
                    "--seed-timeout",
                    str(seed_timeout),
                    "--trace-dir",
                    str(artifacts),
                ],
                env=env,
                check=True,
            )

        def run_raw(*cmd_args: str, expect_nonzero: bool = False) -> None:
            proc = subprocess.run(
                [*command, *cmd_args],
                env=env,
                check=not expect_nonzero,
            )
            if expect_nonzero and proc.returncode == 0:
                raise RuntimeError(
                    f"Expected non-zero exit for {' '.join(cmd_args)}, got 0"
                )

        run_raw("fuzz", "--smoke", "--report-json", str(artifacts / "fuzz.json"))
        run_raw("canary", expect_nonzero=True)
        run(
            "corpus",
            "--jobs",
            jobs,
            "--report-json",
            str(artifacts / "corpus.json"),
            seed_timeout=120,
        )
        run(
            "run",
            "--seed",
            "2026",
            "--seeds",
            "1",
            "--jobs",
            jobs,
            "--assert-coverage",
            "--report-json",
            str(artifacts / "gate-a.json"),
            seed_timeout=60,
        )
        run(
            "random",
            "--scenario",
            "chaos",
            "--seeds",
            "12",
            "--jobs",
            jobs,
            "--master-seed",
            "2026",
            "--assert-coverage",
            "--report-json",
            str(artifacts / "gate-b.json"),
            seed_timeout=60,
        )

    if args.digest_out is not None:
        manifest = build_digest_manifest(artifacts, args.arch_label)
        args.digest_out.parent.mkdir(parents=True, exist_ok=True)
        args.digest_out.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        counts = ", ".join(f"{p}={len(manifest['phases'][p])}" for p in _REQUIRED_PHASES)
        print(
            f"[dst-ci] Wrote fixed-seed digest manifest for {args.arch_label} -> {args.digest_out} ({counts})",
            flush=True,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
