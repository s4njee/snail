#!/usr/bin/env python3
"""Measure the running app against plan.md §4's budgets (backlogv2 S9.1).

    cargo build --release -p snail
    scripts/bench-app.py

Generates two fixture stores in a temporary directory: 200,000 messages over 16 mailboxes and
20,000 events, for startup, and 200,000 messages in one mailbox, for the list. Then it prints a
Markdown table for BENCH.md. Your own mail and settings are never opened. The app opens a real
window, so leave the computer alone while it runs, about a minute. Without a display, run it
under Xvfb with a window manager.

Startup ends at the app's own `first_frame` mark. The list time ends when all 200,000 rows are
loaded, which is when the app starts its scroll benchmark.
"""
import argparse
import os
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
# How long the app scrolls before it logs a result (`tick_mail_scroll_benchmark`).
SCROLL_SECONDS = 6.0


def environment(store):
    return dict(
        os.environ,
        SNAIL_CONFIG_DIR=str(store / "config"),
        SNAIL_CACHE_DIR=str(store / "cache"),
        SNAIL_LOG_DIR=str(store / "log"),
        SNAIL_NO_SYNC="1",
    )


def tool(binary, store, *args):
    return subprocess.run(
        [binary, *args], env=environment(store), check=True, capture_output=True, text=True
    ).stdout


def memory_mb(pid):
    """Resident memory, where `ps` exists."""
    try:
        out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
        return int(out.stdout) / 1024
    except (OSError, ValueError):
        return None


def launch(binary, store, args, pattern, settle=0.0):
    """Start the app, wait for a log line, and return its match, the seconds until it appeared and
    the app's memory."""
    log = store / "log" / "snail.log"
    seen = log.stat().st_size if log.exists() else 0
    started = time.monotonic()
    app = subprocess.Popen([binary, *args], env=environment(store))
    try:
        while time.monotonic() - started < 120:
            if app.poll() is not None:
                sys.exit(f"the app stopped early with status {app.returncode}; see {log}")
            if log.exists():
                with log.open("rb") as file:
                    file.seek(seen)
                    found = re.search(pattern, file.read().decode("utf-8", "replace"))
                if found:
                    elapsed = time.monotonic() - started
                    time.sleep(settle)
                    return found, elapsed, memory_mb(app.pid)
            time.sleep(0.005)
        sys.exit(f"nothing in {log} matched {pattern!r} within two minutes")
    finally:
        app.terminate()
        app.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    name = "snail.exe" if os.name == "nt" else "snail"
    parser.add_argument("--binary", default=str(ROOT / "target" / "release" / name))
    parser.add_argument("--runs", type=int, default=5)
    options = parser.parse_args()

    with tempfile.TemporaryDirectory(prefix="snail-bench-") as scratch:
        startup_store = pathlib.Path(scratch) / "startup"
        list_store = pathlib.Path(scratch) / "list"
        for store in (startup_store, list_store):
            (store / "log").mkdir(parents=True)
        print("generating 200,000 messages", file=sys.stderr)
        tool(options.binary, startup_store, "--generate-fixture")
        queries = tool(options.binary, startup_store, "--bench-store")

        print("starting the app", file=sys.stderr)
        # The first launch fills the system's caches and is not counted.
        starts = [
            launch(options.binary, startup_store, [], r"startup first_frame @ ([\d.]+)ms", 2.0)
            for _ in range(options.runs + 1)
        ][1:]
        frames = [float(found.group(1)) for found, _, _ in starts]

        print("scrolling one mailbox of 200,000", file=sys.stderr)
        scroll = [
            launch(
                options.binary,
                list_store,
                ["--fixture", "--bench-mail-scroll"],
                r"mail-scroll: rows=(\d+) .*draw_p50=([\d.]+)ms draw_p99=([\d.]+)ms",
            )
            for _ in range(options.runs + 1)
        ][1:]

    def median(values):
        values = [value for value in values if value is not None]
        return statistics.median(values) if values else float("nan")

    print(f"Medians of {options.runs} runs\n")
    print("| Metric | Result | Budget, macOS / Linux |")
    print("|---|---|---|")
    print(
        f"| Start to first frame | {median(frames):.0f} ms "
        f"(slowest {max(frames):.0f}) | < 400 / 800 ms |"
    )
    print(
        f"| Start to 200,000 rows listed | {(median([s[1] for s in scroll]) - SCROLL_SECONDS) * 1000:.0f} ms "
        "| < 600 / 1,200 ms |"
    )
    print(
        f"| List scroll at 4,000 px/s, view build p50 / p99 | {median([float(s[0][2]) for s in scroll]):.2f} / "
        f"{median([float(s[0][3]) for s in scroll]):.2f} ms | < 2 / 4 ms, < 8 / 16 ms |"
    )
    print(f"| Memory, started | {median([s[2] for s in starts]):.0f} MB | < 250 / 300 MB |")
    print(
        f"| Memory, 200,000 rows listed and scrolled | {median([s[2] for s in scroll]):.0f} MB "
        "| < 250 / 300 MB |"
    )
    print(f"\n{queries}")


if __name__ == "__main__":
    main()
