#!/usr/bin/env python3
"""The flood probe's CI loop (throwaway branch probe/flood-ci, never
merged). Runs, in this order, writing everything under OUT:

1. the whole pty_signals binary FULL times, as CI runs it;
2. sigterm_ends_the_session_during_a_flood_of_messages alone ALONE times;
3. hx_flood2.py against the built ptty, PROBE trials, then the same number
   with --term-after 0.02, then 3 under strace (--trace);
then saves the end decisions the probe branch's wrapper logged and every
core dump systemd-coredump logged during the job (a shell that crashed
under the flood shows up there), and last runs
4. hx_flood2.py --control (dash under the same flood, no wrapper), CONTROL
   trials.

Each failing run's output is kept. Usage:
flood_loop.py TEST_BIN PTTY OUT FULL ALONE PROBE CONTROL
"""
import json
import os
import re
import subprocess
import sys
import time

TEST_BIN, PTTY, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
FULL, ALONE, PROBE, CONTROL = (int(value) for value in sys.argv[4:8])
FLOOD_TEST = "sigterm_ends_the_session_during_a_flood_of_messages"
HERE = os.path.dirname(os.path.abspath(__file__))
os.makedirs(OUT, exist_ok=True)
summary = open(f"{OUT}/summary.txt", "a")


def note(line):
    print(line, flush=True)
    summary.write(line + "\n")
    summary.flush()


def run(argv, timeout, **kwargs):
    try:
        return subprocess.run(argv, capture_output=True, text=True, timeout=timeout, **kwargs)
    except subprocess.TimeoutExpired as error:
        return subprocess.CompletedProcess(argv, -1, error.stdout or "", f"timeout: {error}")


def tests(label, argv, count, timeout):
    failed_tests = {}
    for number in range(1, count + 1):
        started = time.time()
        done = run(argv, timeout)
        failed = re.findall(r"^test (\S+) \.\.\. FAILED", done.stdout or "", re.M)
        for name in failed:
            failed_tests[name] = failed_tests.get(name, 0) + 1
        if done.returncode != 0:
            with open(f"{OUT}/{label}-fail-{number}.txt", "w") as handle:
                handle.write((done.stdout or "") + (done.stderr or ""))
            note(f"{label} {number}: rc={done.returncode} {time.time() - started:.1f}s {failed}")
    note(f"{label}: {count} runs, failures {json.dumps(failed_tests)}")


def probe(label, extra, trials):
    folder = f"{OUT}/{label}"
    os.makedirs(folder, exist_ok=True)
    done = run([sys.executable, "-I", f"{HERE}/hx_flood2.py", PTTY, folder,
                "--runs", str(trials)] + extra, timeout=trials * 30 + 120)
    with open(f"{folder}/stdout.txt", "w") as handle:
        handle.write((done.stdout or "") + (done.stderr or ""))
    tail = (done.stdout or "").strip().splitlines()
    summary_lines = [line for line in tail if line.startswith("  ") or "processes left" in line]
    note(f"{label} ({' '.join(extra) or 'plain'}): rc={done.returncode}")
    for line in summary_lines:
        note(f"  {line.strip()}")


def shell(command):
    done = run(["bash", "-c", command], timeout=120)
    return (done.stdout or "") + (done.stderr or "")


note("runner: " + shell("uname -r; nproc; cat /proc/sys/kernel/core_pattern; "
                        "cat /proc/sys/kernel/core_pipe_limit; ulimit -c; "
                        "dpkg-query -W dash coreutils 2>/dev/null; readlink -f /bin/sh /usr/bin/sleep")
     .replace("\n", " | "))
job_start = time.strftime("%Y-%m-%d %H:%M:%S")
tests("full", [TEST_BIN], FULL, timeout=600)
tests("alone", [TEST_BIN, "--exact", FLOOD_TEST, "--nocapture"], ALONE, timeout=60)
probe("probe", [], PROBE)
probe("probe-peak", ["--term-after", "0.02"], PROBE)
probe("probe-traced", ["--trace", "3"], 3)
# The probe branch's wrapper logs each end decision to /tmp/pttydiag/<pid>.log.
# Every log is kept in one tarball; the ones where the command exited by
# itself and the end was abrupt anyway, or the session failed after the
# end, or the master poll failed, or the limit could not start, are copied
# out and counted.
diag_dir = "/tmp/pttydiag"
if os.path.isdir(diag_dir):
    shell(f"tar -czf {OUT}/pttydiag.tar.gz -C /tmp pttydiag")
    marks = ("normal end None", "poll failed", "limit started false", "claim lost", "error ")
    counts = {}
    os.makedirs(f"{OUT}/diag", exist_ok=True)
    for name in sorted(os.listdir(diag_dir)):
        with open(f"{diag_dir}/{name}", errors="replace") as handle:
            text = handle.read()
        exited_then_abrupt = re.search(r"end outcome: command exited \d+, owner Watcher", text)
        found = [mark for mark in marks if mark in text] + (["exited then Watcher"] if exited_then_abrupt else [])
        for mark in found:
            counts[mark] = counts.get(mark, 0) + 1
        if found:
            with open(f"{OUT}/diag/{name}", "w") as copy:
                copy.write(text)
    note(f"end decisions: {len(os.listdir(diag_dir))} wrapper logs, marked {json.dumps(counts)}")
with open(f"{OUT}/coredumps.txt", "w") as handle:
    handle.write(shell(f"coredumpctl list --no-pager --since '{job_start}' 2>&1; "
                       f"journalctl --no-pager -t systemd-coredump --since '{job_start}' 2>&1 | tail -n 200"))
note("core dumps logged during the job: see coredumps.txt; "
     + shell(f"coredumpctl list --no-pager --since '{job_start}' 2>/dev/null | tail -n +2 | wc -l").strip())
# Last, and short: a directly flooded dash runs its trap only once the flood
# stops, so each trial takes about 8 s. In run 46361824532 this part ran into
# the step's timeout, before the diagnostics above were saved.
probe("control", ["--control"], CONTROL)
