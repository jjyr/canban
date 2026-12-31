#!/usr/bin/env python3
"""Real-process black-box fault-injection calibration harness (Vortex-Lite).

Inspired by TigerBeetle's `src/vortex.zig`, this harness complements in-process
`canban-sim` DST by driving real compiled `canban` AppServer binaries backed by
real SQLite WAL files on disk through:
  - Online `Model.reconcile()` linearizability & durability checking across
    every fault cycle (monotonic card/note revisions, zero lost ACKed writes)
  - A local TCP-to-Unix fault-injecting proxy (latency + pre-forward, mid-request,
    and mid-response TCP RST/truncation during active traffic + reconnect)
  - A real 2-process multi-host topology (`local` + `remote` AppServers) over
    Noise_XX E2EE TCP through `FaultyProxy` (delay jitter, mid-stream TCP RST,
    and controlled byte-level wire corruption verifying Noise AEAD rejection)
  - Real OS process freeze/thaw (`SIGSTOP` -> pause -> `SIGCONT`)
  - Real concurrent active-write crash (`SIGKILL` while writer threads are
    actively committing SQLite WAL writes) + restart on the same isolated data dir
  - Optional `--duration <secs>` randomized continuous soak mode
  - Optional `--prev-binary <path>` cross-version cold-upgrade retention probe

Post-fault verification confirms that every acknowledged write (projects, cards,
edits, notes, comments, workflows) survives recovery with exact IDs and
monotonic revisions (`LinearizabilityViolation` / `DurabilityViolation` on
loss or regression), and that on-disk SQLite on every host passes
`PRAGMA quick_check` and `PRAGMA foreign_key_check` (`IntegrityViolation`).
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
from typing import Any, Callable

REPO = Path(__file__).resolve().parents[1]
SOCKET_READ_LIMIT = 8 * 1024 * 1024


class LinearizabilityViolation(RuntimeError):
    """Raised when live server state violates monotonic revisions or linearizable values."""


class DurabilityViolation(RuntimeError):
    """Raised when an acknowledged write is missing after fault recovery or upgrade."""


class IntegrityViolation(RuntimeError):
    """Raised when on-disk SQLite integrity or Noise AEAD rejection checks fail."""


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
        for profile in ("sim-release", "debug", "release"):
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


class Model:
    """Online linearizability & durability model tracking all ACKed entities and monotonic revisions."""

    def __init__(self, host_label: str = "local") -> None:
        self.host_label = host_label
        self._lock = threading.Lock()
        self.projects: dict[str, dict[str, Any]] = {}
        self.cards: dict[str, dict[str, Any]] = {}
        self.notes: dict[str, dict[str, Any]] = {}
        self.comments: dict[str, dict[str, Any]] = {}
        self.in_flight_card_updates: dict[str, dict[str, Any]] = {}
        self.reconcile_cycles = 0
        self.in_flight_committed_total = 0

    def record_project(self, pid: str, name: str) -> None:
        with self._lock:
            self.projects[pid] = {"id": pid, "name": name}

    def record_card(self, cid: str, revision: int, title: str, body: str) -> None:
        with self._lock:
            prev = self.cards.get(cid)
            if prev is not None and revision < prev["revision"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): card {cid} revision regressed "
                    f"from {prev['revision']} to {revision}"
                )
            self.cards[cid] = {
                "id": cid,
                "revision": revision,
                "title": title,
                "body": body,
            }

    def record_note(self, nid: str, revision: int, title: str, body: str) -> None:
        with self._lock:
            prev = self.notes.get(nid)
            if prev is not None and revision < prev["revision"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): note {nid} revision regressed "
                    f"from {prev['revision']} to {revision}"
                )
            self.notes[nid] = {
                "id": nid,
                "revision": revision,
                "title": title,
                "body": body,
            }

    def record_comment(self, comment_id: str, card_id: str, body: str) -> None:
        with self._lock:
            self.comments[comment_id] = {
                "id": comment_id,
                "card_id": card_id,
                "body": body,
            }

    def set_in_flight_card_update(self, cid: str, revision: int, title: str, body: str) -> None:
        with self._lock:
            self.in_flight_card_updates[cid] = {
                "revision": revision,
                "title": title,
                "body": body,
            }

    def clear_in_flight_card_update(self, cid: str) -> None:
        with self._lock:
            self.in_flight_card_updates.pop(cid, None)

    def clear_all_in_flight(self) -> None:
        with self._lock:
            self.in_flight_card_updates.clear()

    def project_ids(self) -> list[str]:
        with self._lock:
            return list(self.projects.keys())

    def card_ids(self) -> list[str]:
        with self._lock:
            return list(self.cards.keys())

    def note_ids(self) -> list[str]:
        with self._lock:
            return list(self.notes.keys())

    def get_card(self, cid: str) -> dict[str, Any]:
        with self._lock:
            return dict(self.cards[cid])

    def get_note(self, nid: str) -> dict[str, Any]:
        with self._lock:
            return dict(self.notes[nid])

    def reconcile(
        self,
        rpc_fn: Callable[[str, dict[str, Any] | None], Any],
        check_in_flight: bool = False,
    ) -> dict[str, int]:
        """Reconcile live server state against all ACKed writes and monotonic revisions."""
        with self._lock:
            projects_snap = dict(self.projects)
            cards_snap = {k: dict(v) for k, v in self.cards.items()}
            notes_snap = {k: dict(v) for k, v in self.notes.items()}
            comments_snap = {k: dict(v) for k, v in self.comments.items()}
            in_flight_snap = {k: dict(v) for k, v in self.in_flight_card_updates.items()} if check_in_flight else {}

        in_flight_committed = 0
        projects_list = rpc_fn("project.list", {})
        projects_by_id = {item["id"]: item for item in projects_list}
        for pid, expected in projects_snap.items():
            actual = projects_by_id.get(pid)
            if actual is None:
                raise DurabilityViolation(
                    f"DURABILITY VIOLATION ({self.host_label}): acknowledged project {pid} missing after recovery"
                )
            if actual.get("name") != expected["name"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): project {pid} name mismatch: "
                    f"got {actual.get('name')!r}, expected {expected['name']!r}"
                )

        promoted_cards: dict[str, dict[str, Any]] = {}
        for cid, expected in cards_snap.items():
            try:
                actual = rpc_fn("card.get", {"card_id": cid, "view": "full"})
            except RuntimeError as exc:
                raise DurabilityViolation(
                    f"DURABILITY VIOLATION ({self.host_label}): acknowledged card {cid} "
                    f"(expected rev {expected['revision']}) missing after recovery: {exc}"
                ) from exc

            actual_rev = actual.get("revision")
            if not isinstance(actual_rev, int) or actual_rev < expected["revision"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): card {cid} revision regressed: "
                    f"got {actual_rev}, expected >= {expected['revision']}"
                )

            candidate = in_flight_snap.get(cid)
            matches_acked = (
                actual_rev == expected["revision"]
                and actual.get("title") == expected["title"]
                and actual.get("body") == expected["body"]
            )
            matches_in_flight = (
                candidate is not None
                and actual_rev == candidate["revision"]
                and actual.get("title") == candidate["title"]
                and actual.get("body") == candidate["body"]
            )
            if matches_in_flight:
                promoted_cards[cid] = {
                    "id": actual["id"],
                    "revision": actual_rev,
                    "title": actual["title"],
                    "body": actual["body"],
                }
                in_flight_committed += 1
            elif not matches_acked:
                if actual_rev != expected["revision"]:
                    raise LinearizabilityViolation(
                        f"LINEARIZABILITY VIOLATION ({self.host_label}): card {cid} revision mismatch: "
                        f"got {actual_rev}, expected {expected['revision']}"
                    )
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): card {cid} payload mismatch after recovery: "
                    f"got title={actual.get('title')!r} body={actual.get('body')!r}, "
                    f"expected title={expected['title']!r} body={expected['body']!r}"
                )

        for nid, expected in notes_snap.items():
            try:
                actual = rpc_fn("note.get", {"note_id": nid})
            except RuntimeError as exc:
                raise DurabilityViolation(
                    f"DURABILITY VIOLATION ({self.host_label}): acknowledged note {nid} "
                    f"(expected rev {expected['revision']}) missing after recovery: {exc}"
                ) from exc
            actual_rev = actual.get("revision")
            if not isinstance(actual_rev, int) or actual_rev < expected["revision"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): note {nid} revision regressed: "
                    f"got {actual_rev}, expected >= {expected['revision']}"
                )
            if actual_rev != expected["revision"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): note {nid} revision mismatch: "
                    f"got {actual_rev}, expected {expected['revision']}"
                )
            if actual.get("title") != expected["title"] or actual.get("body") != expected["body"]:
                raise LinearizabilityViolation(
                    f"LINEARIZABILITY VIOLATION ({self.host_label}): note {nid} payload mismatch after recovery"
                )

        comments_by_card: dict[str, list[dict[str, Any]]] = {}
        for comment in comments_snap.values():
            comments_by_card.setdefault(comment["card_id"], []).append(comment)

        for cid, expected_comments in comments_by_card.items():
            timeline = rpc_fn(
                "timeline.list",
                {"card_id": cid, "limit": 200, "kinds": ["comment.created"], "view": "full"},
            )
            items_by_id = {item["id"]: item for item in timeline.get("events", [])}
            for expected in expected_comments:
                actual = items_by_id.get(expected["id"])
                if actual is None:
                    raise DurabilityViolation(
                        f"DURABILITY VIOLATION ({self.host_label}): acknowledged comment {expected['id']} "
                        f"on card {cid} missing after recovery"
                    )
                actual_body = actual.get("body") or actual.get("data", {}).get("body") or actual.get("message")
                if actual_body != expected["body"]:
                    raise LinearizabilityViolation(
                        f"LINEARIZABILITY VIOLATION ({self.host_label}): comment {expected['id']} body mismatch"
                    )

        with self._lock:
            for cid, promoted in promoted_cards.items():
                self.cards[cid] = promoted
                self.in_flight_card_updates.pop(cid, None)
            self.reconcile_cycles += 1
            self.in_flight_committed_total += in_flight_committed
            return {
                "projects": len(self.projects),
                "cards": len(self.cards),
                "notes": len(self.notes),
                "comments": len(self.comments),
                "in_flight_committed": in_flight_committed,
                "reconcile_cycles": self.reconcile_cycles,
            }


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


class FaultyProxy:
    """Bidirectional TCP-to-TCP proxy for Noise_XX multi-host traffic.

    Injects delay jitter, mid-stream TCP RST, and controlled byte-level
    ciphertext corruption to verify Noise_XX AEAD authentication rejection.
    """

    def __init__(self, upstream_host: str, upstream_port: int, seed: int) -> None:
        self.upstream_host = upstream_host
        self.upstream_port = upstream_port
        self._rng = random.Random(seed ^ 0xA5A5_4242)
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._mode = "pass"
        self._next_forced_mode: str | None = None
        self._threads: list[threading.Thread] = []
        self._active_sockets: set[socket.socket] = set()

        self.stats = {
            "connections": 0,
            "delay_injections": 0,
            "mid_stream_resets": 0,
            "byte_corruptions": 0,
        }

        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._listener.bind(("127.0.0.1", 0))
        self._listener.listen(64)
        self._listener.settimeout(0.2)
        self.host, self.port = self._listener.getsockname()
        self._accept_thread = threading.Thread(
            target=self._accept_loop,
            name="vortex-noise-proxy-accept",
            daemon=True,
        )

    def start(self) -> None:
        self._accept_thread.start()

    def set_mode(self, mode: str) -> None:
        if mode not in ("pass", "delay", "mid_stream_rst", "corrupt"):
            raise ValueError(f"Unsupported FaultyProxy mode: {mode}")
        with self._lock:
            self._mode = mode

    def force_next_mode(self, mode: str) -> None:
        if mode not in ("pass", "delay", "mid_stream_rst", "corrupt"):
            raise ValueError(f"Unsupported FaultyProxy mode: {mode}")
        with self._lock:
            self._next_forced_mode = mode

    def _next_connection_mode(self) -> str:
        with self._lock:
            if self._next_forced_mode is not None:
                mode = self._next_forced_mode
                self._next_forced_mode = None
                return mode
            return self._mode

    def _register_sock(self, sock: socket.socket) -> None:
        with self._lock:
            self._active_sockets.add(sock)

    def _unregister_sock(self, sock: socket.socket) -> None:
        with self._lock:
            self._active_sockets.discard(sock)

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
            mode = self._next_connection_mode()
            worker = threading.Thread(
                target=self._handle_conn,
                args=(client_sock, mode),
                name="vortex-noise-proxy-conn",
                daemon=True,
            )
            with self._lock:
                self._threads = [t for t in self._threads if t.is_alive()]
                self._threads.append(worker)
            worker.start()

    def _handle_conn(self, client_sock: socket.socket, mode: str) -> None:
        upstream: socket.socket | None = None
        self._register_sock(client_sock)
        try:
            upstream = socket.create_connection((self.upstream_host, self.upstream_port), timeout=5.0)
            self._register_sock(upstream)
            client_sock.settimeout(1.0)
            upstream.settimeout(1.0)

            done = threading.Event()
            fault_fired = threading.Event()

            def relay(src: socket.socket, dst: socket.socket, direction: str) -> None:
                chunks_seen = 0
                try:
                    while not self._stop.is_set() and not done.is_set():
                        try:
                            data = src.recv(4096)
                        except socket.timeout:
                            continue
                        except OSError:
                            break
                        if not data:
                            break
                        chunks_seen += 1

                        if mode == "delay":
                            delay_s = self._rng.uniform(0.005, 0.025)
                            with self._lock:
                                self.stats["delay_injections"] += 1
                            time.sleep(delay_s)
                        elif mode == "mid_stream_rst" and direction == "c2s" and not fault_fired.is_set():
                            # Forward partial handshake/frame bytes then abruptly RST both peers.
                            fault_fired.set()
                            with self._lock:
                                self.stats["mid_stream_resets"] += 1
                            split = max(1, len(data) // 2)
                            try:
                                dst.sendall(data[:split])
                            except OSError:
                                pass
                            _send_tcp_rst(dst)
                            _send_tcp_rst(src)
                            done.set()
                            return
                        elif (
                            mode == "corrupt"
                            and direction == "s2c"
                            and chunks_seen >= 1
                            and len(data) >= 16
                            and not fault_fired.is_set()
                        ):
                            # Corrupt Noise_XX handshake/AEAD ciphertext bytes in-flight.
                            # Flipping bytes past the 2-byte length header preserves framing
                            # so the Noise_XX AEAD receiver deterministically fails MAC verification.
                            fault_fired.set()
                            with self._lock:
                                self.stats["byte_corruptions"] += 1
                            mutated = bytearray(data)
                            start = min(len(mutated) - 1, max(4, len(mutated) // 2))
                            end = min(len(mutated), start + 4)
                            for idx in range(start, end):
                                mutated[idx] ^= 0xA5
                            data = bytes(mutated)

                        dst.sendall(data)
                except OSError:
                    pass
                finally:
                    done.set()
                    try:
                        dst.shutdown(socket.SHUT_WR)
                    except OSError:
                        pass

            t_c2s = threading.Thread(target=relay, args=(client_sock, upstream, "c2s"), daemon=True)
            t_s2c = threading.Thread(target=relay, args=(upstream, client_sock, "s2c"), daemon=True)
            t_c2s.start()
            t_s2c.start()
            t_c2s.join(timeout=15.0)
            t_s2c.join(timeout=15.0)
        except OSError:
            _send_tcp_rst(client_sock)
        finally:
            if upstream is not None:
                self._unregister_sock(upstream)
                try:
                    upstream.close()
                except OSError:
                    pass
            self._unregister_sock(client_sock)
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
        with self._lock:
            sockets = list(self._active_sockets)
        for sock in sockets:
            try:
                sock.close()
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


def unix_rpc(
    sock_path: Path,
    method: str,
    params: dict[str, Any] | None = None,
    timeout: float = 10.0,
) -> Any:
    payload = (
        json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}}) + "\n"
    ).encode("utf-8")
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout)
            sock.connect(str(sock_path))
            sock.sendall(payload)
            buf = bytearray()
            while b"\n" not in buf:
                chunk = sock.recv(4096)
                if not chunk:
                    raise TransportFaultError(f"EOF waiting for unix response to {method}")
                buf.extend(chunk)
                if len(buf) > SOCKET_READ_LIMIT:
                    raise TransportFaultError(f"Unix response exceeded limit for {method}")
    except (OSError, TimeoutError) as exc:
        raise TransportFaultError(f"Unix transport error on {method}: {exc}") from exc

    try:
        decoded = json.loads(buf.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise TransportFaultError(f"Invalid JSON unix response to {method}: {exc}") from exc

    if "error" in decoded:
        raise RuntimeError(f"RPC error on {method}: {decoded['error']}")
    return decoded["result"]


def cli_remote_rpc(
    binary: Path,
    local_home: Path,
    local_env: dict[str, str],
    endpoint_uri: str,
    method: str,
    params: dict[str, Any] | None = None,
    timeout: float = 10.0,
) -> Any:
    """Invoke a real Noise_XX E2EE TCP RPC via the compiled `canban` CLI binary."""
    cmd = [
        str(binary),
        "--home",
        str(local_home),
        "--endpoint",
        endpoint_uri,
        "call",
        method,
        json.dumps(params or {}),
    ]
    try:
        proc = subprocess.run(
            cmd,
            env=local_env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise TransportFaultError(f"CLI Noise_XX RPC timeout on {method}") from exc

    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise TransportFaultError(f"CLI Noise_XX RPC failed ({proc.returncode}) on {method}: {detail}")

    out = proc.stdout.strip()
    try:
        return json.loads(out)
    except json.JSONDecodeError as exc:
        raise TransportFaultError(f"CLI Noise_XX RPC returned non-JSON on {method}: {out!r}") from exc


def spawn_server(
    binary: Path,
    canban_home: Path,
    env: dict[str, str],
    log_path: Path,
    listen: str | None = None,
) -> subprocess.Popen[bytes]:
    cmd = [str(binary), "--home", str(canban_home), "serve"]
    if listen is not None:
        cmd.extend(["--listen", listen])
    log_file = log_path.open("ab")
    try:
        proc = subprocess.Popen(
            cmd,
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
    rpc_fn: Callable[[str, dict[str, Any] | None], Any],
    proc: subprocess.Popen[bytes],
    canban_home: Path,
    timeout: float = 20.0,
) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"AppServer exited prematurely with code {proc.returncode}")
        try:
            info = rpc_fn("app.ping", {})
            if isinstance(info, dict) and info.get("pid") == proc.pid:
                if Path(info["home"]).resolve() != canban_home.resolve():
                    raise RuntimeError(f"AppServer home mismatch: {info['home']} != {canban_home}")
                return info
        except (TransportFaultError, RuntimeError):
            pass
        time.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for AppServer (pid={proc.pid}) readiness")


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


def _execute_local_mutation(
    rng: random.Random,
    seed: int,
    step: int,
    workspace: Path,
    model: Model,
    call_with_recovery: Callable[..., Any],
) -> None:
    project_ids = model.project_ids()
    card_ids = model.card_ids()
    note_ids = model.note_ids()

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
        idx = len(project_ids)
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
        model.record_project(res["id"], res["name"])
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
        model.record_card(res["id"], res["revision"], res.get("title", title), res.get("body", body))
    elif op_kind == "card.update":
        cid = rng.choice(card_ids)
        cur = model.get_card(cid)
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
        model.record_card(res["id"], res["revision"], res.get("title", new_title), res.get("body", new_body))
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
        model.record_note(res["id"], res["revision"], res["title"], res["body"])
    elif op_kind == "note.update":
        nid = rng.choice(note_ids)
        cur = model.get_note(nid)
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
        model.record_note(res["id"], res["revision"], res["title"], res["body"])
    elif op_kind == "comment.add":
        cid = rng.choice(card_ids)
        body = f"Vortex comment step {step} seed {seed}"
        res = call_with_recovery(
            "comment.add",
            {"card_id": cid, "body": body},
        )
        model.record_comment(res["id"], cid, body)


def _run_sigstop_cycle(
    server: subprocess.Popen[bytes],
    expected_pid: int,
    proxy: TcpFaultProxy,
    model: Model,
) -> None:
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
    if resumed.get("pid") != expected_pid:
        raise RuntimeError(f"Unexpected PID change across SIGSTOP/SIGCONT: {resumed}")
    model.reconcile(lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p))


def _run_active_write_sigkill_cycle(
    binary: Path,
    canban_home: Path,
    env: dict[str, str],
    log_path: Path,
    proxy: TcpFaultProxy,
    server: subprocess.Popen[bytes],
    model: Model,
    seed: int,
    cycle_tag: int,
    active_writers: int,
) -> tuple[subprocess.Popen[bytes], dict[str, int]]:
    """Run concurrent active writers, SIGKILL mid-storm, restart, and reconcile."""
    proxy.set_faults_enabled(False)
    old_pid = server.pid
    worker_count = max(2, active_writers)
    base_project_id = model.project_ids()[0]
    worker_cards: list[str] = []
    for idx in range(worker_count):
        seed_title = f"Active-Write Seed Card {seed}-c{cycle_tag}-{idx}"
        seed_body = f"Initial active-write body c={cycle_tag} w={idx}"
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
        model.record_card(
            created["id"],
            created["revision"],
            created.get("title", seed_title),
            created.get("body", seed_body),
        )
        worker_cards.append(created["id"])

    state_lock = threading.Lock()
    storm_stop = threading.Event()
    enough_acked = threading.Event()
    min_acked_before_kill = worker_count
    worker_errors: list[BaseException] = []
    active_write_acked = 0
    active_write_aborted = 0

    def active_writer_loop(worker_idx: int, owned_cid: str) -> None:
        nonlocal active_write_acked, active_write_aborted
        seq = 0
        while not storm_stop.is_set() and seq < 40:
            seq += 1
            mode = seq % 3
            try:
                if mode == 1:
                    cur = model.get_card(owned_cid)
                    new_title = f"Active-Write Card {seed}-c{cycle_tag}-w{worker_idx}-s{seq}"
                    new_body = f"Concurrent WAL write c={cycle_tag} w={worker_idx} seq={seq} prev_rev={cur['revision']}"
                    model.set_in_flight_card_update(owned_cid, cur["revision"] + 1, new_title, new_body)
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
                    model.clear_in_flight_card_update(owned_cid)
                    model.record_card(
                        res["id"],
                        res["revision"],
                        res.get("title", new_title),
                        res.get("body", new_body),
                    )
                    with state_lock:
                        active_write_acked += 1
                        if active_write_acked >= min_acked_before_kill:
                            enough_acked.set()
                elif mode == 2:
                    title = f"Active-Write New Card {seed}-c{cycle_tag}-w{worker_idx}-s{seq}"
                    body = f"Concurrent create c={cycle_tag} w={worker_idx} seq={seq}"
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
                    model.record_card(
                        res["id"],
                        res["revision"],
                        res.get("title", title),
                        res.get("body", body),
                    )
                    with state_lock:
                        active_write_acked += 1
                        if active_write_acked >= min_acked_before_kill:
                            enough_acked.set()
                else:
                    cbody = f"Concurrent comment c={cycle_tag} w={worker_idx} seq={seq} seed={seed}"
                    res = tcp_rpc(
                        proxy.host,
                        proxy.port,
                        "comment.add",
                        {"card_id": owned_cid, "body": cbody},
                        timeout=3.0,
                    )
                    model.record_comment(res["id"], owned_cid, cbody)
                    with state_lock:
                        active_write_acked += 1
                        if active_write_acked >= min_acked_before_kill:
                            enough_acked.set()
            except (TransportFaultError, RuntimeError):
                with state_lock:
                    active_write_aborted += 1
                break
            except BaseException as exc:  # pragma: no cover - defensive
                with state_lock:
                    worker_errors.append(exc)
                break

    writer_threads = [
        threading.Thread(
            target=active_writer_loop,
            args=(idx, cid),
            name=f"vortex-active-writer-{cycle_tag}-{idx}",
            daemon=True,
        )
        for idx, cid in enumerate(worker_cards)
    ]
    for thread in writer_threads:
        thread.start()

    if not enough_acked.wait(timeout=10.0):
        storm_stop.set()
        for thread in writer_threads:
            thread.join(timeout=5.0)
        raise RuntimeError(
            f"Active-write storm did not acknowledge >= {min_acked_before_kill} writes before SIGKILL "
            f"(got {active_write_acked})"
        )

    kill_process_group(server, signal.SIGKILL)
    storm_stop.set()

    for thread in writer_threads:
        thread.join(timeout=8.0)
        if thread.is_alive():
            raise RuntimeError(f"Active writer thread {thread.name} hung after SIGKILL")
    if worker_errors:
        raise RuntimeError(f"Unexpected error in active writer thread: {worker_errors[0]}")

    new_server = spawn_server(binary, canban_home, env, log_path)
    ping2 = wait_server_ready(
        lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p, timeout=2.0),
        new_server,
        canban_home,
    )
    if ping2["pid"] == old_pid:
        raise RuntimeError("Restarted server unexpectedly reused the exact same PID")

    reconciled = model.reconcile(
        lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p),
        check_in_flight=True,
    )
    model.clear_all_in_flight()

    return new_server, {
        "writers": worker_count,
        "acked_before_sigkill": active_write_acked,
        "in_flight_aborted": active_write_aborted,
        "in_flight_committed": reconciled["in_flight_committed"],
    }


class MultiHostCluster:
    """Manages a real 2-process (`local` + `remote`) Noise_XX topology via `FaultyProxy`."""

    def __init__(self, binary: Path, workspace: Path, seed: int) -> None:
        self.binary = binary
        self.seed = seed
        self.remote_workspace = workspace / "remote-host"
        self.remote_home, self.remote_env = make_isolated_env(self.remote_workspace)
        self.remote_log = self.remote_workspace / "remote-server.log"
        self.remote_sock = self.remote_home / "app.sock"
        self.remote_proc: subprocess.Popen[bytes] | None = None
        self.faulty_proxy: FaultyProxy | None = None
        self.remote_model = Model(host_label="remote")
        self.remote_endpoint_uri: str = ""
        self.remote_pid: int = 0
        self.client_env: dict[str, str] = {}

        self.noise_rpcs_ok = 0
        self.corrupt_rejections = 0
        self.rst_rejections = 0
        self.reconnects_ok = 0

    def start_and_pair(self, local_home: Path, local_env: dict[str, str]) -> None:
        self.remote_proc = spawn_server(
            self.binary,
            self.remote_home,
            self.remote_env,
            self.remote_log,
            listen="127.0.0.1:0",
        )
        ping = wait_server_ready(
            lambda m, p=None: unix_rpc(self.remote_sock, m, p, timeout=2.0),
            self.remote_proc,
            self.remote_home,
        )
        self.remote_pid = ping["pid"]

        # Authorize `local` AppServer's real Noise_XX X25519 identity keypair on `remote`.
        local_dev_info = unix_rpc(local_home / "app.sock", "device.list", {})
        local_pubkey = local_dev_info.get("server_pubkey")
        local_key_path = local_home / "noise.key"
        if not local_pubkey or not local_key_path.is_file():
            raise RuntimeError(f"Local daemon did not expose Noise_XX keypair: {local_dev_info}")
        local_priv_hex = local_key_path.read_text(encoding="utf-8").strip()
        self.client_env = dict(local_env)
        self.client_env["CANBAN_CLIENT_KEY"] = local_priv_hex

        auth_res = unix_rpc(
            self.remote_sock,
            "device.authorize",
            {"pubkey": local_pubkey, "name": "vortex-local-host"},
        )
        server_pubkey = auth_res.get("server_pubkey")
        remote_dev_info = unix_rpc(self.remote_sock, "device.list", {})
        listen_addrs = remote_dev_info.get("listen_addrs") or []
        if not listen_addrs or not server_pubkey:
            raise RuntimeError(f"Remote daemon did not expose Noise_XX TCP listener: {remote_dev_info}")
        host_str, port_str = listen_addrs[0].rsplit(":", 1)
        remote_tcp_port = int(port_str)

        self.faulty_proxy = FaultyProxy(host_str, remote_tcp_port, seed=self.seed)
        self.faulty_proxy.start()

        self.remote_endpoint_uri = f"tcp://{self.faulty_proxy.host}:{self.faulty_proxy.port}?pk={server_pubkey}"

        # Verify authenticated Noise_XX E2EE TCP handshake from `local` -> `FaultyProxy` -> `remote`.
        pair_ping = cli_remote_rpc(
            self.binary,
            local_home,
            self.client_env,
            self.remote_endpoint_uri,
            "app.ping",
            {},
        )
        if pair_ping.get("pid") != self.remote_pid:
            raise RuntimeError(f"Noise_XX paired ping targeted unexpected remote PID: {pair_ping}")
        self.noise_rpcs_ok += 1

        # Seed initial project on remote host via Noise_XX TCP through FaultyProxy.
        remote_repo = self.remote_workspace / "remote-repo-0"
        remote_repo.mkdir(parents=True, exist_ok=True)
        self.faulty_proxy.set_mode("delay")
        proj = cli_remote_rpc(
            self.binary,
            local_home,
            self.client_env,
            self.remote_endpoint_uri,
            "project.create",
            {
                "name": f"vortex-remote-proj-{self.seed}",
                "directory": str(remote_repo),
                "github_auto_link": False,
            },
        )
        self.remote_model.record_project(proj["id"], proj["name"])
        self.noise_rpcs_ok += 1
        self.faulty_proxy.set_mode("pass")

    def run_fault_cycle(
        self,
        local_home: Path,
        _local_env: dict[str, str],
        cycle_idx: int,
    ) -> dict[str, int]:
        """Exercise delay jitter, mid-stream RST, byte-level Noise AEAD corruption, and reconcile."""
        assert self.faulty_proxy is not None
        pid = self.remote_model.project_ids()[0]

        # 1. Write under delay jitter over Noise_XX TCP.
        self.faulty_proxy.set_mode("delay")
        title = f"Remote Noise Card {self.seed}-c{cycle_idx}"
        body = f"Written over Noise_XX FaultyProxy cycle={cycle_idx}"
        created = cli_remote_rpc(
            self.binary,
            local_home,
            self.client_env,
            self.remote_endpoint_uri,
            "card.create",
            {"project_id": pid, "title": title, "body": body},
        )
        self.remote_model.record_card(
            created["id"],
            created["revision"],
            created.get("title", title),
            created.get("body", body),
        )
        self.noise_rpcs_ok += 1

        # 2. Inject mid-stream TCP RST on Noise_XX wire -> verify bounded rejection & clean reconnect.
        self.faulty_proxy.set_mode("pass")
        self.faulty_proxy.force_next_mode("mid_stream_rst")
        rst_rejected = False
        try:
            cli_remote_rpc(
                self.binary,
                local_home,
                self.client_env,
                self.remote_endpoint_uri,
                "app.ping",
                {},
                timeout=5.0,
            )
        except TransportFaultError:
            rst_rejected = True
            self.rst_rejections += 1
        if not rst_rejected:
            raise IntegrityViolation("INTEGRITY VIOLATION: Noise_XX client ignored mid-stream TCP RST")

        ping_after_rst = cli_remote_rpc(
            self.binary,
            local_home,
            self.client_env,
            self.remote_endpoint_uri,
            "app.ping",
            {},
            timeout=5.0,
        )
        if ping_after_rst.get("pid") != self.remote_pid:
            raise RuntimeError(f"Remote PID changed after TCP RST: {ping_after_rst}")
        self.reconnects_ok += 1
        self.noise_rpcs_ok += 1

        # 3. Inject controlled byte-level wire corruption -> Noise_XX AEAD MUST reject cleanly!
        corrupt_before = self.faulty_proxy.stats["byte_corruptions"]
        self.faulty_proxy.force_next_mode("corrupt")
        corrupt_rejected = False
        try:
            cli_remote_rpc(
                self.binary,
                local_home,
                self.client_env,
                self.remote_endpoint_uri,
                "card.get",
                {"card_id": created["id"], "view": "full"},
                timeout=5.0,
            )
        except TransportFaultError:
            corrupt_rejected = True
            self.corrupt_rejections += 1
        if not corrupt_rejected:
            raise IntegrityViolation(
                "INTEGRITY VIOLATION: Noise_XX AEAD failed to reject byte-corrupted wire frame"
            )
        if self.faulty_proxy.stats["byte_corruptions"] <= corrupt_before:
            raise RuntimeError("FaultyProxy did not inject byte corruption during Noise_XX probe")

        # 4. Reconnect cleanly after AEAD rejection and commit a follow-up update.
        updated_title = f"{title} (post-corrupt)"
        updated_body = f"{body} | verified after Noise AEAD rejection"
        updated = cli_remote_rpc(
            self.binary,
            local_home,
            self.client_env,
            self.remote_endpoint_uri,
            "card.update",
            {
                "card_id": created["id"],
                "revision": created["revision"],
                "title": updated_title,
                "body": updated_body,
            },
        )
        self.remote_model.record_card(
            updated["id"],
            updated["revision"],
            updated.get("title", updated_title),
            updated.get("body", updated_body),
        )
        self.reconnects_ok += 1
        self.noise_rpcs_ok += 1

        # 5. Reconcile remote host state via clean direct Unix socket oracle.
        return self.remote_model.reconcile(lambda m, p=None: unix_rpc(self.remote_sock, m, p))

    def shutdown_and_verify_sqlite(self) -> dict[str, Any]:
        if self.remote_proc is not None and self.remote_proc.poll() is None:
            unix_rpc(self.remote_sock, "app.shutdown", {"expected_pid": self.remote_proc.pid})
            self.remote_proc.wait(timeout=15.0)
            self.remote_proc = None
        return verify_sqlite_integrity(self.remote_home / "canban.sqlite")

    def close(self) -> None:
        if self.faulty_proxy is not None:
            self.faulty_proxy.close()
        if self.remote_proc is not None:
            kill_process_group(self.remote_proc, signal.SIGKILL)
            self.remote_proc = None


def run_cold_upgrade_probe(
    prev_binary: Path,
    curr_binary: Path,
    seed: int,
) -> dict[str, Any]:
    """Boot prev_binary, write real SQLite cards + Workflow YAML, stop cleanly, boot curr_binary, verify 100% retention."""
    started_at = time.monotonic()
    tmp_root = "/tmp" if Path("/tmp").is_dir() else None
    workspace = Path(tempfile.mkdtemp(prefix="cvl-upg-", dir=tmp_root))
    canban_home, env = make_isolated_env(workspace)
    log_path = workspace / "upgrade-server.log"
    sock_path = canban_home / "app.sock"
    server: subprocess.Popen[bytes] | None = None
    model = Model(host_label="cold-upgrade")

    try:
        # Phase 1: Boot previous binary and populate projects, cards, edits, notes, comments, and workflow YAML.
        server = spawn_server(prev_binary, canban_home, env, log_path)
        wait_server_ready(lambda m, p=None: unix_rpc(sock_path, m, p, timeout=2.0), server, canban_home)

        repo_dir = workspace / "upgrade-repo"
        repo_dir.mkdir(parents=True, exist_ok=True)
        proj = unix_rpc(
            sock_path,
            "project.create",
            {"name": f"vortex-upgrade-proj-{seed}", "directory": str(repo_dir), "github_auto_link": False},
        )
        model.record_project(proj["id"], proj["name"])

        for idx in range(3):
            title = f"Upgrade Card {seed}-{idx}"
            body = f"Pre-upgrade card body {idx}"
            card = unix_rpc(
                sock_path,
                "card.create",
                {"project_id": proj["id"], "title": title, "body": body},
            )
            model.record_card(card["id"], card["revision"], card.get("title", title), card.get("body", body))
            if idx < 2:
                upd_title = f"{title} (rev2)"
                upd_body = f"{body} | updated before upgrade"
                upd = unix_rpc(
                    sock_path,
                    "card.update",
                    {
                        "card_id": card["id"],
                        "revision": card["revision"],
                        "title": upd_title,
                        "body": upd_body,
                    },
                )
                model.record_card(upd["id"], upd["revision"], upd.get("title", upd_title), upd.get("body", upd_body))
            comment_body = f"Pre-upgrade comment {idx} seed={seed}"
            comment = unix_rpc(sock_path, "comment.add", {"card_id": card["id"], "body": comment_body})
            model.record_comment(comment["id"], card["id"], comment_body)

        note = unix_rpc(
            sock_path,
            "note.save",
            {
                "project_id": proj["id"],
                "title": f"upgrade-note-{seed}",
                "body": f"Pre-upgrade note content seed={seed}",
            },
        )
        model.record_note(note["id"], note["revision"], note["title"], note["body"])

        # Write real Workflow YAML data via workflow.sources -> workflow.apply.
        wf_before = unix_rpc(sock_path, "workflow.sources", {"project_id": proj["id"]})
        wf_sources = wf_before.get("sources") or []
        if not wf_sources:
            raise RuntimeError(f"Expected default workflow sources for project {proj['id']}, got: {wf_before}")
        marker = f"# vortex-cold-upgrade-marker seed={seed}\n"
        updated_sources = []
        for idx, item in enumerate(wf_sources):
            src = item["source"]
            if idx == 0 and marker not in src:
                src = marker + src
            updated_sources.append({"filename": item["filename"], "source": src})
        unix_rpc(
            sock_path,
            "workflow.apply",
            {
                "project_id": proj["id"],
                "revision": wf_before["revision"],
                "sources": updated_sources,
            },
        )
        wf_expected = unix_rpc(sock_path, "workflow.sources", {"project_id": proj["id"]})
        if wf_expected["revision"] == wf_before["revision"]:
            raise RuntimeError(
                f"Expected workflow.apply to change revision: before={wf_before['revision']} after={wf_expected['revision']}"
            )

        model.reconcile(lambda m, p=None: unix_rpc(sock_path, m, p))

        # Stop previous binary cleanly.
        unix_rpc(sock_path, "app.shutdown", {"expected_pid": server.pid})
        server.wait(timeout=15.0)
        server = None

        # Phase 2: Boot current binary against the EXACT SAME isolated data dir.
        server = spawn_server(curr_binary, canban_home, env, log_path)
        wait_server_ready(lambda m, p=None: unix_rpc(sock_path, m, p, timeout=2.0), server, canban_home)

        retained = model.reconcile(lambda m, p=None: unix_rpc(sock_path, m, p))

        wf_after = unix_rpc(sock_path, "workflow.sources", {"project_id": proj["id"]})
        if wf_after.get("revision") != wf_expected.get("revision"):
            raise DurabilityViolation(
                f"DURABILITY VIOLATION (cold-upgrade): workflow revision mismatch: "
                f"got {wf_after.get('revision')}, expected {wf_expected.get('revision')}"
            )
        after_map = {item["filename"]: item["source"] for item in wf_after.get("sources", [])}
        expected_map = {item["filename"]: item["source"] for item in wf_expected.get("sources", [])}
        if after_map != expected_map:
            raise DurabilityViolation(
                f"DURABILITY VIOLATION (cold-upgrade): workflow YAML sources differed after upgrade"
            )

        # Post-upgrade write liveness check.
        first_cid = model.card_ids()[0]
        cur = model.get_card(first_cid)
        post_body = cur["body"] + " | post-upgrade-write"
        post_upd = unix_rpc(
            sock_path,
            "card.update",
            {
                "card_id": first_cid,
                "revision": cur["revision"],
                "title": cur["title"],
                "body": post_body,
            },
        )
        model.record_card(post_upd["id"], post_upd["revision"], post_upd.get("title", cur["title"]), post_upd.get("body", post_body))
        final_verified = model.reconcile(lambda m, p=None: unix_rpc(sock_path, m, p))

        unix_rpc(sock_path, "app.shutdown", {"expected_pid": server.pid})
        server.wait(timeout=15.0)
        server = None

        sqlite_report = verify_sqlite_integrity(canban_home / "canban.sqlite")
        return {
            "status": "PASS",
            "prev_binary": str(prev_binary),
            "curr_binary": str(curr_binary),
            "elapsed_seconds": round(time.monotonic() - started_at, 3),
            "workflow_revision": wf_after["revision"],
            "workflow_files": len(after_map),
            "retained": retained,
            "verified_final": final_verified,
            "sqlite": sqlite_report,
        }
    finally:
        if server is not None:
            kill_process_group(server, signal.SIGKILL)
        shutil.rmtree(workspace, ignore_errors=True)


def _build_repro_command(
    *,
    binary: Path,
    seed: int,
    ops: int,
    duration: float,
    active_writers: int,
    prev_binary: Path | None,
) -> str:
    parts = [
        "python3",
        "scripts/vortex-lite.py",
        "--bin",
        str(binary),
        "--seed",
        str(seed),
    ]
    if duration > 0.0:
        dur_str = str(int(duration)) if float(duration).is_integer() else str(duration)
        parts.extend(["--duration", dur_str])
    else:
        parts.extend(["--ops", str(ops)])
    if active_writers != 3:
        parts.extend(["--active-writers", str(active_writers)])
    if prev_binary is not None:
        parts.extend(["--prev-binary", str(prev_binary)])
    return " ".join(parts)


def run_vortex_lite(
    binary: Path,
    seed: int,
    ops: int,
    duration: float = 0.0,
    active_writers: int = 3,
    prev_binary: Path | None = None,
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
    multihost = MultiHostCluster(binary=binary, workspace=workspace, seed=seed)
    local_model = Model(host_label="local")

    sigstop_events = 0
    sigkill_restarts = 0
    transport_retries = 0
    ambiguous_writes_reconciled = 0
    mid_stream_reset_burst_survived = 0
    active_write_acked = 0
    active_write_aborted = 0
    active_write_in_flight_committed = 0
    local_ops_completed = 0
    multihost_cycles = 0
    phases_passed: list[str] = []
    current_phase = "startup"
    repro_command = _build_repro_command(
        binary=binary,
        seed=seed,
        ops=ops,
        duration=duration,
        active_writers=active_writers,
        prev_binary=prev_binary,
    )

    try:
        proxy.start()
        server = spawn_server(binary, canban_home, env, log_path)
        ping1 = wait_server_ready(
            lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p, timeout=2.0),
            server,
            canban_home,
        )
        current_pid = ping1["pid"]

        # Seed initial local project cleanly.
        proj_dir = workspace / "repo-0"
        proj_dir.mkdir(parents=True, exist_ok=True)
        proj = tcp_rpc(
            proxy.host,
            proxy.port,
            "project.create",
            {"name": f"vortex-proj-{seed}-0", "directory": str(proj_dir), "github_auto_link": False},
        )
        local_model.record_project(proj["id"], proj["name"])

        # Start and pair real 2-process multi-host remote AppServer via FaultyProxy (Noise_XX).
        multihost.start_and_pair(canban_home, env)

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
                        proxy.set_faults_enabled(False)
                        try:
                            if kind == "card":
                                fresh = tcp_rpc(
                                    proxy.host,
                                    proxy.port,
                                    "card.get",
                                    {"card_id": ref, "view": "full"},
                                )
                                local_model.record_card(
                                    fresh["id"],
                                    fresh["revision"],
                                    fresh["title"],
                                    fresh["body"],
                                )
                                ambiguous_writes_reconciled += 1
                                return fresh
                            if kind == "note":
                                fresh = tcp_rpc(proxy.host, proxy.port, "note.get", {"note_id": ref})
                                local_model.record_note(
                                    fresh["id"],
                                    fresh["revision"],
                                    fresh["title"],
                                    fresh["body"],
                                )
                                ambiguous_writes_reconciled += 1
                                return fresh
                            if kind == "note_title":
                                pid, title = ref
                                existing = tcp_rpc(proxy.host, proxy.port, "note.list", {"project_id": pid})
                                match = next((n for n in existing if n.get("title") == title), None)
                                if match is not None:
                                    local_model.record_note(
                                        match["id"],
                                        match["revision"],
                                        match["title"],
                                        match["body"],
                                    )
                                    ambiguous_writes_reconciled += 1
                                    return match
                        finally:
                            proxy.set_faults_enabled(True)
                    if attempt == 3:
                        raise
            raise RuntimeError(f"Exhausted retries for {method}")

        if duration > 0.0:
            # Continuous randomized soak mode with online Model.reconcile() after every fault cycle.
            deadline = time.monotonic() + duration
            cycle = 0
            step = 0
            while time.monotonic() < deadline or cycle == 0:
                cycle += 1
                current_phase = "continuous_workload"
                proxy.set_faults_enabled(True)
                burst = rng.randint(3, 6)
                for _ in range(burst):
                    step += 1
                    if step == 1:
                        proxy.force_next_fault("pre_forward_rst")
                    elif step == 2:
                        proxy.force_next_fault("mid_request_rst")
                    elif step == 3:
                        proxy.force_next_fault("mid_response_rst")
                    _execute_local_mutation(rng, seed, step, workspace, local_model, call_with_recovery)
                    local_ops_completed += 1

                # Reconcile local model after every proxy fault burst.
                proxy.set_faults_enabled(False)
                local_model.reconcile(lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p))

                # Multi-host Noise_XX fault cycle (delay + mid-stream RST + byte-level corrupt + reconcile).
                current_phase = "noise_multihost_corrupt"
                multihost.run_fault_cycle(canban_home, env, cycle)
                multihost_cycles += 1

                # Alternate real OS faults across cycles: SIGSTOP/SIGCONT and concurrent active-write SIGKILL.
                if cycle % 2 == 1:
                    current_phase = "sigstop_cont"
                    _run_sigstop_cycle(server, current_pid, proxy, local_model)
                    sigstop_events += 1
                else:
                    current_phase = "active_write_sigkill"
                    server, aw_stats = _run_active_write_sigkill_cycle(
                        binary=binary,
                        canban_home=canban_home,
                        env=env,
                        log_path=log_path,
                        proxy=proxy,
                        server=server,
                        model=local_model,
                        seed=seed,
                        cycle_tag=cycle,
                        active_writers=active_writers,
                    )
                    current_pid = server.pid
                    sigkill_restarts += 1
                    active_write_acked += aw_stats["acked_before_sigkill"]
                    active_write_aborted += aw_stats["in_flight_aborted"]
                    active_write_in_flight_committed += aw_stats["in_flight_committed"]

            # Ensure at least one SIGKILL cycle ran even for very short --duration values.
            if sigkill_restarts == 0:
                current_phase = "active_write_sigkill"
                server, aw_stats = _run_active_write_sigkill_cycle(
                    binary=binary,
                    canban_home=canban_home,
                    env=env,
                    log_path=log_path,
                    proxy=proxy,
                    server=server,
                    model=local_model,
                    seed=seed,
                    cycle_tag=cycle + 1,
                    active_writers=active_writers,
                )
                current_pid = server.pid
                sigkill_restarts += 1
                active_write_acked += aw_stats["acked_before_sigkill"]
                active_write_aborted += aw_stats["in_flight_aborted"]
                active_write_in_flight_committed += aw_stats["in_flight_committed"]

            phases_passed.extend(["continuous_workload", "noise_multihost_corrupt", "sigstop_cont", "active_write_sigkill"])
        else:
            # Fast PR calibration mode (< 15s): deterministic proxy faults, SIGSTOP, multi-host Noise_XX corrupt, active-write SIGKILL.
            current_phase = "noise_tcp_resets"
            proxy.set_faults_enabled(True)
            forced_pre_rst_at = max(1, ops // 4)
            forced_mid_req_rst_at = max(2, ops // 2)
            forced_mid_resp_rst_at = max(3, (ops * 3) // 4)
            sigstop_at = max(2, (ops * 2) // 3)

            for step in range(1, ops + 1):
                if step == forced_pre_rst_at:
                    proxy.force_next_fault("pre_forward_rst")
                elif step == forced_mid_req_rst_at:
                    proxy.force_next_fault("mid_request_rst")
                elif step == forced_mid_resp_rst_at:
                    proxy.force_next_fault("mid_response_rst")

                if step == sigstop_at:
                    current_phase = "sigstop_cont"
                    _run_sigstop_cycle(server, current_pid, proxy, local_model)
                    sigstop_events += 1
                    current_phase = "noise_tcp_resets"
                    proxy.set_faults_enabled(True)

                _execute_local_mutation(rng, seed, step, workspace, local_model, call_with_recovery)
                local_ops_completed += 1

            # Explicit mid-stream TCP reset burst during active traffic.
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
                proxy.set_faults_enabled(False)
                reconnect_ping = tcp_rpc(proxy.host, proxy.port, "app.ping", timeout=3.0)
                if reconnect_ping.get("pid") != current_pid:
                    raise RuntimeError(f"Server PID unexpectedly changed during TCP reset burst: {reconnect_ping}")
                proxy.set_faults_enabled(True)

            proxy.set_faults_enabled(False)
            if (
                proxy.stats["pre_forward_resets"] < 1
                or proxy.stats["mid_request_resets"] < 1
                or proxy.stats["mid_response_resets"] < 1
            ):
                raise RuntimeError(f"TCP proxy did not exercise all reset modes: {proxy.stats}")
            local_model.reconcile(lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p))
            phases_passed.append("noise_tcp_resets")
            if sigstop_events >= 1:
                phases_passed.append("sigstop_cont")

            # Phase 2: Real 2-process multi-host Noise_XX fault & byte-corruption probe.
            current_phase = "noise_multihost_corrupt"
            multihost.run_fault_cycle(canban_home, env, cycle_idx=1)
            multihost_cycles += 1
            phases_passed.append("noise_multihost_corrupt")

            # Phase 3: Real concurrent active-write SIGKILL recovery.
            current_phase = "active_write_sigkill"
            server, aw_stats = _run_active_write_sigkill_cycle(
                binary=binary,
                canban_home=canban_home,
                env=env,
                log_path=log_path,
                proxy=proxy,
                server=server,
                model=local_model,
                seed=seed,
                cycle_tag=1,
                active_writers=active_writers,
            )
            current_pid = server.pid
            sigkill_restarts += 1
            active_write_acked += aw_stats["acked_before_sigkill"]
            active_write_aborted += aw_stats["in_flight_aborted"]
            active_write_in_flight_committed += aw_stats["in_flight_committed"]
            phases_passed.append("active_write_sigkill")

        # Post-recovery liveness check on local host.
        current_phase = "post_recovery_liveness"
        proxy.set_faults_enabled(False)
        if local_model.card_ids():
            target_cid = local_model.card_ids()[0]
            cur = local_model.get_card(target_cid)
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
            local_model.record_card(
                updated["id"],
                updated["revision"],
                updated.get("title", cur["title"]),
                updated.get("body", post_body),
            )
            post_comment_body = f"Post-SIGKILL recovery check seed={seed}"
            post_comment = tcp_rpc(
                proxy.host,
                proxy.port,
                "comment.add",
                {"card_id": target_cid, "body": post_comment_body},
            )
            local_model.record_comment(post_comment["id"], target_cid, post_comment_body)

        verified_local_final = local_model.reconcile(lambda m, p=None: tcp_rpc(proxy.host, proxy.port, m, p))
        verified_remote_final = multihost.remote_model.reconcile(
            lambda m, p=None: unix_rpc(multihost.remote_sock, m, p)
        )
        phases_passed.append("post_recovery_liveness")

        # Graceful shutdown + direct on-disk SQLite integrity checks on BOTH hosts.
        current_phase = "sqlite_integrity"
        tcp_rpc(proxy.host, proxy.port, "app.shutdown", {"expected_pid": server.pid})
        server.wait(timeout=15.0)
        server = None

        sqlite_local = verify_sqlite_integrity(canban_home / "canban.sqlite")
        sqlite_remote = multihost.shutdown_and_verify_sqlite()
        phases_passed.append("sqlite_integrity")

        cold_upgrade_report: dict[str, Any] = {
            "status": "SKIPPED",
            "prev_binary": None,
            "curr_binary": str(binary),
        }
        if prev_binary is not None:
            current_phase = "cold_upgrade"
            cold_upgrade_report = run_cold_upgrade_probe(
                prev_binary=prev_binary,
                curr_binary=binary,
                seed=seed,
            )
            phases_passed.append("cold_upgrade")

        elapsed_s = round(time.monotonic() - started_at, 3)
        noise_stats = multihost.faulty_proxy.stats if multihost.faulty_proxy is not None else {}

        report: dict[str, Any] = {
            "status": "PASS",
            "mode": "continuous" if duration > 0.0 else "fast",
            "seed": seed,
            "ops": local_ops_completed,
            "duration_requested": duration,
            "binary": str(binary),
            "prev_binary": str(prev_binary) if prev_binary is not None else None,
            "elapsed_seconds": elapsed_s,
            "phases_passed": phases_passed,
            "failing_phase": None,
            "error": None,
            "repro_command": repro_command,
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
            "multihost": {
                "cycles": multihost_cycles,
                "noise_rpcs_ok": multihost.noise_rpcs_ok,
                "delay_injections": noise_stats.get("delay_injections", 0),
                "mid_stream_resets": noise_stats.get("mid_stream_resets", 0),
                "rst_rejections": multihost.rst_rejections,
                "byte_corruptions": noise_stats.get("byte_corruptions", 0),
                "corrupt_rejections": multihost.corrupt_rejections,
                "reconnects_ok": multihost.reconnects_ok,
                "verified_remote": verified_remote_final,
            },
            "active_write_sigkill": {
                "writers": max(2, active_writers),
                "acked_before_sigkill": active_write_acked,
                "in_flight_aborted": active_write_aborted,
                "in_flight_committed": active_write_in_flight_committed,
            },
            "linearizability": {
                "local_reconcile_cycles": local_model.reconcile_cycles,
                "remote_reconcile_cycles": multihost.remote_model.reconcile_cycles,
            },
            "verified_final": verified_local_final,
            "sqlite": sqlite_local,
            "sqlite_remote": sqlite_remote,
            "cold_upgrade": cold_upgrade_report,
        }

        if report_json is not None:
            report_json.parent.mkdir(parents=True, exist_ok=True)
            report_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        return report
    except Exception as exc:
        if report_json is not None:
            elapsed_s = round(time.monotonic() - started_at, 3)
            noise_stats = multihost.faulty_proxy.stats if multihost.faulty_proxy is not None else {}
            if prev_binary is None:
                cu_status = "SKIPPED"
            elif current_phase == "cold_upgrade":
                cu_status = "FAIL"
            else:
                cu_status = "NOT_REACHED"
            fail_report: dict[str, Any] = {
                "status": "FAIL",
                "mode": "continuous" if duration > 0.0 else "fast",
                "seed": seed,
                "ops": local_ops_completed,
                "duration_requested": duration,
                "binary": str(binary),
                "prev_binary": str(prev_binary) if prev_binary is not None else None,
                "elapsed_seconds": elapsed_s,
                "phases_passed": phases_passed,
                "failing_phase": current_phase,
                "error": f"{type(exc).__name__}: {exc}",
                "repro_command": repro_command,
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
                "multihost": {
                    "cycles": multihost_cycles,
                    "noise_rpcs_ok": multihost.noise_rpcs_ok,
                    "delay_injections": noise_stats.get("delay_injections", 0),
                    "mid_stream_resets": noise_stats.get("mid_stream_resets", 0),
                    "rst_rejections": multihost.rst_rejections,
                    "byte_corruptions": noise_stats.get("byte_corruptions", 0),
                    "corrupt_rejections": multihost.corrupt_rejections,
                    "reconnects_ok": multihost.reconnects_ok,
                },
                "cold_upgrade": {
                    "status": cu_status,
                    "prev_binary": str(prev_binary) if prev_binary is not None else None,
                    "curr_binary": str(binary),
                },
            }
            try:
                report_json.parent.mkdir(parents=True, exist_ok=True)
                report_json.write_text(json.dumps(fail_report, indent=2) + "\n", encoding="utf-8")
            except OSError:
                pass
        raise
    finally:
        proxy.close()
        multihost.close()
        if server is not None:
            try:
                os.killpg(os.getpgid(server.pid), signal.SIGCONT)
            except OSError:
                pass
            kill_process_group(server, signal.SIGKILL)
        shutil.rmtree(workspace, ignore_errors=True)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Real-process black-box fault-injection calibration harness (Vortex-Lite)."
    )
    parser.add_argument(
        "--bin",
        dest="binary",
        default=None,
        help="Path to compiled `canban` binary (auto-discovers/builds via CARGO_TARGET_DIR when omitted).",
    )
    parser.add_argument(
        "--prev-binary",
        dest="prev_binary",
        default=None,
        help="Optional path to a previous `canban` binary for cross-version cold-upgrade retention probing.",
    )
    parser.add_argument("--seed", type=int, default=2026, help="Deterministic PRNG seed (default: 2026).")
    parser.add_argument("--ops", type=int, default=12, help="Number of workload operations in fast mode (default: 12).")
    parser.add_argument(
        "--duration",
        type=float,
        default=0.0,
        help="Optional continuous randomized soak duration in seconds (default: 0 = fast PR mode).",
    )
    parser.add_argument(
        "--active-writers",
        type=int,
        default=3,
        help="Concurrent writer threads during active-write SIGKILL phases (default: 3).",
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
    if args.duration < 0:
        print("[vortex-lite] ERROR: --duration must be >= 0", file=sys.stderr)
        return 2
    try:
        binary = resolve_binary(args.binary)
        prev_binary = resolve_binary(args.prev_binary) if args.prev_binary else None
        report = run_vortex_lite(
            binary=binary,
            seed=args.seed,
            ops=args.ops,
            duration=args.duration,
            active_writers=args.active_writers,
            prev_binary=prev_binary,
            report_json=args.report_json,
        )
    except (LinearizabilityViolation, DurabilityViolation, IntegrityViolation) as exc:
        print(f"[vortex-lite] FAIL: {exc}", file=sys.stderr, flush=True)
        return 1
    except Exception as exc:
        print(f"[vortex-lite] ERROR: {exc}", file=sys.stderr, flush=True)
        return 1

    f = report["faults"]
    mh = report["multihost"]
    aw = report["active_write_sigkill"]
    lin = report["linearizability"]
    v = report["verified_final"]
    phases = ",".join(report["phases_passed"])
    upg_part = ""
    cu = report.get("cold_upgrade")
    if isinstance(cu, dict) and cu.get("status") == "PASS":
        upg_part = (
            f" | cold_upgrade(cards={cu['retained']['cards']}, wf_rev={cu['workflow_revision']}, "
            f"sqlite={cu['sqlite']['quick_check']})"
        )
    print(
        f"[vortex-lite] PASS mode={report['mode']} seed={report['seed']} ops={report['ops']} "
        f"elapsed={report['elapsed_seconds']}s | phases=[{phases}] | "
        f"linearizability(local_reconciles={lin['local_reconcile_cycles']}, "
        f"remote_reconciles={lin['remote_reconcile_cycles']}) | "
        f"faults(latency={f['latency_injections']}, pre_rst={f['pre_forward_resets']}, "
        f"mid_req_rst={f['mid_request_resets']}, mid_resp_rst={f['mid_response_resets']}, "
        f"sigstop={f['sigstop_cont_cycles']}, sigkill={f['sigkill_restarts']}) | "
        f"multihost(cycles={mh['cycles']}, rpcs={mh['noise_rpcs_ok']}, delay={mh['delay_injections']}, "
        f"rst={mh['rst_rejections']}, corrupt={mh['byte_corruptions']}, "
        f"aead_rejects={mh['corrupt_rejections']}, reconnects={mh['reconnects_ok']}) | "
        f"active_sigkill(writers={aw['writers']}, acked={aw['acked_before_sigkill']}, "
        f"aborted={aw['in_flight_aborted']}, in_flight_committed={aw['in_flight_committed']}) | "
        f"verified(projects={v['projects']}, cards={v['cards']}, notes={v['notes']}, comments={v['comments']}) | "
        f"sqlite(local={report['sqlite']['quick_check']}/{report['sqlite']['foreign_key_check']}, "
        f"remote={report['sqlite_remote']['quick_check']}/{report['sqlite_remote']['foreign_key_check']})"
        f"{upg_part}",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
