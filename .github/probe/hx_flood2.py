#!/usr/bin/env python3
"""The flood test of tests/pty_signals.rs against a prismtty binary on
Linux, with markers that say how each end went.

  sigterm_ends_the_session_during_a_flood_of_messages: SIGUSR1 and SIGUSR2
  go to the wrapper in turn as fast as they can be sent; then SIGTERM; the
  command traps all three and exits 7 on SIGTERM; the wrapper must exit 7.
  Once on Ubuntu CI it exited 143 about 0.3 s after SIGTERM.

The command's SIGTERM trap writes `term`, and its EXIT trap writes `exit`:
the shell runs that trap when it exits by itself, never when a signal kills
it. (Under a flood bash 3.2 on macOS sometimes skips it after `exit 7` in a
trap; check dash with --control.) Per trial it records the wrapper's status, when the
wrapper exited after SIGTERM, when each marker was written (file times, so
before or after the wrapper's exit), messages sent and handled, and the
wrapper's stderr. The tally then tells apart
  code 7                       the expected end
  143, trap, exit trap         the command exited 7 and the wrapper lost it
  143, trap, no exit trap      the command was killed in or after its trap
  143, no trap                 the command never ran its trap
In --control mode the status is the shell's own: a signal there means the
shell itself died under the flood. On macOS bash 3.2 crashed (SIGSEGV,
SIGILL) in 3 of 3 control trials; a crashing shell dumps core, so every
process it starts gets RLIMIT_CORE 0 (the core handler may still log it).

Modes and variants:
  --control        the same script under the same flood with no wrapper:
                   /bin/sh in a session of its own, messages sent to it,
                   SIGTERM to its process group (as the wrapper's end does),
                   and its wait status read directly
  --term-after S   SIGTERM S seconds into the flood (default 0.5; 0.02 is
                   the flood at its peak)
  --trap-delay S   the SIGTERM trap sleeps S seconds before `exit 7`
  --trace T        the first T trials run the wrapper under
                   strace -f -tt -e trace=signal,process,poll,read,write;
                   strace stops the wrapper at every signal, so traced
                   trials flood far more slowly. The trace is kept for the
                   first traced trial and for every trial that did not end
                   with 7.
  --load K         K busy loops of its own for the whole batch (default 0)
  --flooders F     processes sending the messages (default 4)
  --runs N         trials (default 200)

Rules it keeps: standard library only; it writes only inside a new folder
under SCRATCH, which holds HOME, XDG_CONFIG_HOME, TMPDIR and
PRISMTTY_RUNTIME_DIR (mode 700) for every trial, and the wrapper gets an
explicit `-c` empty config. It sends only SIGTERM, SIGUSR1, SIGUSR2 and
SIGKILL. It signals its own children by the pid fork gave it, while they
are unreaped, so the pid cannot have been reused; any other process (the
command, or under --trace the wrapper below strace) only after reading
/proc/<pid>/cmdline and finding the trial's folder in it. Flood and load
processes end themselves after a fixed time. The last line it prints is
"processes left: N", counting every process whose command line names the
folder.

Usage: python3 -I hx_flood2.py PTTY SCRATCH [options]
"""
import json
import mmap
import os
import shutil
import signal
import sys
import time

IDLE = "i=0; while [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done"
FLOOD_LIMIT = 10.0


def option(name, default, kind):
    if name in sys.argv:
        return kind(sys.argv[sys.argv.index(name) + 1])
    return default


def script(trial, trap_delay):
    if "'" in trial:
        sys.exit("the folder's path must not contain a single quote")
    delay = f"sleep {trap_delay}; " if trap_delay else ""
    return (
        f"D='{trial}'; echo $$ >> \"$D/sessions\"; "
        "trap 'echo x >> \"$D/got\"' USR1; trap 'echo y >> \"$D/got\"' USR2; "
        f"trap 'echo term > \"$D/term\"; {delay}exit 7' TERM; "
        "trap 'echo exit > \"$D/exit\"' EXIT; echo READY; " + IDLE
    )


def at_default():
    """In a child: every signal at its default action and unblocked. Python
    ignores SIGPIPE and SIGXFSZ, and an ssh or nohup parent may ignore HUP,
    INT or QUIT; an ignored signal survives exec."""
    for number in range(1, signal.NSIG):
        if number in (signal.SIGKILL, signal.SIGSTOP):
            continue
        try:
            signal.signal(number, signal.SIG_DFL)
        except (OSError, ValueError):
            pass
    signal.pthread_sigmask(signal.SIG_SETMASK, [])
    import resource

    resource.setrlimit(resource.RLIMIT_CORE, (0, resource.getrlimit(resource.RLIMIT_CORE)[1]))


def processes():
    """(pid, parent pid, command line) of every process. Without /proc (a
    trial run on macOS) ps gives the same."""
    if not os.path.isdir("/proc"):
        import subprocess

        rows = subprocess.run(
            ["ps", "-A", "-ww", "-o", "pid=,ppid=,command="], capture_output=True, text=True
        ).stdout.splitlines()
        return [(int(r.split(None, 2)[0]), int(r.split(None, 2)[1]), r.split(None, 2)[2])
                for r in rows if len(r.split(None, 2)) == 3]
    found = []
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            with open(f"/proc/{name}/stat") as handle:
                parent = int(handle.read().rsplit(")", 1)[1].split()[1])
        except (OSError, IndexError, ValueError):
            continue
        found.append((int(name), parent, cmdline(name)))
    return found


def cmdline(pid):
    if not os.path.isdir("/proc"):
        import subprocess

        return subprocess.run(
            ["ps", "-ww", "-o", "command=", "-p", str(pid)], capture_output=True, text=True
        ).stdout.strip()
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as handle:
            return handle.read().replace(b"\0", b" ").decode(errors="replace")
    except OSError:
        return ""


def naming(folder):
    """Pids of the processes whose command line names `folder`."""
    return [pid for pid, _, line in processes() if pid != os.getpid() and folder in line]


def kill_checked(pid, folder):
    """SIGKILL to a process that is not our own child, only after its
    command line was read and names `folder`."""
    if folder in cmdline(pid):
        try:
            os.kill(pid, signal.SIGKILL)
            return True
        except ProcessLookupError:
            pass
    return False


def spawn(argv, env, trial, new_session):
    out = os.open(f"{trial}/output", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    err = os.open(f"{trial}/stderr", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    null = os.open(os.devnull, os.O_RDONLY)
    pid = os.fork()
    if pid == 0:
        try:
            at_default()
            if new_session:
                os.setsid()
            os.dup2(null, 0)
            os.dup2(out, 1)
            os.dup2(err, 2)
            os.execve(argv[0], argv, env)
        finally:
            os._exit(127)
    for fd in (out, err, null):
        os.close(fd)
    return pid


def start_flooders(target, count, stop, check_folder):
    """Children sending SIGUSR1 and SIGUSR2 in turn to `target` until the
    shared byte `stop` is set, or FLOOD_LIMIT seconds; each reports how many
    it sent. With `check_folder`, `target` is not our child: they read its
    command line again every 256 signals and stop when it no longer names
    the folder."""
    flooders = []
    for index in range(count):
        read_end, write_end = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.close(read_end)
            sent = 0
            kinds = (signal.SIGUSR1, signal.SIGUSR2)
            until = time.monotonic() + FLOOD_LIMIT
            try:
                while stop[0] == 0 and time.monotonic() < until:
                    if check_folder and check_folder not in cmdline(target):
                        break
                    for _ in range(256):
                        os.kill(target, kinds[(sent + index) & 1])
                        sent += 1
            except ProcessLookupError:
                pass
            os.write(write_end, str(sent).encode())
            os._exit(0)
        os.close(write_end)
        flooders.append((pid, read_end))
    return flooders


def stop_flooders(flooders, stop):
    stop[0] = 1
    sent = 0
    for pid, read_end in flooders:
        os.waitpid(pid, 0)
        sent += int(os.read(read_end, 64) or b"0")
        os.close(read_end)
    stop[0] = 0
    return sent


def exited(pid):
    return os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT | os.WNOHANG) is not None


def wait_for_file(path, needle, seconds):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        try:
            with open(path, "rb") as handle:
                if needle in handle.read():
                    return True
        except OSError:
            pass
        time.sleep(0.002)
    return False


def written_after(path, wall_ns):
    """When `path` was last written, in seconds after `wall_ns`."""
    try:
        return round((os.stat(path).st_mtime_ns - wall_ns) / 1e9, 3)
    except OSError:
        return None


def wrapper_below(strace_pid, trial, seconds=5):
    """The pid of the wrapper strace started, once its command line names
    the trial's folder."""
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        for pid, parent, line in processes():
            if parent == strace_pid and f"{trial}/empty.yml" in line:
                return pid
        time.sleep(0.005)
    return None


def trial_run(args, base, number, stop):
    trial = f"{base}/trial-{number}"
    os.mkdir(trial, 0o700)
    for sub in ("config", "tmp"):
        os.mkdir(f"{trial}/{sub}", 0o700)
    os.mkdir(f"{trial}/runtime", 0o700)
    with open(f"{trial}/empty.yml", "w") as handle:
        handle.write("rules: []\n")
    env = {
        "HOME": trial,
        "XDG_CONFIG_HOME": f"{trial}/config",
        "PRISMTTY_RUNTIME_DIR": f"{trial}/runtime",
        "TMPDIR": f"{trial}/tmp",
        "PATH": "/usr/bin:/bin",
        "TERM": "xterm-256color",
    }
    command = ["/bin/sh", "-c", script(trial, args["trap_delay"])]
    traced = number <= args["trace"] and not args["control"]
    if args["control"]:
        argv = command
    else:
        argv = [args["ptty"], "-c", f"{trial}/empty.yml", "--"] + command
        if traced:
            argv = [args["strace"], "-f", "-tt", "-e", "trace=signal,process,poll,read,write",
                    "-o", f"{trial}/strace.txt"] + argv
    child = spawn(argv, env, trial, new_session=args["control"])
    result = {"trial": number, "traced": traced}
    target, check = child, None
    if traced:
        target = wrapper_below(child, trial)
        check = trial
    if target is None or not wait_for_file(f"{trial}/output", b"READY", 10):
        os.kill(child, signal.SIGKILL)
        os.waitpid(child, 0)
        result["error"] = "no READY" if target else "no wrapper below strace"
        return result, trial
    flooders = start_flooders(target, args["flooders"], stop, check)
    time.sleep(args["term_after"])
    term_wall = time.time_ns()
    term_sent = time.monotonic()
    if args["control"]:
        os.killpg(child, signal.SIGTERM)  # the shell leads its own group
    elif not traced or check in cmdline(target):
        os.kill(target, signal.SIGTERM)
    took = None
    while time.monotonic() - term_sent < 8:
        if exited(child):
            took = time.monotonic() - term_sent
            break
        time.sleep(0.001)
    sent = stop_flooders(flooders, stop)
    if took is None:
        os.kill(child, signal.SIGKILL)
    _, status = os.waitpid(child, 0)
    got = 0
    try:
        with open(f"{trial}/got") as handle:
            got = sum(1 for _ in handle)
    except OSError:
        pass
    with open(f"{trial}/stderr", errors="replace") as handle:
        stderr = handle.read()
    result.update(
        code=os.WEXITSTATUS(status) if os.WIFEXITED(status) else None,
        signal=os.WTERMSIG(status) if os.WIFSIGNALED(status) else None,
        took=None if took is None else round(took, 3),
        trap_at=written_after(f"{trial}/term", term_wall),
        exit_trap_at=written_after(f"{trial}/exit", term_wall),
        messages_sent=sent,
        messages_handled=got,
        stderr=stderr[-600:],
    )
    return result, trial


def clean_trial(trial):
    """Kills what is left of a trial (its command, which ends by itself
    within ten seconds anyway), checked by command line, and counts it."""
    time.sleep(0.05)
    left = naming(trial)
    try:
        with open(f"{trial}/sessions") as handle:
            recorded = [int(pid) for pid in handle.read().split()]
    except (OSError, ValueError):
        recorded = []
    for pid in set(left) | set(recorded):
        kill_checked(pid, trial)
    return len(left)


def load(count, seconds):
    pids = []
    for _ in range(count):
        pid = os.fork()
        if pid == 0:
            end = time.monotonic() + seconds
            spins = 0
            while time.monotonic() < end:
                spins += 1
            os._exit(0)
        pids.append(pid)
    return pids


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    args = {
        "ptty": os.path.abspath(sys.argv[1]),
        "runs": option("--runs", 200, int),
        "load": option("--load", 0, int),
        "flooders": option("--flooders", 4, int),
        "trace": option("--trace", 0, int),
        "term_after": option("--term-after", 0.5, float),
        "trap_delay": option("--trap-delay", 0.0, float),
        "control": "--control" in sys.argv,
        "strace": shutil.which("strace"),
    }
    if not args["control"] and not os.access(args["ptty"], os.X_OK):
        sys.exit(f"not an executable: {args['ptty']}")
    if args["trace"] and not args["strace"]:
        print("strace not found: no trial is traced")
        args["trace"] = 0
    scratch = os.path.abspath(sys.argv[2])
    base = f"{scratch}/hx-flood-{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}"
    os.makedirs(base, 0o700)
    stop = mmap.mmap(-1, 1)
    hogs = load(args["load"], min(args["runs"] * 15, 3600)) if args["load"] else []
    tally = {}
    left_total = 0
    try:
        with open(f"{base}/results.jsonl", "w") as log:
            for number in range(1, args["runs"] + 1):
                result, trial = trial_run(args, base, number, stop)
                result["left_after"] = clean_trial(trial)
                if result.get("traced") and result.get("code") == 7 and number > 1:
                    # A trace is kept for the first traced trial and for any
                    # trial that did not end with 7; the rest are large.
                    os.remove(f"{trial}/strace.txt")
                left_total += result["left_after"]
                log.write(json.dumps(result) + "\n")
                log.flush()
                if result.get("code") != 7 or result.get("left_after"):
                    print(json.dumps(result), flush=True)
                key = (
                    result.get("error"),
                    result.get("code"),
                    result.get("signal"),
                    result.get("trap_at") is not None,
                    result.get("exit_trap_at") is not None,
                )
                tally.setdefault(key, []).append(result.get("took"))
    finally:
        for pid in hogs:
            os.kill(pid, signal.SIGKILL)  # our own unreaped children
        for pid in hogs:
            os.waitpid(pid, 0)
    mode = "control (no wrapper)" if args["control"] else args["ptty"]
    print(f"{args['runs']} trials of {mode}, load {args['load']}, {args['flooders']} flooders, "
          f"SIGTERM {args['term_after']} s in, trap delay {args['trap_delay']} s; folder {base}")
    for (error, code, sig, trap, exit_trap), took in sorted(tally.items(), key=str):
        known = [t for t in took if t is not None]
        span = f"{min(known):.3f}-{max(known):.3f} s" if known else "no exit"
        what = error or (f"code {code} signal {sig} trap {'ran' if trap else 'not run'} "
                         f"exit trap {'ran' if exit_trap else 'not run'}")
        print(f"  {what}: {len(took)} trials, {span}")
    time.sleep(0.2)
    print(f"processes left: {len(naming(base))}")


if __name__ == "__main__":
    main()
