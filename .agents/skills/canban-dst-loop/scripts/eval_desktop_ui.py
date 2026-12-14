#!/usr/bin/env python3
"""Isolated Desktop Native UI evaluation harness for Canban.

Captures PNG screenshots and Accessibility Tree diagnostics for an isolated
`mise run dev` (`CanbanDev`) instance via `cua-driver`, strips inherited
`HC_*` and `CANBAN_*` environment variables, and writes a structured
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
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


def sanitized_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    """Return an environment stripped of inherited HC_* and CANBAN_* variables."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("HC_") and not k.startswith("CANBAN_")
    }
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


def discover_dev_app_id(repo_root: Path) -> str | None:
    """Find the most recently written isolated CanbanDev app_id under `.local/dev`."""
    dev_root = repo_root / ".local" / "dev"
    if not dev_root.is_dir():
        return None
    candidates = sorted(
        dev_root.glob("*/instance.json"),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    )
    for path in candidates:
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        app_id = data.get("app_id")
        if isinstance(app_id, str) and app_id.strip():
            return app_id.strip()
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


def extract_structured_state(resp: dict[str, Any]) -> dict[str, Any]:
    """Return the structured state dict from `get_window_state`."""
    structured = resp.get("structuredContent")
    if isinstance(structured, dict):
        return structured
    return resp


def extract_cua_action_error(resp: dict[str, Any] | None, err: str | None) -> str | None:
    """Return an error string if a cua-driver action call failed or was refused."""
    if err:
        return err
    if resp is None:
        return "empty response from cua-driver"
    if resp.get("isError"):
        content = resp.get("content")
        if isinstance(content, list):
            texts = [
                str(item.get("text")).strip()
                for item in content
                if isinstance(item, dict) and item.get("text")
            ]
            if texts:
                return "; ".join(texts)
        return str(resp.get("error") or resp.get("message") or "cua-driver returned isError=true")
    state = extract_structured_state(resp)
    if state.get("error"):
        return str(state["error"])
    if state.get("effect") == "refused":
        reason = state.get("reason") or state.get("message") or "action refused by cua-driver"
        return f"refused: {reason}"
    return None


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
    max_elements: int = 2000,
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


def wait_for_dev_windows(
    cua_bin: str,
    dev_app_id: str,
    timeout_s: float,
) -> tuple[list[dict[str, Any]], str | None]:
    """Poll `list_windows` until at least one window for `dev_app_id` appears."""
    deadline = time.monotonic() + timeout_s
    last_error: str | None = None
    while time.monotonic() < deadline:
        resp, err = run_cua_call(cua_bin, "list_windows", {"app": dev_app_id}, timeout_s=15.0)
        if err and not resp:
            last_error = err
        else:
            windows = extract_windows(resp)
            if windows:
                return windows, None
        time.sleep(0.35)
    return [], last_error or f"no windows found for app '{dev_app_id}' within {timeout_s}s"


def audit_dev_app(
    dev_app_id: str,
    out_dir: Path,
    cua_bin: str,
    window_timeout_s: float,
    settle_ms: int,
) -> dict[str, Any]:
    """Audit an isolated CanbanDev instance via its bundle id."""
    audit: dict[str, Any] = {
        "app_id": dev_app_id,
        "status": "error",
        "windows": [],
        "total_unlabeled_buttons": 0,
        "degraded_reasons": [],
        "error": None,
    }

    windows, err = wait_for_dev_windows(cua_bin, dev_app_id, window_timeout_s)
    if not windows:
        audit["error"] = err or f"no windows found for app '{dev_app_id}'"
        return audit

    if settle_ms > 0:
        time.sleep(settle_ms / 1000.0)

    layer0 = [w for w in windows if w.get("layer") in (None, 0)]
    targets = layer0 if layer0 else windows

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
    elif audit["windows"] and all(
        not w.get("error") and w.get("screenshot_exists") for w in audit["windows"]
    ):
        audit["status"] = "ok"
    else:
        audit["status"] = "error"
    return audit


SHORTCUT_AUDIT_STEPS: tuple[tuple[str, list[str], str, list[str]], ...] = (
    ("cmd_k", ["cmd", "k"], "dev_shortcut_cmd_k.png", ["escape"]),
    ("cmd_i", ["cmd", "i"], "dev_shortcut_cmd_i.png", ["escape"]),
    ("cmd_j", ["cmd", "j"], "dev_shortcut_cmd_j.png", ["cmd", "j"]),
    ("cmd_backslash", ["cmd", "\\"], "dev_shortcut_cmd_backslash.png", ["cmd", "\\"]),
)


def run_shortcut_audit(
    cua_bin: str,
    pid: int,
    window_id: int,
    out_dir: Path,
    settle_ms: int,
) -> dict[str, Any]:
    """Run a non-destructive keyboard shortcut & multi-view smoke audit via cua-driver."""
    focus_resp, focus_raw_err = run_cua_call(
        cua_bin,
        "bring_to_front",
        {"pid": pid, "window_id": window_id},
        timeout_s=15.0,
    )
    focus_err = extract_cua_action_error(focus_resp, focus_raw_err)
    if focus_err is None and settle_ms > 0:
        time.sleep(min(settle_ms, 400) / 1000.0)

    steps: list[dict[str, Any]] = []
    all_passed = True
    dismiss_settle_s = min(max(settle_ms, 0), 400) / 1000.0

    for name, keys, filename, dismiss_keys in SHORTCUT_AUDIT_STEPS:
        shot_path = out_dir / filename
        hotkey_resp, hotkey_raw_err = run_cua_call(
            cua_bin,
            "hotkey",
            {
                "pid": pid,
                "window_id": window_id,
                "keys": keys,
                "delivery_mode": "foreground",
            },
            timeout_s=15.0,
        )
        hotkey_err = extract_cua_action_error(hotkey_resp, hotkey_raw_err)

        if hotkey_err is None and settle_ms > 0:
            time.sleep(settle_ms / 1000.0)

        cap: dict[str, Any] | None = None
        dismiss_err: str | None = None
        step_error: str | None = hotkey_err

        if hotkey_err is None:
            cap = capture_window(cua_bin, pid, window_id, shot_path, max_elements=2000)
            if cap.get("error"):
                step_error = str(cap["error"])
            elif cap.get("degraded_reason"):
                step_error = f"degraded: {cap['degraded_reason']}"
            elif not cap.get("screenshot_exists"):
                step_error = "shortcut screenshot missing or empty"
            elif int(cap.get("ax_element_count") or 0) <= 0:
                step_error = "AX tree empty after shortcut (window may be unresponsive)"

            if len(dismiss_keys) == 1:
                esc_resp, esc_raw_err = run_cua_call(
                    cua_bin,
                    "press_key",
                    {
                        "pid": pid,
                        "window_id": window_id,
                        "key": dismiss_keys[0],
                        "delivery_mode": "foreground",
                    },
                    timeout_s=15.0,
                )
            else:
                esc_resp, esc_raw_err = run_cua_call(
                    cua_bin,
                    "hotkey",
                    {
                        "pid": pid,
                        "window_id": window_id,
                        "keys": dismiss_keys,
                        "delivery_mode": "foreground",
                    },
                    timeout_s=15.0,
                )
            dismiss_err = extract_cua_action_error(esc_resp, esc_raw_err)
            if dismiss_err is None and dismiss_settle_s > 0:
                time.sleep(dismiss_settle_s)

        if step_error is not None or dismiss_err is not None:
            all_passed = False

        steps.append(
            {
                "name": name,
                "keys": keys,
                "screenshot_path": str(cap["screenshot_path"]) if cap else str(shot_path),
                "screenshot_exists": bool(cap.get("screenshot_exists")) if cap else False,
                "screenshot_bytes": int(cap.get("screenshot_bytes") or 0) if cap else 0,
                "ax_element_count": int(cap.get("ax_element_count") or 0) if cap else 0,
                "degraded_reason": cap.get("degraded_reason") if cap else None,
                "dismiss_error": dismiss_err,
                "error": step_error,
            }
        )

    return {
        "attempted": True,
        "passed": all_passed and bool(steps),
        "pid": pid,
        "window_id": window_id,
        "focus_ok": focus_err is None,
        "focus_error": focus_err,
        "steps": steps,
    }


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Capture isolated CanbanDev Desktop UI screenshots and "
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
        "--dev-app-id",
        type=str,
        default=None,
        help="Isolated CanbanDev bundle id to audit (auto-discovered from .local/dev/*/instance.json if omitted).",
    )
    parser.add_argument(
        "--launch-dev",
        action="store_true",
        help="Start an isolated instance via `mise run dev` before auditing and stop it with `mise run dev-stop` on exit.",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path.cwd(),
        help="Repository root containing `.local/dev` (default: current working directory).",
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
        default=20.0,
        help="Seconds to wait for the CanbanDev window to appear (default: 20.0).",
    )
    parser.add_argument(
        "--settle-ms",
        type=int,
        default=1200,
        help="Milliseconds to wait after window discovery before capture (default: 1200).",
    )
    parser.add_argument(
        "--skip-shortcut-audit",
        action="store_true",
        help="Skip the post-capture keyboard shortcut smoke audit (Cmd+K / Cmd+I).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    out_dir = args.out_dir.expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    repo_root = args.repo_root.expanduser().resolve()

    caffeinate_proc: subprocess.Popen[Any] | None = None
    launched_dev = False
    dev_audit: dict[str, Any] | None = None
    shortcut_audit: dict[str, Any] = {
        "attempted": False,
        "passed": False,
        "skipped_reason": None,
        "steps": [],
    }
    fatal_error: str | None = None

    try:
        if not args.no_caffeinate:
            caffeinate_proc = start_caffeinate()

        if args.launch_dev:
            start_res = subprocess.run(
                ["mise", "run", "dev"],
                cwd=repo_root,
                env=sanitized_env(),
                capture_output=True,
                text=True,
                check=False,
            )
            if start_res.returncode != 0:
                fatal_error = (
                    f"mise run dev failed (rc={start_res.returncode}): "
                    f"{(start_res.stderr or start_res.stdout).strip()[-400:]}"
                )
            else:
                launched_dev = True

        if fatal_error is None:
            dev_app_id = args.dev_app_id or discover_dev_app_id(repo_root)
            if not dev_app_id:
                fatal_error = (
                    "no CanbanDev app id provided or discovered under .local/dev/*/instance.json; "
                    "pass --dev-app-id or --launch-dev"
                )
                shortcut_audit["skipped_reason"] = "no CanbanDev app id available"
            else:
                dev_audit = audit_dev_app(
                    dev_app_id=dev_app_id,
                    out_dir=out_dir,
                    cua_bin=args.cua_bin,
                    window_timeout_s=args.window_timeout_s,
                    settle_ms=args.settle_ms,
                )
                if args.skip_shortcut_audit:
                    shortcut_audit["skipped_reason"] = "disabled by --skip-shortcut-audit"
                elif dev_audit.get("status") != "ok":
                    shortcut_audit["skipped_reason"] = (
                        f"main window audit status is '{dev_audit.get('status')}'"
                    )
                else:
                    healthy_windows = [
                        w
                        for w in dev_audit.get("windows", [])
                        if not w.get("error")
                        and not w.get("degraded_reason")
                        and w.get("screenshot_exists")
                        and w.get("pid") is not None
                        and w.get("window_id") is not None
                    ]
                    if not healthy_windows:
                        shortcut_audit["skipped_reason"] = "no healthy main window available"
                    else:
                        primary = healthy_windows[0]
                        shortcut_audit = run_shortcut_audit(
                            cua_bin=args.cua_bin,
                            pid=int(primary["pid"]),
                            window_id=int(primary["window_id"]),
                            out_dir=out_dir,
                            settle_ms=args.settle_ms,
                        )
        else:
            shortcut_audit["skipped_reason"] = "fatal error before audit"
    finally:
        if launched_dev:
            subprocess.run(
                ["mise", "run", "dev-stop"],
                cwd=repo_root,
                env=sanitized_env(),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        terminate_process(caffeinate_proc)

    degraded_reasons = sorted(
        set(dev_audit.get("degraded_reasons", [])) if dev_audit else set()
    )
    windows = dev_audit.get("windows", []) if dev_audit else []
    windows_captured = sum(1 for w in windows if w.get("screenshot_exists"))
    total_unlabeled = int(dev_audit.get("total_unlabeled_buttons") or 0) if dev_audit else 0

    report: dict[str, Any] = {
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "platform": sys.platform,
        "caffeinate_active": caffeinate_proc is not None,
        "fatal_error": fatal_error,
        "dev_app_audit": dev_audit,
        "shortcut_audit": shortcut_audit,
        "summary": {
            "windows_captured": windows_captured,
            "total_unlabeled_buttons": total_unlabeled,
            "degraded_reasons": degraded_reasons,
            "shortcut_audit_attempted": bool(shortcut_audit.get("attempted")),
            "shortcut_audit_passed": bool(shortcut_audit.get("passed")),
        },
    }

    report_path = out_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote desktop UI evaluation report to {report_path}")

    if fatal_error:
        return 1
    if dev_audit and dev_audit.get("status") == "error":
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
