//! End to end: after a foreground local command whose output switched the
//! colors ends, the laptop's colors come back, while a device reached
//! through a local client keeps its colors as long as it is connected.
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

const WAIT_LIMIT: Duration = Duration::from_secs(15);
const REPORT: &str = "prismtty: profiles selected: ";

/// A fake ssh: a Junos banner, then a prompt (`match` gives the laptop's
/// own prompt). `pause` stops the client itself.
const FAKE_SSH: &str = r#"#!/bin/sh
case "$1" in
  match) if [ "$SHELL_KIND" = zsh ]; then prompt='laptop% '; else prompt='laptop$ '; fi ;;
  *) prompt='lab@sw1> ' ;;
esac
printf '%s\n' '--- JUNOS 22.4R3 Kernel 64-bit'
printf '%s' "$prompt"
while IFS= read -r line; do
  case "$line" in
    exit)
      # With CLOSE_GATE set, the close waits until the test opens that FIFO.
      if [ -n "$CLOSE_GATE" ]; then IFS= read -r _ < "$CLOSE_GATE_FILE"; fi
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
if select.select([input_fd], [], [], 300.0)[0]:
    command = os.read(input_fd, 256)
    if b'show version' in command:
        os.write(1, b'Hostname: sw1\r\n')
        os.write(1, prompt.encode())
os.close(input_fd)
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zsh,
    Bash,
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

struct Session {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    dir: tempfile::TempDir,
    kind: Kind,
}

impl Session {
    /// `ptty --show-profile` wrapping an interactive shell with no startup
    /// files, a scratch home, an empty config, and the fake devices.
    fn start(kind: Kind, shell: &Path, detached_mode: &str) -> Self {
        Self::start_with(kind, shell, detached_mode, &[])
    }

    fn start_with(kind: Kind, shell: &Path, detached_mode: &str, env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("scratch");
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).expect("bin");
        for (name, body) in [("ssh", FAKE_SSH), ("detached-client", DETACHED_CLIENT)] {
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

        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
        builder.env_clear();
        builder.cwd(dir.path());
        builder.env("HOME", dir.path());
        builder.env("XDG_CONFIG_HOME", dir.path().join("xdg"));
        builder.env("PRISMTTY_RUNTIME_DIR", &runtime);
        builder.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        builder.env("TERM", "xterm");
        builder.env("LANG", "C");
        builder.env("DETACHED_COMMAND_FILE", dir.path().join("detached.fifo"));
        builder.env("DETACHED_PID_FILE", dir.path().join("detached.pid"));
        builder.env("DETACHED_MODE", detached_mode);
        builder.env("CLOSE_GATE_FILE", close_gate(dir.path()));
        for (name, value) in env {
            builder.env(name, value);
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
        let session = Self {
            child,
            writer,
            output,
            dir,
            kind,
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

    /// Waits until `needle` has appeared `count` times in the output.
    fn wait_for(&self, needle: &str, count: usize) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while self.text().matches(needle).count() < count {
            assert!(
                Instant::now() < deadline,
                "{}: waiting for {needle:?} x{count}; output: {:?}",
                self.name(),
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Types `keys` a byte at a time, as a person does.
    fn type_keys(&mut self, keys: &[u8]) {
        for byte in keys {
            self.writer.write_all(&[*byte]).expect("type");
            self.writer.flush().expect("flush");
            thread::sleep(Duration::from_millis(20));
        }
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
        let text = self.text();
        let end = text.find(marker).expect("marker in output");
        report_list(&text[..end])
            .pop()
            .unwrap_or_else(|| "none".to_string())
    }

    fn prompts(&self) -> usize {
        self.text().matches(self.prompt()).count()
    }

    /// Lets the fake client's `exit` go on: with `CLOSE_GATE` set it waits
    /// at the FIFO `close.gate` until this opens it, so what the test typed
    /// before is typed before the close.
    fn open_close_gate(&self) {
        let gate = self.dir.path().join("close.gate");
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
                        "{}: the client never waited at the gate: {error}",
                        self.name()
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };
        opened.write_all(b"go\n").expect("open the gate");
    }
}

/// Makes the FIFO a fake client's close waits at when `CLOSE_GATE` is set.
fn close_gate(dir: &Path) -> PathBuf {
    let gate = dir.join("close.gate");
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

impl Drop for Session {
    fn drop(&mut self) {
        // The detached client ends itself; end it here if a test stopped
        // before it did. It is this test's own process.
        if let Ok(pid) = std::fs::read_to_string(self.dir.path().join("detached.pid")) {
            if let Ok(pid) = pid.trim().parse::<libc::pid_t>() {
                // SAFETY: kill only signals; the pid was written by this
                // test's own client.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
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

#[test]
fn a_long_local_log_s_colors_end_when_its_job_is_gone() {
    for (kind, shell) in shells() {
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
    }
}

#[test]
fn a_device_reached_after_job_control_is_turned_off_keeps_its_colors() {
    // Design review 78's `nojob` witness: the client runs in the shell's
    // own group and shows the laptop's prompt.
    for (kind, shell) in shells() {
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
    }
}

#[test]
fn a_device_reached_with_exec_keeps_its_colors() {
    for (kind, shell) in shells() {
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
    }
}

#[test]
fn a_device_client_that_stops_itself_keeps_its_colors() {
    // Review 78's `selfstop` witness: the shell's prompt comes back while
    // the client is stopped, then `fg` resumes it.
    for (kind, shell) in shells() {
        let mut session = Session::start(kind, &shell, "single");
        cat_long_log(&mut session);
        let prompts = session.prompts();
        session.run("alias sw='ssh match'", prompts + 1);
        session.run("sw", prompts + 2);
        session.type_keys(b"pause\r");
        session.wait_for("Device client suspended", 1);
        session.wait_for(session.prompt(), prompts + 3);
        session.type_keys(b"fg\r");
        // Resumed, the client shows its prompt again and reads the keys.
        session.wait_for(session.prompt(), prompts + 4);
        session.type_keys(b"show version\r");
        session.wait_for("Hostname: sw1", 1);
        assert_eq!(
            session.profile_before("Hostname: sw1"),
            "generic, juniper",
            "{}: {:?}",
            session.name(),
            session.reports()
        );
        session.type_keys(b"exit\r");
    }
}

/// A KNOWN LIMIT, pinned so that any change to it is seen: a client that
/// leaves its job (design review 85) is never seen in the foreground, so
/// once the shell's prompt is back its later output is drawn as local
/// output. PrismTTY cannot tell which program wrote a line.
#[test]
fn known_limit_a_client_that_detaches_from_its_job_is_colored_as_local_output() {
    for mode in ["single", "double_exec"] {
        for (kind, shell) in shells() {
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
        }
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
        for (kind, shell) in shells() {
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
                session.open_close_gate();
            } else {
                session.open_close_gate();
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
        }
    }
}
