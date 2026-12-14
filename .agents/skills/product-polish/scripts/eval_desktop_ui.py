#!/usr/bin/env python3
"""Isolated Desktop Native UI evaluation harness for Canban.

Captures PNG screenshots and Accessibility Tree diagnostics for Canban Gallery
scenes (and an optional isolated CanbanDev bundle) via `cua-driver`, strips
inherited `HC_*` and `CANBAN_*` environment variables, and writes a structured
`report.json` without ever touching `~/.canban`.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

DEFAULT_GALLERY_BIN = ".local/CanbanGallery.app/Contents/MacOS/gallery"
DEFAULT_SCENES = (
    "settings,settings-diagnostics,review-working-tree,notifications,"
    "schedules,card-local,workbench-open,theme-popover"
)


def sanitized_env(isolated_root: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    """Return an environment stripped of inherited HC_* and CANBAN_* variables."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("HC_") and not k.startswith("CANBAN_")
    }
    xdg_state = isolated_root / "xdg-state"
    xdg_config = isolated_root / "xdg-config"
    xdg_state.mkdir(parents=True, exist_ok=True)
    xdg_config.mkdir(parents=True, exist_ok=True)
    env["XDG_STATE_HOME"] = str(xdg_state)
    env["XDG_CONFIG_HOME"] = str(xdg_config)
    if extra:
        env.update(extra)
    return env


def terminate_process(proc: subprocess.Popen[Any] | None, timeout_s: float = 3.0) -> None:
    """Best-effort graceful termination followed by SIGKILL."""
    if proc is None or proc.poll() is not None:
        return
    try:
        if os.name == "posix":
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                return
            except OSError:
                proc.terminate()
        else:
            proc.terminate()
        proc.wait(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        try:
            if os.name == "posix":
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    return
                except OSError:
                    proc.kill()
            else:
                proc.kill()
            proc.wait(timeout=2.0)
        except OSError:
            pass
    except OSError:
        pass


def start_caffeinate() -> subprocess.Popen[Any] | None:
    """Keep display awake on macOS while the harness runs (best-effort)."""
    if sys.platform != "darwin":
        return None
    caffeinate_bin = shutil.which("caffeinate")
    if not caffeinate_bin:
        return None
    try:
        return subprocess.Popen(
            [caffeinate_bin, "-d", "-i", "-w", str(os.getpid())],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except OSError:
        return None


def run_cua_call(
    cua_bin: str,
    tool_name: str,
    payload: dict[str, Any],
    timeout_s: float = 20.0,
) -> tuple[dict[str, Any] | None, str | None]:
    """Invoke `cua-driver call <tool_name> <json>` and parse JSON output."""
    cmd = [cua_bin, "call", tool_name, json.dumps(payload)]
    try:
        completed = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout_s,
            check=False,
        )
    except FileNotFoundError:
        return None, f"cua-driver binary not found: {cua_bin}"
    except subprocess.TimeoutExpired:
        return None, f"cua-driver call {tool_name} timed out after {timeout_s}s"
    except OSError as exc:
        return None, f"cua-driver call {tool_name} failed: {exc}"

    stdout = completed.stdout.strip()
    stderr = completed.stderr.strip()
    if not stdout:
        err = stderr or f"empty response (exit code {completed.returncode})"
        return None, err

    try:
        parsed = json.loads(stdout)
    except json.JSONDecodeError:
        # Handle occasional leading/trailing log lines around JSON payload.
        start = stdout.find("{")
        end = stdout.rfind("}")
        if start != -1 and end > start:
            try:
                parsed = json.loads(stdout[start : end + 1])
            except json.JSONDecodeError as exc:
                return None, f"invalid JSON from cua-driver ({exc}): {stdout[:300]}"
        else:
            return None, f"non-JSON output from cua-driver: {stdout[:300]}"

    if not isinstance(parsed, dict):
        return None, f"unexpected JSON payload type: {type(parsed).__name__}"

    if completed.returncode != 0:
        err_msg = (
            parsed.get("error")
            or parsed.get("message")
            or stderr
            or f"cua-driver exited with {completed.returncode}"
        )
        return parsed, str(err_msg)

    return parsed, None


def extract_windows(payload: dict[str, Any] | None) -> list[dict[str, Any]]:
    """Extract window records from a `list_windows` response."""
    if not payload:
        return []
    windows = payload.get("windows")
    if isinstance(windows, list):
        return [w for w in windows if isinstance(w, dict)]
    structured = payload.get("structuredContent")
    if isinstance(structured, dict) and isinstance(structured.get("windows"), list):
        return [w for w in structured["windows"] if isinstance(w, dict)]
    return []


def pick_primary_window(windows: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Select the primary top-level window (layer 0, largest/frontmost)."""
    if not windows:
        return None

    def score(win: dict[str, Any]) -> tuple[int, int, float, int]:
        layer = win.get("layer")
        layer_ok = 1 if (layer is None or layer == 0) else 0
        bounds = win.get("bounds") or {}
        width = float(bounds.get("width") or bounds.get("w") or 0.0)
        height = float(bounds.get("height") or bounds.get("h") or 0.0)
        area = width * height
        non_empty = 1 if (width >= 100.0 and height >= 100.0) else 0
        z_index = win.get("z_index")
        z_val = int(z_index) if isinstance(z_index, int) else -1
        return (layer_ok, non_empty, area, z_val)

    return max(windows, key=score)


def wait_for_window(
    cua_bin: str,
    pid: int,
    proc: subprocess.Popen[Any],
    timeout_s: float,
) -> tuple[dict[str, Any] | None, str | None]:
    """Poll `list_windows` for the spawned gallery process until a window appears."""
    deadline = time.monotonic() + timeout_s
    last_error: str | None = None
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return None, f"gallery process exited early with code {proc.returncode}"
        resp, err = run_cua_call(cua_bin, "list_windows", {"pid": pid}, timeout_s=10.0)
        if err:
            last_error = err
        else:
            win = pick_primary_window(extract_windows(resp))
            if win and win.get("window_id") is not None:
                bounds = win.get("bounds") or {}
                w = float(bounds.get("width") or bounds.get("w") or 0.0)
                h = float(bounds.get("height") or bounds.get("h") or 0.0)
                if w > 0.0 and h > 0.0:
                    return win, None
        time.sleep(0.25)
    return None, last_error or f"timed out waiting for window (pid={pid})"


def extract_structured_state(resp: dict[str, Any]) -> dict[str, Any]:
    """Return the structured state dict from `get_window_state`."""
    structured = resp.get("structuredContent")
    if isinstance(structured, dict):
        return structured
    return resp


def audit_ax_elements(elements: list[dict[str, Any]]) -> dict[str, Any]:
    """Audit AX elements for unlabeled buttons and basic structural metrics."""
    button_count = 0
    unlabeled_buttons: list[dict[str, Any]] = []
    for elem in elements:
        if not isinstance(elem, dict):
            continue
        role = str(elem.get("role") or "")
        role_lower = role.lower()
        is_button = "button" in role_lower
        if not is_button:
            continue
        button_count += 1
        label = str(elem.get("label") or "").strip()
        title = str(elem.get("title") or "").strip()
        value = str(elem.get("value") or "").strip()
        description = str(elem.get("description") or "").strip()
        if not (label or title or value or description):
            unlabeled_buttons.append(
                {
                    "element_index": elem.get("element_index"),
                    "element_token": elem.get("element_token"),
                    "role": role,
                    "frame": elem.get("frame"),
                    "parent_index": elem.get("parent_index"),
                    "depth": elem.get("depth"),
                }
            )
    return {
        "ax_element_count": len(elements),
        "button_count": button_count,
        "unlabeled_button_count": len(unlabeled_buttons),
        "unlabeled_buttons": unlabeled_buttons,
    }


def capture_window(
    cua_bin: str,
    pid: int,
    window_id: int,
    screenshot_path: Path,
    max_elements: int = 1000,
) -> dict[str, Any]:
    """Capture a window screenshot and AX tree via `cua-driver call get_window_state`."""
    screenshot_path.parent.mkdir(parents=True, exist_ok=True)
    payload: dict[str, Any] = {
        "pid": pid,
        "window_id": window_id,
        "tree_format": "elements",
        "max_elements": max_elements,
        "screenshot_format": "png",
        "screenshot_out_file": str(screenshot_path),
    }
    resp, err = run_cua_call(cua_bin, "get_window_state", payload, timeout_s=25.0)
    result: dict[str, Any] = {
        "pid": pid,
        "window_id": window_id,
        "screenshot_path": str(screenshot_path),
        "screenshot_exists": False,
        "screenshot_bytes": 0,
        "degraded_reason": None,
        "truncated": False,
        "truncation_reason": None,
        "error": err,
    }
    if resp:
        state = extract_structured_state(resp)
        degraded = state.get("degraded_reason") or resp.get("degraded_reason")
        if degraded:
            result["degraded_reason"] = str(degraded)
        result["truncated"] = bool(state.get("truncated", False))
        trunc_reason = state.get("truncation_reason")
        if trunc_reason:
            result["truncation_reason"] = str(trunc_reason)
        if state.get("snapshot_id"):
            result["snapshot_id"] = state["snapshot_id"]
        reported_file = state.get("screenshot_file_path")
        if reported_file:
            result["screenshot_path"] = str(reported_file)
            screenshot_path = Path(str(reported_file))
        elements = state.get("elements")
        if isinstance(elements, list):
            result.update(audit_ax_elements(elements))
        else:
            result.update(
                {
                    "ax_element_count": 0,
                    "button_count": 0,
                    "unlabeled_button_count": 0,
                    "unlabeled_buttons": [],
                }
            )
    else:
        result.update(
            {
                "ax_element_count": 0,
                "button_count": 0,
                "unlabeled_button_count": 0,
                "unlabeled_buttons": [],
            }
        )

    if screenshot_path.is_file():
        size = screenshot_path.stat().st_size
        result["screenshot_exists"] = size > 0
        result["screenshot_bytes"] = size

    return result


def evaluate_scene(
    scene: str,
    index: int,
    gallery_bin: Path,
    out_dir: Path,
    isolated_root: Path,
    cua_bin: str,
    window_timeout_s: float,
    settle_ms: int,
    active_procs: list[subprocess.Popen[Any]],
) -> dict[str, Any]:
    """Launch a single CANBAN_GALLERY_SCENE, capture screenshot + AX audit, then terminate."""
    slug = scene.replace("/", "_").replace(" ", "_")
    screenshot_path = out_dir / f"{index:02d}_{slug}.png"
    scene_root = isolated_root / f"scene-{index:02d}-{slug}"
    env = sanitized_env(scene_root, {"CANBAN_GALLERY_SCENE": scene})

    record: dict[str, Any] = {
        "scene": scene,
        "status": "error",
        "screenshot_path": str(screenshot_path),
        "screenshot_exists": False,
        "screenshot_bytes": 0,
        "degraded_reason": None,
        "error": None,
    }

    proc: subprocess.Popen[Any] | None = None
    try:
        proc = subprocess.Popen(
            [str(gallery_bin)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        active_procs.append(proc)

        win, win_err = wait_for_window(cua_bin, proc.pid, proc, window_timeout_s)
        if win is None:
            record["error"] = win_err or "window not found"
            return record

        if settle_ms > 0:
            time.sleep(settle_ms / 1000.0)

        window_id = int(win["window_id"])
        capture = capture_window(cua_bin, proc.pid, window_id, screenshot_path)
        record.update(capture)
        record["window_title"] = win.get("title")
        record["window_bounds"] = win.get("bounds")

        if capture.get("degraded_reason"):
            record["status"] = "degraded"
        elif capture.get("error"):
            record["status"] = "error"
        elif capture.get("screenshot_exists"):
            record["status"] = "ok"
        else:
            record["status"] = "error"
            record["error"] = record.get("error") or "screenshot file missing or empty"
        return record
    except OSError as exc:
        record["error"] = f"failed to launch gallery binary: {exc}"
        return record
    finally:
        terminate_process(proc)
        if proc is not None:
            try:
                active_procs.remove(proc)
            except ValueError:
                pass
            if proc.stderr is not None:
                try:
                    proc.stderr.close()
                except OSError:
                    pass


def audit_dev_app(
    dev_app_id: str,
    out_dir: Path,
    cua_bin: str,
) -> dict[str, Any]:
    """Audit an already-running isolated CanbanDev instance via its bundle id."""
    resp, err = run_cua_call(cua_bin, "list_windows", {"app": dev_app_id}, timeout_s=15.0)
    audit: dict[str, Any] = {
        "app_id": dev_app_id,
        "status": "error",
        "windows": [],
        "total_unlabeled_buttons": 0,
        "degraded_reasons": [],
        "error": err,
    }
    if err and not resp:
        return audit

    windows = extract_windows(resp)
    layer0 = [w for w in windows if w.get("layer") in (None, 0)]
    targets = layer0 if layer0 else windows
    if not targets:
        audit["error"] = f"no windows found for app '{dev_app_id}'"
        return audit

    degraded_reasons: list[str] = []
    total_unlabeled = 0
    for idx, win in enumerate(targets, start=1):
        pid = win.get("pid")
        wid = win.get("window_id")
        if pid is None or wid is None:
            continue
        shot = out_dir / f"dev_{idx:02d}_{wid}.png"
        cap = capture_window(cua_bin, int(pid), int(wid), shot, max_elements=2000)
        cap["window_title"] = win.get("title")
        cap["window_bounds"] = win.get("bounds")
        audit["windows"].append(cap)
        total_unlabeled += int(cap.get("unlabeled_button_count") or 0)
        if cap.get("degraded_reason"):
            degraded_reasons.append(str(cap["degraded_reason"]))

    audit["total_unlabeled_buttons"] = total_unlabeled
    audit["degraded_reasons"] = sorted(set(degraded_reasons))
    if degraded_reasons:
        audit["status"] = "degraded"
    elif audit["windows"] and all(not w.get("error") for w in audit["windows"]):
        audit["status"] = "ok"
    else:
        audit["status"] = "error"
    return audit


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Capture isolated Canban Desktop Gallery scene screenshots and "
            "Accessibility Tree diagnostics via cua-driver."
        )
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("desktop-eval-out"),
        help="Output directory for PNG screenshots and report.json (default: ./desktop-eval-out).",
    )
    parser.add_argument(
        "--gallery-bin",
        type=Path,
        default=Path(DEFAULT_GALLERY_BIN),
        help=f"Path to the Canban Gallery binary (default: {DEFAULT_GALLERY_BIN}).",
    )
    parser.add_argument(
        "--scenes",
        type=str,
        default=DEFAULT_SCENES,
        help=f"Comma-separated CANBAN_GALLERY_SCENE list (default: {DEFAULT_SCENES}).",
    )
    parser.add_argument(
        "--dev-app-id",
        type=str,
        default=None,
        help="Optional isolated CanbanDev bundle id to audit AX tree and unlabeled buttons.",
    )
    parser.add_argument(
        "--no-caffeinate",
        action="store_true",
        help="Disable macOS caffeinate keep-awake wrapper.",
    )
    parser.add_argument(
        "--cua-bin",
        type=str,
        default="cua-driver",
        help="Path or name of the cua-driver CLI binary (default: cua-driver).",
    )
    parser.add_argument(
        "--window-timeout-s",
        type=float,
        default=15.0,
        help="Seconds to wait for each gallery window to appear (default: 15.0).",
    )
    parser.add_argument(
        "--no-build",
        action="store_true",
        help="Skip refreshing the gallery binary via `mise run build-gallery` before capturing.",
    )
    parser.add_argument(
        "--settle-ms",
        type=int,
        default=1200,
        help="Milliseconds to wait after window discovery before capture (default: 1200).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    out_dir = args.out_dir.expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    gallery_bin = args.gallery_bin.expanduser().resolve()
    scenes = [s.strip() for s in args.scenes.split(",") if s.strip()]

    caffeinate_proc: subprocess.Popen[Any] | None = None
    active_procs: list[subprocess.Popen[Any]] = []
    temp_dir = Path(tempfile.mkdtemp(prefix="canban-desktop-eval-"))

    scene_results: list[dict[str, Any]] = []
    dev_audit: dict[str, Any] | None = None
    fatal_error: str | None = None

    try:
        if not args.no_caffeinate:
            caffeinate_proc = start_caffeinate()

        if scenes:
            if not args.no_build and args.gallery_bin == Path(DEFAULT_GALLERY_BIN):
                build_res = subprocess.run(
                    ["mise", "run", "build-gallery"],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if build_res.returncode != 0:
                    fatal_error = (
                        f"mise run build-gallery failed (rc={build_res.returncode}): "
                        f"{(build_res.stderr or build_res.stdout).strip()[-400:]}"
                    )
            if fatal_error is None and not gallery_bin.is_file():
                fatal_error = f"gallery binary not found: {gallery_bin}"
            elif fatal_error is None:
                for idx, scene in enumerate(scenes, start=1):
                    res = evaluate_scene(
                        scene=scene,
                        index=idx,
                        gallery_bin=gallery_bin,
                        out_dir=out_dir,
                        isolated_root=temp_dir,
                        cua_bin=args.cua_bin,
                        window_timeout_s=args.window_timeout_s,
                        settle_ms=args.settle_ms,
                        active_procs=active_procs,
                    )
                    scene_results.append(res)

        if args.dev_app_id:
            dev_audit = audit_dev_app(
                dev_app_id=args.dev_app_id,
                out_dir=out_dir,
                cua_bin=args.cua_bin,
            )
    finally:
        for proc in list(active_procs):
            terminate_process(proc)
        terminate_process(caffeinate_proc)
        shutil.rmtree(temp_dir, ignore_errors=True)

    degraded_reasons = sorted(
        {
            str(r["degraded_reason"])
            for r in scene_results
            if r.get("degraded_reason")
        }
        | (set(dev_audit.get("degraded_reasons", [])) if dev_audit else set())
    )
    total_unlabeled = sum(
        int(r.get("unlabeled_button_count") or 0) for r in scene_results
    ) + (int(dev_audit.get("total_unlabeled_buttons") or 0) if dev_audit else 0)

    captured_scenes = sum(1 for r in scene_results if r.get("screenshot_exists"))
    degraded_scenes = sum(1 for r in scene_results if r.get("status") == "degraded")
    failed_scenes = sum(1 for r in scene_results if r.get("status") == "error")

    report: dict[str, Any] = {
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "platform": sys.platform,
        "gallery_bin": str(gallery_bin),
        "caffeinate_active": caffeinate_proc is not None,
        "scenes_requested": scenes,
        "fatal_error": fatal_error,
        "scenes": scene_results,
        "dev_app_audit": dev_audit,
        "summary": {
            "total_scenes": len(scenes),
            "captured_scenes": captured_scenes,
            "degraded_scenes": degraded_scenes,
            "failed_scenes": failed_scenes,
            "total_unlabeled_buttons": total_unlabeled,
            "degraded_reasons": degraded_reasons,
        },
    }

    report_path = out_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote desktop UI evaluation report to {report_path}")

    if fatal_error or failed_scenes > 0:
        return 1
    if dev_audit and dev_audit.get("status") == "error":
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
