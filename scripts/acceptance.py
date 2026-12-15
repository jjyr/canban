#!/usr/bin/env python3
"""Local acceptance through real built-in canban-pty, CLI, workflows, and SQLite; no paid model or external hc."""
import argparse
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

parser = argparse.ArgumentParser()
parser.add_argument("--home", type=Path)
args = parser.parse_args()
repo = Path(__file__).resolve().parents[1]
base = args.home or Path(tempfile.mkdtemp(prefix="cb-", dir="/private/tmp"))
home = base / "home"
cli = repo / "target/debug/canban"
source = base / "source"
source.mkdir(parents=True, exist_ok=True)
env = {k: v for k, v in os.environ.items() if not k.startswith(("CANBAN_", "HC_", "HERDR_", "XDG_"))}
env["CANBAN_HOME"] = str(home)
env["XDG_STATE_HOME"] = str(base / "xdg-state")
env["XDG_CONFIG_HOME"] = str(base / "xdg-config")

interrupt_fixture = base / "interrupt-fixture.py"
interrupt_fixture.write_text(r'''import json, os, signal, sys, time
from pathlib import Path
marker_dir = Path(sys.argv[1])
def on_int(_sig, _frame):
    (marker_dir / "interrupted.json").write_text(json.dumps({"pid": os.getpid()}))
    raise SystemExit(0)
signal.signal(signal.SIGINT, on_int)
(marker_dir / "ready.json").write_text(json.dumps({"pid": os.getpid()}))
while True:
    time.sleep(0.05)
''')

log = open(base / "server.log", "a")
server = subprocess.Popen([str(cli), "serve"], env=env, stdout=log, stderr=log)


def call(method, params=None):
    result = subprocess.run([str(cli), "--full", "call", method, json.dumps(params or {})], env=env, text=True, capture_output=True, timeout=95)
    if result.returncode:
        raise RuntimeError(result.stderr)
    return json.loads(result.stdout)


def wait_for(predicate, label, timeout=40):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise RuntimeError((base / "server.log").read_text())
        try:
            value = call("app.snapshot")
        except (RuntimeError, FileNotFoundError):
            time.sleep(0.15)
            continue
        if predicate(value):
            return value
        time.sleep(0.2)
    raise RuntimeError(f"Timed out: {label}\n{(base / 'server.log').read_text()}")


try:
    wait_for(lambda _: True, "AppServer starts")
    core = call("herdr.status")
    assert core.get("builtin") is True and core.get("ready") is True and core["core"]["id"], core
    print(f"BUILTIN_PTY_CONNECTED {core['version']} core={core['core']['id']}", flush=True)

    review_workflow_yaml = """schema: 1
id: delivery:{id}
name: Development
workspace:
  create_worktree: false
  sync_base: false
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  develop:
    event: card.column_entered
    start_at: script:develop
    match:
      column: develop
steps:
  - id: script:develop
    uses: script
    with:
      run: printf 'Built-in workflow executed card task.\\n' > canban-acceptance.txt
      shell: sh
      timeout_seconds: 30
    next: move:develop
  - id: move:develop
    uses: card.move
    with:
      column: review
    next: script:review
  - id: script:review
    uses: script
    with:
      run: test -f canban-acceptance.txt
      shell: sh
      timeout_seconds: 30
    next: __end
  - id: __end
    uses: complete
"""
    project = call("project.create", {"workflow_yaml": review_workflow_yaml.format(id="mvp"), "name": "MVP Acceptance", "directory": str(source)})
    note = call("note.save", {"project_id": project["id"], "title": "Human Context", "body": "Only modify the disposable acceptance project."})
    card = call("card.create", {"project_id": project["id"], "title": "Verify automatic development and review", "body": "Create the acceptance deliverable and verify workflow progression."})
    attachment = call("attachment.add", {"card_id": card["id"], "name": "sample.txt", "bytes": list(b"pasted resource")})
    move = {"card_id": card["id"], "revision": card["revision"], "stage": "develop", "request_key": "acceptance-move"}
    call("card.move", move)
    call("card.move", move)

    state = wait_for(
        lambda s: any(c["id"] == card["id"] and c["stage"] == "review" for c in s["cards"])
        and any(r["card_id"] == card["id"] and r["state"] == "completed" for r in s.get("workflow_runs", [])),
        "Develop -> Review workflow completion",
    )
    assert (source / "canban-acceptance.txt").exists()
    assert call("note.read", {"note_id": note["id"]})["body"] == note["body"]
    help_text = subprocess.run([str(cli), "--help"], capture_output=True, text=True, check=True).stdout
    assert not any(line.strip().startswith("note ") for line in help_text.splitlines())
    print("DEVELOP_REVIEW_OK workflow progression, idempotent move, and deliverable verified", flush=True)

    comment = call("comment.add", {"card_id": card["id"], "body": "Acceptance review comment"})
    assert comment["id"]
    att_path = attachment["path"]
    original = call("resource.read", {"card_id": card["id"], "path": att_path})["body"]
    assert original == "pasted resource", original
    current = next(c for c in call("app.snapshot")["cards"] if c["id"] == card["id"])
    archived = call("card.archive", {"card_id": current["id"], "revision": current["revision"], "request_key": "acceptance-archive"})
    assert (home / archived["path"]).exists()
    assert not (home / att_path).exists()
    assert call("resource.read", {"card_id": card["id"], "path": att_path})["body"] == original
    current = next(c for c in call("app.snapshot")["cards"] if c["id"] == card["id"])
    call("card.restore", {"card_id": current["id"], "revision": current["revision"]})
    assert (home / att_path).exists()
    with sqlite3.connect(home / "canban.sqlite") as db:
        assert db.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
    print("ARCHIVE_RESTORE_WAL_OK compressed resources remain readable", flush=True)

    server.terminate()
    server.wait(timeout=10)
    server = subprocess.Popen([str(cli), "serve"], env=env, stdout=log, stderr=log)
    restored = wait_for(
        lambda s: any(c["id"] == card["id"] and c["stage"] == "review" for c in s["cards"]),
        "AppServer restart",
    )
    assert any(r["card_id"] == card["id"] and r["state"] == "completed" for r in restored.get("workflow_runs", []))
    print("RESTART_OK", flush=True)

    barrier = home / "acceptance-barrier"
    barrier.mkdir(parents=True, exist_ok=True)
    concurrent_yaml = """schema: 1
id: concurrent:{id}
name: Concurrent
workspace:
  create_worktree: false
  sync_base: false
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: done
    name: Done
on:
  develop:
    event: card.column_entered
    start_at: script:barrier
    match:
      column: develop
steps:
  - id: script:barrier
    uses: script
    with:
      run: |
        touch "{barrier}/worker-{index}"
        i=0
        while [ ! -f "{barrier}/release" ] && [ "$i" -lt 300 ]; do
          sleep 0.1
          i=$((i + 1))
        done
        test -f "{barrier}/release"
      shell: sh
      timeout_seconds: 40
    next: move:done
  - id: move:done
    uses: card.move
    with:
      column: done
    next: __end
  - id: __end
    uses: complete
"""
    cards = []
    for index in range(3):
        proj_dir = base / f"concurrent-{index}"
        proj_dir.mkdir(parents=True, exist_ok=True)
        proj = call(
            "project.create",
            {
                "workflow_yaml": concurrent_yaml.format(id=f"c{index}", barrier=barrier, index=index),
                "name": f"Concurrent {index}",
                "directory": str(proj_dir),
            },
        )
        c = call("card.create", {"project_id": proj["id"], "title": f"Concurrent Card {index}"})
        cards.append(c["id"])
        call("card.move", {"card_id": c["id"], "revision": c["revision"], "stage": "develop"})

    wait_for(
        lambda _: len([p for p in barrier.iterdir() if p.name.startswith("worker-")]) == 3,
        "Three concurrent workflow script runs reach barrier",
    )
    (barrier / "release").touch()
    wait_for(
        lambda s: all(
            any(c["id"] == cid and c["stage"] == "done" for c in s["cards"])
            for cid in cards
        ),
        "Three concurrent workflow runs finish independently",
    )
    print("CONCURRENT_WORKFLOWS_OK three isolated projects ran concurrently", flush=True)

    # Smoke-test built-in canban-pty terminal creation, context observation, input, interrupt, and close.
    pty_dir = base / "pty-smoke"
    pty_dir.mkdir(parents=True, exist_ok=True)
    term = call("terminal.create", {"cwd": str(pty_dir), "name": "Built-in PTY smoke"})
    assert term["runtime"]["terminal"], term
    wait_for(
        lambda s: any(
            c["terminal_id"] == term["id"] and c.get("cwd") and Path(c["cwd"]).resolve() == pty_dir.resolve()
            for c in s.get("terminal_contexts", [])
        ),
        "Built-in PTY initial context",
    )
    call(
        "terminal.send",
        {
            "terminal_id": term["id"],
            "text": f"/usr/bin/python3 {interrupt_fixture} {pty_dir}",
            "submit": True,
        },
    )
    wait_for(lambda _: (pty_dir / "ready.json").exists(), "Built-in PTY child process ready")
    call("terminal.interrupt", {"terminal_id": term["id"]})
    wait_for(lambda _: (pty_dir / "interrupted.json").exists(), "Built-in PTY interrupt delivery")
    call("terminal.close", {"terminal_id": term["id"]})
    print(f"BUILTIN_PTY_INTERRUPT_SMOKE_OK\nACCEPTANCE_HOME={home}\nACCEPTANCE_PASSED", flush=True)
finally:
    server.terminate()
    server.wait(timeout=10)
    log.close()
