#!/usr/bin/env python3
"""Check a release hub's idle memory or compare two builds on one Linux runner."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import sys
import tempfile
import time


def memory(pid: int) -> tuple[int, int | None]:
    value = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], timeout=5).strip()
    if not value.isdigit() or int(value) <= 0:
        raise ValueError(f"invalid RSS for hub {pid}: {value!r}")
    rss = int(value)
    if sys.platform != "linux":
        return rss, None

    status = Path(f"/proc/{pid}/status").read_bytes()
    match = re.search(rb"^RssAnon:[ \t]+([0-9]+) kB$", status, re.MULTILINE)
    if not match or not 0 < int(match[1]) <= rss:
        raise ValueError(f"missing or invalid RssAnon for hub {pid}")
    return rss, int(match[1])


def sample(binary: Path) -> tuple[int, int | None]:
    # Keep hub.sock short enough for Unix sockets, and never inherit CATALY_SOCKET.
    with tempfile.TemporaryDirectory(prefix="cy.", dir="/tmp") as root:
        env = {
            "HOME": f"{root}/home",
            "XDG_CONFIG_HOME": f"{root}/config",
            "XDG_STATE_HOME": f"{root}/state",
            "XDG_RUNTIME_DIR": f"{root}/run",
        }
        for directory in env.values():
            Path(directory).mkdir(mode=0o700)
        config = Path(root, "config/cataly/config.toml")
        config.parent.mkdir(mode=0o700)
        config.touch(mode=0o600)
        env["PATH"] = os.environ["PATH"]

        hub = subprocess.Popen([binary, "hub"], env=env)
        try:
            deadline = time.monotonic() + 10
            while hub.poll() is None:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise ValueError(f"{binary} status did not answer within 10 s")
                status = subprocess.run(
                    [binary, "status"], env=env, timeout=remaining,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
                if status.returncode == 0:
                    break
                time.sleep(0.02)
            else:
                raise ValueError(f"{binary} hub exited before readiness: {hub.returncode}")

            time.sleep(10)
            result = memory(hub.pid)
            if hub.poll() is not None:
                raise ValueError(f"{binary} hub exited during sampling: {hub.returncode}")
        finally:
            hub.terminate()
            try:
                hub.wait(timeout=5)
            except subprocess.TimeoutExpired:
                hub.kill()
                hub.wait(timeout=5)
                raise
        if hub.returncode:
            raise ValueError(f"{binary} hub failed to stop cleanly: {hub.returncode}")
        return result


def check(binary: Path) -> None:
    limit = int(os.environ["MAX_IDLE_KB"])
    anon_limit = int(os.environ["MAX_IDLE_ANON_KB"])
    print(f"release binary bytes: {binary.stat().st_size}")
    rss, anon = sample(binary)
    print(f"hub idle resident memory kB: {rss} (limit {limit})")
    shown = anon if anon is not None else "not told by this OS"
    print(f"hub idle anonymous memory kB: {shown} (limit {anon_limit})")
    if rss > limit:
        raise ValueError("the idle hub's memory grew past its limit")
    if anon is not None and anon > anon_limit:
        raise ValueError("the idle hub's own data grew past its limit")


def verify(binary: Path, key: str) -> str:
    sha = os.environ[key]
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError(f"{key} must be a full commit SHA")
    report = json.loads(subprocess.check_output([binary, "version", "--json"], timeout=5))
    if not isinstance(report, dict) or report.get("commit") != sha or report.get("target") != "linux-x64":
        raise ValueError(f"{binary} does not report {key}={sha} and target linux-x64")
    return sha


def compare(base: Path, head: Path) -> None:
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        raise ValueError("comparison requires a linux-x64 runner")
    base_sha = verify(base, "BASE_SHA")
    head_sha = verify(head, "HEAD_SHA")
    before, after = base.stat().st_size, head.stat().st_size
    baseline, candidate = [], []
    for _ in range(5):
        baseline.append(sample(base))
        candidate.append(sample(head))

    lines = [
        "### Release comparison (linux-x64)",
        "",
        f"Base `{base_sha}` · Head `{head_sha}`",
        "",
        "Five alternating starts per build. Memory is median (min–max), 10 s after status.",
        "",
        "| Metric | Base | Head | Head − base | Ranges |",
        "| --- | ---: | ---: | ---: | --- |",
        f"| Binary bytes | {before} | {after} | {after - before:+} | — |",
    ]
    for index, label in enumerate(("Idle RSS (KiB)", "Idle RssAnon (KiB)")):
        a = [row[index] for row in baseline]
        b = [row[index] for row in candidate]
        overlap = max(min(a), min(b)) <= min(max(a), max(b))
        lines.append(
            f"| {label} | {median(a)} ({min(a)}–{max(a)}) | {median(b)} ({min(b)}–{max(b)}) "
            f"| {median(b) - median(a):+} | {'overlap' if overlap else 'do not overlap'} |"
        )
    summary = "\n".join(lines) + "\n"
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
            output.write(summary)
    else:
        print(summary, end="")


if __name__ == "__main__":
    try:
        binaries = [Path(arg).resolve() for arg in sys.argv[1:]]
        if len(binaries) == 1:
            check(*binaries)
        elif len(binaries) == 2:
            compare(*binaries)
        else:
            raise ValueError("usage: ci-idle.py BINARY | BASE_BINARY HEAD_BINARY")
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(f"::error::{error}")
