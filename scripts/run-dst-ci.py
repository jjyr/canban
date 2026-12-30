#!/usr/bin/env python3
"""Run the sim-release DST regression and coverage gates in isolation."""

import os
from pathlib import Path
import subprocess
import tempfile


def main():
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

        def run(*args):
            subprocess.run(
                [*command, *args, "--seed-timeout", "60", "--trace-dir", str(artifacts)],
                env=env,
                check=True,
            )

        def run_raw(*args, expect_nonzero=False):
            proc = subprocess.run(
                [*command, *args],
                env=env,
                check=not expect_nonzero,
            )
            if expect_nonzero and proc.returncode == 0:
                raise RuntimeError(
                    f"Expected non-zero exit for {' '.join(args)}, got 0"
                )

        run_raw("fuzz", "--smoke", "--report-json", str(artifacts / "fuzz.json"))
        run_raw("canary", expect_nonzero=True)
        run("corpus", "--jobs", "4", "--report-json", str(artifacts / "corpus.json"))
        run("run", "--seed", "2026", "--seeds", "1", "--jobs", "4", "--assert-coverage",
            "--report-json", str(artifacts / "gate-a.json"))
        run(
            "random", "--scenario", "chaos", "--seeds", "12", "--jobs", "4",
            "--master-seed", "2026", "--assert-coverage",
            "--report-json", str(artifacts / "gate-b.json"),
        )


if __name__ == "__main__":
    main()
