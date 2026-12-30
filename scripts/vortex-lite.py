#!/usr/bin/env python3
"""Lightweight real-process black-box fault-injection calibration harness (Vortex-Lite).

Inspired by TigerBeetle's `src/vortex.zig`, this harness complements in-process
`canban-sim` DST by driving a real compiled `canban` AppServer binary backed by
real SQLite WAL files on disk through:
  - A local TCP fault-injecting proxy (latency + pre-forward, mid-request, and
    mid-response TCP RST/truncation during active traffic + reconnect verification)
  - Real OS process freeze/thaw (`SIGSTOP` -> pause -> `SIGCONT`)
  - Real concurrent active-write crash (`SIGKILL` while writer threads are actively
    committing SQLite WAL writes) + restart on the same isolated data directory

Post-fault verification confirms that every acknowledged write (projects, cards,
edits, notes, comments) survives crash/restart with exact IDs and revisions via
live read RPCs (`DurabilityViolation` on loss/mismatch), and that on-disk SQLite
passes `PRAGMA quick_check` and `PRAGMA foreign_key_check` (`IntegrityViolation`
on corruption).
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import random
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

REPO = Path(__file__).resolve().parents[1]
SOCKET_READ_LIMIT = 8 * 1024 * 1024


class DurabilityViolation(RuntimeError):
    """Raised when an acknowledged write is missing or corrupted after fault recovery."""


class IntegrityViolation(RuntimeError):
    """Raised when on-disk SQLite integrity checks fail."""


class TransportFaultError(RuntimeError):
    """Raised when an RPC fails due to an injected or unexpected transport drop/reset."""


def resolve_binary(explicit_bin: str | None) -> Path:
    if explicit_bin:
        candidate = Path(explicit_bin).expanduser().resolve()
        if not candidate.is_file():
            raise FileNotFoundError(f"--bin path does not exist: {candidate}")
        return candidate

    target_dirs: list[Path] = []
    cargo_target_dir = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target_dir:
        target_dirs.append(Path(cargo_target_dir).expanduser())
    target_dirs.append(REPO / "target")

    for target_dir in target_dirs:
        for profile in ("debug", "release"):
            candidate = target_dir / profile / "canban"
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return candidate.resolve()

    build_env = os.environ.copy()
    build_env.setdefault("CANBAN_UPDATES_DISABLED", "1")
    build_env.setdefault("CANBAN_GH_BIN", "/usr/bin/false")
    print("[vortex-lite] Building real `canban` binary via cargo...", flush=True)
    subprocess.run(
        ["cargo", "build", "--locked", "-p", "canban-cli", "--bin", "canban"],
        cwd=REPO,
        env=build_env,
        check=True,
    )
    built_root = Path(cargo_target_dir).expanduser() if cargo_target_dir else (REPO / "target")
    built = built_root / "debug" / "canban"
    if not built.is_file():
        raise FileNotFoundError(f"Expected built binary not found at {built}")
    return built.resolve()


def make_isolated_env(workspace: Path) -> tuple[Path, dict[str, str]]:
    home_dir = workspace / "home"
    canban_home = workspace / "canban"
    tmp_dir = workspace / "tmp"
    xdg_config = workspace / "xdg-config"
    xdg_state = workspace / "xdg-state"
    xdg_data = workspace / "xdg-data"
    for directory in (home_dir, canban_home, tmp_dir, xdg_config, xdg_state, xdg_data):
        directory.mkdir(parents=True, exist_ok=True)

    real_user_canban = (Path.home() / ".canban").resolve()
    if canban_home.resolve() == real_user_canban:
        raise RuntimeError("Refusing to operate on ~/.canban")

    sock_path = canban_home / "app.sock"
    sock_limit = 104 if sys.platform == "darwin" else 108
    if len(os.fsencode(sock_path)) >= sock_limit:
        raise RuntimeError(f"Isolated Unix socket path exceeds platform limit: {sock_path}")

    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("HC_", "CANBAN_", "HERDR_", "XDG_")) and k != "CARD_ID"
    }
    env.update(
        {
            "HOME": str(home_dir),
            "TMPDIR": str(tmp_dir),
            "XDG_CONFIG_HOME": str(xdg_config),
            "XDG_STATE_HOME": str(xdg_state),
            "XDG_DATA_HOME": str(xdg_data),
            "CANBAN_HOME": str(canban_home),
            "CANBAN_UPDATES_DISABLED": "1",
            "CANBAN_GH_BIN": "/usr/bin/false",
        }
    )
    return canban_home, env


def _send_tcp_rst(sock: socket.socket) -> None:
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    except OSError:
        pass
    try:
        sock.close()
    except OSError:
        pass


class TcpFaultProxy:
    """Local TCP-to-Unix-socket proxy with deterministic latency and TCP RST injection."""

    def __init__(self, upstream_sock: Path, seed: int) -> None:
        self.upstream_sock = upstream_sock
        self._rng = random.Random(seed ^ 0x5A5A_1337)
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._faults_enabled = False
        self._next_forced_fault: str | None = None
        self._consecutive_resets = 0
        self._threads: list[threading.Thread] = []

        self.stats = {
            "connections": 0,
            "latency_injections": 0,
            "pre_forward_resets": 0,
            "mid_request_resets": 0,
            "mid_response_resets": 0,
        }

        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._listener.bind(("127.0.0.1", 0))
        self._listener.listen(64)
        self._listener.settimeout(0.2)
        self.host, self.port = self._listener.getsockname()
        self._accept_thread = threading.Thread(target=self._accept_loop, name="vortex-proxy-accept", daemon=True)

    def start(self) -> None:
        self._accept_thread.start()

    def set_faults_enabled(self, enabled: bool) -> None:
        with self._lock:
            self._faults_enabled = enabled
            if not enabled:
                self._next_forced_fault = None

    def force_next_fault(self, kind: str) -> None:
        """Schedule a guaranteed fault ('pre_forward_rst', 'mid_request_rst', or 'mid_response_rst')."""
        with self._lock:
            self._next_forced_fault = kind

    def _choose_action(self) -> tuple[str, float]:
        with self._lock:
            if not self._faults_enabled:
                return ("pass", 0.0)
            if self._next_forced_fault is not None:
                forced = self._next_forced_fault
                self._next_forced_fault = None
                self._consecutive_resets += 1
                return (forced, 0.0)
            roll = self._rng.random()
            if self._consecutive_resets < 2:
                if roll < 0.08:
                    self._consecutive_resets += 1
                    return ("pre_forward_rst", 0.0)
                if roll < 0.16:
                    self._consecutive_resets += 1
                    return ("mid_request_rst", 0.0)
                if roll < 0.24:
                    self._consecutive_resets += 1
                    return ("mid_response_rst", 0.0)
            self._consecutive_resets = 0
            if roll < 0.60:
                return ("latency", self._rng.uniform(0.008, 0.030))
            return ("pass", 0.0)

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                client_sock, _ = self._listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self._lock:
                self.stats["connections"] += 1
            worker = threading.Thread(
                target=self._handle_client,
                args=(client_sock,),
                name="vortex-proxy-conn",
                daemon=True,
            )
            with self._lock:
                self._threads = [t for t in self._threads if t.is_alive()]
                self._threads.append(worker)
            worker.start()

    def _handle_client(self, client_sock: socket.socket) -> None:
        upstream: socket.socket | None = None
        try:
            client_sock.settimeout(10.0)
            req_buf = bytearray()
            while b"\n" not in req_buf:
                chunk = client_sock.recv(4096)
                if not chunk:
                    return
                req_buf.extend(chunk)
                if len(req_buf) > SOCKET_READ_LIMIT:
                    return

            action, delay_s = self._choose_action()
            if action == "pre_forward_rst":
                with self._lock:
                    self.stats["pre_forward_resets"] += 1
                _send_tcp_rst(client_sock)
                return

            if action == "mid_request_rst":
                with self._lock:
                    self.stats["mid_request_resets"] += 1
                upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                upstream.settimeout(5.0)
                upstream.connect(str(self.upstream_sock))
                raw_req = bytes(req_buf).rstrip(b"\n")
                split = max(1, len(raw_req) // 2)
                upstream.sendall(raw_req[:split])
                upstream.close()
                upstream = None
                _send_tcp_rst(client_sock)
                return

            if action == "latency" and delay_s > 0:
                with self._lock:
                    self.stats["latency_injections"] += 1
                time.sleep(delay_s)

            upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            upstream.settimeout(10.0)
            upstream.connect(str(self.upstream_sock))
            upstream.sendall(bytes(req_buf))

            resp_buf = bytearray()
            while b"\n" not in resp_buf:
                chunk = upstream.recv(4096)
                if not chunk:
                    break
                resp_buf.extend(chunk)
                if len(resp_buf) > SOCKET_READ_LIMIT:
                    break

            if action == "mid_response_rst" and len(resp_buf) > 4:
                with self._lock:
                    self.stats["mid_response_resets"] += 1
                split = max(1, len(resp_buf) // 2)
                client_sock.sendall(bytes(resp_buf[:split]))
                _send_tcp_rst(client_sock)
                return

            if resp_buf:
                client_sock.sendall(bytes(resp_buf))
        except OSError:
            _send_tcp_rst(client_sock)
        finally:
            if upstream is not None:
                try:
                    upstream.close()
                except OSError:
                    pass
            try:
                client_sock.close()
            except OSError:
                pass

    def close(self) -> None:
        self._stop.set()
        try:
            self._listener.close()
        except OSError:
            pass
        self._accept_thread.join(timeout=2.0)
        with self._lock:
            threads = list(self._threads)
        for thread in threads:
            thread.join(timeout=1.0)


def tcp_rpc(
    host: str,
    port: int,
    method: str,
    params: dict[str, Any] | None = None,
    timeout: float = 10.0,
) -> Any:
    payload = (
        json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}}) + "\n"
    ).encode("utf-8")
    try:
        with socket.create_connection((host, port), timeout=timeout) as sock:
            sock.settimeout(timeout)
            sock.sendall(payload)
            buf = bytearray()
            while b"\n" not in buf:
                chunk = sock.recv(4096)
                if not chunk:
                    raise TransportFaultError(f"EOF waiting for response to {method}")
                buf.extend(chunk)
                if len(buf) > SOCKET_READ_LIMIT:
                    raise TransportFaultError(f"Response exceeded limit for {method}")
    except (OSError, TimeoutError) as exc:
        raise TransportFaultError(f"Transport error on {method}: {exc}") from exc

    try:
        decoded = json.loads(buf.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise TransportFaultError(f"Truncated/invalid JSON response to {method}: {exc}") from exc

    if "error" in decoded:
        raise RuntimeError(f"RPC error on {method}: {decoded['error']}")
    return decoded["result"]


def spawn_server(
    binary: Path,
    canban_home: Path,
    env: dict[str, str],
    log_path: Path,
) -> subprocess.Popen[bytes]:
    log_file = log_path.open("ab")
    try:
        proc = subprocess.Popen(
            [str(binary), "--home", str(canban_home), "serve"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log_file,
            stderr=log_file,
            start_new_session=True,
        )
    finally:
        log_file.close()
    return proc


def kill_process_group(proc: subprocess.Popen[bytes] | None, sig: int = signal.SIGKILL) -> None:
    if proc is None:
        return
    if proc.poll() is not None:
        return
    try:
        os.killpg(os.getpgid(proc.pid), sig)
    except ProcessLookupError:
        pass
    except OSError:
        try:
            proc.kill()
        except OSError:
            pass
    try:
        proc.wait(timeout=10.0)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except OSError:
            pass
        proc.wait(timeout=5.0)


def wait_server_ready(
    proxy: TcpFaultProxy,
    proc: subprocess.Popen[bytes],
    canban_home: Path,
    timeout: float = 20.0,
) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"AppServer exited prematurely with code {proc.returncode}")
        try:
            info = tcp_rpc(proxy.host, proxy.port, "app.ping", timeout=2.0)
            if isinstance(info, dict) and info.get("pid") == proc.pid:
                if Path(info["home"]).resolve() != canban_home.resolve():
                    raise RuntimeError(f"AppServer home mismatch: {info['home']} != {canban_home}")
                return info
        except (TransportFaultError, RuntimeError):
            pass
        time.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for AppServer (pid={proc.pid}) readiness")


def verify_durability(
    proxy: TcpFaultProxy,
    acked_projects: dict[str, dict[str, Any]],
    acked_cards: dict[str, dict[str, Any]],
    acked_notes: dict[str, dict[str, Any]],
    acked_comments: dict[str, dict[str, Any]],
    in_flight_card_updates: dict[str, dict[str, Any]] | None = None,
) -> dict[str, int]:
    in_flight_committed = 0
    projects_list = tcp_rpc(proxy.host, proxy.port, "project.list")
    projects_by_id = {item["id"]: item for item in projects_list}
    for pid, expected in acked_projects.items():
        actual = projects_by_id.get(pid)
        if actual is None:
            raise DurabilityViolation(f"DURABILITY VIOLATION: acknowledged project {pid} missing after recovery")
        if actual.get("name") != expected["name"]:
            raise DurabilityViolation(
                f"DURABILITY VIOLATION: project {pid} name mismatch: got {actual.get('name')!r}, expected {expected['name']!r}"
            )

    for cid, expected in acked_cards.items():
        try:
            actual = tcp_rpc(proxy.host, proxy.port, "card.get", {"card_id": cid, "view": "full"})
        except RuntimeError as exc:
            raise DurabilityViolation(
                f"DURABILITY VIOLATION: acknowledged card {cid} (expected rev {expected['revision']}) missing after recovery: {exc}"
            ) from exc
        candidate = in_flight_card_updates.get(cid) if in_flight_card_updates else None
        matches_acked = (
            actual.get("revision") == expected["revision"]
            and actual.get("title") == expected["title"]
            and actual.get("body") == expected["body"]
        )
        matches_in_flight = (
            candidate is not None
            and actual.get("revision") == candidate["revision"]
            and actual.get("title") == candidate["title"]
            and actual.get("body") == candidate["body"]
        )
        if matches_in_flight:
            acked_cards[cid] = {
                "id": actual["id"],
                "revision": actual["revision"],
                "title": actual["title"],
                "body": actual["body"],
            }
            in_flight_committed += 1
        elif not matches_acked:
            if actual.get("revision") != expected["revision"]:
                raise DurabilityViolation(
                    f"DURABILITY VIOLATION: card {cid} revision mismatch: got {actual.get('revision')}, expected {expected['revision']}"
                )
            raise DurabilityViolation(
                f"DURABILITY VIOLATION: card {cid} payload mismatch after recovery: "
                f"got title={actual.get('title')!r} body={actual.get('body')!r}, "
                f"expected title={expected['title']!r} body={expected['body']!r}"
            )

    for nid, expected in acked_notes.items():
        try:
            actual = tcp_rpc(proxy.host, proxy.port, "note.get", {"note_id": nid})
        except RuntimeError as exc:
            raise DurabilityViolation(
                f"DURABILITY VIOLATION: acknowledged note {nid} (expected rev {expected['revision']}) missing after recovery: {exc}"
            ) from exc
        if actual.get("revision") != expected["revision"]:
            raise DurabilityViolation(
                f"DURABILITY VIOLATION: note {nid} revision mismatch: got {actual.get('revision')}, expected {expected['revision']}"
            )
        if actual.get("title") != expected["title"] or actual.get("body") != expected["body"]:
            raise DurabilityViolation(
                f"DURABILITY VIOLATION: note {nid} payload mismatch after recovery"
            )

    comments_by_card: dict[str, list[dict[str, Any]]] = {}
    for comment in acked_comments.values():
        comments_by_card.setdefault(comment["card_id"], []).append(comment)

    for cid, expected_comments in comments_by_card.items():
        timeline = tcp_rpc(
            proxy.host,
            proxy.port,
            "timeline.list",
            {"card_id": cid, "limit": 200, "kinds": ["comment.created"], "view": "full"},
        )
        items_by_id = {item["id"]: item for item in timeline.get("events", [])}
        for expected in expected_comments:
            actual = items_by_id.get(expected["id"])
            if actual is None:
                raise DurabilityViolation(
                    f"DURABILITY VIOLATION: acknowledged comment {expected['id']} on card {cid} missing after recovery"
                )
            actual_body = actual.get("body") or actual.get("data", {}).get("body") or actual.get("message")
            if actual_body != expected["body"]:
                raise DurabilityViolation(
                    f"DURABILITY VIOLATION: comment {expected['id']} body mismatch after recovery"
                )

    return {
        "projects": len(acked_projects),
        "cards": len(acked_cards),
        "notes": len(acked_notes),
        "comments": len(acked_comments),
        "in_flight_committed": in_flight_committed,
    }


def verify_sqlite_integrity(db_path: Path) -> dict[str, Any]:
    if not db_path.is_file():
        raise IntegrityViolation(f"INTEGRITY VIOLATION: expected SQLite database not found at {db_path}")
    conn = sqlite3.connect(str(db_path))
    try:
        quick_rows = [row[0] for row in conn.execute("PRAGMA quick_check").fetchall()]
        if quick_rows != ["ok"]:
            raise IntegrityViolation(f"INTEGRITY VIOLATION: PRAGMA quick_check failed: {quick_rows}")
        fk_rows = conn.execute("PRAGMA foreign_key_check").fetchall()
        if fk_rows:
            raise IntegrityViolation(f"INTEGRITY VIOLATION: PRAGMA foreign_key_check non-empty: {fk_rows}")
        card_count = conn.execute("SELECT COUNT(*) FROM cards").fetchone()[0]
        project_count = conn.execute("SELECT COUNT(*) FROM projects").fetchone()[0]
        note_count = conn.execute("SELECT COUNT(*) FROM notes").fetchone()[0]
        event_count = conn.execute("SELECT COUNT(*) FROM events").fetchone()[0]
    finally:
        conn.close()
    return {
        "quick_check": "ok",
        "foreign_key_check": "ok",
        "row_counts": {
            "projects": project_count,
            "cards": card_count,
            "notes": note_count,
            "events": event_count,
        },
    }


def run_vortex_lite(
    binary: Path,
    seed: int,
    ops: int,
    active_writers: int = 3,
    report_json: Path | None = None,
) -> dict[str, Any]:
    started_at = time.monotonic()
    rng = random.Random(seed)
    tmp_root = "/tmp" if Path("/tmp").is_dir() else None
    workspace = Path(tempfile.mkdtemp(prefix="cvl-", dir=tmp_root))
    canban_home, env = make_isolated_env(workspace)
    log_path = workspace / "server.log"
    proxy = TcpFaultProxy(canban_home / "app.sock", seed=seed)
    server: subprocess.Popen[bytes] | None = None

    acked_projects: dict[str, dict[str, Any]] = {}
    acked_cards: dict[str, dict[str, Any]] = {}
    acked_notes: dict[str, dict[str, Any]] = {}
    acked_comments: dict[str, dict[str, Any]] = {}
    sigstop_events = 0
    sigkill_restarts = 0
    transport_retries = 0
    ambiguous_writes_reconciled = 0
    mid_stream_reset_burst_survived = 0
    active_write_acked = 0
    active_write_aborted = 0
    phases_passed: list[str] = []

    try:
        proxy.start()
        server = spawn_server(binary, canban_home, env, log_path)
        ping1 = wait_server_ready(proxy, server, canban_home)
        initial_pid = ping1["pid"]

        # Seed initial project cleanly so every subsequent workload op has a valid project.
        proj_dir = workspace / "repo-0"
        proj_dir.mkdir(parents=True, exist_ok=True)
        proj = tcp_rpc(
            proxy.host,
            proxy.port,
            "project.create",
            {"name": f"vortex-proj-{seed}-0", "directory": str(proj_dir), "github_auto_link": False},
        )
        acked_projects[proj["id"]] = {"id": proj["id"], "name": proj["name"]}

        # Enable TCP proxy fault injection for the main workload.
        proxy.set_faults_enabled(True)
        # Guarantee pre-forward, mid-request, and mid-response resets occur.
        forced_pre_rst_at = max(1, ops // 4)
        forced_mid_req_rst_at = max(2, ops // 2)
        forced_mid_resp_rst_at = max(3, (ops * 3) // 4)
        sigstop_at = max(2, (ops * 2) // 3)

        def call_with_recovery(
            method: str,
            params: dict[str, Any],
            reconcile_entity: tuple[str, Any] | None = None,
        ) -> Any:
            nonlocal transport_retries, ambiguous_writes_reconciled
            for attempt in range(4):
                try:
                    return tcp_rpc(proxy.host, proxy.port, method, params)
                except TransportFaultError:
                    transport_retries += 1
                    if reconcile_entity is not None:
                        kind, ref = reconcile_entity
                        # Reconcile server state after an ambiguous mid-response reset.
                        proxy.set_faults_enabled(False)
                        try:
                            if kind == "card":
                                fresh = tcp_rpc(
                                    proxy.host,
                                    proxy.port,
                                    "card.get",
                                    {"card_id": ref, "view": "full"},
                                )
                                acked_cards[ref] = {
                                    "id": fresh["id"],
                                    "revision": fresh["revision"],
                                    "title": fresh["title"],
                                    "body": fresh["body"],
                                }
                                ambiguous_writes_reconciled += 1
                                return fresh
                            if kind == "note":
                                fresh = tcp_rpc(proxy.host, proxy.port, "note.get", {"note_id": ref})
                                acked_notes[ref] = {
                                    "id": fresh["id"],
                                    "revision": fresh["revision"],
                                    "title": fresh["title"],
                                    "body": fresh["body"],
                                }
                                ambiguous_writes_reconciled += 1
                                return fresh
                            if kind == "note_title":
                                pid, title = ref
                                existing = tcp_rpc(proxy.host, proxy.port, "note.list", {"project_id": pid})
                                match = next((n for n in existing if n.get("title") == title), None)
                                if match is not None:
                                    acked_notes[match["id"]] = {
                                        "id": match["id"],
                                        "revision": match["revision"],
                                        "title": match["title"],
                                        "body": match["body"],
                                    }
                                    ambiguous_writes_reconciled += 1
                                    return match
                        finally:
                            proxy.set_faults_enabled(True)
                    if attempt == 3:
                        raise
            raise RuntimeError(f"Exhausted retries for {method}")

        for step in range(1, ops + 1):
            if step == forced_pre_rst_at:
                proxy.force_next_fault("pre_forward_rst")
            elif step == forced_mid_req_rst_at:
                proxy.force_next_fault("mid_request_rst")
            elif step == forced_mid_resp_rst_at:
                proxy.force_next_fault("mid_response_rst")

            if step == sigstop_at:
                # Real OS process freeze: SIGSTOP -> verify unresponsive -> pause -> SIGCONT -> verify alive.
                pgid = os.getpgid(server.pid)
                os.killpg(pgid, signal.SIGSTOP)
                frozen_timed_out = False
                proxy.set_faults_enabled(False)
                try:
                    try:
                        tcp_rpc(proxy.host, proxy.port, "app.ping", timeout=0.15)
                    except TransportFaultError:
                        frozen_timed_out = True
                    time.sleep(0.20)
                finally:
                    os.killpg(pgid, signal.SIGCONT)
                if not frozen_timed_out:
                    raise RuntimeError("Server unexpectedly responded while frozen under SIGSTOP")
                resumed = tcp_rpc(proxy.host, proxy.port, "app.ping", timeout=5.0)
                if resumed.get("pid") != initial_pid:
                    raise RuntimeError(f"Unexpected PID change across SIGSTOP/SIGCONT: {resumed}")
                sigstop_events += 1
                proxy.set_faults_enabled(True)

            # Choose a deterministic mix of project, card, edit, note, and comment mutations.
            project_ids = list(acked_projects.keys())
            card_ids = list(acked_cards.keys())
            note_ids = list(acked_notes.keys())

            if not card_ids:
                op_kind = "card.create"
            elif not note_ids:
                op_kind = "note.create"
            else:
                op_kind = rng.choices(
                    ["card.create", "card.update", "note.create", "note.update", "comment.add", "project.create"],
                    weights=[25, 25, 15, 15, 15, 5],
                    k=1,
                )[0]

            if op_kind == "project.create":
                idx = len(acked_projects)
                pdir = workspace / f"repo-{idx}"
                pdir.mkdir(parents=True, exist_ok=True)
                res = call_with_recovery(
                    "project.create",
                    {
                        "name": f"vortex-proj-{seed}-{step}",
                        "directory": str(pdir),
                        "github_auto_link": False,
                    },
                )
                acked_projects[res["id"]] = {"id": res["id"], "name": res["name"]}
            elif op_kind == "card.create":
                pid = rng.choice(project_ids)
                title = f"Vortex Card {seed}-{step}"
                body = f"Initial body at step {step} (seed {seed})"
                res = call_with_recovery(
                    "card.create",
                    {
                        "project_id": pid,
                        "title": title,
                        "body": body,
                    },
                )
                acked_cards[res["id"]] = {
                    "id": res["id"],
                    "revision": res["revision"],
                    "title": res.get("title", title),
                    "body": res.get("body", body),
                }
            elif op_kind == "card.update":
                cid = rng.choice(card_ids)
                cur = acked_cards[cid]
                new_title = f"Vortex Card {seed}-{step} (edited)"
                new_body = f"Edited body at step {step} from rev {cur['revision']}"
                res = call_with_recovery(
                    "card.update",
                    {
                        "card_id": cid,
                        "revision": cur["revision"],
                        "title": new_title,
                        "body": new_body,
                    },
                    reconcile_entity=("card", cid),
                )
                acked_cards[cid] = {
                    "id": res["id"],
                    "revision": res["revision"],
                    "title": res.get("title", new_title),
                    "body": res.get("body", new_body),
                }
            elif op_kind == "note.create":
                pid = rng.choice(project_ids)
                note_title = f"vortex-note-{seed}-{step}"
                res = call_with_recovery(
                    "note.save",
                    {
                        "project_id": pid,
                        "title": note_title,
                        "body": f"Note content step {step}",
                    },
                    reconcile_entity=("note_title", (pid, note_title)),
                )
                acked_notes[res["id"]] = {
                    "id": res["id"],
                    "revision": res["revision"],
                    "title": res["title"],
                    "body": res["body"],
                }
            elif op_kind == "note.update":
                nid = rng.choice(note_ids)
                cur = acked_notes[nid]
                res = call_with_recovery(
                    "note.save",
                    {
                        "note_id": nid,
                        "revision": cur["revision"],
                        "title": cur["title"],
                        "body": f"Updated note body at step {step} from rev {cur['revision']}",
                    },
                    reconcile_entity=("note", nid),
                )
                acked_notes[nid] = {
                    "id": res["id"],
                    "revision": res["revision"],
                    "title": res["title"],
                    "body": res["body"],
                }
            elif op_kind == "comment.add":
                cid = rng.choice(card_ids)
                body = f"Vortex comment step {step} seed {seed}"
                res = call_with_recovery(
                    "comment.add",
                    {"card_id": cid, "body": body},
                )
                acked_comments[res["id"]] = {
                    "id": res["id"],
                    "card_id": cid,
                    "body": body,
                }

        # Explicit mid-stream TCP reset burst during active traffic: verify bounded
        # failure (no hung client), clean reconnect, and exact state consistency.
        proxy.set_faults_enabled(True)
        for forced_kind in ("pre_forward_rst", "mid_request_rst", "mid_response_rst"):
            proxy.force_next_fault(forced_kind)
            reset_observed = False
            try:
                tcp_rpc(proxy.host, proxy.port, "project.list", timeout=3.0)
            except TransportFaultError:
                reset_observed = True
            if not reset_observed:
                raise RuntimeError(f"Expected {forced_kind} to trigger TransportFaultError during active burst")
            mid_stream_reset_burst_survived += 1
            # Clean reconnect immediately after mid-stream reset.
            proxy.set_faults_enabled(False)
            reconnect_ping = tcp_rpc(proxy.host, proxy.port, "app.ping", timeout=3.0)
            if reconnect_ping.get("pid") != initial_pid:
                raise RuntimeError(f"Server PID unexpectedly changed during TCP reset burst: {reconnect_ping}")
            proxy.set_faults_enabled(True)

        proxy.set_faults_enabled(False)
        if (
            proxy.stats["pre_forward_resets"] < 1
            or proxy.stats["mid_request_resets"] < 1
            or proxy.stats["mid_response_resets"] < 1
        ):
            raise RuntimeError(f"TCP proxy did not exercise all reset modes: {proxy.stats}")
        verify_durability(
            proxy,
            acked_projects,
            acked_cards,
            acked_notes,
            acked_comments,
        )
        phases_passed.append("noise_tcp_resets")
        if sigstop_events >= 1:
            phases_passed.append("sigstop_cont")

        # Phase 2: Real concurrent active-write SIGKILL recovery.
        # Provision one dedicated card per concurrent writer so threads never race on
        # the same card's optimistic revision while hammering SQLite WAL concurrently.
        worker_count = max(2, active_writers)
        base_project_id = next(iter(acked_projects))
        worker_cards: list[str] = []
        for idx in range(worker_count):
            seed_title = f"Active-Write Seed Card {seed}-{idx}"
            seed_body = f"Initial active-write body {idx}"
            created = tcp_rpc(
                proxy.host,
                proxy.port,
                "card.create",
                {
                    "project_id": base_project_id,
                    "title": seed_title,
                    "body": seed_body,
                },
                timeout=5.0,
            )
            acked_cards[created["id"]] = {
                "id": created["id"],
                "revision": created["revision"],
                "title": created.get("title", seed_title),
                "body": created.get("body", seed_body),
            }
            worker_cards.append(created["id"])

        state_lock = threading.Lock()
        in_flight_card_updates: dict[str, dict[str, Any]] = {}
        storm_stop = threading.Event()
        enough_acked = threading.Event()
        min_acked_before_kill = worker_count
        worker_errors: list[BaseException] = []

        def active_writer_loop(worker_idx: int, owned_cid: str) -> None:
            nonlocal active_write_acked, active_write_aborted
            seq = 0
            while not storm_stop.is_set() and seq < 40:
                seq += 1
                mode = seq % 3
                try:
                    if mode == 1:
                        with state_lock:
                            cur = dict(acked_cards[owned_cid])
                            new_title = f"Active-Write Card {seed}-w{worker_idx}-s{seq}"
                            new_body = f"Concurrent WAL write w={worker_idx} seq={seq} prev_rev={cur['revision']}"
                            in_flight_card_updates[owned_cid] = {
                                "revision": cur["revision"] + 1,
                                "title": new_title,
                                "body": new_body,
                            }
                        res = tcp_rpc(
                            proxy.host,
                            proxy.port,
                            "card.update",
                            {
                                "card_id": owned_cid,
                                "revision": cur["revision"],
                                "title": new_title,
                                "body": new_body,
                            },
                            timeout=3.0,
                        )
                        with state_lock:
                            in_flight_card_updates.pop(owned_cid, None)
                            acked_cards[owned_cid] = {
                                "id": res["id"],
                                "revision": res["revision"],
                                "title": res.get("title", new_title),
                                "body": res.get("body", new_body),
                            }
                            active_write_acked += 1
                            if active_write_acked >= min_acked_before_kill:
                                enough_acked.set()
                    elif mode == 2:
                        title = f"Active-Write New Card {seed}-w{worker_idx}-s{seq}"
                        body = f"Concurrent create w={worker_idx} seq={seq}"
                        res = tcp_rpc(
                            proxy.host,
                            proxy.port,
                            "card.create",
                            {
                                "project_id": base_project_id,
                                "title": title,
                                "body": body,
                            },
                            timeout=3.0,
                        )
                        with state_lock:
                            acked_cards[res["id"]] = {
                                "id": res["id"],
                                "revision": res["revision"],
                                "title": res.get("title", title),
                                "body": res.get("body", body),
                            }
                            active_write_acked += 1
                            if active_write_acked >= min_acked_before_kill:
                                enough_acked.set()
                    else:
                        cbody = f"Concurrent comment w={worker_idx} seq={seq} seed={seed}"
                        res = tcp_rpc(
                            proxy.host,
                            proxy.port,
                            "comment.add",
                            {"card_id": owned_cid, "body": cbody},
                            timeout=3.0,
                        )
                        with state_lock:
                            acked_comments[res["id"]] = {
                                "id": res["id"],
                                "card_id": owned_cid,
                                "body": cbody,
                            }
                            active_write_acked += 1
                            if active_write_acked >= min_acked_before_kill:
                                enough_acked.set()
                except (TransportFaultError, RuntimeError):
                    with state_lock:
                        active_write_aborted += 1
                    if storm_stop.is_set():
                        break
                    # Connection failed due to SIGKILL; stop writing.
                    break
                except BaseException as exc:  # pragma: no cover - defensive
                    with state_lock:
                        worker_errors.append(exc)
                    break

        writer_threads = [
            threading.Thread(
                target=active_writer_loop,
                args=(idx, cid),
                name=f"vortex-active-writer-{idx}",
                daemon=True,
            )
            for idx, cid in enumerate(worker_cards)
        ]
        for thread in writer_threads:
            thread.start()

        # Wait until concurrent writes are actively committing, then SIGKILL mid-storm.
        if not enough_acked.wait(timeout=10.0):
            storm_stop.set()
            for thread in writer_threads:
                thread.join(timeout=5.0)
            raise RuntimeError(
                f"Active-write storm did not acknowledge >= {min_acked_before_kill} writes before SIGKILL "
                f"(got {active_write_acked})"
            )

        kill_process_group(server, signal.SIGKILL)
        server = None
        sigkill_restarts += 1
        storm_stop.set()

        for thread in writer_threads:
            thread.join(timeout=8.0)
            if thread.is_alive():
                raise RuntimeError(f"Active writer thread {thread.name} hung after SIGKILL")
        if worker_errors:
            raise RuntimeError(f"Unexpected error in active writer thread: {worker_errors[0]}")

        server = spawn_server(binary, canban_home, env, log_path)
        ping2 = wait_server_ready(proxy, server, canban_home)
        if ping2["pid"] == initial_pid:
            raise RuntimeError("Restarted server unexpectedly reused the exact same PID")

        # Verify every acknowledged write (including all writes acked right before
        # active-write SIGKILL) survived crash + restart via live read RPCs.
        verified_after_crash = verify_durability(
            proxy,
            acked_projects,
            acked_cards,
            acked_notes,
            acked_comments,
            in_flight_card_updates=in_flight_card_updates,
        )
        phases_passed.append("active_write_sigkill")

        # Post-restart liveness: issue one edit + one comment and verify they commit cleanly.
        if acked_cards:
            target_cid = next(iter(acked_cards))
            cur = acked_cards[target_cid]
            post_body = cur["body"] + "\npost-recovery-verified"
            updated = tcp_rpc(
                proxy.host,
                proxy.port,
                "card.update",
                {
                    "card_id": target_cid,
                    "revision": cur["revision"],
                    "title": cur["title"],
                    "body": post_body,
                },
            )
            acked_cards[target_cid] = {
                "id": updated["id"],
                "revision": updated["revision"],
                "title": updated.get("title", cur["title"]),
                "body": updated.get("body", post_body),
            }
            post_comment_body = f"Post-SIGKILL recovery check seed={seed}"
            post_comment = tcp_rpc(
                proxy.host,
                proxy.port,
                "comment.add",
                {"card_id": target_cid, "body": post_comment_body},
            )
            acked_comments[post_comment["id"]] = {
                "id": post_comment["id"],
                "card_id": target_cid,
                "body": post_comment_body,
            }

        verified_final = verify_durability(
            proxy,
            acked_projects,
            acked_cards,
            acked_notes,
            acked_comments,
        )
        phases_passed.append("post_recovery_liveness")

        # Graceful shutdown before direct on-disk SQLite integrity verification.
        tcp_rpc(proxy.host, proxy.port, "app.shutdown", {"expected_pid": server.pid})
        server.wait(timeout=15.0)
        server = None

        sqlite_report = verify_sqlite_integrity(canban_home / "canban.sqlite")
        phases_passed.append("sqlite_integrity")
        elapsed_s = round(time.monotonic() - started_at, 3)

        report = {
            "status": "PASS",
            "seed": seed,
            "ops": ops,
            "binary": str(binary),
            "elapsed_seconds": elapsed_s,
            "phases_passed": phases_passed,
            "faults": {
                "latency_injections": proxy.stats["latency_injections"],
                "pre_forward_resets": proxy.stats["pre_forward_resets"],
                "mid_request_resets": proxy.stats["mid_request_resets"],
                "mid_response_resets": proxy.stats["mid_response_resets"],
                "mid_stream_reset_burst_survived": mid_stream_reset_burst_survived,
                "transport_retries": transport_retries,
                "ambiguous_writes_reconciled": ambiguous_writes_reconciled,
                "sigstop_cont_cycles": sigstop_events,
                "sigkill_restarts": sigkill_restarts,
            },
            "active_write_sigkill": {
                "writers": worker_count,
                "acked_before_sigkill": active_write_acked,
                "in_flight_aborted": active_write_aborted,
                "in_flight_committed": verified_after_crash["in_flight_committed"],
            },
            "verified_after_crash": verified_after_crash,
            "verified_final": verified_final,
            "sqlite": sqlite_report,
        }

        if report_json is not None:
            report_json.parent.mkdir(parents=True, exist_ok=True)
            report_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        return report
    finally:
        proxy.close()
        if server is not None:
            try:
                os.killpg(os.getpgid(server.pid), signal.SIGCONT)
            except OSError:
                pass
            kill_process_group(server, signal.SIGKILL)
        shutil.rmtree(workspace, ignore_errors=True)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Lightweight real-process black-box fault-injection calibration harness (Vortex-Lite)."
    )
    parser.add_argument(
        "--bin",
        dest="binary",
        default=None,
        help="Path to compiled `canban` binary (auto-discovers/builds via CARGO_TARGET_DIR when omitted).",
    )
    parser.add_argument("--seed", type=int, default=2026, help="Deterministic PRNG seed (default: 2026).")
    parser.add_argument("--ops", type=int, default=12, help="Number of workload operations (default: 12).")
    parser.add_argument(
        "--active-writers",
        type=int,
        default=3,
        help="Concurrent writer threads during the active-write SIGKILL phase (default: 3).",
    )
    parser.add_argument(
        "--report-json",
        type=Path,
        default=None,
        help="Optional path to write structured JSON report.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    if args.ops < 1:
        print("[vortex-lite] ERROR: --ops must be >= 1", file=sys.stderr)
        return 2
    try:
        binary = resolve_binary(args.binary)
        report = run_vortex_lite(
            binary=binary,
            seed=args.seed,
            ops=args.ops,
            active_writers=args.active_writers,
            report_json=args.report_json,
        )
    except (DurabilityViolation, IntegrityViolation) as exc:
        print(f"[vortex-lite] FAIL: {exc}", file=sys.stderr, flush=True)
        return 1
    except Exception as exc:
        print(f"[vortex-lite] ERROR: {exc}", file=sys.stderr, flush=True)
        return 1

    f = report["faults"]
    aw = report["active_write_sigkill"]
    v = report["verified_final"]
    phases = ",".join(report["phases_passed"])
    print(
        f"[vortex-lite] PASS seed={report['seed']} ops={report['ops']} elapsed={report['elapsed_seconds']}s | "
        f"phases=[{phases}] | "
        f"faults(latency={f['latency_injections']}, pre_rst={f['pre_forward_resets']}, "
        f"mid_req_rst={f['mid_request_resets']}, mid_resp_rst={f['mid_response_resets']}, "
        f"burst_resets={f['mid_stream_reset_burst_survived']}, sigstop={f['sigstop_cont_cycles']}, "
        f"sigkill={f['sigkill_restarts']}) | "
        f"active_sigkill(writers={aw['writers']}, acked={aw['acked_before_sigkill']}, "
        f"aborted={aw['in_flight_aborted']}, in_flight_committed={aw['in_flight_committed']}) | "
        f"verified(projects={v['projects']}, cards={v['cards']}, notes={v['notes']}, comments={v['comments']}) | "
        f"sqlite(quick_check={report['sqlite']['quick_check']}, fk={report['sqlite']['foreign_key_check']})",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
