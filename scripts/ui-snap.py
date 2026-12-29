#!/usr/bin/env python3
"""
Orchestrator for `mise run ui-snap`: captures deterministic Light + Dark PNGs
for Canban Desktop (NSH offscreen GTK4/AppKit) and Mobile WebUI (Playwright).

Never touches `~/.canban`. Uses isolated temporary HOME/XDG directories and
auto-manages `gtk4-broadwayd` on a free local port on Linux with guaranteed cleanup.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

DESKTOP_PAGES = [
    "board",
    "task-proof",
    "diff-review",
    "workbench-notes",
    "insights",
    "workflow-studio",
    "chats",
    "ui-kit-gallery",
]
MOBILE_PAGES = [
    "mobile-card",
    "mobile-diff",
    "mobile-insights",
    "mobile-chat",
]
ALL_PAGES = DESKTOP_PAGES + MOBILE_PAGES


def pick_free_broadway_port() -> tuple[int, int]:
    """Return `(port, display_num)` where `port = 8080 + display_num` is free on 127.0.0.1."""
    for display_num in range(100, 900):
        port = 8080 + display_num
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                s.bind(("127.0.0.1", port))
                return port, display_num
            except OSError:
                continue
    raise RuntimeError("Could not find a free local TCP port for gtk4-broadwayd")


def wait_for_port(port: int, timeout_s: float = 5.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            if s.connect_ex(("127.0.0.1", port)) == 0:
                return
        time.sleep(0.05)
    raise RuntimeError(f"gtk4-broadwayd did not listen on 127.0.0.1:{port} within {timeout_s}s")


def isolated_env(sandbox_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    home = sandbox_dir / "home"
    xdg_config = sandbox_dir / "xdg_config"
    xdg_state = sandbox_dir / "xdg_state"
    xdg_cache = sandbox_dir / "xdg_cache"
    xdg_runtime = sandbox_dir / "xdg_runtime"
    for d in (home, xdg_config, xdg_state, xdg_cache, xdg_runtime):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(xdg_runtime, 0o700)
    env["HOME"] = str(home)
    env["XDG_CONFIG_HOME"] = str(xdg_config)
    env["XDG_STATE_HOME"] = str(xdg_state)
    env["XDG_CACHE_HOME"] = str(xdg_cache)
    env["XDG_RUNTIME_DIR"] = str(xdg_runtime)
    env["CANBAN_UPDATES_DISABLED"] = "1"
    env["CANBAN_GH_BIN"] = "/usr/bin/false"
    return env


def ensure_desktop_binary() -> Path:
    cmd = ["cargo", "build", "--locked", "-p", "canban-ui", "--example", "ui_snap"]
    subprocess.run(cmd, cwd=REPO_ROOT, check=True, stdout=sys.stderr)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    bin_path = target_dir / "debug" / "examples" / "ui_snap"
    if not bin_path.exists():
        raise RuntimeError(f"Expected ui_snap binary at {bin_path}")
    return bin_path


def ensure_web_wasm() -> Path:
    env = os.environ.copy()
    env["RUSTFLAGS"] = '--cfg getrandom_backend="custom" -C link-arg=-s'
    cmd = [
        "cargo",
        "build",
        "--profile",
        "wasm-release",
        "--locked",
        "-p",
        "canban-web-app",
        "--target",
        "wasm32-unknown-unknown",
    ]
    subprocess.run(cmd, cwd=REPO_ROOT, env=env, check=True, stdout=sys.stderr)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    wasm_path = target_dir / "wasm32-unknown-unknown" / "wasm-release" / "canban_web.wasm"
    if not wasm_path.exists():
        raise RuntimeError(f"Expected canban_web.wasm at {wasm_path}")
    return wasm_path


def run_desktop_snaps(
    bin_path: Path,
    pages: list[str],
    theme: str,
    out_dir: Path,
    sandbox_dir: Path,
    fixture_dump: Path | None,
) -> list[dict]:
    env = isolated_env(sandbox_dir)
    cmd = [
        str(bin_path),
        "--out",
        str(out_dir),
        "--pages",
        ",".join(pages),
        "--theme",
        theme,
        "--width",
        "1440",
        "--height",
        "900",
    ]
    if fixture_dump is not None:
        cmd.extend(["--dump-fixture-json", str(fixture_dump)])

    broadway_proc: subprocess.Popen | None = None
    try:
        if platform.system() == "Linux":
            broadway_bin = shutil.which("gtk4-broadwayd")
            if not broadway_bin:
                raise RuntimeError("gtk4-broadwayd not found in PATH on Linux")
            port, display_num = pick_free_broadway_port()
            broadway_proc = subprocess.Popen(
                [broadway_bin, "-a", "127.0.0.1", "-p", str(port), f":{display_num}"],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            wait_for_port(port)
            env["GDK_BACKEND"] = "broadway"
            env["GSK_RENDERER"] = "cairo"
            env["BROADWAY_DISPLAY"] = f":{display_num}"
            env.pop("DISPLAY", None)
            env.pop("WAYLAND_DISPLAY", None)

        proc = subprocess.run(
            cmd,
            cwd=REPO_ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"ui_snap failed (exit {proc.returncode}):\n{proc.stderr}\n{proc.stdout}"
            )
        parsed = json.loads(proc.stdout)
        return parsed.get("images", [])
    finally:
        if broadway_proc is not None:
            broadway_proc.terminate()
            try:
                broadway_proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                broadway_proc.kill()
                broadway_proc.wait(timeout=3)


def dump_fixture_only(bin_path: Path, fixture_dump: Path, sandbox_dir: Path) -> None:
    env = isolated_env(sandbox_dir)
    subprocess.run(
        [str(bin_path), "--dump-fixture-json", str(fixture_dump), "--dump-only"],
        cwd=REPO_ROOT,
        env=env,
        check=True,
        stdout=sys.stderr,
    )


def run_mobile_snaps(
    fixture_dump: Path,
    pages: list[str],
    theme: str,
    out_dir: Path,
    wasm_path: Path,
) -> list[dict]:
    env = os.environ.copy()
    env["CANBAN_WEB_WASM"] = str(wasm_path)
    cmd = [
        "node",
        str(REPO_ROOT / "scripts" / "ui-snap-mobile.mjs"),
        "--fixture",
        str(fixture_dump),
        "--out",
        str(out_dir),
        "--pages",
        ",".join(pages),
        "--theme",
        theme,
    ]
    proc = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"ui-snap-mobile.mjs failed (exit {proc.returncode}):\n{proc.stderr}\n{proc.stdout}"
        )
    parsed = json.loads(proc.stdout)
    return parsed.get("images", [])


def main() -> int:
    parser = argparse.ArgumentParser(description="Capture deterministic Canban UI screenshots.")
    parser.add_argument(
        "--page",
        action="append",
        help=f"Page(s) to capture (comma-separated or repeatable). Choices: {', '.join(ALL_PAGES)}",
    )
    parser.add_argument(
        "--theme",
        choices=["light", "dark", "both"],
        default="both",
        help="Theme variant(s) to capture (default: both)",
    )
    parser.add_argument(
        "--out",
        help="Output directory for PNG files (defaults to an isolated temp directory)",
    )
    args = parser.parse_args()

    if args.page:
        requested: list[str] = []
        for raw in args.page:
            for item in raw.split(","):
                item = item.strip()
                if item:
                    if item not in ALL_PAGES:
                        parser.error(f"Unknown page '{item}'. Valid: {', '.join(ALL_PAGES)}")
                    if item not in requested:
                        requested.append(item)
    else:
        requested = list(ALL_PAGES)

    desktop_pages = [p for p in requested if p in DESKTOP_PAGES]
    mobile_pages = [p for p in requested if p in MOBILE_PAGES]

    if args.out:
        out_dir = Path(args.out).resolve()
        out_dir.mkdir(parents=True, exist_ok=True)
    else:
        out_dir = Path(tempfile.mkdtemp(prefix="canban-ui-snap-")).resolve()

    bin_path = ensure_desktop_binary()
    wasm_path = ensure_web_wasm() if mobile_pages else None

    images: list[dict] = []
    with tempfile.TemporaryDirectory(prefix="canban-ui-snap-sandbox-") as tmp:
        sandbox_dir = Path(tmp)
        fixture_dump = sandbox_dir / "fixture.json"

        if desktop_pages:
            images.extend(
                run_desktop_snaps(
                    bin_path=bin_path,
                    pages=desktop_pages,
                    theme=args.theme,
                    out_dir=out_dir,
                    sandbox_dir=sandbox_dir,
                    fixture_dump=fixture_dump if mobile_pages else None,
                )
            )
        elif mobile_pages:
            dump_fixture_only(bin_path=bin_path, fixture_dump=fixture_dump, sandbox_dir=sandbox_dir)

        if mobile_pages and wasm_path is not None:
            images.extend(
                run_mobile_snaps(
                    fixture_dump=fixture_dump,
                    pages=mobile_pages,
                    theme=args.theme,
                    out_dir=out_dir,
                    wasm_path=wasm_path,
                )
            )

    manifest = {
        "out": str(out_dir),
        "count": len(images),
        "images": images,
    }
    print(json.dumps(manifest, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
