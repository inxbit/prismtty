//! End to end: after a foreground local command whose output switched the
//! colors ends, and the shell has no other job left, the laptop's colors
//! come back; a prompt's helper in a process group of its own whose parent
//! has ended does not hold them back. The device clients here keep their
//! colors while they are in use, and the known limits, a client that leaves
//! the shell's session or whose parent has ended, are pinned as such.
//! Real interactive zsh and bash on a terminal of their own, with fake
//! devices on PATH. A shell that is not installed is skipped with a note.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

/// Only a hang should reach it; a loaded runner can stall for seconds.
const WAIT_LIMIT: Duration = Duration::from_secs(60);
const REPORT: &str = "prismtty: profiles selected: ";
/// How zsh tells that a job stopped on terminal input.
const STOP_NOTICE: &str = "suspended (tty input)";
/// How long, on macOS, a background client may take to stop on terminal
/// input, from the moment its pid is known, before
/// `Session::wait_stop_repairing` takes its stop for lost. Measured on a
/// loaded Mac (990 stops in 45 runs of this file, three at a time, load
/// averages 13.7 to 27.5): at most 350 ms, 153 ms at the 99th percentile,
/// so none of those stops would have been nudged. A nudge sent while a
/// stop is under way could itself be the SIGCONT that loses it; the next
/// nudge repairs that.
#[cfg(target_os = "macos")]
const NUDGE_AFTER: Duration = Duration::from_secs(5);
/// The spacing of the nudges after `NUDGE_AFTER`.
#[cfg(target_os = "macos")]
const NUDGE_EVERY: Duration = Duration::from_secs(1);
/// How long the output must rest, once a nudged client is stopped, before
/// `Session::wait_stop_repairing` returns. Measured on a loaded Mac (300
/// stops of zsh's clients in 30 runs of this file, three at a time, load
/// averages 51 to 113): zsh's notice and prompt were drawn, and the output
/// changed for the last time, at most 74 ms after the stop was seen (33 ms
/// at the 99th percentile).
#[cfg(target_os = "macos")]
const QUIET_AFTER_REPAIR: Duration = Duration::from_secs(1);

/// How often `judge_session` starts one session of a test at most.
const START_TRIES: u32 = 3;
/// What bash writes when its child's `setpgid` failed as a job started:
/// "child setpgid (PID to PID): Operation not permitted".
const JOB_START_FAILED: &str = "child setpgid (";
/// The file in a session's directory to which a test sends the shell's
/// stderr while a background job starts.
const START_ERRORS: &str = "start.err";

thread_local! {
    /// Whether a session this thread's test has ended showed
    /// `JOB_START_FAILED`; see `judge_session`.
    static JOB_START_SPOILED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How long, in seconds, a fake that leaves the shell's jobs lives at most
/// (the orphan, the helper's process, the Python clients), so a test that
/// stopped early leaves nothing running for good. It is past the sum of
/// every wait one session can make (fewer than sixty waits of
/// `WAIT_LIMIT`): a fake must not end while its test still waits within
/// its limits.
///
/// The shell's own jobs set no alarm. They read with a plain `read` and are
/// run once, as a client is: bash 5's `read -t` waits in select, where
/// SIGTTIN never stops a background reader, and a fake that ran itself
/// again to set an alarm was, on macOS, found with its stop lost (see
/// `Session::wait_stop_repairing`) in about 2 of 100 runs of one test (1
/// of 600 when run once). They normally end when the session ends: a
/// reader of the terminal by its hangup, a job at a gate when the gate is
/// opened. That is no guarantee: a reader left with its stop lost stayed
/// so after its terminal was revoked, and a gate job a failing test leaves
/// before it opened its gate can miss the opening.
const FAKE_LIFE: &str = "3600";

/// A fake ssh: a Junos banner (Cisco with `FAKE_SSH_CISCO` set, none with
/// `FAKE_SSH_QUIET` set), then a prompt (`match` gives the laptop's own
/// prompt). `pause` stops the client itself.
const FAKE_SSH: &str = r#"#!/bin/sh
case "$1" in
  match) if [ "$SHELL_KIND" = zsh ]; then prompt='laptop% '; else prompt='laptop$ '; fi ;;
  *) prompt='lab@sw1> ' ;;
esac
echo $$ > "$CLIENT_PID_FILE"
if [ -n "$FAKE_SSH_QUIET" ]; then
  :
elif [ -n "$FAKE_SSH_CISCO" ]; then
  printf '%s\n' 'Cisco IOS Software, C2960 Software (C2960-LANBASEK9-M), Version 15.0(2)SE11'
else
  printf '%s\n' '--- JUNOS 22.4R3 Kernel 64-bit'
fi
printf '%s' "$prompt"
while IFS= read -r line; do
  case "$line" in
    exit)
      # With CLOSE_GATE set, the close waits until the test opens that FIFO.
      if [ -n "$CLOSE_GATE" ]; then
        exec 4<>"$CLOSE_GATE_FILE"
        IFS= read -r _ <&4
      fi
      # With SHARED_CLOSE set, the only line a client that went through a
      # shared connection (OpenSSH's ControlMaster) prints as it closes.
      if [ -n "$SHARED_CLOSE" ]; then printf 'Shared connection to sw1 closed.\n'; exit 0; fi
      # With SAME_READ_CLOSE set, the close line and the laptop's prompt in
      # one write, as one read may bring both.
      if [ -n "$SAME_READ_CLOSE" ]; then
        if [ "$SHELL_KIND" = zsh ]; then here='laptop% '; else here='laptop$ '; fi
        printf 'Connection to sw1 closed.\n%s' "$here"
      else printf 'Connection to sw1 closed.\n'; fi
      exit 0 ;;
    pause) printf '%s\n' 'Device client suspended'; kill -STOP $$; printf '%s' "$prompt" ;;
    *) printf '%s\n' 'Hostname: sw1'; printf '%s' "$prompt" ;;
  esac
done
"#;

/// Design review 88's client: a Cisco banner and the laptop's prompt.
const CISCOHOST: &str = r#"#!/bin/sh
if [ "$SHELL_KIND" = zsh ]; then prompt='laptop% '; else prompt='laptop$ '; fi
echo $$ > "$CLIENT_PID_FILE"
printf '%s\n' 'Cisco IOS Software, C2960 Software (C2960-LANBASEK9-M), Version 15.0(2)SE11'
printf '%s' "$prompt"
while IFS= read -r line; do
  case "$line" in
    exit) printf 'Connection to ciscohost closed.\n'; exit 0 ;;
    *) printf '%s\n' 'Hostname: sw1'; printf '%s' "$prompt" ;;
  esac
done
"#;

/// Experiment A of review 99's follow-up: a client that shows nothing it
/// can be known by, with the laptop's prompt as its own.
const QUIETHOST: &str = r#"#!/bin/sh
if [ "$SHELL_KIND" = zsh ]; then prompt='laptop% '; else prompt='laptop$ '; fi
echo $$ > "$CLIENT_PID_FILE"
printf '%s' "$prompt"
while IFS= read -r line; do
  case "$line" in
    exit) printf 'Connection to quiethost closed.\n'; exit 0 ;;
    *) printf '%s\n' 'Hostname: quiet1'; printf '%s' "$prompt" ;;
  esac
done
"#;

/// A job that prints nothing and ends once the test opens its gate. It
/// opens the FIFO for reading and writing, which does not wait for a
/// writer, so the session's end can open the gate too.
const GATEJOB: &str = r#"#!/bin/sh
echo $$ > "$JOB_PID_FILE"
exec 3<>"$JOB_GATE_FILE"
IFS= read -r _ <&3
"#;

/// A job that prints a line once the test opens its gate.
const BGLINE: &str = r#"#!/bin/sh
echo $$ > "$JOB_PID_FILE"
exec 3<>"$JOB_GATE_FILE"
IFS= read -r _ <&3
echo BGLINE
"#;

/// A job that ends at once.
const QUICKJOB: &str = "#!/bin/sh\necho $$ > \"$JOB_PID_FILE\"\n";

/// Like powerlevel10k's helpers: a process whose parent has exited, in a
/// group of its own, holding the terminal open, never in the foreground.
/// It writes the pid of that process, which outlives the script and waits
/// at `helper.gate` for the session's end, `FAKE_LIFE` at most.
const HELPER: &str = r#"#!/bin/sh
( exec 3</dev/tty; exec perl -e 'alarm shift; exec @ARGV or exit 127' "$FAKE_LIFE" sh -c 'exec 4<>"$HELPER_GATE_FILE"; IFS= read -r _ <&4' ) &
echo $! > "$HELPER_PID_FILE"
"#;

/// Leaves a process whose parent has exited, as `(ssh host &)` or a client
/// that puts itself in the background does: it prints a device line once
/// the test opens `job.gate`.
const ORPHANTALKER: &str = r#"#!/bin/sh
echo $$ > "$JOB_PID_FILE"
( exec perl -e 'alarm shift; exec @ARGV or exit 127' "$FAKE_LIFE" sh -c 'echo $$ > "$ORPHAN_PID_FILE"; exec 3<>"$JOB_GATE_FILE"; IFS= read -r _ <&3 && printf "%s\n" "Gi0/1 is up, line protocol is up (left behind)"' ) &
"#;

/// Design review 85's client: it leaves its job (fork and setsid, or a
/// double fork that execs), keeps the terminal, prints the laptop's prompt
/// and answers a command sent through a FIFO.
const DETACHED_CLIENT: &str = r#"#!/usr/bin/env python3
import os
import select
import sys

fifo = os.environ['DETACHED_COMMAND_FILE']
if sys.argv[1:] != ['worker']:
    try:
        os.unlink(fifo)
    except FileNotFoundError:
        pass
    os.mkfifo(fifo, 0o600)
    pid = os.fork()
    if pid:
        sys.exit(0)
    os.setsid()
    if os.environ.get('DETACHED_MODE') == 'double_exec':
        pid = os.fork()
        if pid:
            sys.exit(0)
        os.execv(sys.executable, [sys.executable, __file__, 'worker'])

with open(os.environ['DETACHED_PID_FILE'], 'w') as handle:
    handle.write(str(os.getpid()))

prompt = 'laptop% ' if os.environ['SHELL_KIND'] == 'zsh' else 'laptop$ '
input_fd = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
os.write(1, prompt.encode())
# The test sends its command when it is ready; the bound only ends the
# client if the test stopped without ending it.
if select.select([input_fd], [], [], float(os.environ['FAKE_LIFE']))[0]:
    command = os.read(input_fd, 256)
    if b'show version' in command:
        os.write(1, b'Hostname: sw1\r\n')
        os.write(1, prompt.encode())
os.close(input_fd)
"#;

/// A worker for `zpty`, as zsh-async keeps one: it says its pid and waits
/// for its terminal to end.
const ZPTYWORKER: &str = "#!/bin/sh\necho $$ > \"$ORPHAN_PID_FILE\"\nexec cat\n";

/// A process of a pipeline (not its group's leader) that starts a session
/// of its own while the shell is still its parent, keeps the terminal as
/// its output, and prints a device line once the test opens `job.gate`.
const SETSIDTALKER: &str = r#"#!/usr/bin/env python3
import os
import select

os.setsid()
with open(os.environ['ORPHAN_PID_FILE'], 'w') as handle:
    handle.write(str(os.getpid()))
# Read and write, so the open does not wait for the test; the wait is bounded.
gate = os.open(os.environ['JOB_GATE_FILE'], os.O_RDWR)
if select.select([gate], [], [], float(os.environ['FAKE_LIFE']))[0]:
    os.read(gate, 64)
    os.write(1, b'Gi0/1 is up, line protocol is up (left the session)\n')
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zsh,
    Bash,
}

/// Where `marker` stands alone on a line of `text`, which holds no CR:
/// the command's output, not the line typed to print it.
fn marker_line(text: &str, marker: &str) -> Option<usize> {
    text.find(&format!("\n{marker}\n"))
}

#[test]
fn a_marker_line_is_found_also_after_bash_5_s_bare_cr() {
    // As Linux CI's bash 5 wrote it (escapes removed), and as bash 3.2
    // and zsh write it.
    for raw in [
        "laptop$ echo $$ > shell.pid; echo NOTED\r\n\rNOTED\r\nlaptop$ ",
        "laptop$ echo $$ > shell.pid; echo NOTED\r\nNOTED\r\nlaptop$ ",
        "laptop% echo NOTED\r\r\nNOTED\r\nlaptop% ",
    ] {
        let text = raw.replace('\r', "");
        let at = marker_line(&text, "NOTED").expect("the marker's own line");
        assert!(text[at..].contains("laptop"), "{raw:?}");
    }
    // The typed line that prints the marker is not the marker's line.
    assert_eq!(marker_line("laptop$ echo NOTED\n", "NOTED"), None);
}

/// The shells installed here, each with its interactive arguments.
fn shells() -> Vec<(Kind, PathBuf)> {
    let mut found = Vec::new();
    for (kind, name) in [(Kind::Zsh, "zsh"), (Kind::Bash, "bash")] {
        match ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
            .iter()
            .map(|dir| Path::new(dir).join(name))
            .find(|path| path.exists())
        {
            Some(path) => found.push((kind, path)),
            None => eprintln!("{name} is not installed here: its cases are skipped"),
        }
    }
    found
}

/// Runs `body`, one session of a test, with each shell installed here.
fn each_shell(body: impl Fn(Kind, PathBuf)) {
    for (kind, shell) in shells() {
        judge_session(|| body(kind, shell.clone()));
    }
}

/// Runs one session of a test and takes its verdict, with one exception:
/// a session that fails and in which bash wrote `JOB_START_FAILED` is not
/// judged. It is started again, `START_TRIES` times in all at most. A
/// session that passes is a pass whatever bash wrote, and one that fails
/// without that line is the verdict at once.
///
/// The reason is macOS with bash 3.2, not PrismTTY. When bash starts a
/// job, its child and bash itself both call `setpgid` for the child, and
/// when the two calls meet, one of them fails with EPERM. If it is the
/// child's, the child writes that line and runs the command, and the
/// command can then stay in the shell's own process group for good, while
/// the terminal is given to the group named by its pid. A client started
/// so reads the terminal from the background of the session leader's
/// group and gets EIO; a job started so counts as one more process of the
/// shell's group and keeps the colors. The test then fails on what it did
/// not set up. Most starts with that line end well, and every start seen
/// to end so had the line. It is rare, and frequent while another process
/// asks the system about every process, as a process viewer does. No fake
/// can avoid it: it is in that group before its first line runs.
fn judge_session(session: impl Fn()) {
    for tries in 1..=START_TRIES {
        JOB_START_SPOILED.set(false);
        let Err(failure) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&session)) else {
            return;
        };
        if !JOB_START_SPOILED.get() {
            std::panic::resume_unwind(failure);
        }
        let test = thread::current();
        let test = test.name().unwrap_or("local_colors");
        if tries == START_TRIES {
            eprintln!(
                "{test}: bash's start of a job failed in each of {START_TRIES} sessions \
                 (\"{JOB_START_FAILED}\"), so none of them is a verdict"
            );
            std::panic::resume_unwind(failure);
        }
        eprintln!(
            "{test}: session {tries} of {START_TRIES} failed after bash's start of a job \
             failed in it (\"{JOB_START_FAILED}\"): not judged, starting it again"
        );
    }
}

struct Session {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    dir: tempfile::TempDir,
    kind: Kind,
    /// Set for a traced session: stops its process recorder.
    recording: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Session {
    /// `ptty --show-profile` wrapping an interactive shell with no startup
    /// files, a scratch home, an empty config, and the fake devices.
    fn start(kind: Kind, shell: &Path, detached_mode: &str) -> Self {
        Self::start_with(kind, shell, detached_mode, &[])
    }

    fn start_with(kind: Kind, shell: &Path, detached_mode: &str, env: &[(&str, &str)]) -> Self {
        Self::start_inner(kind, shell, detached_mode, env, false)
    }

    /// Like `start`; with `LOCAL_COLORS_KEEP` naming a directory, also
    /// with `--trace-io` and a recorder of the shell's children, groups and
    /// sessions, whose files are copied there when the test fails. The
    /// recorder runs `ps` every 20 ms, so it is off by default: it changes
    /// the timing it is meant to look at.
    fn start_traced(kind: Kind, shell: &Path) -> Self {
        let traced = std::env::var_os("LOCAL_COLORS_KEEP").is_some();
        Self::start_inner(kind, shell, "single", &[], traced)
    }

    fn start_inner(
        kind: Kind,
        shell: &Path,
        detached_mode: &str,
        env: &[(&str, &str)],
        traced: bool,
    ) -> Self {
        let dir = tempfile::tempdir().expect("scratch");
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).expect("bin");
        for (name, body) in [
            ("ssh", FAKE_SSH),
            ("ciscohost", CISCOHOST),
            ("quiethost", QUIETHOST),
            ("gatejob", GATEJOB),
            ("quickjob", QUICKJOB),
            ("bgline", BGLINE),
            ("detached-client", DETACHED_CLIENT),
            ("helper", HELPER),
            ("orphantalker", ORPHANTALKER),
            ("setsidtalker", SETSIDTALKER),
            ("zptyworker", ZPTYWORKER),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, body).expect("fake writes");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("fake is executable");
        }
        let log: String = (0..1500)
            .map(|n| {
                format!(
                    "Router#show interface Gi0/{n}\nGigabitEthernet0/{n} is up, line protocol is up\n"
                )
            })
            .collect();
        std::fs::write(dir.path().join("long.log"), log).expect("log writes");
        let runtime = dir.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("runtime mode");
        let config = dir.path().join("empty.yml");
        std::fs::write(&config, "rules: []\n").expect("config writes");
        let zdotdir = dir.path().join("zdot");
        let cache = dir.path().join("cache");
        std::fs::create_dir(&zdotdir).expect("zdotdir");
        std::fs::create_dir(&cache).expect("cache");

        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
        builder.env_clear();
        builder.cwd(dir.path());
        builder.env("HOME", dir.path());
        builder.env("ZDOTDIR", &zdotdir);
        builder.env("XDG_CONFIG_HOME", dir.path().join("xdg"));
        builder.env("XDG_CACHE_HOME", &cache);
        builder.env("FAKE_LIFE", FAKE_LIFE);
        builder.env("PRISMTTY_RUNTIME_DIR", &runtime);
        builder.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        builder.env("TERM", "xterm");
        builder.env("LANG", "C");
        builder.env("DETACHED_COMMAND_FILE", dir.path().join("detached.fifo"));
        builder.env("DETACHED_PID_FILE", dir.path().join("detached.pid"));
        builder.env("DETACHED_MODE", detached_mode);
        builder.env("CLOSE_GATE_FILE", fifo(dir.path(), "close.gate"));
        builder.env("HELPER_GATE_FILE", fifo(dir.path(), "helper.gate"));
        builder.env("JOB_GATE_FILE", fifo(dir.path(), "job.gate"));
        builder.env("JOB_PID_FILE", dir.path().join("job.pid"));
        builder.env("CLIENT_PID_FILE", dir.path().join("client.pid"));
        builder.env("HELPER_PID_FILE", dir.path().join("helper.pid"));
        builder.env("ORPHAN_PID_FILE", dir.path().join("orphan.pid"));
        for (name, value) in env {
            builder.env(name, value);
        }
        if traced {
            builder.arg("--trace-io");
            builder.arg(dir.path().join("trace.log"));
        }
        builder.args(["--show-profile", "--config"]);
        builder.arg(&config);
        builder.arg("--");
        builder.arg(shell);
        match kind {
            Kind::Zsh => {
                builder.env("SHELL_KIND", "zsh");
                builder.env("PS1", "laptop%% ");
                builder.args(["-f", "-i"]);
            }
            Kind::Bash => {
                builder.env("SHELL_KIND", "bash");
                builder.env("PS1", "laptop$ ");
                builder.args(["--norc", "--noprofile", "-i"]);
            }
        }
        let child = pair.slave.spawn_command(builder).expect("spawn ptty");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let writer = pair.master.take_writer().expect("writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        thread::spawn(move || {
            let _master = pair.master;
            let mut buf = [0_u8; 4096];
            while let Ok(read) = reader.read(&mut buf) {
                if read == 0 {
                    break;
                }
                sink.lock().expect("output").extend_from_slice(&buf[..read]);
            }
        });
        let recording = traced.then(|| {
            let wrapper = child.process_id().expect("the wrapper's pid");
            record_processes(wrapper, dir.path().join("processes.log"))
        });
        let session = Self {
            child,
            writer,
            output,
            dir,
            kind,
            recording,
        };
        session.wait_for(session.prompt(), 1);
        session
    }

    fn prompt(&self) -> &'static str {
        match self.kind {
            Kind::Zsh => "laptop% ",
            Kind::Bash => "laptop$ ",
        }
    }

    fn name(&self) -> &'static str {
        match self.kind {
            Kind::Zsh => "zsh",
            Kind::Bash => "bash",
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("output")).into_owned()
    }

    /// The last lines of the output, for a failure's message.
    fn tail(&self) -> String {
        let plain = self.plain_text();
        let start = plain.len().saturating_sub(1500);
        let start = (start..plain.len())
            .find(|at| plain.is_char_boundary(*at))
            .unwrap_or(0);
        plain[start..].to_string()
    }

    /// The output without escape sequences, as the lines read.
    fn plain_text(&self) -> String {
        let text = self.text();
        let mut plain = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch != '\u{1b}' {
                plain.push(ch);
            } else if chars.next_if_eq(&'[').is_some() {
                // A control sequence ends at its final byte.
                while chars.next().is_some_and(|ch| !('@'..='~').contains(&ch)) {}
            } else {
                chars.next();
            }
        }
        plain
    }

    /// The output without escape sequences or carriage returns: bash 5
    /// ends its bracketed paste mode and writes a bare CR before a
    /// command's output (`\r\n ESC[?2004l \r`); bash 3.2 and zsh do not.
    fn plain_lines(&self) -> String {
        self.plain_text().replace('\r', "")
    }

    /// Whether bash wrote `JOB_START_FAILED`, to the terminal or to
    /// `START_ERRORS`; see `judge_session`.
    fn job_start_failed(&self) -> bool {
        let hidden = std::fs::read_to_string(self.dir.path().join(START_ERRORS));
        self.plain_text().contains(JOB_START_FAILED)
            || hidden.is_ok_and(|text| text.contains(JOB_START_FAILED))
    }

    /// Waits until `needle` has appeared `count` times in the output.
    fn wait_for(&self, needle: &str, count: usize) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while self.text().matches(needle).count() < count {
            assert!(
                Instant::now() < deadline,
                "{}: timed out after {WAIT_LIMIT:?} waiting for {needle:?} x{count}; output: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Types `keys`. They arrive together or apart as the terminal reads
    /// them; no step depends on that.
    fn type_keys(&mut self, keys: &[u8]) {
        self.writer.write_all(keys).expect("type");
        self.writer.flush().expect("flush");
    }

    /// Types `line` and Enter, then waits for the shell's prompt to be
    /// shown `prompts` times in all.
    fn run(&mut self, line: &str, prompts: usize) {
        self.type_keys(line.as_bytes());
        self.type_keys(b"\r");
        self.wait_for(self.prompt(), prompts);
    }

    /// Every profile report so far, in order.
    fn reports(&self) -> Vec<String> {
        report_list(&self.text())
    }

    /// The profile reported last before `marker` first appears.
    fn profile_before(&self, marker: &str) -> String {
        let text = self.plain_text();
        let end = text.find(marker).expect("marker in output");
        report_list(&text[..end])
            .pop()
            .unwrap_or_else(|| "none".to_string())
    }

    fn prompts(&self) -> usize {
        self.text().matches(self.prompt()).count()
    }

    /// Lets a fake go on that waits at the FIFO `name`: the client's
    /// `exit` with `CLOSE_GATE` set (`close.gate`), so what the test typed
    /// before is typed before the close, or `gatejob` (`job.gate`).
    fn open_gate(&self, name: &str) {
        let gate = self.dir.path().join(name);
        let deadline = Instant::now() + WAIT_LIMIT;
        let mut opened = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&gate)
            {
                Ok(file) => break file,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "{}: nothing waited at {name}: {error}",
                        self.name()
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };
        opened.write_all(b"go\n").expect("open the gate");
    }

    /// The pid a fake wrote to `file` once it has started.
    fn wait_pid(&self, file: &str) -> libc::pid_t {
        let path = self.dir.path().join(file);
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            if let Some(pid) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for {file}: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until `ps` shows the process that wrote `file` in a state
    /// `ready` accepts.
    fn wait_stat(&self, file: &str, what: &str, ready: impl Fn(&str) -> bool) {
        let pid = self.wait_pid(file);
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let stat = ps_row(pid, "stat=");
            if ready(&stat) {
                return;
            }
            if Instant::now() >= deadline {
                self.stat_timed_out(pid, what, &stat, "");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Fails the test: `pid` was not seen `what` in time, last in state
    /// `stat`; `tried` tells what was done about it, if anything.
    fn stat_timed_out(&self, pid: libc::pid_t, what: &str, stat: &str, tried: &str) -> ! {
        // What the process is and where it stands, for the report.
        let seen = ps_row(pid, "pid=,ppid=,pgid=,tpgid=,stat=,args=");
        panic!(
            "{}: timed out waiting for pid {pid} {what} ({stat:?}; {seen}){tried}: {:?}",
            self.name(),
            self.text()
        );
    }

    /// Stopped in the background on terminal input, and told: zsh tells of
    /// the stop at once, and draws its prompt again when it was already
    /// drawn, so this also waits, after `from` bytes of the output without
    /// escapes (taken before the line or key that started or resumed the
    /// job), for that notice and the prompt after it. Keys typed next are
    /// then typed at a drawn prompt (see `wait_redrawn_after`).
    fn wait_stopped(&self, file: &str, from: usize) {
        self.wait_stop(file);
        self.wait_redrawn_after(from, STOP_NOTICE);
    }

    /// Stopped (ps state T) in the background on terminal input; the shell
    /// may not have told of it yet. On macOS a lost stop is repaired first
    /// (see `wait_stop_repairing`).
    fn wait_stop(&self, file: &str) {
        #[cfg(target_os = "macos")]
        self.wait_stop_repairing(file);
        #[cfg(not(target_os = "macos"))]
        self.wait_stat(file, "to stop", |stat| stat.starts_with('T'));
    }

    /// macOS can lose a background reader's stop, with or without
    /// PrismTTY (a plain shell on a terminal of its own shows it too). In
    /// the kernel's stop path (`psignal_internal`, and the same shape where
    /// a held stop signal is taken on the way back to user mode) the
    /// process is marked stopped (`p_stat = SSTOP`) and the signal lock is
    /// released (`proc_signalend`) before `stop()` suspends its task
    /// (`task_suspend_internal`). A SIGCONT handled in that gap finds no
    /// suspension to undo (`task_resume_internal`) and marks the process
    /// running; the suspension that follows stays. The process then counts
    /// as running (ps state S) while its task stays suspended. The shell may
    /// never be told of the stop, or may have been told of an earlier one
    /// and believe it still stopped, and nothing in the kernel repairs it:
    /// `orphanpg` skips it, as it is not marked stopped, and the terminal's
    /// hangup does not wake it. One more SIGCONT does: the reader reads
    /// again, gets SIGTTIN and stops as it should.
    ///
    /// So a client that is not stopped `NUDGE_AFTER` after its pid is known
    /// is sent SIGCONT, about once a second, while it is still a background
    /// job of this test's shell and not stopped; each nudge writes one line
    /// to stderr, which the test harness does not capture. A SIGCONT does
    /// nothing to a process that runs or sleeps, so a client that never
    /// reaches its read still fails here after `WAIT_LIMIT`, with what was
    /// tried.
    ///
    /// After a repair the shell may tell of the stop again, or may not.
    /// zsh does not when it still believes the job stopped from a notice
    /// already printed (`update_job` returns early for a job marked
    /// stopped); it does, and draws its prompt again, when it saw the job
    /// continue in between (a SIGCONT that left the process marked
    /// continued, or a nudge that met a stop just completed). So once a
    /// nudged client is stopped, this waits for the output to rest for
    /// `QUIET_AFTER_REPAIR`: keys typed next do not meet that redraw.
    ///
    /// Established for the kernel from its public source (the newest public
    /// XNU tag, older than the kernel measured) and by forcing it: SIGCONT
    /// bursts timed into a reader's SIGTTIN stops left it in exactly that
    /// state, and one more SIGCONT freed it. The sender on a developer Mac
    /// can be a security tool that continues processes moments after they
    /// stop: on the Mac measured one did, for processes that stopped
    /// themselves with kill(2). Not shown: who sends the SIGCONT when a
    /// plain reader is stopped by the kernel's own SIGTTIN, as here. Not run
    /// on Linux, which keeps the plain wait.
    #[cfg(target_os = "macos")]
    fn wait_stop_repairing(&self, file: &str) {
        let pid = self.wait_pid(file);
        let start = Instant::now();
        let mut next = start + NUDGE_AFTER;
        let mut sent = 0;
        let mut states: Vec<String> = Vec::new();
        let mut refused = String::new();
        loop {
            let stat = ps_row(pid, "stat=");
            if stat.starts_with('T') {
                if sent > 0 {
                    self.wait_quiet(QUIET_AFTER_REPAIR);
                }
                return;
            }
            if start.elapsed() >= WAIT_LIMIT {
                let tried = if sent == 0 {
                    format!("; not nudged: {refused}")
                } else {
                    format!(
                        "; sent SIGCONT {sent} times from {NUDGE_AFTER:?} on, in states {}{}",
                        states.join(", "),
                        if refused.is_empty() {
                            String::new()
                        } else {
                            format!("; then not nudged: {refused}")
                        }
                    )
                };
                self.stat_timed_out(pid, "to stop", &stat, &tried);
            }
            if Instant::now() >= next {
                next = Instant::now() + NUDGE_EVERY;
                match self.nudge(pid, start.elapsed()) {
                    Ok(seen) => {
                        sent += 1;
                        if !states.contains(&seen) {
                            states.push(seen);
                        }
                    }
                    Err(why) => refused = why,
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the output has not changed for `rest`.
    #[cfg(target_os = "macos")]
    fn wait_quiet(&self, rest: Duration) {
        let deadline = Instant::now() + WAIT_LIMIT;
        let mut seen = self.output.lock().expect("output").len();
        let mut since = Instant::now();
        while since.elapsed() < rest {
            assert!(
                Instant::now() < deadline,
                "{}: the output did not rest for {rest:?}: {:?}",
                self.name(),
                self.tail()
            );
            thread::sleep(Duration::from_millis(20));
            let now = self.output.lock().expect("output").len();
            if now != seen {
                seen = now;
                since = Instant::now();
            }
        }
    }

    /// Sends `pid` one SIGCONT if it is a background job of this test's
    /// shell and not stopped, and writes that to stderr: Ok with the state
    /// it was in, or Err with why it was not sent.
    #[cfg(target_os = "macos")]
    fn nudge(&self, pid: libc::pid_t, waited: Duration) -> Result<String, String> {
        let numbers = |row: &str| -> Vec<libc::pid_t> {
            row.split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect()
        };
        let wrapper = self
            .child
            .process_id()
            .and_then(|pid| libc::pid_t::try_from(pid).ok())
            .ok_or("the wrapper's pid is unknown")?;
        let [shell] = numbers(&ps_row(pid, "ppid="))[..] else {
            return Err(format!("pid {pid} is gone"));
        };
        let [shell_parent, shell_group] = numbers(&ps_row(shell, "ppid=,pgid="))[..] else {
            return Err(format!("its parent {shell} is gone"));
        };
        if shell_parent != wrapper {
            return Err(format!(
                "its parent {shell} is not the shell (parent {shell_parent}, wrapper {wrapper})"
            ));
        }
        // Its state again, and where it stands, right before the signal.
        let row = ps_row(pid, "stat=,ppid=,pgid=,tpgid=");
        let stat = row.split_whitespace().next().unwrap_or("").to_string();
        let [parent, group, terminal] = numbers(&row)[..] else {
            return Err(format!("pid {pid} is gone"));
        };
        if parent != shell || group <= 1 || group == shell_group || group == terminal {
            return Err(format!(
                "pid {pid} is not a background job of the shell {shell} \
                 (parent {parent}, group {group}, the shell's {shell_group}, \
                 the terminal's {terminal})"
            ));
        }
        if stat.starts_with('T') || stat.starts_with('Z') {
            return Err(format!("pid {pid} is in state {stat:?}"));
        }
        // SAFETY: kill only signals. `pid` is, just now, a child of the
        // shell, whose parent is this test's wrapper (its own child, not
        // reaped, so that pid names it), in a background group of its own:
        // a job this test started. SIGCONT changes nothing for a process
        // that is not stopped.
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let _ = writeln!(
            std::io::stderr(),
            "{}: {}: pid {pid} not stopped after {waited:.1?} (state {stat:?}); \
             sent it SIGCONT (see Session::wait_stop_repairing)",
            thread::current().name().unwrap_or("local_colors"),
            self.name()
        );
        Ok(format!("{stat:?}"))
    }

    /// Waits for `needle` from a client that `fg` has just resumed. This
    /// wait timed out once, on a loaded Mac, and the output could not say
    /// why. On a timeout it now reports the rows of the client and the
    /// shell, sends the client one more SIGCONT after checking the parent
    /// chain, reports again two seconds later, and fails as before.
    ///
    /// The report gives clues, not a cause. State T says the client was
    /// stopped when it was sampled; the shell may or may not have seen that
    /// stop. `needle` present after the SIGCONT fits a continue lost by the
    /// system (see `Session::wait_stop_repairing`), but it can also have
    /// come by itself. A client in the terminal's foreground group that
    /// still has not answered fits keys that did not reach it. Take a trace
    /// before naming one of them.
    fn wait_for_resumed(&self, needle: &str, client: libc::pid_t, shell: Option<libc::pid_t>) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while !self.text().contains(needle) {
            if Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            // The output first, before any process is looked at.
            let output = self.text();
            let _ = writeln!(
                std::io::stderr(),
                "{}: timed out after {WAIT_LIMIT:?} waiting for {needle:?}; output: {output:?}",
                self.name()
            );
            let stand = |pid: libc::pid_t| ps_row_lossy(pid, "pid=,ppid=,pgid=,tpgid=,stat=,args=");
            let before = format!(
                "client [{}], shell [{}]",
                stand(client),
                shell.map(stand).unwrap_or_default()
            );
            let _ = writeln!(std::io::stderr(), "{}: {before}", self.name());
            // It can have come while the rows were taken.
            let early = self.text().contains(needle);
            let sent = self.continue_own_client(client, shell);
            thread::sleep(Duration::from_secs(2));
            let present = self.text().contains(needle);
            panic!(
                "{}: timed out after {WAIT_LIMIT:?} waiting for {needle:?}; {before}; \
                 {needle:?} present before the signal: {early}; one more SIGCONT: {sent}; \
                 present two seconds later: {present}; client then [{}]; output: {output:?}",
                self.name(),
                stand(client)
            );
        }
    }

    /// Sends `client` one SIGCONT after checking that it is a child of
    /// `shell`, and `shell` a child of this test's wrapper. Says what the
    /// checks and the call gave; a call that succeeded is no proof that the
    /// client resumed.
    fn continue_own_client(&self, client: libc::pid_t, shell: Option<libc::pid_t>) -> String {
        let parent = |pid: libc::pid_t| ps_row_lossy(pid, "ppid=").parse::<libc::pid_t>().ok();
        let wrapper = self
            .child
            .process_id()
            .and_then(|pid| libc::pid_t::try_from(pid).ok());
        let Some(shell) = shell else {
            return "not sent (the shell's pid is unknown)".to_string();
        };
        if wrapper.is_none() || parent(shell) != wrapper || parent(client) != Some(shell) {
            return format!("not sent (pid {client} is not a child of this test's shell)");
        }
        // SAFETY: kill only signals. In the checks just above, `client` was
        // a child of the shell, and the shell a child of this test's wrapper
        // (its own child, not reaped, so that pid names it). The checks are
        // snapshots, as in `nudge`: a client that ended since, with its pid
        // taken by another child of that shell, would get the signal.
        // SIGCONT does nothing to a process that is not stopped.
        if unsafe { libc::kill(client, libc::SIGCONT) } == 0 {
            "sent".to_string()
        } else {
            format!("kill failed: {}", std::io::Error::last_os_error())
        }
    }

    /// In the foreground of the shell's terminal and running: keys typed
    /// now are its keys.
    fn wait_foreground(&self, file: &str) {
        self.wait_stat(file, "in the foreground", |stat| {
            stat.contains('+') && !stat.starts_with('T')
        });
    }

    /// Types `line` and Enter, then waits for the shell's prompt after the
    /// line `marker` that the command prints.
    fn run_until(&mut self, line: &str, marker: &str) {
        self.type_keys(line.as_bytes());
        self.type_keys(b"\r");
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let text = self.plain_lines();
            if marker_line(&text, marker).is_some_and(|at| text[at..].contains(self.prompt())) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for {marker:?} and the prompt: {text:?}",
                self.name()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// zsh tells of a job's end at once and then draws its prompt again.
    /// Waits, after `from` bytes of the output without escapes, for the
    /// notice holding `notice` and the prompt drawn after it, so the next
    /// line is typed at that prompt and not while zsh draws it (that race
    /// has a pin of its own). bash tells only before its next prompt.
    fn wait_redrawn_after(&self, from: usize, notice: &str) {
        if self.kind != Kind::Zsh {
            return;
        }
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let text = self.plain_text();
            let after = text.get(from..).unwrap_or("");
            if after
                .find(notice)
                .is_some_and(|at| after[at..].contains(self.prompt()))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for the notice {notice:?} and the prompt: {after:?}",
                self.name()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs a command seen as a job of its own: it prints `word`, then
    /// waits for a key, so that line is read while its job owns the
    /// terminal. Returns once the shell's prompt is back.
    fn run_seen(&mut self, word: &str) {
        self.type_keys(format!("sh -c 'echo {word}; read x'\r").as_bytes());
        let deadline = Instant::now() + WAIT_LIMIT;
        while marker_line(&self.plain_lines(), word).is_none() {
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for {word:?}: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
        self.type_keys(b"\r");
        // The first prompt after its line is the shell's own. A count of
        // prompts could be met early by the shell's redraw after a job
        // notice, which zsh prints whenever a job ends.
        loop {
            let text = self.plain_lines();
            let at = marker_line(&text, word).expect("the line was seen");
            if text[at..].contains(self.prompt()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for the prompt after {word:?}: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs a command through two separately observed foreground reads, so
    /// the second one is credited after the command has become current.
    fn run_seen_credited(&mut self, first: &str, second: &str) {
        assert!(!first.contains(second) && !second.contains(first));
        self.type_keys(format!("sh -c 'echo {first}; read x; echo {second}; read y'\r").as_bytes());
        let deadline = Instant::now() + WAIT_LIMIT;
        for marker in [first, second] {
            while marker_line(&self.plain_lines(), marker).is_none() {
                assert!(
                    Instant::now() < deadline,
                    "{}: timed out waiting for {marker:?}: {:?}",
                    self.name(),
                    self.text()
                );
                thread::sleep(Duration::from_millis(20));
            }
            self.type_keys(b"\r");
        }
        loop {
            let text = self.plain_lines();
            let at = marker_line(&text, second).expect("the second line was seen");
            if text[at..].contains(self.prompt()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for the prompt after {second:?}: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ends the job that wrote `job.pid`: it is this test's own process.
    fn kill_job(&self) {
        let pid = self.wait_pid("job.pid");
        // SAFETY: kill only signals; the pid was written by this test's job.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    /// Ends the leader of the process group that the process that wrote
    /// `file` is in, and waits until it is gone and reaped. A group's id is
    /// its leader's pid, and no other process gets that pid while the group
    /// has a member, so this signals nothing the test did not start.
    fn end_group_leader(&self, file: &str) {
        let member = self.wait_pid(file);
        // SAFETY: getpgid has no memory-safety preconditions.
        let leader = unsafe { libc::getpgid(member) };
        assert!(
            leader > 1 && leader != member,
            "{}: pid {member} leads its group or is gone ({leader})",
            self.name()
        );
        // SAFETY: kill only signals; the group is this test's job.
        unsafe { libc::kill(leader, libc::SIGKILL) };
        let deadline = Instant::now() + WAIT_LIMIT;
        // SAFETY: signal 0 delivers nothing.
        while unsafe { libc::kill(leader, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for the group's leader to end: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the last profile reported is `profiles`.
    fn wait_report(&self, profiles: &str) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while self.reports().last().map(String::as_str) != Some(profiles) {
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for the report {profiles:?}: {:?}",
                self.name(),
                self.reports()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the job that wrote `job.pid` is gone and reaped.
    fn wait_job_gone(&self) {
        let pid = self.wait_pid("job.pid");
        let deadline = Instant::now() + WAIT_LIMIT;
        // SAFETY: signal 0 delivers nothing; the pid is this test's job.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "{}: timed out waiting for the job to end: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// What `ps` shows for `pid` in the columns `fields`, trimmed: empty once
/// the process is gone.
fn ps_row(pid: libc::pid_t, fields: &str) -> String {
    let out = std::process::Command::new("ps")
        .args(["-o", fields, "-p", &pid.to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// As `ps_row`, for a failure's report: a `ps` that cannot run is said in
/// the row and does not panic.
fn ps_row_lossy(pid: libc::pid_t, fields: &str) -> String {
    match std::process::Command::new("ps")
        .args(["-o", fields, "-p", &pid.to_string()])
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(error) => format!("ps failed: {error}"),
    }
}

/// Makes the FIFO `name` in `dir` for a fake to wait at.
fn fifo(dir: &Path, name: &str) -> PathBuf {
    let gate = dir.join(name);
    let path = std::ffi::CString::new(gate.as_os_str().as_encoded_bytes()).expect("path");
    // SAFETY: `path` is a valid NUL-terminated path in the test's scratch.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");
    gate
}

fn report_list(text: &str) -> Vec<String> {
    text.match_indices(REPORT)
        .map(|(at, _)| {
            text[at + REPORT.len()..]
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        })
        .collect()
}

/// Every 20 ms, while the session runs: the wrapped shell's children and
/// the members of its group, each with its parent, group, session and
/// state, written when they change, with the milliseconds since the
/// recorder started (within a few ms of the wrapper's own trace clock).
fn record_processes(wrapper: u32, log: PathBuf) -> Arc<std::sync::atomic::AtomicBool> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let running = Arc::new(AtomicBool::new(true));
    let still = Arc::clone(&running);
    thread::spawn(move || {
        let start = Instant::now();
        let mut file = std::fs::File::create(&log).expect("process log");
        let mut last = String::new();
        let mut shell = None;
        while still.load(Ordering::Relaxed) {
            let listing = std::process::Command::new("ps")
                .args(["-axo", "pid=,ppid=,pgid=,stat=,comm="])
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default();
            let rows: Vec<Vec<&str>> = listing
                .lines()
                .map(|line| line.split_whitespace().collect::<Vec<_>>())
                .filter(|fields| fields.len() >= 5)
                .collect();
            if shell.is_none() {
                shell = rows
                    .iter()
                    .find(|fields| fields[1] == wrapper.to_string())
                    .map(|fields| fields[0].to_string());
            }
            if let Some(shell) = &shell {
                let mut now = String::new();
                for fields in rows
                    .iter()
                    .filter(|fields| fields[1] == *shell || fields[2] == *shell)
                {
                    let pid: libc::pid_t = fields[0].parse().unwrap_or(0);
                    // SAFETY: getsid has no memory-safety preconditions.
                    let sid = unsafe { libc::getsid(pid) };
                    now.push_str(&format!(
                        " [pid {} ppid {} pgid {} sid {sid} {} {}]",
                        fields[0], fields[1], fields[2], fields[3], fields[4]
                    ));
                }
                if now != last {
                    let _ = writeln!(
                        file,
                        "{:>7} ms shell {shell}:{}",
                        start.elapsed().as_millis(),
                        if now.is_empty() { " none" } else { &now }
                    );
                    last = now;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    running
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.job_start_failed() {
            JOB_START_SPOILED.set(true);
        }
        if let Some(recording) = &self.recording {
            recording.store(false, std::sync::atomic::Ordering::Relaxed);
            // A failed test keeps its trace, its process log and its screen.
            if thread::panicking() {
                if let Some(keep) = std::env::var_os("LOCAL_COLORS_KEEP") {
                    let keep = PathBuf::from(keep);
                    let test = thread::current()
                        .name()
                        .unwrap_or("test")
                        .replace(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_', "-");
                    let stamp = format!("{test}-{}-{}", self.name(), std::process::id());
                    for file in ["trace.log", "processes.log"] {
                        let _ = std::fs::copy(
                            self.dir.path().join(file),
                            keep.join(format!("{stamp}-{file}")),
                        );
                    }
                    let _ = std::fs::write(keep.join(format!("{stamp}-screen.txt")), self.text());
                    eprintln!(
                        "kept the failed session's files in {} as {stamp}-*",
                        keep.display()
                    );
                }
            }
        }
        // Each gate this test made is opened, so a fake waiting there goes
        // on and ends, and the wrapper's end hangs up the shell's terminal,
        // which normally ends the shell, its jobs and the fakes that read
        // the terminal (see `FAKE_LIFE` for the cases it can miss). A fake
        // outside the shell's jobs also ends itself within FAKE_LIFE.
        // Nothing is signalled by a pid it wrote: only the wrapper, through
        // this test's own handle.
        for gate in ["job.gate", "close.gate", "helper.gate", "detached.fifo"] {
            if let Ok(mut opened) = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(self.dir.path().join(gate))
            {
                let _ = opened.write_all(b"go\ngo\ngo\ngo\n");
            }
        }
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            if let Some(pid) = self.child.process_id() {
                // SAFETY: kill only signals; the pid is this test's wrapper,
                // its child and not yet reaped, so it cannot name another.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// `cat long.log` at the shell's prompt: the log switches to Cisco.
fn cat_long_log(session: &mut Session) {
    let prompts = session.prompts();
    session.run("cat long.log", prompts + 1);
    assert!(
        session.reports().contains(&"generic, cisco".to_string()),
        "{}: {:?}",
        session.name(),
        session.text()
    );
}

/// `judge_session` itself, with no shell: which failed sessions it starts
/// again, and when it stops.
#[test]
fn a_failed_session_is_started_again_only_after_bash_s_start_of_a_job_failed() {
    let runs = std::cell::Cell::new(0);
    // A session whose first `spoiled` runs show bash's line, as a
    // `Session` records it when it ends, and whose first `failing` runs
    // fail. Returns whether `judge_session` failed.
    let fails = |spoiled: u32, failing: u32| {
        runs.set(0);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            judge_session(|| {
                runs.set(runs.get() + 1);
                if runs.get() <= spoiled {
                    JOB_START_SPOILED.set(true);
                }
                assert!(runs.get() > failing, "this session fails");
            });
        }))
        .is_err()
    };
    let always = START_TRIES + 1;
    // A pass is a pass, with the line or without it.
    assert_eq!((fails(0, 0), runs.get()), (false, 1));
    assert_eq!((fails(always, 0), runs.get()), (false, 1));
    // A failure without the line is the verdict at once.
    assert_eq!((fails(0, always), runs.get()), (true, 1));
    // A failure with the line is not: the next session decides, also by
    // failing without the line.
    assert_eq!((fails(1, 1), runs.get()), (false, 2));
    assert_eq!((fails(1, always), runs.get()), (true, 2));
    // The last session allowed decides in any case.
    assert_eq!(
        (fails(always, START_TRIES - 1), runs.get()),
        (false, START_TRIES)
    );
    assert_eq!((fails(always, always), runs.get()), (true, START_TRIES));
}

#[test]
fn a_long_local_log_s_colors_end_when_its_job_is_gone() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        cat_long_log(&mut session);
        let prompts = session.prompts();
        session.run("echo NEXT$((40+2))", prompts + 1);
        session.wait_for("NEXT42", 1);
        assert_eq!(
            session.profile_before("NEXT42"),
            "generic",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
    });
}

#[test]
fn a_device_reached_after_job_control_is_turned_off_keeps_its_colors() {
    // Design review 78's `nojob` witness: the client runs in the shell's
    // own group and shows the laptop's prompt.
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        cat_long_log(&mut session);
        let off = match kind {
            Kind::Zsh => "setopt NO_MONITOR",
            Kind::Bash => "set +m",
        };
        let prompts = session.prompts();
        session.run(off, prompts + 1);
        session.run("alias sw='ssh match'", prompts + 2);
        session.run("sw", prompts + 3);
        session.run("show version", prompts + 4);
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, juniper",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.run("exit", prompts + 5);
    });
}

#[test]
fn a_device_reached_with_exec_keeps_its_colors() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        cat_long_log(&mut session);
        let prompts = session.prompts();
        session.run("exec ssh match", prompts + 1);
        session.run("show version", prompts + 2);
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, juniper",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
    });
}

#[test]
fn a_device_client_that_stops_itself_keeps_its_colors() {
    // Review 78's `selfstop` witness: the shell's prompt comes back while
    // the client is stopped, then `fg` resumes it.
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        cat_long_log(&mut session);
        let prompts = session.prompts();
        session.run("alias sw='ssh match'", prompts + 1);
        session.run("sw", prompts + 2);
        // Taken while the client runs, for `wait_for_resumed`'s report.
        let client = session.wait_pid("client.pid");
        let shell_pid = ps_row_lossy(client, "ppid=").parse::<libc::pid_t>().ok();
        session.type_keys(b"pause\r");
        session.wait_for("Device client suspended", 1);
        session.wait_for(session.prompt(), prompts + 3);
        session.type_keys(b"fg\r");
        // Resumed, the client shows its prompt again and reads the keys.
        session.wait_for(session.prompt(), prompts + 4);
        session.type_keys(b"show version\r");
        session.wait_for_resumed("Hostname: sw1", client, shell_pid);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, juniper",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.type_keys(b"exit\r");
    });
}

/// A KNOWN LIMIT, pinned so that any change to it is seen: a client that
/// leaves its job (design review 85) is never seen in the foreground, so
/// once the shell's prompt is back its later output is drawn as local
/// output. PrismTTY cannot tell which program wrote a line.
#[test]
fn known_limit_a_client_that_detaches_from_its_job_is_colored_as_local_output() {
    for mode in ["single", "double_exec"] {
        each_shell(|kind, shell| {
            let mut session = Session::start(kind, &shell, mode);
            let prompts = session.prompts();
            // The log is larger than the terminal holds, so cat is still
            // writing, its job owning the terminal, when the switch is read.
            session.type_keys(b"cat long.log; detached-client\r");
            // The shell's prompt and the client's copy of it.
            session.wait_for(session.prompt(), prompts + 2);
            let deadline = Instant::now() + WAIT_LIMIT;
            while session.reports().last().map(String::as_str) != Some("generic") {
                assert!(
                    Instant::now() < deadline,
                    "{} {mode}: no return to the local colors: {:?}",
                    session.name(),
                    session.reports()
                );
                thread::sleep(Duration::from_millis(20));
            }
            let fifo = session.dir.path().join("detached.fifo");
            let mut command = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
                .expect("the detached client is still reading");
            command.write_all(b"show version\n").expect("send");
            drop(command);
            session.wait_for("Hostname: sw1", 1);
            let reports = session.reports();
            assert!(
                reports.contains(&"generic, cisco".to_string()),
                "{} {mode}: {reports:?}",
                session.name()
            );
            assert_eq!(
                session.profile_before("Hostname: sw1"),
                "generic",
                "{} {mode}: the still-connected client's answer is drawn as local output",
                session.name()
            );
        });
    }
}

#[test]
fn a_device_reached_through_an_alias_switches_back_once_when_it_closes() {
    // The alias hides `ssh` from PrismTTY, so the watch sees the client's
    // job; profile-leave's close messages see its close line. The close
    // line and a prompt come in one write, with the next command typed
    // before the shell's prompt is back or at it: the client's close
    // waits at a gate until the test has typed what it types first. The
    // colors change back once.
    for typed_ahead in [true, false] {
        each_shell(|kind, shell| {
            let mut session = Session::start_with(
                kind,
                &shell,
                "single",
                &[("SAME_READ_CLOSE", "1"), ("CLOSE_GATE", "1")],
            );
            let name = format!("{} typed ahead {typed_ahead}", session.name());
            let prompts = session.prompts();
            session.run("alias sw='ssh sw1'", prompts + 1);
            session.type_keys(b"sw\r");
            session.wait_for("lab@sw1> ", 1);
            session.type_keys(b"show version\r");
            session.wait_for("Hostname: sw1", 1);
            assert_eq!(
                session.profile_before("Hostname: sw1"),
                "generic, juniper",
                "{name}: {:?}",
                session.reports()
            );
            session.wait_for("lab@sw1> ", 2);
            session.type_keys(b"exit\r");
            if typed_ahead {
                // Shown by the terminal as typed while the client reads.
                session.type_keys(b"echo NEXT$((40+2))\r");
                session.wait_for("NEXT$((40+2))", 1);
                session.open_gate("close.gate");
            } else {
                session.open_gate("close.gate");
                // The client's copy of the prompt and the shell's own.
                session.wait_for(session.prompt(), prompts + 3);
                session.type_keys(b"echo NEXT$((40+2))\r");
            }
            session.wait_for("NEXT42", 1);
            assert_eq!(
                session.profile_before("NEXT42"),
                "generic",
                "{name}: {:?}",
                session.reports()
            );
            let reports = session.reports();
            let after = &reports[reports
                .iter()
                .position(|report| report == "generic, juniper")
                .expect("juniper")..];
            assert_eq!(after, ["generic, juniper", "generic"], "{name}");
        });
    }
}

/// `ssh` typed at the shell opens a connection that only its close line
/// ends: no job watch runs across it. Through a shared connection
/// (OpenSSH's ControlMaster) that line is `Shared connection to HOST
/// closed.`, and the device here prints no `logout` before it. The plain
/// line is the control.
#[test]
fn a_device_left_over_a_shared_ssh_connection_gives_the_colors_back() {
    for (env, close) in [
        (&[][..], "Connection to sw1 closed."),
        (
            &[("SHARED_CLOSE", "1")][..],
            "Shared connection to sw1 closed.",
        ),
    ] {
        each_shell(|kind, shell| {
            let mut session = Session::start_with(kind, &shell, "single", env);
            let name = format!("{} {close:?}", session.name());
            let prompts = session.prompts();
            session.type_keys(b"ssh sw1\r");
            session.wait_for("lab@sw1> ", 1);
            session.type_keys(b"show version\r");
            session.wait_for("Hostname: sw1", 1);
            assert_eq!(
                session.profile_before("Hostname: sw1"),
                "generic, juniper",
                "{name}: {:?}",
                session.reports()
            );
            session.wait_for("lab@sw1> ", 2);
            session.type_keys(b"exit\r");
            session.wait_for(session.prompt(), prompts + 1);
            assert!(
                session.plain_lines().contains(&format!("\n{close}\n")),
                "{name}: {:?}",
                session.tail()
            );
            session.type_keys(b"echo NEXT$((40+2))\r");
            session.wait_for("NEXT42", 1);
            assert_eq!(
                session.profile_before("NEXT42"),
                "generic",
                "{name}: {:?}",
                session.reports()
            );
        });
    }
}

/// Design review 88: an ordinary client put in the background behind a
/// local command, then brought forward with `fg`. Its banner is the log's
/// own profile, so it switches nothing, and its prompt is the laptop's.
#[test]
fn a_client_put_in_the_background_and_brought_forward_keeps_its_colors() {
    for (form, bash, zsh) in [
        (
            "ssh",
            "cat long.log; ssh match &",
            "cat long.log; { ssh match &; }",
        ),
        (
            "function",
            "go() { cat long.log; ssh match & }",
            "go() { cat long.log; ssh match &; }",
        ),
        (
            "ciscohost",
            "cat long.log; ciscohost &",
            "cat long.log; { ciscohost &; }",
        ),
    ] {
        each_shell(|kind, shell| {
            let mut session =
                Session::start_with(kind, &shell, "single", &[("FAKE_SSH_CISCO", "1")]);
            let name = format!("{} {form}", session.name());
            let line = if kind == Kind::Zsh { zsh } else { bash };
            let mut prompts = session.prompts();
            let starting = session.plain_text().len();
            if form == "function" {
                session.run(line, prompts + 1);
                prompts += 1;
                session.type_keys(b"go\r");
            } else {
                session.type_keys(format!("{line}\r").as_bytes());
            }
            // The client's banner and its copy of the prompt, the shell's
            // own prompt, and the client stopped on terminal input.
            session.wait_for("Cisco IOS Software, C2960", 1);
            session.wait_for(session.prompt(), prompts + 2);
            session.wait_stopped("client.pid", starting);
            session.type_keys(b"fg\r");
            session.wait_foreground("client.pid");
            session.type_keys(b"show version\r");
            session.wait_for("Hostname: sw1", 1);
            assert_eq!(
                session.profile_before("Hostname: sw1"),
                "generic, cisco",
                "{name}: the client's answer after fg: {:?}",
                session.reports()
            );
            let prompts = session.prompts();
            session.type_keys(b"exit\r");
            session.wait_for("closed.", 1);
            session.wait_for(session.prompt(), prompts + 1);
            session.type_keys(b"echo NEXT$((40+2))\r");
            session.wait_for("NEXT42", 1);
            assert_eq!(
                session.profile_before("NEXT42"),
                "generic",
                "{name}: once the client is gone: {:?}",
                session.reports()
            );
        });
    }
}

/// Design review 88: a job left in the background, stopped, disowned or
/// under nohup keeps the colors as 1.4.1 leaves them while it exists, and
/// the next command after it is gone ends them.
#[test]
fn a_job_left_behind_keeps_the_colors_until_it_is_gone() {
    for form in ["silent", "disown", "nohup", "stopped"] {
        each_shell(|kind, shell| {
            let mut session = Session::start_traced(kind, &shell);
            let name = format!("{} {form}", session.name());
            let prompts = session.prompts();
            match form {
                "silent" | "disown" => session.type_keys(b"cat long.log; gatejob &\r"),
                "nohup" => session.type_keys(b"cat long.log; nohup gatejob >/dev/null 2>&1 &\r"),
                _ => session.type_keys(b"cat long.log; gatejob\r"),
            }
            session.wait_pid("job.pid");
            if form == "stopped" {
                session.type_keys(b"\x1a");
            }
            session.wait_for(session.prompt(), prompts + 1);
            if form == "disown" {
                session.run_until("disown; echo DISOWNED", "DISOWNED");
            }
            // A command seen with a job of its own ends while the job is
            // still there: only the job keeps the colors.
            session.run_seen("ONE");
            session.type_keys(b"echo STILL$((40+2))\r");
            session.wait_for("STILL42", 1);
            assert_eq!(
                session.profile_before("STILL42"),
                "generic, cisco",
                "{name}: while the job exists: {:?}",
                session.reports()
            );
            let ending = session.plain_text().len();
            if form == "stopped" {
                session.kill_job();
            } else {
                session.open_gate("job.gate");
            }
            session.wait_job_gone();
            if form != "disown" {
                // A disowned job is no longer the shell's to tell of.
                session.wait_redrawn_after(ending, "gatejob");
            }
            session.run_seen_credited("READY42", "TWO");
            session.type_keys(b"echo NEXT$((40+2))\r");
            session.wait_for("NEXT42", 1);
            // This proves the colors are back by the NEXT42 output, not that
            // typing NEXT caused the restore.
            assert_eq!(
                session.profile_before("NEXT42"),
                "generic",
                "{name}: once the job is gone: {:?}; output: {:?}",
                session.reports(),
                session.tail()
            );
        });
    }
}

/// Design review 88: a background job that ended before the prompt does not
/// keep the colors.
#[test]
fn a_background_job_that_has_ended_does_not_keep_the_colors() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        let starting = session.plain_text().len();
        session.run_until("quickjob & cat long.log; echo LOGGED", "LOGGED");
        session.wait_job_gone();
        // Under load the job can end after the prompt, and zsh then tells
        // of it and draws the prompt again.
        session.wait_redrawn_after(starting, "done");
        session.run_seen("ONE");
        session.type_keys(b"echo NEXT$((40+2))\r");
        session.wait_for("NEXT42", 1);
        assert_eq!(
            session.profile_before("NEXT42"),
            "generic",
            "{}: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
    });
}

/// Design review 88: after the laptop's colors came back, a client put in
/// the background and brought forward is detected like any command.
#[test]
fn a_client_put_in_the_background_after_the_restore_gets_its_colors() {
    each_shell(|kind, shell| {
        let mut session = Session::start_with(kind, &shell, "single", &[("FAKE_SSH_CISCO", "1")]);
        session.run_until("cat long.log; echo LOGGED", "LOGGED");
        session.type_keys(b"echo BACK$((40+2))\r");
        session.wait_for("BACK42", 1);
        assert_eq!(
            session.profile_before("BACK42"),
            "generic",
            "{}",
            session.name()
        );
        session.run_until("alias sw='ssh match'; echo ALIASED", "ALIASED");
        let starting = session.plain_text().len();
        session.type_keys(b"sw &\r");
        session.wait_for("Cisco IOS Software, C2960", 1);
        session.wait_stopped("client.pid", starting);
        session.type_keys(b"fg\r");
        session.wait_foreground("client.pid");
        session.type_keys(b"show version\r");
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, cisco",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.type_keys(b"exit\r");
    });
}

/// Design review 95, rule 7: a prompt's helper is not a child of the shell
/// (powerlevel10k's helpers have parent 1), so it does not keep the colors.
#[test]
fn a_prompt_helper_whose_parent_has_exited_does_not_keep_the_colors() {
    each_shell(|kind, shell| {
        let mut session = Session::start_traced(kind, &shell);
        // Started in the background, as a prompt starts its helper: never
        // in the foreground.
        let starting = session.plain_text().len();
        // The shell's stderr is off the terminal while the job starts, as
        // in `the_colors_are_back_at_the_next_line_after_a_background_job_ended`.
        session.run_until("{ helper & } 2>start.err; echo HELPED", "HELPED");
        session.wait_pid("helper.pid");
        session.wait_redrawn_after(starting, "done");
        session.run_until("cat long.log; echo LOGGED", "LOGGED");
        session.type_keys(b"echo NEXT$((40+2))\r");
        session.wait_for("NEXT42", 1);
        assert_eq!(
            session.profile_before("NEXT42"),
            "generic",
            "{}: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
    });
}

/// Design review 95: a pipeline put in the background whose first process,
/// the group's leader, has exited is still the shell's job: the client in
/// it keeps the colors, and `fg` answers in them.
#[test]
fn a_pipeline_whose_first_process_has_exited_keeps_the_colors() {
    each_shell(|kind, shell| {
        let mut session = Session::start_with(kind, &shell, "single", &[("FAKE_SSH_CISCO", "1")]);
        // `sh -c` gives the client the terminal as its input; zsh would
        // otherwise join the pipe and the terminal (MULTIOS).
        let line = if kind == Kind::Zsh {
            "cat long.log; { gatejob | sh -c 'exec ssh match </dev/tty' &; }"
        } else {
            "cat long.log; gatejob | sh -c 'exec ssh match </dev/tty' &"
        };
        let starting = session.plain_text().len();
        session.type_keys(format!("{line}\r").as_bytes());
        session.wait_for("Cisco IOS Software, C2960", 1);
        session.wait_stop("client.pid");
        // The stop on terminal input stopped the whole group: the leader is
        // killed, as it cannot end on its own. It is found by the client's
        // group, not by `job.pid`: the stop can come before it wrote that.
        session.end_group_leader("client.pid");
        // zsh tells of the stop once no process of the job runs: waited for
        // after the leader is gone, it comes also if the leader never
        // stopped.
        session.wait_redrawn_after(starting, STOP_NOTICE);
        session.run_seen("ONE");
        session.type_keys(b"echo STILL$((40+2))\r");
        session.wait_for("STILL42", 1);
        assert_eq!(
            session.profile_before("STILL42"),
            "generic, cisco",
            "{}: with the client left behind: {:?}",
            session.name(),
            session.reports()
        );
        session.type_keys(b"fg\r");
        session.wait_foreground("client.pid");
        session.type_keys(b"show version\r");
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, cisco",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        let prompts = session.prompts();
        session.type_keys(b"exit\r");
        session.wait_for("closed.", 1);
        session.wait_for(session.prompt(), prompts + 1);
        session.type_keys(b"echo NEXT$((40+2))\r");
        session.wait_for("NEXT42", 1);
        assert_eq!(
            session.profile_before("NEXT42"),
            "generic",
            "{}: once the client is gone: {:?}",
            session.name(),
            session.reports()
        );
    });
}

/// Known limit, design review 95: a process whose parent has exited, as
/// `(ssh host &)` or a client that puts itself in the background leaves,
/// is not the shell's job. The shell cannot bring it forward, it does not
/// keep the colors, and what it prints once they are back is drawn in the
/// laptop's colors.
#[test]
fn known_limit_a_job_whose_parent_has_exited_is_colored_as_local_output() {
    each_shell(|kind, shell| {
        let mut session = Session::start_traced(kind, &shell);
        let prompts = session.prompts();
        let starting = session.plain_text().len();
        // The shell's stderr is off the terminal while the job starts, as
        // in `the_colors_are_back_at_the_next_line_after_a_background_job_ended`.
        session.type_keys(b"cat long.log; { orphantalker & } 2>start.err\r");
        session.wait_pid("orphan.pid");
        session.wait_job_gone();
        session.wait_for(session.prompt(), prompts + 1);
        // The job can end after the prompt, and zsh then tells of it and
        // draws the prompt again.
        session.wait_redrawn_after(starting, "done");
        session.type_keys(b"echo STILL$((40+2))\r");
        session.wait_for("STILL42", 1);
        assert_eq!(
            session.profile_before("STILL42"),
            "generic",
            "{}: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
        session.open_gate("job.gate");
        session.wait_for("(left behind)", 1);
        assert_eq!(
            session.profile_before("(left behind)"),
            "generic",
            "{}: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
    });
}

/// Design review 95: a background job of the shell that ends while the
/// prompt waits does not keep the colors: they are back before the next
/// line's output. Nothing the binary records shows which check brought
/// them back, so the test claims no more. The sleep below makes it likely
/// that the quiet check ran, and declined, while the job lived, which
/// leaves the restore to the first key; no assertion depends on it. That
/// order, and that the colors do not come back by themselves before the
/// key, is pinned by the stream test
/// `a_job_at_an_idle_prompt_is_listed_once_and_the_next_key_checks_again`.
#[test]
fn the_colors_are_back_at_the_next_line_after_a_background_job_ended() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        if kind == Kind::Zsh {
            // As bash does: the job's end is told at the next prompt, not
            // with a redraw of this one.
            session.run_until("setopt no_notify; echo QUIET", "QUIET");
        }
        let prompts = session.prompts();
        // The job starts with the shell's stderr off the terminal, in
        // `START_ERRORS`. On macOS bash 3.2's child can fail its setpgid
        // (EPERM) when bash's own call runs at the same time, and its
        // "child setpgid" line, landing after the prompt, leaves the next
        // line unchecked, as
        // `a_line_typed_after_output_that_followed_the_prompt_is_not_checked`
        // pins. The file keeps the line for `judge_session`.
        session.type_keys(b"cat long.log; { gatejob & } 2>start.err\r");
        session.wait_pid("job.pid");
        session.wait_for(session.prompt(), prompts + 1);
        // Makes it likely that the quiet check, 250 ms after the prompt,
        // runs while the job lives; no assertion depends on it.
        thread::sleep(Duration::from_millis(1500));
        session.open_gate("job.gate");
        session.wait_job_gone();
        session.type_keys(b"echo NEXT$((40+2))\r");
        session.wait_for("NEXT42", 1);
        assert_eq!(
            session.profile_before("NEXT42"),
            "generic",
            "{}: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
    });
}

/// Known limit, accepted 2026-12-01 (review 99, experiment A): a client
/// started at the prompt once the laptop's colors are back starts in them,
/// as one started at the moment they come back does; it is colored once it
/// identifies itself. 1.6.0 drew the first answer in Cisco only because
/// the log's colors were never ended.
#[test]
fn known_limit_a_client_started_after_the_restore_is_colored_once_it_identifies_itself() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        session.run_until("cat long.log; echo LOGGED", "LOGGED");
        // The log switched to Cisco; then the quiet check brought the
        // laptop's colors back, with no key typed.
        assert!(
            session.reports().contains(&"generic, cisco".to_string()),
            "{}: the log did not switch: {:?}",
            session.name(),
            session.reports()
        );
        session.wait_report("generic");
        let prompts = session.prompts();
        session.type_keys(b"quiethost\r");
        session.wait_pid("client.pid");
        session.wait_for(session.prompt(), prompts + 1);
        session.type_keys(b"show version\r");
        session.wait_for("Hostname: quiet1", 1);
        assert_eq!(
            session.profile_before("Hostname: quiet1"),
            "generic",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        let prompts = session.prompts();
        session.type_keys(b"exit\r");
        session.wait_for("Connection to quiethost closed.", 1);
        session.wait_for(session.prompt(), prompts + 1);
        // A client that identifies itself gets its own colors.
        let prompts = session.prompts();
        session.type_keys(b"ciscohost\r");
        session.wait_for("Cisco IOS Software, C2960", 1);
        session.wait_for(session.prompt(), prompts + 1);
        session.type_keys(b"show version\r");
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, cisco",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        let prompts = session.prompts();
        session.type_keys(b"exit\r");
        session.wait_for("Connection to ciscohost closed.", 1);
        session.wait_for(session.prompt(), prompts + 1);
    });
}

/// Design review 95, item 1: a client that shows nothing it can be known
/// by, started in the background after the laptop's colors came back and
/// brought forward with `fg`, answers in the laptop's colors. 1.5.2 drew it
/// in Cisco only because the log's colors were never ended.
#[test]
fn a_quiet_client_started_in_the_background_after_the_restore_answers_in_the_laptop_s_colors() {
    each_shell(|kind, shell| {
        let mut session = Session::start_with(kind, &shell, "single", &[("FAKE_SSH_QUIET", "1")]);
        session.run_until("cat long.log; echo LOGGED", "LOGGED");
        session.type_keys(b"echo BACK$((40+2))\r");
        session.wait_for("BACK42", 1);
        assert_eq!(
            session.profile_before("BACK42"),
            "generic",
            "{}",
            session.name()
        );
        let starting = session.plain_text().len();
        session.type_keys(b"ssh match &\r");
        session.wait_stopped("client.pid", starting);
        session.type_keys(b"fg\r");
        session.wait_foreground("client.pid");
        session.type_keys(b"show version\r");
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.type_keys(b"exit\r");
    });
}

/// Design review 95: however the shell brings a background client forward
/// (`fg %N`, `fg %ssh`, `%N`, or `bg` and then `fg`), the client kept the
/// colors while it waited and answers in them.
#[test]
fn every_way_of_bringing_a_background_client_forward_keeps_its_colors() {
    for form in ["fg %N", "fg %ssh", "%N", "bg"] {
        each_shell(|kind, shell| {
            let mut session =
                Session::start_with(kind, &shell, "single", &[("FAKE_SSH_CISCO", "1")]);
            let name = format!("{} {form}", session.name());
            let line = if kind == Kind::Zsh {
                "cat long.log; { ssh match &; }"
            } else {
                "cat long.log; ssh match &"
            };
            let starting = session.plain_text().len();
            session.type_keys(format!("{line}\r").as_bytes());
            session.wait_for("Cisco IOS Software, C2960", 1);
            session.wait_stopped("client.pid", starting);
            session.run_seen("ONE");
            session.type_keys(b"echo STILL$((40+2))\r");
            session.wait_for("STILL42", 1);
            assert_eq!(
                session.profile_before("STILL42"),
                "generic, cisco",
                "{name}: while the client waits: {:?}",
                session.reports()
            );
            // The job's number as the shell told it: `[N] pid`.
            let pid = session.wait_pid("client.pid");
            let text = session.plain_text();
            let job = text
                .find(&format!("] {pid}"))
                .and_then(|end| text[..end].rfind('[').map(|start| &text[start + 1..end]))
                .expect("the shell's job notice")
                .to_string();
            if form == "bg" {
                // Resumed in the background, it stops again on terminal
                // input; `fg` then brings it forward.
                let told = if kind == Kind::Zsh {
                    "continued"
                } else {
                    "ssh match &"
                };
                let before = session.text().matches(told).count();
                let resuming = session.plain_text().len();
                session.type_keys(b"bg\r");
                session.wait_for(told, before + 1);
                session.wait_stopped("client.pid", resuming);
                session.type_keys(b"fg\r");
            } else {
                session.type_keys(format!("{}\r", form.replace('N', &job)).as_bytes());
            }
            session.wait_foreground("client.pid");
            session.type_keys(b"show version\r");
            session.wait_for("Hostname: sw1", 1);
            assert_eq!(
                session.profile_before("Hostname: sw1"),
                "generic, cisco",
                "{name}: the client's answer: {:?}",
                session.reports()
            );
            session.type_keys(b"exit\r");
        });
    }
}

/// Design review 95: a prompt that keeps a worker on a terminal of its own
/// (zsh-async does with zpty, for the pure prompt) leaves a child of the
/// shell in another session. The shell cannot bring it forward here, so it
/// does not keep the colors.
#[test]
fn a_zpty_worker_does_not_keep_the_colors() {
    for (kind, shell) in shells() {
        if kind != Kind::Zsh {
            continue;
        }
        let mut session = Session::start(kind, &shell, "single");
        session.run_until(
            "zmodload zsh/zpty && zpty worker zptyworker && echo STARTED",
            "STARTED",
        );
        session.wait_pid("orphan.pid");
        session.run_until("cat long.log; echo LOGGED", "LOGGED");
        session.type_keys(b"echo NEXT$((40+2))\r");
        session.wait_for("NEXT42", 1);
        assert_eq!(
            session.profile_before("NEXT42"),
            "generic",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.run_until("zpty -d worker; echo ENDED", "ENDED");
    }
}

/// Known limit, design review 95: a child of the shell that starts a
/// session of its own is not a job the shell can bring forward, so it does
/// not keep the colors, and what it then prints to this terminal is drawn
/// in the laptop's colors.
#[test]
fn known_limit_a_child_that_leaves_the_session_is_colored_as_local_output() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        session.run_until("echo $$ > shell.pid; echo NOTED", "NOTED");
        let shell_pid = session.wait_pid("shell.pid");
        let prompts = session.prompts();
        // Not the first process of its pipeline, so not a group leader:
        // setsid succeeds while the shell stays its parent.
        let line = if kind == Kind::Zsh {
            "cat long.log; { true | setsidtalker &; }"
        } else {
            "cat long.log; true | setsidtalker &"
        };
        session.type_keys(format!("{line}\r").as_bytes());
        let talker = session.wait_pid("orphan.pid");
        let parent = std::process::Command::new("ps")
            .args(["-o", "ppid=", "-p", &talker.to_string()])
            .output()
            .expect("ps");
        assert_eq!(
            String::from_utf8_lossy(&parent.stdout).trim(),
            shell_pid.to_string(),
            "{}: the talker is the shell's own child",
            session.name()
        );
        session.wait_for(session.prompt(), prompts + 1);
        session.type_keys(b"echo STILL$((40+2))\r");
        session.wait_for("STILL42", 1);
        assert_eq!(
            session.profile_before("STILL42"),
            "generic",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.open_gate("job.gate");
        session.wait_for("(left the session)", 1);
        assert_eq!(
            session.profile_before("(left the session)"),
            "generic",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
    });
}

/// Known limit, design review 95: a line whose first key comes when other
/// output has followed the prompt (a background job's line here; zsh's
/// notice that a job ended does the same when the key comes before zsh
/// draws the prompt again) is not checked. The colors stay as before this
/// change, also through a builtin typed at a drawn prompt after it, and
/// come back when the next command with a job of its own, typed at a drawn
/// prompt, ends.
#[test]
fn a_line_typed_after_output_that_followed_the_prompt_is_not_checked() {
    each_shell(|kind, shell| {
        let mut session = Session::start(kind, &shell, "single");
        if kind == Kind::Zsh {
            // As bash does by default: a job's end is told at the next
            // prompt, so no redraw puts the prompt back under the line.
            session.run_until("setopt no_notify; echo QUIET", "QUIET");
        }
        let prompts = session.prompts();
        session.type_keys(b"cat long.log; bgline &\r");
        session.wait_pid("job.pid");
        session.wait_for(session.prompt(), prompts + 1);
        // The background job's line lands after the prompt, then the job
        // ends; the shell draws nothing more.
        session.open_gate("job.gate");
        session.wait_for("BGLINE", 1);
        session.wait_job_gone();
        session.type_keys(b"sh -c 'echo AHEAD'\r");
        session.wait_for("AHEAD\r\n", 1);
        session.type_keys(b"echo STILL$((40+2))\r");
        session.wait_for("STILL42", 1);
        assert_eq!(
            session.profile_before("STILL42"),
            "generic, cisco",
            "{}: the line typed after the job's output: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
        // A builtin at a drawn prompt changes nothing.
        session.type_keys(b"echo NEXT$((40+2))\r");
        session.wait_for("NEXT42", 1);
        session.run_seen_credited("READY42", "TWO");
        assert_eq!(
            session.profile_before("TWO"),
            "generic, cisco",
            "{}: through the builtin: {:?}",
            session.name(),
            session.reports()
        );
        session.type_keys(b"echo LAST$((40+2))\r");
        session.wait_for("LAST42", 1);
        assert_eq!(
            session.profile_before("LAST42"),
            "generic",
            "{}: once a command with a job typed at a drawn prompt ends: {:?}; output: {:?}",
            session.name(),
            session.reports(),
            session.tail()
        );
    });
}
