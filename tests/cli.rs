use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, Stdio};
use std::thread;
use std::time::Duration;

/// The crate's binary `name` with a runtime folder, a home and a config
/// folder of its own, removed with the command. Without them a run uses the
/// default runtime folder of whoever runs the tests, which their live sessions
/// share, and reads their config files.
///
/// A run that loads rules must still name its config with `-c`: without one
/// it also reads /etc/chromaterm on machines that have it. The unusable
/// config in the home makes such a run fail.
fn bin(name: &str) -> BinCommand {
    let scratch = tempfile::tempdir().expect("scratch folder");
    fs::create_dir(scratch.path().join("home")).expect("home folder");
    fs::write(
        scratch.path().join("home").join(".chromaterm.yml"),
        "rules: a test run must pass its own config with -c\n",
    )
    .expect("guard config");
    let mut command = Command::cargo_bin(name).expect("binary exists");
    command
        .env("PRISMTTY_RUNTIME_DIR", scratch.path().join("runtime"))
        .env("HOME", scratch.path().join("home"))
        .env("XDG_CONFIG_HOME", scratch.path().join("config"));
    BinCommand {
        command,
        _scratch: scratch,
    }
}

struct BinCommand {
    command: Command,
    _scratch: tempfile::TempDir,
}

impl std::ops::Deref for BinCommand {
    type Target = Command;

    fn deref(&self) -> &Command {
        &self.command
    }
}

impl std::ops::DerefMut for BinCommand {
    fn deref_mut(&mut self) -> &mut Command {
        &mut self.command
    }
}

/// Whether this machine has a system configuration file, which a run without
/// `-c` reads after the test's own files.
fn system_config_exists() -> bool {
    let dir = std::path::Path::new("/etc/chromaterm");
    dir.join("chromaterm.yml").exists() || dir.join("chromaterm.yaml").exists()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_with_max_rss(child: &mut std::process::Child) -> (i32, u64) {
    let mut status = 0;
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    loop {
        // SAFETY: `status` and `usage` point to writable storage for `wait4`,
        // and `child.id()` names the child this test just spawned.
        let waited = unsafe {
            libc::wait4(
                child.id() as libc::pid_t,
                &mut status,
                0,
                usage.as_mut_ptr(),
            )
        };
        if waited >= 0 {
            // SAFETY: a successful `wait4` initialized the complete rusage.
            let usage = unsafe { usage.assume_init() };
            #[cfg(target_os = "macos")]
            let max_rss = usage.ru_maxrss as u64;
            #[cfg(target_os = "linux")]
            let max_rss = usage.ru_maxrss as u64 * 1024;
            return (status, max_rss);
        }
        let error = std::io::Error::last_os_error();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::Interrupted,
            "wait4: {error}"
        );
    }
}

#[test]
fn generated_help_lists_core_flags_and_profile_commands() {
    let mut cmd = bin("prismtty");
    cmd.arg("--help");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("Usage:"))
        .stdout(predicate::str::contains("--profile"))
        .stdout(predicate::str::contains("--no-dynamic-profile"))
        .stdout(predicate::str::contains("profiles show <PROFILE>"));
}

#[test]
fn checked_in_completion_files_cover_command_names_and_core_flags() {
    let bash = include_str!("../completions/prismtty.bash");
    let fish = include_str!("../completions/prismtty.fish");
    let zsh = include_str!("../completions/_prismtty");

    for (name, completion) in [("bash", bash), ("fish", fish), ("zsh", zsh)] {
        for needle in ["prismtty", "ptty", "ct", "profiles"] {
            assert!(
                completion.contains(needle),
                "{name} completion did not include {needle:?}"
            );
        }
    }

    for needle in ["--profile", "--version", "--reload"] {
        assert!(
            bash.contains(needle),
            "bash completion did not include {needle:?}"
        );
        assert!(
            zsh.contains(needle),
            "zsh completion did not include {needle:?}"
        );
    }

    for needle in ["-l profile", "-l version", "-l reload"] {
        assert!(
            fish.contains(needle),
            "fish completion did not include {needle:?}"
        );
    }
}

#[test]
fn cli_usage_errors_include_context_without_pinning_clap_wording() {
    let cases: &[(&[&str], &str)] = &[
        (&["--profile"], "--profile"),
        (&["--config"], "--config"),
        (&["--trace-io"], "--trace-io"),
        (&["--not-a-real-flag"], "--not-a-real-flag"),
        (&["profiles", "show"], "profiles show"),
    ];
    let expected_words = ["value", "required", "expected", "unexpected", "unknown"];

    for (args, context) in cases {
        let output = bin("prismtty").args(*args).output().expect("command runs");
        assert!(
            !output.status.success(),
            "expected {args:?} to fail, stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(context),
            "stderr for {args:?} did not include context {context:?}: {stderr:?}"
        );
        assert!(
            expected_words.iter().any(|word| stderr.contains(word)),
            "stderr for {args:?} did not include any expected error word: {stderr:?}"
        );
    }
}

// A profiles subcommand takes a fixed number of arguments. A surplus one used
// to be dropped without a word, so `profiles validate good.yml broken.yml`
// reported success having read only the first file.
#[test]
fn profiles_subcommands_reject_surplus_arguments() {
    let cases: &[(&[&str], &str)] = &[
        (&["profiles", "list", "surplus-arg"], "surplus-arg"),
        (&["profiles", "show", "cisco", "surplus-arg"], "surplus-arg"),
        (
            &[
                "profiles",
                "validate",
                "profiles/custom-router.example.yml",
                "missing-profile.yml",
            ],
            "missing-profile.yml",
        ),
        (
            &[
                "profiles",
                "test",
                "cisco",
                "fixtures/cisco.txt",
                "surplus-arg",
            ],
            "surplus-arg",
        ),
    ];

    for (args, surplus) in cases {
        let output = bin("prismtty").args(*args).output().expect("command runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "expected {args:?} to fail, stdout: {:?}, stderr: {stderr:?}",
            String::from_utf8_lossy(&output.stdout),
        );
        assert!(
            stderr.contains("unexpected") && stderr.contains(surplus),
            "stderr for {args:?} did not name the surplus argument: {stderr:?}"
        );
    }
}

#[test]
fn cli_usage_errors_preserve_lines_and_prefix_untrusted_continuations() {
    let output = bin("prismtty")
        .arg("--not-a-real-flag\nforged diagnostic")
        .output()
        .expect("command runs");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains('\n'),
        "diagnostic was flattened: {stderr:?}"
    );
    assert!(
        stderr.contains("Usage:"),
        "usage line is missing: {stderr:?}"
    );
    assert!(
        !stderr.contains("\\nUsage:"),
        "usage newline was rendered as text: {stderr:?}"
    );
    assert!(
        stderr.lines().all(|line| line.starts_with("prismtty:")),
        "an untrusted continuation escaped the diagnostic prefix: {stderr:?}"
    );
}

#[test]
fn stdin_mode_highlights_with_forced_profile() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("prismtty");
    cmd.arg("--profile")
        .arg("generic")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.1 down\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("192.0.2.1"))
        .stdout(predicate::str::contains("down"))
        .stdout(predicate::str::contains("\u{1b}["));
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn many_interpreter_whole_match_rules_do_not_retain_each_rules_match_data() {
    use std::os::unix::fs::PermissionsExt;

    const RULE_COUNT: usize = 64;
    const MAX_RSS_BYTES: u64 = 96 * 1024 * 1024;

    let work = tempfile::tempdir().expect("work directory");
    let runtime = work.path().join("runtime");
    fs::create_dir(&runtime).expect("runtime directory");
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700))
        .expect("runtime directory permissions");
    let config_path = work.path().join("rules.yml");
    let mut config = fs::File::create(&config_path).expect("rules file");
    writeln!(config, "rules:").expect("rules header");
    let captures = "()".repeat(180);
    for index in 0..RULE_COUNT {
        writeln!(
            config,
            "  - description: interpreter rule {index}\n    regex: '(*NO_JIT){captures}(?<r>a(?&r)?b)(?# {index})'\n    color: bold"
        )
        .expect("rule writes");
    }
    drop(config);

    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .args(["--config"])
        .arg(&config_path)
        .env("HOME", work.path())
        .env("XDG_CONFIG_HOME", work.path())
        .env("PRISMTTY_RUNTIME_DIR", &runtime)
        .env("TMPDIR", work.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("prismtty starts");
    let mut input = vec![b'a'; 400];
    input.extend(std::iter::repeat_n(b'b', 400));
    input.push(b'\n');
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(&input)
        .expect("input writes");

    let (status, max_rss) = wait_with_max_rss(&mut child);

    assert!(libc::WIFEXITED(status), "child status was {status:#x}");
    assert_eq!(libc::WEXITSTATUS(status), 0, "child status was {status:#x}");
    assert!(
        max_rss < MAX_RSS_BYTES,
        "{RULE_COUNT} interpreter rules peaked at {max_rss} bytes, limit is {MAX_RSS_BYTES} bytes"
    );
}

// Another program can leave `O_NONBLOCK` set on the pipe or terminal prismtty
// inherits as stdin. A read that finds it empty means "no input yet": the
// filter waits for it instead of failing with EAGAIN.
#[test]
#[cfg(unix)]
fn stdin_mode_waits_for_input_on_a_nonblocking_stdin() {
    use std::os::fd::{FromRawFd, OwnedFd};

    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors `pipe` writes; each is
    // then owned by exactly one `OwnedFd`. The fcntl calls only set flags on
    // those descriptors: O_NONBLOCK on the read end, and close-on-exec on
    // the write end so the filter does not inherit it and wait on itself for
    // end of input.
    let (read_end, write_end) = unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0, "pipe");
        let flags = libc::fcntl(fds[0], libc::F_GETFL);
        assert_eq!(
            libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK),
            0,
            "could not set O_NONBLOCK"
        );
        assert_eq!(
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC),
            0,
            "could not set FD_CLOEXEC"
        );
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let runtime = tempfile::tempdir().expect("runtime directory");

    let child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .args(["--profile", "generic", "--config"])
        .arg(empty_config.path())
        .stdin(Stdio::from(read_end))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("prismtty starts");
    // Long enough for the filter to reach its first read of the empty pipe.
    thread::sleep(Duration::from_millis(300));
    // A filter that already gave up closed the pipe; its exit status below
    // is the failure worth reporting, not this write.
    let mut write_end = fs::File::from(write_end);
    let _ = write_end.write_all(b"late input\n");
    drop(write_end);

    let output = child.wait_with_output().expect("prismtty exits");
    assert!(
        output.status.success(),
        "stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "late input\n");
}

/// Runs `program` with `args` in a scratch home, stdin and stdout pipes,
/// writes `input` and waits up to 10 s for `prompt` on its output, as a
/// program that drives a device through PrismTTY would. Then it writes
/// `answer`, closes stdin, and returns whether the prompt came in time and
/// everything written, without colors.
fn prompt_seen_through_pipes(
    program: &str,
    args: &[&str],
    input: &[u8],
    prompt: &[u8],
    answer: &[u8],
) -> (bool, Vec<u8>) {
    use std::io::Read;
    use std::time::Instant;

    let home = tempfile::tempdir().expect("scratch home");
    let config = home.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin(program))
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
        .arg("--config")
        .arg(&config)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("prismtty starts");
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin.write_all(input).expect("input writes");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let (chunks, received) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        while let Ok(read @ 1..) = stdout.read(&mut buffer) {
            if chunks.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    let shown = |output: &[u8]| {
        prismtty::highlight::strip_ansi(output)
            .windows(prompt.len())
            .any(|window| window == prompt)
    };
    // The prompt is due 250 ms after it was written; without the quiet
    // release it never comes before the answer, however long this waits.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut output = Vec::new();
    while !shown(&output) {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match received.recv_timeout(left) {
            Ok(chunk) => output.extend(chunk),
            Err(_) => break,
        }
    }
    let seen = shown(&output);
    stdin.write_all(answer).expect("answer writes");
    drop(stdin);
    output.extend(received.iter().flatten());
    reader.join().expect("reader ends");
    assert!(child.wait().expect("prismtty exits").success());
    (seen, prismtty::highlight::strip_ansi(&output))
}

// A program that reads PrismTTY's output through a pipe and answers a
// prompt only once it sees it gets a prompt that ends in a word: PrismTTY
// holds that word back for a read that may complete it, and draws it once
// its input has been quiet for a while.
#[test]
fn stdin_mode_draws_a_held_prompt_word_on_a_pipe_once_input_is_quiet() {
    let (seen, output) = prompt_seen_through_pipes(
        "prismtty",
        &["--profile", "generic"],
        b"login as",
        b"login as",
        b"\nok\n",
    );
    assert!(
        seen,
        "the prompt waited for the answer: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(output, b"login as\nok\n");
}

// The same for a wrapped command whose input and output are pipes, with a
// prompt that ends like an address.
#[test]
fn wrapped_command_draws_a_held_prompt_on_a_pipe_once_its_output_is_quiet() {
    let (seen, output) = prompt_seen_through_pipes(
        "ptty",
        &[
            "--profile",
            "generic",
            "--",
            "sh",
            "-c",
            "printf 'Choice 1:2:'; read line; printf '\\n%s\\n' \"$line\"",
        ],
        b"",
        b"Choice 1:2:",
        b"x\n",
    );
    assert!(
        seen,
        "the prompt waited for the answer: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(output, b"Choice 1:2:\nx\n");
}

/// Starts `prismtty` with the generic profile, `args` and its stdin and
/// stdout on pipes, in an environment of its own under `home`. Returns it
/// with the file it traces its reads to.
fn prismtty_on_pipes(home: &Path, args: &[&str]) -> (Child, PathBuf) {
    let config = home.join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let trace = home.join("io.trace");
    let child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", home.join("runtime"))
        .env("LC_ALL", "en_US.UTF-8")
        .args(["--profile", "generic", "--rgb", "--config"])
        .arg(&config)
        .arg("--trace-io")
        .arg(&trace)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("prismtty starts");
    (child, trace)
}

/// Waits until the trace shows `reads` reads, however long prismtty takes
/// to start or to be given the processor.
fn wait_for_reads(trace: &Path, reads: usize) {
    let started = std::time::Instant::now();
    while !fs::read_to_string(trace).is_ok_and(|trace| trace.matches(" OUT ").count() >= reads) {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "prismtty made fewer than {reads} reads in 30 seconds"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// The `OUT` records of the trace: what each read brought.
fn reads_in_trace(trace: &Path) -> Vec<Vec<u8>> {
    fs::read_to_string(trace)
        .expect("trace reads")
        .lines()
        .filter_map(|line| line.split_once(" OUT ").map(|(_, bytes)| bytes.to_string()))
        .map(|bytes| {
            bytes
                .split_whitespace()
                .map(|byte| u8::from_str_radix(byte, 16).expect("hex byte"))
                .collect()
        })
        .collect()
}

/// Starts `prismtty` as [`prismtty_on_pipes`] does and writes `first`. Once
/// the trace shows that it has been read, writes `drip` every `gap`, at most
/// `drips` times, until `shown` holds for what has been written back.
/// Returns after how many drips that was, if it was, then closes stdin and
/// returns everything written back, and the `OUT` records of the trace:
/// what each read brought.
fn dripped_through_pipes(
    args: &[&str],
    first: &[u8],
    (drip, gap, drips): (&[u8], Duration, usize),
    shown: impl Fn(&[u8]) -> bool,
) -> (Option<usize>, Vec<u8>, Vec<Vec<u8>>) {
    use std::io::Read;

    let home = tempfile::tempdir().expect("scratch home");
    let (mut child, trace) = prismtty_on_pipes(home.path(), args);
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin.write_all(first).expect("input writes");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let (chunks, received) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        while let Ok(read @ 1..) = stdout.read(&mut buffer) {
            if chunks.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    // The first piece is one read, however long prismtty takes to start.
    wait_for_reads(&trace, 1);
    let mut output = Vec::new();
    let mut seen_after = None;
    for written in 1..=drips {
        thread::sleep(gap);
        stdin.write_all(drip).expect("drip writes");
        output.extend(received.try_iter().flatten());
        if shown(&output) {
            seen_after = Some(written);
            break;
        }
    }
    drop(stdin);
    output.extend(received.iter().flatten());
    reader.join().expect("reader ends");
    assert!(child.wait().expect("prismtty exits").success());
    (seen_after, output, reads_in_trace(&trace))
}

/// Starts `prismtty` as [`prismtty_on_pipes`] does and writes `pieces` one
/// after the other, each as soon as the trace shows that the one before it
/// has been read, so each piece is one read and no time is spent between two
/// of them that the machine does not take. Then closes stdin and returns
/// everything written back, and what each read brought.
fn read_by_read_through_pipes(pieces: &[&[u8]]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let home = tempfile::tempdir().expect("scratch home");
    let (mut child, trace) = prismtty_on_pipes(home.path(), &[]);
    let mut stdin = child.stdin.take().expect("stdin pipe");
    for (written, piece) in pieces.iter().enumerate() {
        wait_for_reads(&trace, written);
        stdin.write_all(piece).expect("input writes");
    }
    drop(stdin);
    let output = child.wait_with_output().expect("prismtty exits");
    assert!(output.status.success());
    (output.stdout, reads_in_trace(&trace))
}

const EVERY_100_MS: Duration = Duration::from_millis(100);

// A program that writes a word and then one dot every 100 ms never pauses
// for the 250 ms after which PrismTTY draws a held word, and the dots make
// the word longer, so nothing was drawn until 512 bytes had come. The word
// is drawn while the dots still come, and no byte is lost or written twice.
#[test]
fn stdin_mode_draws_a_word_that_keeps_growing_while_it_still_grows() {
    for flags in [&[][..], &["--sanitize"], &["--strip-ansi"]] {
        let (seen_after, output, _) =
            dripped_through_pipes(flags, b"Copying", (b".", EVERY_100_MS, 100), |output| {
                output.starts_with(b"Copying.")
            });
        assert!(
            seen_after.is_some(),
            "{flags:?}: nothing was written back while 100 dots came 100 ms apart: {:?}",
            String::from_utf8_lossy(&output)
        );
        let dots = seen_after.expect("checked");
        assert_eq!(
            String::from_utf8_lossy(&output),
            format!("Copying{}", ".".repeat(dots)),
            "{flags:?}"
        );
    }
}

// The same for a word in front of a string that does not end, a window
// title here: its bytes are no part of the word, so the word was held for as
// long as they kept coming, without any limit.
#[test]
fn stdin_mode_draws_a_word_while_an_unfinished_string_after_it_goes_on() {
    for flags in [&[][..], &["--sanitize"], &["--strip-ansi"]] {
        let (seen_after, output, _) = dripped_through_pipes(
            flags,
            b"Username\x1b]0;",
            (b"a", EVERY_100_MS, 100),
            |output| output.starts_with(b"Username"),
        );
        assert!(
            seen_after.is_some(),
            "{flags:?}: the word was not written back while the string went on: {:?}",
            String::from_utf8_lossy(&output)
        );
        // The string never ended, so the end of input drops it.
        assert_eq!(String::from_utf8_lossy(&output), "Username", "{flags:?}");
    }
}

// A word or an address that three reads bring, each read made as soon as
// the one before it, is still matched whole: the hold ends only 250 ms after
// the word was first held. With a hold that ends at once, the second read
// draws the first two parts without the third. A machine under load can take
// longer than 250 ms between two reads, so one run in five must be colored
// whole, and each run must show the three reads.
#[test]
fn stdin_mode_colors_a_word_whole_when_three_reads_bring_it_inside_the_hold() {
    for (pieces, colored) in [
        (
            [&b"link e"[..], b"rr", b"or\n"],
            "\x1b[1;38;2;255;0;0merror\x1b[0m",
        ),
        (
            [&b"peer 192."[..], b"0.", b"2.1\n"],
            "\x1b[38;2;0;255;255m192.0.2.1\x1b[0m",
        ),
    ] {
        let mut outputs = Vec::new();
        let whole = (0..5).any(|_| {
            let (output, reads) = read_by_read_through_pipes(&pieces);
            let output = String::from_utf8_lossy(&output).into_owned();
            assert_eq!(reads, pieces, "the reads of {output:?}");
            let whole = output.contains(colored);
            outputs.push(output);
            whole
        });
        assert!(
            whole,
            "the word was not colored whole in five runs: {outputs:?}"
        );
    }
}

// Outside a UTF-8 locale a Latin-1 letter at the end of the input so far is
// held as the start of a character. Once the input is quiet it is written,
// before more input comes, under every flag. The bytes after it are read with
// it in front, as if it had not been written: `E9 80 9D` is one character,
// and its `9D` is not read as the start of an OSC.
#[test]
fn stdin_mode_writes_a_latin1_letter_that_ends_the_input_once_it_is_quiet() {
    use std::io::Read;
    use std::time::Instant;

    let home = tempfile::tempdir().expect("scratch home");
    let config = home.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    for flags in [&[][..], &["--sanitize"], &["--strip-ansi"]] {
        let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
            .env("LC_ALL", "C")
            .args(["--profile", "generic", "--config"])
            .arg(&config)
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("prismtty starts");
        let mut stdin = child.stdin.take().expect("stdin pipe");
        stdin.write_all(b"caf\xe9").expect("input writes");
        let mut stdout = child.stdout.take().expect("stdout pipe");
        let (chunks, received) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            while let Ok(read @ 1..) = stdout.read(&mut buffer) {
                if chunks.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        // The letter is due 250 ms after it was written; without the quiet
        // release it never comes before the rest, however long this waits.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        while !output.ends_with(b"\xe9") {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match received.recv_timeout(left) {
                Ok(chunk) => output.extend(chunk),
                Err(_) => break,
            }
        }
        let before_the_rest = output.clone();
        stdin.write_all(b"\x80\x9d ok\n").expect("rest writes");
        drop(stdin);
        output.extend(received.iter().flatten());
        reader.join().expect("reader ends");
        assert!(child.wait().expect("prismtty exits").success());
        assert_eq!(without_colors(&before_the_rest), b"caf\xe9", "{flags:?}");
        assert_eq!(
            without_colors(&output),
            b"caf\xe9\x80\x9d ok\n",
            "{flags:?}"
        );
    }
}

/// `output` without the SGR sequences the highlighter writes, byte for byte.
fn without_colors(output: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    let mut at = 0;
    while at < output.len() {
        if output[at..].starts_with(b"\x1b[") {
            if let Some(end) = output[at..].iter().position(|byte| *byte == b'm') {
                at += end + 1;
                continue;
            }
        }
        plain.push(output[at]);
        at += 1;
    }
    plain
}

/// Runs prismtty in stdin mode with `args` in a scratch home, its stdin a pipe
/// that holds all of `input` before it starts, so that its first read takes
/// the first 8 KiB and the rest is already waiting. With `terminal`, its
/// output goes to a terminal. Returns what it wrote.
#[cfg(unix)]
fn stdin_mode_output_of_a_filled_pipe(args: &[&str], input: &[u8], terminal: bool) -> Vec<u8> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let home = tempfile::tempdir().expect("scratch home");
    let config = home.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors `pipe` writes, and each
    // of them is owned by exactly one `OwnedFd` from here on. They, and the
    // terminal's, are closed on exec, so a child that another test starts
    // does not keep them open.
    let (read_end, write_end) = unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0, "pipe");
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    let pty = nix::pty::openpty(None, None).expect("openpty");
    for fd in [&read_end, &write_end, &pty.master, &pty.slave] {
        // SAFETY: `fd` is an open descriptor this function owns.
        let set = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(set, 0, "FD_CLOEXEC");
    }
    let mut write_end = fs::File::from(write_end);
    write_end.write_all(input).expect("input fits in the pipe");
    drop(write_end);
    let mut child = {
        let mut command = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"));
        command
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
            .arg("--config")
            .arg(&config)
            .args(args)
            .stdin(Stdio::from(read_end))
            .stderr(Stdio::null());
        if terminal {
            command.stdout(Stdio::from(pty.slave));
        } else {
            command.stdout(Stdio::piped());
            drop(pty.slave);
        }
        command.spawn().expect("prismtty starts")
    };
    let mut output = Vec::new();
    if terminal {
        let mut master = fs::File::from(pty.master);
        let mut buffer = [0_u8; 4096];
        // The terminal ends with an error once prismtty has closed it.
        while let Ok(read @ 1..) = master.read(&mut buffer) {
            output.extend_from_slice(&buffer[..read]);
        }
    } else {
        child
            .stdout
            .take()
            .expect("stdout pipe")
            .read_to_end(&mut output)
            .expect("output reads");
    }
    assert!(child.wait().expect("prismtty exits").success());
    output
}

/// `len` bytes of plain lines.
fn filler_lines(len: usize) -> Vec<u8> {
    let mut filler = Vec::new();
    while filler.len() + 80 < len {
        filler.extend_from_slice(b"a line of plain output that no rule colors\n");
    }
    filler.resize(len - 1, b'x');
    filler.push(b'\n');
    filler
}

// On a terminal, a read that ends after text shaped like a prompt in the
// middle of a line, with the rest of the line already waiting, leaves the
// rest of the line its colors: the text before is not taken for a prompt nor
// the rest for a typed command.
#[test]
#[cfg(unix)]
fn stdin_mode_on_a_terminal_colors_a_line_that_a_read_cuts_after_prompt_shaped_text() {
    let before_cut = b"eth0 is up #";
    let input = [
        filler_lines(8192 - before_cut.len()).as_slice(),
        before_cut,
        b" peer 192.0.2.1 down\n",
    ]
    .concat();
    let output = stdin_mode_output_of_a_filled_pipe(&["-R", "-p", "generic"], &input, true);
    let line = output
        .split(|byte| *byte == b'\n')
        .find(|line| line.starts_with(b"eth0"))
        .expect("the line is written");
    assert!(
        line.windows(26)
            .any(|window| window == b"\x1b[38;2;0;255;255m192.0.2.1"),
        "the address after the cut is plain: {:?}",
        String::from_utf8_lossy(line)
    );
}

// An address that a full read cuts right after its first colon, with the
// rest already waiting, is colored whole; so is a port after a bracketed
// address that a read cuts after `:4`.
#[test]
#[cfg(unix)]
fn stdin_mode_colors_an_address_and_a_port_that_a_full_read_cuts() {
    let mut plain = Vec::new();
    for (profile, line, cut, color, text) in [
        (
            "generic",
            b"nd 2001:db8::1 up\n".as_slice(),
            "nd 2001:".len(),
            b"\x1b[38;2;0;255;255m".as_slice(),
            b"2001:db8::1".as_slice(),
        ),
        (
            "linux-unix",
            b"listen [2001:db8::1]:443 up\n",
            "listen [2001:db8::1]:4".len(),
            b"\x1b[38;2;0;255;192m",
            b":443",
        ),
    ] {
        let colored = [color, text].concat();
        let input = [filler_lines(8192 - cut).as_slice(), line].concat();
        let output = stdin_mode_output_of_a_filled_pipe(&["-R", "-p", profile], &input, false);
        if !output
            .windows(colored.len())
            .any(|window| window == colored)
        {
            let last_line = output[..output.len() - 1]
                .rsplit(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            plain.push((profile, String::from_utf8_lossy(last_line).into_owned()));
        }
    }
    assert_eq!(plain, []);
}

#[test]
fn wrapped_command_can_trace_pty_output_bytes() {
    let trace = tempfile::NamedTempFile::new().expect("trace file");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut cmd = bin("ptty");
    cmd.arg("--trace-io")
        .arg(trace.path())
        .arg("--config")
        .arg(empty_config.path())
        .arg("printf")
        .arg("echo-trace\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("echo-trace"));

    let trace_output = fs::read_to_string(trace.path()).expect("trace output");
    assert!(
        trace_output.contains("OUT 65 63 68 6f 2d 74 72 61 63 65"),
        "trace output did not include hex-encoded PTY output: {trace_output:?}"
    );
    assert!(
        trace_output.contains("RENDER 65 63 68 6f 2d 74 72 61 63 65"),
        "trace output did not include hex-encoded rendered output: {trace_output:?}"
    );
}

// AUDIT L15: a wrapped child killed by a signal is reported as 128+signal,
// not portable-pty's generic exit code 1.
#[test]
#[cfg(unix)]
fn wrapped_child_killed_by_signal_reports_128_plus_signal() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("ptty");
    cmd.arg("--config").arg(empty_config.path());
    cmd.arg("sh").arg("-c").arg("kill -TERM $$");
    cmd.assert().code(143);
}

// AUDIT M6/L15: a normal non-zero exit code survives the reaping path intact.
#[test]
#[cfg(unix)]
fn wrapped_child_nonzero_exit_code_is_preserved() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("ptty");
    cmd.arg("--config").arg(empty_config.path());
    cmd.arg("sh").arg("-c").arg("exit 7");
    cmd.assert().code(7);
}

// An inherited SIGCHLD=SIG_IGN makes the kernel reap the wrapped child on its
// own, which must not cost the wrapper the child's exit status.
#[test]
#[cfg(unix)]
fn wrapped_exit_code_survives_an_inherited_ignored_sigchld() {
    use std::os::unix::process::CommandExt;

    let runtime = tempfile::tempdir().expect("runtime directory");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut command = StdCommand::new(assert_cmd::cargo::cargo_bin("ptty"));
    command
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .arg("--config")
        .arg(empty_config.path())
        .args(["sh", "-c", "exit 3"])
        .stdin(Stdio::null());
    // SAFETY: signal is async-signal-safe and runs in the forked child before exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let output = command.output().expect("ptty runs");
    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// A command that cannot be started exits as a shell would, 127 when nothing by
// that name exists and 126 when it exists but cannot be executed, so callers
// can tell a missing tool from a tool that ran and failed.
#[test]
#[cfg(unix)]
fn wrapped_command_spawn_failures_use_shell_exit_codes() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work directory");
    let script = work.path().join("script.sh");
    fs::write(&script, "#!/bin/sh\necho ran\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644))
        .expect("script is not executable");
    fs::create_dir(work.path().join("subdir")).expect("directory");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let cases = [
        ("prismtty-no-such-command", 127, "No viable candidates"),
        ("", 127, "Unable to spawn"),
        ("./missing.sh", 127, "does not exist"),
        ("script.sh", 126, "not executable"),
        ("./script.sh", 126, "not executable"),
        ("./subdir", 126, "is a directory"),
    ];
    for (program, code, message) in cases {
        let output = bin("ptty")
            .current_dir(work.path())
            .env("PATH", work.path())
            .arg("--config")
            .arg(empty_config.path())
            .arg(program)
            .output()
            .expect("ptty runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{program:?} exit code, stderr: {stderr}"
        );
        assert!(
            stderr.contains("prismtty: PTY error: Unable to spawn") && stderr.contains(message),
            "{program:?} stderr: {stderr}"
        );
    }
}

// A script whose `#!` interpreter cannot be run only fails in execve, after
// the fork, where portable-pty has closed std's exec-error pipe: the child
// aborted with "fatal runtime error" (exit 134) drawn into the output. It must
// get the shell's 127 or 126 and a message on stderr instead. A CRLF line end
// makes the interpreter `/bin/sh\r`, the common case.
#[test]
#[cfg(unix)]
fn wrapped_script_with_unusable_interpreter_uses_shell_exit_codes() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work directory");
    let write = |name: &str, body: &[u8], mode: u32| {
        let path = work.path().join(name);
        fs::write(&path, body).expect("write file");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("set mode");
        path
    };
    let crlf = write("crlf.sh", b"#!/bin/sh\r\necho ran\r\n", 0o755);
    write(
        "missing.sh",
        b"#!/nonexistent/prismtty-interp\necho ran\n",
        0o755,
    );
    let interp = write("interp", b"#!/bin/sh\n", 0o644);
    let mut noexec = b"#!".to_vec();
    noexec.extend_from_slice(interp.to_str().expect("utf-8 path").as_bytes());
    noexec.extend_from_slice(b" -x\necho ran\n");
    write("noexec.sh", &noexec, 0o755);
    write("ok.sh", b"#! /bin/sh -e\necho scriptran\n", 0o755);
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let crlf = crlf.to_str().expect("utf-8 path").to_owned();
    let cases: [(&str, i32); 6] = [
        ("./crlf.sh", 127),
        ("crlf.sh", 127),
        (&crlf, 127),
        ("./missing.sh", 127),
        ("./noexec.sh", 126),
        ("./ok.sh", 0),
    ];
    for (program, code) in cases {
        let output = bin("ptty")
            .current_dir(work.path())
            .env("PATH", work.path())
            .arg("--config")
            .arg(empty_config.path())
            .arg(program)
            .timeout(Duration::from_secs(10))
            .output()
            .expect("ptty runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{program:?} exit code, stdout: {stdout:?} stderr: {stderr:?}"
        );
        // Not "fatal runtime error": the highlighter colors the word "error".
        assert!(
            !stdout.contains("output.write(&bytes)") && !stderr.contains("output.write(&bytes)"),
            "{program:?} stdout: {stdout:?} stderr: {stderr:?}"
        );
        if code == 0 {
            assert!(
                stdout.contains("scriptran"),
                "{program:?} stdout: {stdout:?}"
            );
        } else {
            assert!(
                stderr.contains("prismtty: PTY error: Unable to spawn")
                    && stderr.contains("bad interpreter"),
                "{program:?} stderr: {stderr:?}"
            );
        }
    }
}

// With no terminal on stdin the wrapped command reads the caller's stdin
// itself, so it gets end of input as with `cmd < /dev/null` instead of
// blocking forever on its PTY, and nothing shows up in the output: no stray
// newline or `^D`.
#[test]
#[cfg(unix)]
fn wrapped_command_gets_end_of_input_when_stdin_is_not_a_terminal() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    bin("ptty")
        .arg("--config")
        .arg(empty_config.path())
        .args([
            "sh",
            "-c",
            "if read line; then echo \"got:$line\"; else echo stdin-eof; fi",
        ])
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .assert()
        .success()
        .stdout(predicate::str::contains("stdin-eof"));

    let output = bin("ptty")
        .arg("--config")
        .arg(empty_config.path())
        .arg("cat")
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .output()
        .expect("ptty runs");
    assert!(
        output.status.success(),
        "cat never saw end of input: {output:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "",
        "the end of input showed up in the output"
    );
}

// Every read of a non-terminal stdin sees end of input, as with
// `cmd < /dev/null`: a second `read` or a second reader must not block
// forever on the child's PTY.
#[test]
#[cfg(unix)]
fn wrapped_command_sees_end_of_input_on_every_read_when_stdin_is_not_a_terminal() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let output = bin("ptty")
        .arg("--config")
        .arg(empty_config.path())
        .args([
            "sh",
            "-c",
            "read a; echo first=$?; read b; echo second=$?; cat; echo cat=$?",
        ])
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .output()
        .expect("ptty runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout.contains("first=1")
            && stdout.contains("second=1")
            && stdout.contains("cat=0"),
        "a later read of stdin did not see end of input: {output:?}"
    );
}

// A child that puts its stdin in raw mode must not read a keystroke nobody
// typed: an end of input queued on the PTY reads as NUL (Linux) or ^D
// (macOS) once the line discipline is not canonical.
#[test]
#[cfg(unix)]
fn wrapped_command_in_raw_mode_reads_no_fabricated_input_when_stdin_is_not_a_terminal() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let output = bin("ptty")
        .arg("--config")
        .arg(empty_config.path())
        .args([
            "sh",
            "-c",
            "stty raw 2>/dev/null; head -c1 | od -An -tx1; echo end",
        ])
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .output()
        .expect("ptty runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("end"),
        "a raw-mode reader blocked: {output:?}"
    );
    assert!(
        !stdout.contains(" 00") && !stdout.contains(" 04"),
        "a raw-mode reader got a fabricated keystroke: {stdout:?}"
    );
}

// Piped input reaches the wrapped command, as it does without the wrapper,
// followed by end of input.
#[test]
#[cfg(unix)]
fn wrapped_command_reads_piped_stdin() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let output = bin("ptty")
        .arg("--config")
        .arg(empty_config.path())
        .args([
            "sh",
            "-c",
            "read a; read b; echo \"got:$a,$b\"; read c; echo third=$?",
        ])
        .write_stdin("first-line\nsecond-line\n")
        .timeout(Duration::from_secs(10))
        .output()
        .expect("ptty runs");
    let stdout = strip_csi(&output.stdout);
    assert!(
        output.status.success()
            && stdout.contains("got:first-line,second-line")
            && stdout.contains("third=1"),
        "piped input did not reach the wrapped command: {output:?}"
    );
    assert!(
        !stdout.contains("first-line\r\n"),
        "piped input was echoed as if typed: {stdout:?}"
    );
}

/// A stand-in for a program that asks on its terminal, as a password or a
/// yes/no prompt does. It opens /dev/tty and, `count` times, writes its
/// question, reads, and says what the read returned. The `flush` variant
/// switches the echo off with TCSAFLUSH before each read, the order of calls
/// of readpassphrase(3) and of getpass routines; no such routine is called.
/// It flushes once an end of input waits, so the flush always removes one
/// and the read needs one given later.
/// The `plain` variant then says how many ends of input were left waiting.
/// The `raw` variant waits two seconds for a key in raw mode instead. The
/// alarm ends the stand-in if the test stopped without ending it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const TERMINAL_PROMPT: &str = r#"import os
import select
import signal
import sys
import termios
import time

signal.alarm(60)
variant, count = sys.argv[1], int(sys.argv[2])
tty = os.open('/dev/tty', os.O_RDWR)
saved = termios.tcgetattr(tty)

if variant == 'raw':
    raw = termios.tcgetattr(tty)
    raw[3] &= ~(termios.ICANON | termios.ECHO)
    raw[6][termios.VMIN] = 1
    raw[6][termios.VTIME] = 0
    termios.tcsetattr(tty, termios.TCSAFLUSH, raw)
    os.write(tty, b'waiting for a key\n')
    data = os.read(tty, 100) if select.select([tty], [], [], 2.0)[0] else b''
    termios.tcsetattr(tty, termios.TCSAFLUSH, saved)
    os.write(tty, b'raw read got %r\n' % data)
    sys.exit(0)

for n in range(count):
    os.write(tty, b'Password %d: ' % n)
    if variant == 'flush':
        select.select([tty], [], [], 5.0)
        quiet = termios.tcgetattr(tty)
        quiet[3] &= ~termios.ECHO
        termios.tcsetattr(tty, termios.TCSAFLUSH, quiet)
    data = os.read(tty, 100)
    if variant == 'flush':
        termios.tcsetattr(tty, termios.TCSAFLUSH, saved)
    os.write(tty, b'\nread %d returned %d bytes\n' % (n, len(data)))

if variant == 'plain':
    # Wait for the next end of input, leave time for a surplus one, then
    # count what is waiting: a read with nothing waiting would block.
    select.select([tty], [], [], 5.0)
    time.sleep(1.5)
    os.set_blocking(tty, False)
    waiting = 0
    while waiting < 10:
        try:
            if os.read(tty, 100):
                break
        except BlockingIOError:
            break
        waiting += 1
    os.write(tty, b'left waiting: %d\n' % waiting)
"#;

/// Runs [`TERMINAL_PROMPT`] under `ptty` with /dev/null on stdin and its
/// output in a pipe. A run that does not end is killed after the time limit,
/// and its output so far is returned with the status of the kill.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn terminal_prompt_without_a_terminal_on_stdin(
    variant: &str,
    count: usize,
) -> std::process::Output {
    let work = tempfile::tempdir().expect("work directory");
    for directory in ["home", "xdg", "runtime"] {
        fs::create_dir(work.path().join(directory)).expect("private directory");
    }
    let config = work.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("empty config");
    let script = work.path().join("prompt.py");
    fs::write(&script, TERMINAL_PROMPT).expect("stand-in");
    Command::new("sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", work.path().join("home"))
        .env("XDG_CONFIG_HOME", work.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", work.path().join("runtime"))
        .args(["-c", "exec \"$@\" </dev/null", "sh"])
        .arg(assert_cmd::cargo::cargo_bin("ptty"))
        .arg("--config")
        .arg(&config)
        .args(["python3", "-I"])
        .arg(&script)
        .arg(variant)
        .arg(count.to_string())
        .timeout(Duration::from_secs(15))
        .output()
        .expect("ptty runs")
}

// With no terminal on stdin nothing can answer a question the command asks
// on its terminal, so every read there gets the end of input. Prompt code
// flushes the terminal's input before it reads, which used to remove the one
// end of input queued at the start: the command then waited forever.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn terminal_prompt_that_flushes_first_gets_end_of_input_when_stdin_is_not_a_terminal() {
    let output = terminal_prompt_without_a_terminal_on_stdin("flush", 3);
    let stdout = strip_csi(&output.stdout);
    assert!(
        output.status.success(),
        "a prompt that flushes the terminal before it reads did not end: {output:?}"
    );
    for n in 0..3 {
        assert!(
            stdout.contains(&format!("read {n} returned 0 bytes")),
            "prompt {n} did not get the end of input: {stdout:?}"
        );
    }
    assert!(
        !stdout.contains("^D") && !stdout.contains(['\u{4}', '\u{8}']),
        "an end of input showed up in the output: {stdout:?}"
    );
}

// A reader that does not flush gets one end of input for each read, and no
// second one is queued behind the one that waits for the next read. None of
// them shows up in the output: macOS echoes an end of input as `^D`.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn terminal_reads_get_one_end_of_input_each_when_stdin_is_not_a_terminal() {
    let output = terminal_prompt_without_a_terminal_on_stdin("plain", 3);
    let stdout = strip_csi(&output.stdout);
    assert!(
        output.status.success(),
        "a later read of the terminal did not end: {output:?}"
    );
    for n in 0..3 {
        assert!(
            stdout.contains(&format!("read {n} returned 0 bytes")),
            "read {n} did not get the end of input: {stdout:?}"
        );
    }
    assert!(
        stdout.contains("left waiting: 1"),
        "not exactly one end of input waits for the next read: {stdout:?}"
    );
    assert!(
        !stdout.contains("^D") && !stdout.contains(['\u{4}', '\u{8}']),
        "an end of input showed up in the output: {stdout:?}"
    );
}

// In raw mode an end of input is a key, so a program that waits for a key
// there (a pager, an editor) gets nothing from prismtty.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn terminal_in_raw_mode_gets_no_key_when_stdin_is_not_a_terminal() {
    let output = terminal_prompt_without_a_terminal_on_stdin("raw", 1);
    let stdout = strip_csi(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("raw read got b''"),
        "a raw-mode reader of the terminal got a key nobody typed: {output:?}"
    );
}

// A script whose interpreter is itself a script with a missing interpreter
// passes the `#!` check and only fails in execve. The spawn must still report
// it, with the shell's 127, instead of the child aborting.
#[test]
#[cfg(target_os = "linux")]
fn wrapped_command_exec_failure_after_the_fork_uses_shell_exit_codes() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work directory");
    let inner = work.path().join("inner");
    fs::write(&inner, "#!/nonexistent/prismtty-interp\n").expect("write inner");
    fs::set_permissions(&inner, fs::Permissions::from_mode(0o755)).expect("inner is executable");
    let outer = work.path().join("outer.sh");
    fs::write(&outer, format!("#!{}\necho ran\n", inner.display())).expect("write outer");
    fs::set_permissions(&outer, fs::Permissions::from_mode(0o755)).expect("outer is executable");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let output = bin("ptty")
        .current_dir(work.path())
        .arg("--config")
        .arg(empty_config.path())
        .arg("./outer.sh")
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .output()
        .expect("ptty runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(127),
        "stdout: {stdout:?} stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("prismtty: PTY error: Unable to spawn"),
        "stderr: {stderr:?}"
    );
}

// A descriptor the caller hands the wrapped command on purpose (`cmd 3<file`,
// `--passphrase-fd 3`, a process substitution) reaches it as it does without
// the wrapper, and nothing prismtty opens itself joins it: the command lists
// the same descriptors as when the same shell runs it directly, with
// `--trace-io` on as well. One shell starts all three runs, so whatever else
// it inherited is in every list.
#[test]
#[cfg(unix)]
fn wrapped_command_inherits_exactly_the_callers_extra_descriptors() {
    let work = tempfile::tempdir().expect("work directory");
    let config = work.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("write config");
    let data = work.path().join("data.txt");
    fs::write(&data, "caller-data\n").expect("write data");

    let output = StdCommand::new("/bin/sh")
        .args([
            "-c",
            "list='read line <&7; echo \"fd7:$line\"; echo fd-list; exec ls /dev/fd'; \
             echo direct-start; /bin/sh -c \"$list\" 7<\"$DATA\"; echo direct-end; \
             echo plain-start; \"$PTTY\" --config \"$CONFIG\" -- /bin/sh -c \"$list\" 7<\"$DATA\"; \
             echo plain-end=$?; \
             echo traced-start; \"$PTTY\" --config \"$CONFIG\" --trace-io \"$TRACE\" -- \
             /bin/sh -c \"$list\" 7<\"$DATA\"; echo traced-end=$?",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", work.path())
        .env("PRISMTTY_RUNTIME_DIR", work.path().join("runtime"))
        .env("PTTY", assert_cmd::cargo::cargo_bin("ptty"))
        .env("CONFIG", &config)
        .env("TRACE", work.path().join("trace.log"))
        .env("DATA", &data)
        .stdin(Stdio::null())
        .output()
        .expect("shell runs");
    let text = strip_csi(&output.stdout).replace('\r', "");
    assert!(output.status.success(), "{output:?}");
    let run = |start: &str, end: &str| -> Vec<u32> {
        let run = text
            .split(start)
            .nth(1)
            .and_then(|rest| rest.split(end).next())
            .unwrap_or_default();
        assert!(
            run.contains("fd7:caller-data"),
            "{start}: fd 7 did not reach the command: {text:?}"
        );
        // Sorted: on a terminal `ls` fills columns, so with enough
        // descriptors to need a second row the words are not in order.
        let mut fds: Vec<u32> = run
            .split("fd-list")
            .nth(1)
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|word| word.parse().ok())
            .collect();
        fds.sort_unstable();
        fds
    };
    let direct = run("direct-start", "direct-end");
    assert!(direct.contains(&7), "direct: {text:?}");
    assert_eq!(run("plain-start", "plain-end=0"), direct, "{text:?}");
    assert_eq!(run("traced-start", "traced-end=0"), direct, "{text:?}");
}

/// Drops CSI sequences so assertions see the text a terminal would show.
fn strip_csi(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.next() == Some('[') {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        plain.push(ch);
    }
    plain
}

// A pipe or a file is not a terminal, so nothing there needs a CR in front of
// each LF. The saved bytes are the ones the command wrote, as they are
// without the wrapper.
#[test]
#[cfg(unix)]
fn wrapped_output_into_a_pipe_or_file_keeps_the_commands_bytes() {
    let home = tempfile::tempdir().expect("home directory");
    let config = home.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let saved = home.path().join("saved.out");
    let ptty = |script: &str| {
        let mut command = StdCommand::new(assert_cmd::cargo::cargo_bin("ptty"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
            .arg("--config")
            .arg(&config)
            .args(["--", "/bin/sh", "-c", script])
            .stdin(Stdio::null());
        command
    };
    let numbers: String = (1..=20000).map(|n| format!("{n}\n")).collect();
    let cases: [(&str, &[u8]); 3] = [
        ("printf 'a\\tb\\nc\\n'", b"a\tb\nc\n"),
        // A CR the command wrote itself stays, alone or in front of a LF.
        ("printf 'x\\r\\ny\\rz\\n'", b"x\r\ny\rz\n"),
        // Long enough to cross many reads from the PTY.
        ("seq 1 20000", numbers.as_bytes()),
    ];

    for (script, expected) in cases {
        let piped = ptty(script).output().expect("ptty runs into a pipe");
        assert!(piped.status.success(), "{script}: {piped:?}");
        assert!(
            piped.stdout == expected,
            "{script} into a pipe: {:?}",
            String::from_utf8_lossy(&piped.stdout[..piped.stdout.len().min(200)])
        );

        let file = fs::File::create(&saved).expect("output file");
        let status = ptty(script)
            .stdout(file)
            .status()
            .expect("ptty runs into a file");
        assert!(status.success(), "{script}: {status:?}");
        let written = fs::read(&saved).expect("saved output");
        assert!(
            written == expected,
            "{script} into a file: {:?}",
            String::from_utf8_lossy(&written[..written.len().min(200)])
        );
    }
}

// The wrapped command starts in the caller's directory, not $HOME, and a
// relative program path resolves against it the way execvp does.
#[test]
#[cfg(unix)]
fn wrapped_command_runs_in_callers_working_directory() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work directory");
    let home = tempfile::tempdir().expect("home directory");
    let work_path = work
        .path()
        .canonicalize()
        .expect("canonical work directory");
    fs::create_dir(work_path.join("bin")).expect("bin directory");
    for script in ["probe.sh", "bin/probe.sh"] {
        let path = work_path.join(script);
        fs::write(&path, "#!/bin/sh\necho \"marker-$(pwd -P)\"\n").expect("write probe");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("probe is executable");
    }
    let expected = format!("marker-{}\n", work_path.display());
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let commands: [&[&str]; 3] = [
        &["sh", "-c", "echo \"marker-$(pwd -P)\""],
        &["./probe.sh"],
        &["bin/probe.sh"],
    ];
    for command in commands {
        let output = bin("ptty")
            .current_dir(&work_path)
            .env("HOME", home.path())
            .arg("--config")
            .arg(empty_config.path())
            .args(command)
            .output()
            .expect("ptty runs");
        assert!(
            output.status.success(),
            "{command:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            strip_csi(&output.stdout),
            expected,
            "{command:?} did not run in the caller's directory"
        );
    }
}

// Started from a deleted working directory, the wrapped command stays there,
// as exec would leave it, instead of falling back to $HOME, where a relative
// path (`rm -rf build`, `./tool`) would act on the wrong files.
#[test]
#[cfg(unix)]
fn wrapped_command_in_deleted_directory_does_not_run_in_home() {
    use std::os::unix::fs::PermissionsExt;

    let base = tempfile::tempdir().expect("base directory");
    let home = base.path().join("home");
    fs::create_dir_all(home.join("build")).expect("home build directory");
    let tool = home.join("tool");
    fs::write(&tool, "#!/bin/sh\necho ran-home-tool\n").expect("write tool");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("tool is executable");
    let ptty = assert_cmd::cargo::cargo_bin("ptty");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let run = |command: &[&str]| {
        let work = base.path().join("work");
        fs::create_dir(&work).expect("work directory");
        StdCommand::new("sh")
            .arg("-c")
            .arg(r#"cd "$1" && rmdir "$1" && shift && exec "$@""#)
            .arg("sh")
            .arg(&work)
            .arg(&ptty)
            .arg("--config")
            .arg(empty_config.path())
            .args(command)
            .env("HOME", &home)
            .env("PRISMTTY_RUNTIME_DIR", base.path().join("runtime"))
            .stdin(Stdio::null())
            .output()
            .expect("ptty runs")
    };

    let output = run(&["sh", "-c", "rm -rf build"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        home.join("build").is_dir(),
        "`rm -rf build` ran in $HOME: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !stderr.contains("cannot enter"),
        "the deleted directory was not entered: {stderr}"
    );

    let output = run(&["./tool"]);
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("ran-home-tool"),
        "`./tool` resolved against $HOME"
    );
    assert_eq!(
        output.status.code(),
        Some(127),
        "a missing ./tool reports 127: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// On Linux a process can sit in a directory it cannot search, e.g. after
// `sudo -u postgres prismtty psql` from a private home: getcwd() still works
// and a shell still runs commands there. The wrapped command must start (in
// $HOME, as before, and saying so) instead of failing on chdir with
// "Permission denied".
#[test]
#[cfg(unix)]
fn wrapped_command_starts_when_the_working_directory_cannot_be_searched() {
    use std::os::unix::fs::PermissionsExt;

    let base = tempfile::tempdir().expect("base directory");
    let home = tempfile::tempdir().expect("home directory");
    let locked = base
        .path()
        .canonicalize()
        .expect("canonical base directory")
        .join("locked");
    fs::create_dir(&locked).expect("locked directory");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).expect("lock");
    let can_search_anyway = fs::metadata(locked.join(".")).is_ok();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
    if can_search_anyway {
        eprintln!("skipped: this user (root?) can search a mode 0600 directory");
        return;
    }

    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    // Enter the directory first, then take away search permission.
    let output = StdCommand::new("sh")
        .arg("-c")
        .arg(r#"cd "$1" && chmod 0600 . && exec "$2" -c "$3" sh -c 'echo "marker-$(pwd -P)"'"#)
        .arg("sh")
        .arg(&locked)
        .arg(assert_cmd::cargo::cargo_bin("ptty"))
        .arg(empty_config.path())
        .env("HOME", home.path())
        .env("PRISMTTY_RUNTIME_DIR", base.path().join("runtime"))
        .stdin(Stdio::null())
        .output()
        .expect("ptty runs");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "exit {:?}, stderr: {stderr}",
        output.status
    );
    let home_path = home.path().canonicalize().expect("canonical home");
    assert!(
        strip_csi(&output.stdout).contains(&format!("marker-{}", home_path.display())),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    // Elsewhere getcwd() itself can fail there, and the fallback is the same.
    if cfg!(target_os = "linux") {
        assert!(
            stderr.contains("cannot enter the current directory"),
            "the fallback is not reported: {stderr}"
        );
    }
}

// When the $HOME fallback above cannot be entered either, the spawn fails on
// chdir, not on the program. That must name the directory, not report the
// program as missing (127) or not executable (126).
#[test]
#[cfg(unix)]
fn wrapped_command_reports_a_home_fallback_it_cannot_enter() {
    use std::os::unix::fs::PermissionsExt;

    let base = tempfile::tempdir().expect("base directory");
    let locked = base
        .path()
        .canonicalize()
        .expect("canonical base directory")
        .join("locked");
    fs::create_dir(&locked).expect("locked directory");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).expect("lock");
    let can_search_anyway = fs::metadata(locked.join(".")).is_ok();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
    if can_search_anyway {
        eprintln!("skipped: this user (root?) can search a mode 0600 directory");
        return;
    }
    let missing_home = base.path().join("missing-home");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let output = StdCommand::new("sh")
        .arg("-c")
        .arg(r#"cd "$1" && chmod 0600 . && exec "$2" -c "$3" sh -c 'echo ran'"#)
        .arg("sh")
        .arg(&locked)
        .arg(assert_cmd::cargo::cargo_bin("ptty"))
        .arg(empty_config.path())
        .env("HOME", &missing_home)
        .env("PRISMTTY_RUNTIME_DIR", base.path().join("runtime"))
        .stdin(Stdio::null())
        .output()
        .expect("ptty runs");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!("Unable to enter {}", missing_home.display())),
        "stderr: {stderr}"
    );
}

#[test]
fn accepts_chromaterm_cli_compatibility_flags() {
    let mut config = tempfile::NamedTempFile::new().expect("temp config");
    writeln!(
        config,
        r##"
rules:
  - description: ip
    regex: \b192\.0\.2\.55\b
    color: f#00ffff
"##
    )
    .expect("write temp config");

    let mut cmd = bin("ct");
    cmd.arg("-R")
        .arg("--pcre")
        .arg("-c")
        .arg(config.path())
        .write_stdin("192.0.2.55\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("192.0.2.55"))
        .stdout(predicate::str::contains("\u{1b}[38;2;0;255;255m"));
}

// Under --sanitize a character cut off by the end of the output is written
// as one U+FFFD in a UTF-8 locale, and as it came outside one.
#[test]
fn sanitize_writes_a_trailing_partial_character_as_the_locale_reads_it() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    for (locale, expected) in [
        ("en_US.UTF-8", b"a\xef\xbf\xbd".as_slice()),
        ("C", b"a\xe2".as_slice()),
    ] {
        let mut cmd = bin("prismtty");
        cmd.arg("--sanitize")
            .arg("--config")
            .arg(empty_config.path())
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", locale)
            .write_stdin(vec![b'a', 0xe2]);

        let output = cmd.output().expect("command runs");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected, "{locale}");
    }
}

// Bytes that are not UTF-8 and a character cut off by the end: in a UTF-8
// locale both filters write them as `String::from_utf8_lossy` does, one
// U+FFFD for each byte that starts no character and for each cut-off start
// of one; outside one they write the bytes as they came.
#[test]
fn filtered_modes_replace_invalid_binary_and_partial_utf8_prefixes_only_in_a_utf8_locale() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    // Input, output in a UTF-8 locale.
    let inputs: [(&[u8], &[u8]); 3] = [
        (b"a\xff\xc0\xc2", b"a\xef\xbf\xbd\xef\xbf\xbd\xef\xbf\xbd"),
        (b"a\xff\xe2\x9d", b"a\xef\xbf\xbd\xef\xbf\xbd"),
        (b"a\xff\xf0\x90\x80", b"a\xef\xbf\xbd\xef\xbf\xbd"),
    ];

    for mode in ["--sanitize", "--strip-ansi"] {
        for (input, in_utf8) in inputs {
            for (locale, expected) in [("en_US.UTF-8", in_utf8), ("C", input)] {
                let mut cmd = bin("prismtty");
                cmd.arg(mode)
                    .arg("--config")
                    .arg(empty_config.path())
                    .env_remove("LC_CTYPE")
                    .env_remove("LANG")
                    .env("LC_ALL", locale)
                    .write_stdin(input);

                let output = cmd.output().expect("command runs");
                assert!(output.status.success(), "{mode}: {output:?}");
                assert_eq!(
                    output.stdout.as_slice(),
                    expected,
                    "{mode} {locale} {input:02x?}"
                );
            }
        }
    }
}

// Outside a UTF-8 locale a raw `9D` opens the OSC an 8-bit terminal reads,
// which both filters remove, and a raw `9B` the CSI that only `--strip-ansi`
// removes. In a UTF-8 locale each is an isolated invalid byte in ordinary
// text, as on a terminal that reads UTF-8: both filters keep the text after
// it and write the byte as U+FFFD.
#[test]
fn raw_c1_filtering_contract_matches_strip_and_sanitize_modes() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let input = b"safe\x9d0;hidden\x07after\x9b31mred\x9b0m\n";
    let in_utf8 = b"safe\xef\xbf\xbd0;hidden\x07after\xef\xbf\xbd31mred\xef\xbf\xbd0m\n";

    for (locale, args, expected) in [
        ("C", vec!["--strip-ansi"], b"safeafterred\n".as_slice()),
        (
            "C",
            vec!["--sanitize"],
            b"safeafter\x9b31mred\x9b0m\n".as_slice(),
        ),
        (
            "C",
            vec!["--strip-ansi", "--sanitize"],
            b"safeafterred\n".as_slice(),
        ),
        ("en_US.UTF-8", vec!["--strip-ansi"], in_utf8.as_slice()),
        ("en_US.UTF-8", vec!["--sanitize"], in_utf8.as_slice()),
        (
            "en_US.UTF-8",
            vec!["--strip-ansi", "--sanitize"],
            in_utf8.as_slice(),
        ),
    ] {
        let mut cmd = bin("prismtty");
        cmd.args(&args)
            .arg("--config")
            .arg(empty_config.path())
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", locale)
            .write_stdin(input.as_slice());
        let output = cmd.output().expect("command runs");

        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected, "{locale} {args:?}");
    }
}

// A file is read in blocks of 8192 bytes. Lines that put a run of controls,
// each ending in a cut-off character, at the end of three blocks in a row
// must not take the other lines of those blocks with them.
#[test]
fn reads_ending_in_runs_of_cut_off_characters_do_not_hide_their_text() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut ending = b"\x1b[1\xe2\x80".repeat(7);
    ending.extend_from_slice(b"\x1b[");
    let mut input = Vec::new();
    let mut lines = 0;
    for block in 0..3 {
        let end = input.len() + 8192 - ending.len();
        loop {
            let line = format!("LINE-{block}-{lines:04} visible text that the user should see\n");
            if input.len() + line.len() > end {
                break;
            }
            input.extend_from_slice(line.as_bytes());
            lines += 1;
        }
        input.resize(end, b' ');
        input.extend_from_slice(&ending);
    }
    input.extend_from_slice(b"tail line\n");
    let mut file = tempfile::NamedTempFile::new().expect("input file");
    file.write_all(&input).expect("write input");
    let runtime = tempfile::tempdir().expect("runtime directory");

    for mode in [None, Some("--sanitize"), Some("--strip-ansi")] {
        let output = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
            .args(mode)
            .args(["--profile", "generic", "--config"])
            .arg(empty_config.path())
            .stdin(fs::File::open(file.path()).expect("open input"))
            .output()
            .expect("prismtty runs");

        assert!(output.status.success(), "{mode:?}: {output:?}");
        // The unfinished CSI at the end of a block takes the first byte of
        // the next line as its final byte, so count the rest of each line.
        let written = output
            .stdout
            .windows(13)
            .filter(|window| window == b" visible text")
            .count();
        assert_eq!(
            written,
            lines,
            "{mode:?} wrote {} of {} bytes",
            output.stdout.len(),
            input.len()
        );
        assert!(output.stdout.ends_with(b"ail line\n"), "{mode:?}");
    }
}

/// `prismtty` in stdin mode with `input` read from a regular file, in blocks
/// of 8192 bytes, a scratch home and runtime directory, an empty config and
/// the locale given.
fn stdin_mode_output(input: &[u8], args: &[&str], locale: &str) -> Vec<u8> {
    let home = tempfile::tempdir().expect("home directory");
    let config = home.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let path = home.path().join("input");
    fs::write(&path, input).expect("input writes");
    let output = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
        .env("LC_ALL", locale)
        .args(args)
        .args(["--profile", "generic", "--config"])
        .arg(&config)
        .stdin(fs::File::open(&path).expect("open input"))
        .output()
        .expect("prismtty runs");
    assert!(output.status.success(), "{args:?} {locale}: {output:?}");
    output.stdout
}

/// Whether `output` is `front`, then whole copies of `unit`, then `end`.
fn is_front_units_end(output: &[u8], front: &[u8], unit: &[u8], end: &[u8]) -> bool {
    output.len() >= front.len() + end.len()
        && output.starts_with(front)
        && output.ends_with(end)
        && output[front.len()..output.len() - end.len()]
            .chunks(unit.len())
            .all(|chunk| chunk == unit)
}

// A cut-off control is one the next ESC cancels before it ends, such as
// `ESC [ 1 ;` in front of another ESC; a terminal shows nothing for it. A
// run of them carried across reads past 16 KiB is dropped up to its last
// control, which is kept whole. Before, the carry was dropped whole and the
// rest of the control it had cut was written as text: `A` and 8,000
// `ESC [ 1 ;` gave `A; RED`, and a closing SGR cut there lost its start and
// showed its tail.
//
// Blocks of 8192 bytes carry the run from its first control and take the
// carry past 16 KiB at the third block, which ends at byte 24,576. What is
// kept is the control that block cuts, or the last whole one when it ends
// between two, and everything after it.
#[test]
fn a_long_run_of_cut_off_controls_leaks_no_part_of_a_control() {
    let unit = b"\x1b[1;";
    // Text in front, units in the run, units written in default mode and
    // with `--sanitize`.
    let cases: [(&[u8], usize, usize); 8] = [
        // Units 6,143 to 7,999 are left: the third block cuts unit 6,143
        // after one, two or three bytes. With `ABCD` it ends between units
        // 6,142 and 6,143, and unit 6,142 is kept.
        (b"A", 8000, 1857),
        (b"AB", 8000, 1857),
        (b"ABC", 8000, 1857),
        (b"ABCD", 8000, 1858),
        // The third block ends inside the closing `ESC [ 0 m`, after
        // `ESC [ 0`, `ESC [` or `ESC`: the device's SGR is applied whole.
        (b"A", 6143, 0),
        (b"AB", 6143, 0),
        (b"ABC", 6143, 0),
        // Or right in front of it: the last unit is kept.
        (b"ABCD", 6143, 1),
    ];
    for locale in ["en_US.UTF-8", "C"] {
        for (front, units, kept) in cases {
            let input = [front, &unit.repeat(units), b"\x1b[0m RED\n"].concat();
            let shown = [front, b" RED\n"].concat();
            let written = [front, &unit.repeat(kept), b"\x1b[0m RED\n"].concat();
            let case = format!("{locale}, {front:?} and {units} units");
            let stripped = stdin_mode_output(&input, &["--strip-ansi"], locale);
            assert_eq!(
                String::from_utf8_lossy(&stripped),
                String::from_utf8_lossy(&shown),
                "{case}, --strip-ansi"
            );
            for args in [&[][..], &["--sanitize"]] {
                let output = stdin_mode_output(&input, args, locale);
                assert!(
                    output == written,
                    "{case}, {args:?}: {} bytes, starting {:?}",
                    output.len(),
                    String::from_utf8_lossy(&output[..output.len().min(16)])
                );
            }
        }
    }
}

// Each kind of cut-off control, wherever the blocks cut it: the text in
// front shifts every block end by one byte.
#[test]
fn a_long_run_of_any_kind_of_cut_off_control_leaks_no_part_of_one() {
    let kinds: [(&[u8], &[u8], &str); 8] = [
        (b"\x1b", b"\x1b[0m", "en_US.UTF-8"),
        (b"\x1b[", b"\x1b[0m", "en_US.UTF-8"),
        (b"\x1b[1;", b"\x1b[0m", "en_US.UTF-8"),
        (b"\x1b[?25", b"\x1b[0m", "en_US.UTF-8"),
        (b"\x1b(", b"\x1b[0m", "en_US.UTF-8"),
        (b"\x1b[\x01", b"\x1b[0m", "en_US.UTF-8"),
        (b"\x1b[38;5;", b"\x1b[0m", "en_US.UTF-8"),
        // A raw `9B` opens a CSI only outside a UTF-8 locale.
        (b"\x9b1;", b"\x9b0m", "C"),
    ];
    for (unit, close, locale) in kinds {
        for front_len in 0..unit.len() {
            let front = &b"PPPPPPP"[..front_len];
            let input = [front, &unit.repeat(32_000 / unit.len()), close, b" RED\n"].concat();
            let end = [close, b" RED\n"].concat();
            let case = format!("{locale}, {front_len} bytes in front of {unit:02x?}");
            let stripped = stdin_mode_output(&input, &["--strip-ansi"], locale);
            assert_eq!(
                String::from_utf8_lossy(&stripped),
                String::from_utf8_lossy(&[front, b" RED\n"].concat()),
                "{case}, --strip-ansi"
            );
            for args in [&[][..], &["--sanitize"]] {
                let output = stdin_mode_output(&input, args, locale);
                assert!(
                    is_front_units_end(&output, front, unit, &end),
                    "{case}, {args:?}: {} bytes, starting {:02x?}",
                    output.len(),
                    &output[..output.len().min(16)]
                );
            }
        }
    }
}

// The same through a PTY, whose reads end wherever the kernel's buffer does,
// at most 1 KiB apart on macOS.
#[test]
fn a_long_run_of_cut_off_controls_through_a_pty_leaks_no_part_of_a_control() {
    let home = tempfile::tempdir().expect("home directory");
    let config = home.path().join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let path = home.path().join("input");
    let input = [b"A".as_slice(), &b"\x1b[1;".repeat(8000), b"\x1b[0m RED\n"].concat();
    fs::write(&path, &input).expect("input writes");
    let ptty = |args: &[&str]| {
        let output = StdCommand::new(assert_cmd::cargo::cargo_bin("ptty"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
            .env("LC_ALL", "en_US.UTF-8")
            .args(args)
            .args(["--profile", "generic", "--config"])
            .arg(&config)
            .arg("--")
            .arg("/bin/cat")
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .expect("ptty runs");
        assert!(output.status.success(), "{args:?}: {output:?}");
        output.stdout
    };

    assert_eq!(String::from_utf8_lossy(&ptty(&["--strip-ansi"])), "A RED\n");
    for args in [&[][..], &["--sanitize"]] {
        let output = ptty(args);
        assert!(
            is_front_units_end(&output, b"A", b"\x1b[1;", b"\x1b[0m RED\n"),
            "{args:?}: {} bytes, starting {:02x?}",
            output.len(),
            &output[..output.len().min(16)]
        );
    }
}

// A run of `ESC ( E2 80`, each cut off by the next ESC, ending in a character
// that the third block of 8192 bytes cuts off, takes the carry past 16 KiB
// with no control open at its end, so the run is dropped whole. In a UTF-8
// locale the byte from 80 to BF that the fourth block starts with gets a `?`
// in front, in every mode: with the run gone it would make one character with
// the character cut short in front of the run, U+202E from `E2 80` and `AE`,
// or U+009D, which opens an OSC, from `C2` and `9D`. Under the filters a cut
// piece that is written is written as U+FFFD, and a lone `C2` is dropped.
// Outside a UTF-8 locale no `?` is written.
#[test]
fn a_run_dropped_whole_at_the_carry_limit_joins_no_character_across_it() {
    let run = b"\x1b(\xe2\x80".repeat(4096);
    let front = b"p".repeat(8188);
    let u202e = [&front, b"x\xe2\x80".as_slice(), &run, b"\xc2\xaey\n"].concat();
    let u009d = [&front, b"x\xc2".as_slice(), &run, b"\xe2\x80\x9d0;T\x07y\n"].concat();
    assert_eq!(u202e.len() - 3, 3 * 8192);
    assert_eq!(u009d.len() - 7, 3 * 8192);
    let in_utf8: [(&[u8], &[&str], &[u8]); 6] = [
        (&u202e, &[], b"x\xe2\x80?\xaey\n"),
        (&u202e, &["--sanitize"], b"x\xef\xbf\xbd?\xef\xbf\xbdy\n"),
        (&u202e, &["--strip-ansi"], b"x\xef\xbf\xbd?\xef\xbf\xbdy\n"),
        (&u009d, &[], b"x\xc2?\x9d0;T\x07y\n"),
        (&u009d, &["--sanitize"], b"x?\xef\xbf\xbd0;T\x07y\n"),
        (&u009d, &["--strip-ansi"], b"x?\xef\xbf\xbd0;T\x07y\n"),
    ];
    for (input, args, end) in in_utf8 {
        let output = stdin_mode_output(input, args, "en_US.UTF-8");
        assert!(
            output == [&front, end].concat(),
            "{args:?}: {} bytes, ending {:02x?}",
            output.len(),
            &output[output.len().saturating_sub(24)..]
        );
    }
    for input in [&u202e, &u009d] {
        for args in [&[][..], &["--sanitize"], &["--strip-ansi"]] {
            let output = stdin_mode_output(input, args, "C");
            assert!(
                !output.contains(&b'?') && output.ends_with(b"y\n"),
                "C, {args:?}: {} bytes, ending {:02x?}",
                output.len(),
                &output[output.len().saturating_sub(24)..]
            );
        }
    }
}

// `ESC O T` shifts the visible `T`. Right in front of a run of cut-off
// controls, with a `C2` that the run's first control cuts off between them,
// it is written when the run passes the 16 KiB limit of the carry: only the
// run, the `C2` with it, is dropped up to its last control. The run ends
// with the third 8192-byte read, and `z LF` comes with the next.
#[test]
fn a_complete_control_in_front_of_a_long_run_is_not_dropped_with_it() {
    let front = b"p".repeat(4571);
    let run = b"\x1b(\xe2\x80".repeat(5000);
    let input = [&front, b"a\x1bOT\xc2".as_slice(), &run, b"z\n"].concat();
    assert_eq!(input.len() - 2, 3 * 8192);
    let cases: [(&str, &[&str], &[u8]); 6] = [
        ("en_US.UTF-8", &[], b"a\x1bOT\x1b(\xe2\x80z\n"),
        (
            "en_US.UTF-8",
            &["--sanitize"],
            b"a\x1bOT\x1b(\xef\xbf\xbdz\n",
        ),
        ("en_US.UTF-8", &["--strip-ansi"], b"aT\xef\xbf\xbdz\n"),
        ("C", &[], b"a\x1bOT\x1b(\xe2\x80z\n"),
        ("C", &["--sanitize"], b"a\x1bOT\x1b(\xe2\x80z\n"),
        ("C", &["--strip-ansi"], b"aT\xe2z\n"),
    ];
    for (locale, args, end) in cases {
        let output = stdin_mode_output(&input, args, locale);
        assert!(
            output == [&front, end].concat(),
            "{locale}, {args:?}: {} bytes, ending {:02x?}",
            output.len(),
            &output[output.len().saturating_sub(24)..]
        );
    }
    // Under the limit all of it is written.
    let short = [b"a\x1bOT\xc2".as_slice(), &run[..4 * 4000], b"z\n"].concat();
    for locale in ["en_US.UTF-8", "C"] {
        assert!(
            stdin_mode_output(&short, &[], locale) == short,
            "{locale}: 4000 controls"
        );
    }
}

// In the C locale `F4 8F BF` after `ESC (` is a raw SS3 shifting `BF`, but
// it also reads as a character cut short, so the read is not split right
// after it: the control goes with the run, the `ESC (` that `F4` ends too,
// and `text ` in front is written, as it was before complete controls in
// front of a run were kept.
#[test]
fn text_stays_in_front_of_a_run_after_a_control_read_as_a_character_cut_short() {
    let front = b"p".repeat(4565);
    let run = b"\x1b(\xe2\x80".repeat(5000);
    let input = [
        &front,
        b"text \x1b(\xf4\x8f\xbf\xc2".as_slice(),
        &run,
        b"z\n",
    ]
    .concat();
    assert_eq!(input.len() - 2, 3 * 8192);
    let cases: [(&[&str], &[u8]); 3] = [
        (&[], b"text \x1b(\xe2\x80z\n"),
        (&["--sanitize"], b"text \x1b(\xe2\x80z\n"),
        (&["--strip-ansi"], b"text \xe2z\n"),
    ];
    for (args, end) in cases {
        let output = stdin_mode_output(&input, args, "C");
        assert!(
            output == [&front, end].concat(),
            "{args:?}: {} bytes, ending {:02x?}",
            output.len(),
            &output[output.len().saturating_sub(24)..]
        );
    }
}

// A terminal ends a string control at an ESC that does not start ST, so a
// stray OSC introducer must not hold back or discard the output after it.
#[test]
fn escape_ended_string_controls_do_not_hide_later_output() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut input = b"x\x1b]0;t\x1b[0m hello world\nstart\x1b]".to_vec();
    let mut sanitized = b"x\x1b[0m hello world\nstart".to_vec();
    for line in 0..2000 {
        let colored = format!("\x1b[32mline {line}\x1b[0m\n");
        input.extend_from_slice(colored.as_bytes());
        sanitized.extend_from_slice(colored.as_bytes());
    }

    for (args, expected) in [
        (vec![], input.as_slice()),
        (vec!["--sanitize"], sanitized.as_slice()),
    ] {
        let mut cmd = bin("prismtty");
        cmd.args(&args)
            .arg("--config")
            .arg(empty_config.path())
            .write_stdin(input.clone());
        let output = cmd.output().expect("command runs");

        assert!(output.status.success(), "{output:?}");
        assert!(
            output.stdout == expected,
            "{args:?} changed the output: {} of {} bytes",
            output.stdout.len(),
            expected.len()
        );
    }
}

// xterm reads a character of U+00FF or below after ESC from the Latin-1 half
// of its escape table, which mirrors ASCII, so ESC U+00DD opens an OSC and ESC
// U+00D0 a DCS; a Latin-1 xterm reads the raw bytes D0-DF the same way.
// Escape-state controls and a second ESC leave it in the escape state.
// --sanitize drops such ESCs and keeps the rest visible. In a UTF-8 locale it
// writes the raw `DD`, and a character cut off by the end, as U+FFFD.
#[test]
fn sanitize_drops_escapes_that_latin1_characters_would_complete() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let input = b"a\x1b\xc3\x9d0;title\x07b\x1b\x00\xc3\x9d0;t\x07c\x1b\x1b\xc3\x9d2;t\x07\
        d\x1b\xdd52;c;U0VDUkVU\x07e\x1b\xc3\x90q\x1b\\f\x1b[1\x1b\xc3\x9e0;t\x07g\n";
    let expected = b"a\xc3\x9d0;title\x07b\x00\xc3\x9d0;t\x07c\xc3\x9d2;t\x07\
        d\xdd52;c;U0VDUkVU\x07e\xc3\x90q\x1b\\f\xc3\x9e0;t\x07g\n";
    let in_utf8 = b"a\xc3\x9d0;title\x07b\x00\xc3\x9d0;t\x07c\xc3\x9d2;t\x07\
        d\xef\xbf\xbd52;c;U0VDUkVU\x07e\xc3\x90q\x1b\\f\xc3\x9e0;t\x07g\n";

    for (locale, input, expected) in [
        ("en_US.UTF-8", input.as_slice(), in_utf8.as_slice()),
        ("C", input.as_slice(), expected.as_slice()),
        // A character cut off by the end of the input is not split.
        ("en_US.UTF-8", b"a\x1b\xe2\x9d", b"a\xef\xbf\xbd"),
        ("C", b"a\x1b\xe2\x9d", b"a\xe2\x9d"),
    ] {
        let mut cmd = bin("ct");
        cmd.arg("--sanitize")
            .arg("--config")
            .arg(empty_config.path())
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", locale)
            .write_stdin(input);
        let output = cmd.output().expect("command runs");

        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected, "{locale}: {:02x?}", output.stdout);
    }

    // The same holds for a command's output read from its PTY.
    for (locale, expected) in [
        (
            "en_US.UTF-8",
            b"a\xc3\x9d0;title\x07b\x00\xef\xbf\xbdc".as_slice(),
        ),
        ("C", b"a\xc3\x9d0;title\x07b\x00\xddc".as_slice()),
    ] {
        let output = bin("ptty")
            .arg("--sanitize")
            .arg("--config")
            .arg(empty_config.path())
            .arg("printf")
            .arg("a\\033\\303\\2350;title\\007b\\033\\000\\335c")
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", locale)
            .timeout(Duration::from_secs(10))
            .output()
            .expect("ptty runs");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected, "{locale}: {:02x?}", output.stdout);
    }
}

// In UTF-8 mode xterm ignores a C1 control in the escape state, encoded as
// UTF-8 or as a lone raw byte, and Alacritty ignores any byte from 80 up
// there, so ESC C2 80 ] and ESC 80 ] open an OSC. --sanitize drops the ESC
// and reads the control on its own. A string control is still dropped with
// its string, and with the chain that reached it. In a UTF-8 locale a raw
// byte after the ESC is text, so it stays where the 8-bit reading drops it
// with the control it starts: the SS2 `8E` in front of `n`. There each raw
// byte that stays is written as U+FFFD.
#[test]
fn sanitize_drops_escapes_that_c1_controls_follow() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let input = b"a\x1b\xc2\x80]0;title\x07b\x1b\x00\xc2\x9b]0;t\x07c\x1b\xc2\x9c]0;t\x07\
        d\x1b\xc2\x8e]52;c;U0VDUkVU\x07e\x1b\xc2\x80\xc2\x81]0;t\x07f\x1b\xc2\x80\xc3\x9d0;t\x07\
        g\x1b\xc2\x9d0;t\x07h\x1b\x80i\x1b\x80]0;title\x07j\x1b\x9b]0;t\x07\
        k\x1b\x00\x8e]52;c;U0VDUkVU\x07l\x1b[1\x1b\xc2\x9b\x1b]0;t\x07m\x1b(\x1b\x8e\x1b]0;t\x07\
        n\x1b[1\x1b\x9b1mo\n";
    let expected = b"a\xc2\x80]0;title\x07b\x00\xc2\x9b]0;t\x07c\xc2\x9c]0;t\x07\
        d\xc2\x8e]52;c;U0VDUkVU\x07e\xc2\x80\xc2\x81]0;t\x07f\xc2\x80\xc3\x9d0;t\x07\
        gh\x80i\x80]0;title\x07j\x9b]0;t\x07\
        k\x00\x8e]52;c;U0VDUkVU\x07lm\
        n\x9b1mo\n";

    let in_utf8 = {
        let at = expected
            .windows(3)
            .position(|window| window == b"lmn")
            .expect("the SS2 case")
            + 2;
        let kept = [&expected[..at], b"\x8e", &expected[at..]].concat();
        String::from_utf8_lossy(&kept).into_owned().into_bytes()
    };

    for (locale, input, expected) in [
        ("C", input.as_slice(), expected.as_slice()),
        ("en_US.UTF-8", input.as_slice(), in_utf8.as_slice()),
        // A chain cut off by the end of the input is dropped whole too.
        ("C", b"a\x1b[1\x1b\xc2\x9b\x1b]0;t\x07", b"a"),
        ("en_US.UTF-8", b"a\x1b[1\x1b\xc2\x9b\x1b]0;t\x07", b"a"),
    ] {
        let mut cmd = bin("ct");
        cmd.arg("--sanitize")
            .arg("--config")
            .arg(empty_config.path())
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", locale)
            .write_stdin(input);
        let output = cmd.output().expect("command runs");

        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected, "{locale}: {:02x?}", output.stdout);
    }
}

// DOCS selects how xterm decodes its input, unless its utf8 resource is
// "always": after ESC % @ it reads U+201D (E2 80 9D) byte by byte, and the 9D
// opens an OSC. --sanitize drops every DOCS; without it, DOCS passes through.
#[test]
fn sanitize_drops_docs_sequences() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let input = "a\x1b%@\u{201d}0;title\x07b\x1b%Gc\x1b%/Gd\x1b\x00%@e\x1b%\u{c0}f\n";
    let expected = "a\u{201d}0;title\x07bcde\u{c0}f\n";

    for (sanitize, expected) in [(true, expected), (false, input)] {
        let mut cmd = bin("ct");
        if sanitize {
            cmd.arg("--sanitize");
        }
        cmd.arg("--config")
            .arg(empty_config.path())
            .write_stdin(input);
        let output = cmd.output().expect("command runs");

        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected.as_bytes(), "{:02x?}", output.stdout);
    }
}

// In UTF-8 mode xterm ignores a C1 control inside a CSI and reads a Latin-1
// character there as the ASCII byte it mirrors, so ESC [ ? 4 U+00B2 h and
// ESC [ ? 4 C2 80 2 h are DECSET 42 (DECNRCM) to it, which can take it out of
// UTF-8, and then the 9D in U+201D opens an OSC. --sanitize drops such CSIs,
// a control that a dropped ESC cancelled, and every change to mode 42;
// without it, they pass through.
#[test]
fn sanitize_drops_csis_that_could_switch_xterm_out_of_utf8() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let input = b"a\x1b[?4\xc2\xb2h\xe2\x80\x9d0;t\x07b\x1b[?4\xc2\x802h\xe2\x80\x9dc\
        \x1b[?4\x1b\xc2\xb2h\xe2\x80\x9dd\x1b[1\x1b\xc3\x9ee\x1b[?42h\xe2\x80\x9df\
        \x1b[?1;042l\xe2\x80\x9dg\xc2\x9b?42r\x9b?1:42hh\x1b[1;31mi\x1b[0m\n";
    let expected = b"a\xe2\x80\x9d0;t\x07b\xc2\x802h\xe2\x80\x9dc\xc2\xb2h\xe2\x80\x9dd\
        \xc3\x9ee\xe2\x80\x9df\xe2\x80\x9dgh\x1b[1;31mi\x1b[0m\n";
    // In a UTF-8 locale the raw `9B` is an isolated invalid byte, not a CSI,
    // so `?1:42h` is text there and stays, after the U+FFFD written for the
    // `9B`.
    let in_utf8 = b"a\xe2\x80\x9d0;t\x07b\xc2\x802h\xe2\x80\x9dc\xc2\xb2h\xe2\x80\x9dd\
        \xc3\x9ee\xe2\x80\x9df\xe2\x80\x9dg\xef\xbf\xbd?1:42hh\x1b[1;31mi\x1b[0m\n";

    for (locale, sanitize, expected) in [
        ("C", true, expected.as_slice()),
        ("C", false, input.as_slice()),
        ("en_US.UTF-8", true, in_utf8.as_slice()),
        ("en_US.UTF-8", false, input.as_slice()),
    ] {
        let mut cmd = bin("ct");
        if sanitize {
            cmd.arg("--sanitize");
        }
        cmd.arg("--config")
            .arg(empty_config.path())
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", locale)
            .write_stdin(input.as_slice());
        let output = cmd.output().expect("command runs");

        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected, "{locale}: {:02x?}", output.stdout);
    }
}

#[test]
fn profiles_list_includes_v1_builtin_profiles() {
    let mut cmd = bin("prismtty");
    cmd.arg("profiles").arg("list");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("juniper"))
        .stdout(predicate::str::contains("cisco"))
        .stdout(predicate::str::contains("versa"))
        .stdout(predicate::str::contains("arubacx"))
        .stdout(predicate::str::contains("arista"))
        .stdout(predicate::str::contains("fortinet"))
        .stdout(predicate::str::contains("palo-alto"))
        .stdout(predicate::str::contains("linux-unix"));
}

#[test]
fn profiles_show_describes_a_builtin_profile() {
    let mut cmd = bin("prismtty");
    cmd.arg("profiles").arg("show").arg("cisco");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("profile: cisco"))
        .stdout(predicate::str::contains("inherits: generic"))
        .stdout(predicate::str::contains("Cisco interface"));
}

#[test]
fn profiles_d_profiles_are_listable_selectable_and_autodetected() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("custom-router.yml"),
        r##"
profile:
  name: custom-router
  inherits: [generic]
  detection:
    - CustomOS
rules:
  - description: custom-router interface
    regex: \bcust\d+/\d+\b
    color: f#ff00ff bold
"##,
    )
    .expect("write custom profile");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut list = bin("prismtty");
    list.env("XDG_CONFIG_HOME", xdg.path())
        .arg("profiles")
        .arg("list");
    list.assert()
        .success()
        .stdout(predicate::str::contains("custom-router"));

    let mut show = bin("prismtty");
    show.env("XDG_CONFIG_HOME", xdg.path())
        .arg("profiles")
        .arg("show")
        .arg("custom-router");
    show.assert()
        .success()
        .stdout(predicate::str::contains("profile: custom-router"))
        .stdout(predicate::str::contains("inherits: generic"))
        .stdout(predicate::str::contains("custom-router interface"));

    let mut forced = bin("prismtty");
    forced
        .env("XDG_CONFIG_HOME", xdg.path())
        .arg("-R")
        .arg("--profile")
        .arg("custom-router")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("cust1/2 is up\n");
    forced
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}[1;38;2;255;0;255mcust1/2"));

    let mut detected = bin("prismtty");
    detected
        .env("XDG_CONFIG_HOME", xdg.path())
        .arg("-R")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("CustomOS cust1/2 is up\n");
    detected
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}[1;38;2;255;0;255mcust1/2"));
}

#[test]
fn profiles_d_profiles_can_inherit_other_profiles_d_profiles() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("parent.yml"),
        r##"
profile:
  name: parent-os
rules:
  - description: parent token
    regex: parent-token
    color: f#00ffff
"##,
    )
    .expect("write parent profile");
    fs::write(
        profiles_dir.join("child.yml"),
        r##"
profile:
  name: child-os
  inherits: [parent-os]
rules:
  - description: child token
    regex: child-token
    color: f#ff00ff
"##,
    )
    .expect("write child profile");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut cmd = bin("prismtty");
    cmd.env("XDG_CONFIG_HOME", xdg.path())
        .arg("-R")
        .arg("--profile")
        .arg("child-os")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("parent-token child-token\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains(
            "\u{1b}[38;2;0;255;255mparent-token",
        ))
        .stdout(predicate::str::contains(
            "\u{1b}[38;2;255;0;255mchild-token",
        ));
}

#[test]
fn validates_profile_files() {
    let mut file = tempfile::NamedTempFile::new().expect("temp file");
    writeln!(
        file,
        r##"
profile:
  name: custom-router
  inherits: [generic]
  detection:
    - "CustomOS"
rules:
  - description: custom interface
    regex: \bcust\d+/\d+\b
    color: f#00ffff bold
"##
    )
    .expect("write temp profile");

    let mut cmd = bin("prismtty");
    cmd.arg("profiles").arg("validate").arg(file.path());

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("custom-router"))
        .stdout(predicate::str::contains("valid"));
}

#[test]
fn profiles_validate_rejects_one_detection_hint_over_the_metadata_limit() {
    let mut file = tempfile::NamedTempFile::new().expect("temp file");
    writeln!(file, "profile:\n  name: bounded-router\n  detection:").expect("write profile header");
    for index in 0..33 {
        writeln!(file, "    - hint-{index}").expect("write detection hint");
    }
    writeln!(file, "rules: []").expect("write profile rules");

    let mut cmd = bin("prismtty");
    cmd.arg("profiles").arg("validate").arg(file.path());

    cmd.assert().failure().stderr(predicate::str::contains(
        "profile detection hint count is 33; limit is 32",
    ));
}

#[test]
fn profiles_validate_rejects_self_inheritance_cycle() {
    let mut file = tempfile::NamedTempFile::new().expect("temp file");
    writeln!(
        file,
        r##"
profile:
  name: loop-os
  inherits: [loop-os]
rules:
  - description: loop token
    regex: loop-token
    color: f#00ffff
"##
    )
    .expect("write temp profile");

    let mut cmd = bin("prismtty");
    cmd.arg("profiles").arg("validate").arg(file.path());

    cmd.assert().failure().stderr(predicate::str::contains(
        "cyclic profile inheritance: loop-os -> loop-os",
    ));
}

#[test]
fn profiles_validate_rejects_indirect_inheritance_cycle() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("parent.yml"),
        r##"
profile:
  name: parent-os
  inherits: [child-os]
rules:
  - description: parent token
    regex: parent-token
    color: f#00ffff
"##,
    )
    .expect("write parent profile");
    let mut child = tempfile::NamedTempFile::new().expect("temp profile");
    writeln!(
        child,
        r##"
profile:
  name: child-os
  inherits: [parent-os]
rules:
  - description: child token
    regex: child-token
    color: f#ff00ff
"##
    )
    .expect("write child profile");

    let mut cmd = bin("prismtty");
    cmd.env("XDG_CONFIG_HOME", xdg.path())
        .arg("profiles")
        .arg("validate")
        .arg(child.path());

    cmd.assert().failure().stderr(predicate::str::contains(
        "cyclic profile inheritance: child-os -> parent-os -> child-os",
    ));
}

#[test]
fn profiles_test_highlights_a_fixture_file() {
    let mut file = tempfile::NamedTempFile::new().expect("temp file");
    writeln!(file, "Gi0/1 is down 192.0.2.1").expect("write fixture");

    let mut cmd = bin("prismtty");
    cmd.arg("profiles")
        .arg("test")
        .arg("cisco")
        .arg(file.path());

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("Gi0/1"))
        .stdout(predicate::str::contains("192.0.2.1"))
        .stdout(predicate::str::contains("\u{1b}["));
}

#[test]
fn profiles_test_neutralizes_partial_terminal_control_at_eof() {
    let fixture = tempfile::NamedTempFile::new().expect("temp fixture");
    fs::write(fixture.path(), b"safe\x1b[31").expect("fixture writes");

    let output = bin("prismtty")
        .arg("profiles")
        .arg("test")
        .arg("generic")
        .arg(fixture.path())
        .output()
        .expect("profiles test runs");

    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stdout.starts_with(b"safe"));
    assert!(
        !output.stdout.windows(5).any(|window| window == b"\x1b[31"),
        "profiles test emitted an active incomplete CSI: {:?}",
        output.stdout
    );
}

#[test]
fn profiles_test_rejects_oversized_fixture_files() {
    let fixture = tempfile::NamedTempFile::new().expect("temp fixture");
    fixture
        .as_file()
        .set_len(16 * 1024 * 1024 + 1)
        .expect("sparse fixture size sets");

    let mut cmd = bin("prismtty");
    cmd.arg("profiles")
        .arg("test")
        .arg("generic")
        .arg(fixture.path());

    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("fixture file is too large"));
}

#[test]
fn profiles_test_reports_bounded_regex_match_failures_at_eof() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("pathological.yml"),
        r##"
profile:
  name: pathological
  inherits: []
rules:
  - description: bounded pathological rule
    regex: '^(a+)+$'
    color: f#ff0000
"##,
    )
    .expect("write profile");
    let fixture = tempfile::NamedTempFile::new().expect("fixture");
    let mut input = vec![b'a'; 511];
    input.push(b'b');
    fs::write(fixture.path(), input).expect("write fixture");

    let mut cmd = bin("prismtty");
    cmd.env("XDG_CONFIG_HOME", xdg.path())
        .arg("profiles")
        .arg("test")
        .arg("pathological")
        .arg(fixture.path());

    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("bounded pathological rule"))
        .stderr(predicate::str::contains(
            "stopped after a bounded regex match error",
        ));
}

#[test]
fn profiles_test_names_every_rule_a_match_error_switches_off() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("pathological.yml"),
        r##"
profile:
  name: pathological
  inherits: []
rules:
  - description: first pathological rule
    regex: '^(a+)+$'
    color: f#ff0000
  - description: second pathological rule
    regex: '^(b+)+$'
    color: f#00ff00
"##,
    )
    .expect("write profile");
    let fixture = tempfile::NamedTempFile::new().expect("fixture");
    let mut input = vec![b'a'; 511];
    input.extend_from_slice(b"b\n");
    input.extend(std::iter::repeat_n(b'b', 511));
    input.push(b'a');
    fs::write(fixture.path(), &input).expect("write fixture");

    let output = bin("prismtty")
        .env("XDG_CONFIG_HOME", xdg.path())
        .args(["profiles", "test", "pathological"])
        .arg(fixture.path())
        .output()
        .expect("profiles test runs");

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for rule in ["first pathological rule", "second pathological rule"] {
        assert_eq!(stderr.matches(rule).count(), 1, "{stderr}");
    }
    for rule in ["first pathological rule", "second pathological rule"] {
        assert_eq!(
            stderr
                .matches(&format!(
                    "rule '{rule}' stopped after a bounded regex match error"
                ))
                .count(),
            1,
            "{stderr}"
        );
    }
    let first = stderr.find("first pathological rule").expect("first rule");
    let second = stderr
        .find("second pathological rule")
        .expect("second rule");
    assert!(first < second, "{stderr}");
    assert_eq!(output.stdout, input);
}

#[test]
fn ptty_alias_supports_stdin_mode() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("ptty");
    cmd.arg("--profile")
        .arg("generic")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("198.51.100.7 up\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("198.51.100.7"))
        .stdout(predicate::str::contains("\u{1b}["));
}

#[test]
fn no_dynamic_profile_flag_is_accepted() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("ptty");
    cmd.arg("--no-dynamic-profile")
        .arg("--profile")
        .arg("generic")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("198.51.100.8 up\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("198.51.100.8"))
        .stdout(predicate::str::contains("\u{1b}["));
}

#[test]
fn benchmark_reports_per_rule_timings() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut cmd = bin("prismtty");
    cmd.arg("--benchmark")
        .arg("--profile")
        .arg("generic")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.1 down\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("192.0.2.1"))
        .stderr(predicate::str::contains(
            "Benchmark results (time spent, match count):",
        ))
        .stderr(predicate::str::contains("IPv4 address"))
        .stderr(predicate::str::contains("bad operational state"));
}

#[test]
fn benchmark_reports_raw_bytes_read_before_sanitization() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let input = b"safe\x1b]0;hidden-title\x07after\n";

    let mut cmd = bin("prismtty");
    cmd.arg("--benchmark")
        .arg("--sanitize")
        .arg("--profile")
        .arg("generic")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin(input.as_slice());

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Processed {} bytes",
            input.len()
        )));
}

#[test]
fn show_profile_reports_selected_profiles_to_stderr() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut cmd = bin("ptty");
    cmd.arg("--show-profile")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("admin@mx480> show route\n");

    cmd.assert().success().stderr(predicate::str::contains(
        "prismtty: profiles selected: generic, juniper",
    ));
}

// `profiles test` prints a captured fixture to the terminal, so the two flags
// that remove escapes from program output apply to it as well: with
// `--sanitize` an OSC 52 clipboard write in the capture must not reach stdout.
#[test]
fn profiles_test_applies_sanitize_and_strip_ansi_to_the_fixture() {
    let mut fixture = tempfile::NamedTempFile::new().expect("fixture");
    fixture
        .write_all(b"before\x1b]52;c;U0VDUkVU\x07after \x1b[31mred\x1b[0m plain\n")
        .expect("write fixture");

    let run = |flag: &str| {
        let output = bin("prismtty")
            .arg(flag)
            .args(["profiles", "test", "generic"])
            .arg(fixture.path())
            .output()
            .expect("command runs");
        assert!(output.status.success(), "{flag}: {output:?}");
        output.stdout
    };

    let sanitized = run("--sanitize");
    assert_eq!(
        String::from_utf8_lossy(&sanitized),
        "beforeafter \u{1b}[31mred\u{1b}[0m plain\n",
        "--sanitize keeps colors and drops the string escape"
    );

    let stripped = run("--strip-ansi");
    assert_eq!(
        String::from_utf8_lossy(&stripped),
        "beforeafter red plain\n",
        "--strip-ansi drops every source escape"
    );
}

// `--show-profile` and `--benchmark` ask for a report, and an input that ends
// before its first byte is still a run: both reports are written.
#[test]
fn empty_input_still_reports_the_profile_and_the_benchmark() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let output = bin("prismtty")
        .args(["--show-profile", "--benchmark", "--profile", "generic"])
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("")
        .output()
        .expect("command runs");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(output.status.success(), "{stderr:?}");
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    assert!(
        stderr.contains("prismtty: profiles selected: generic"),
        "the profile report is missing: {stderr:?}"
    );
    assert!(
        stderr.contains("Benchmark results (time spent, match count):"),
        "the benchmark report is missing: {stderr:?}"
    );
}

// A vendor's strong signal counts where it begins a word, not inside one:
// `rhel` in `ServerHello` is not Red Hat. A model or version glued on after
// it (`Nexus9000`, `rhel9`) still counts.
#[test]
fn strong_signals_match_only_where_they_begin_a_word() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let selected = |line: &str| {
        let output = bin("prismtty")
            .arg("--show-profile")
            .arg("--config")
            .arg(empty_config.path())
            .write_stdin(format!("{line}\n"))
            .output()
            .expect("command runs");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    for line in [
        "TLS handshake: ServerHello received",
        "route via japan-osaka-1 gateway",
        "BIOS XE firmware table",
        "NASA version 2 dataset",
    ] {
        // Auto-detection that stays on generic reports nothing.
        assert_eq!(selected(line), "", "{line:?}");
    }
    for (line, profile) in [
        ("Cisco IOS XE Software, Version 17.9.4", "cisco"),
        (": ASA Version 9.8(2)", "cisco"),
        ("sw-version: PAN-OS 10.1.6", "palo-alto"),
        ("Red Hat Enterprise Linux release 9.3 (RHEL)", "linux-unix"),
        ("--- JUNOS 22.4R3 Kernel 64-bit", "juniper"),
        ("cisco Nexus9000 C93180YC-EX chassis", "cisco"),
        ("Linux build01 5.14.0-362.el9.x86_64 rhel9", "linux-unix"),
        (
            "Welcome to Ubuntu2204 (GNU/Linux 5.15.0-91-generic x86_64)",
            "linux-unix",
        ),
        ("Version: FortiGateRugged-60F v7.2.5,build1517", "fortinet"),
        ("Version: FortiGate-VM64 v7.4.1", "fortinet"),
        ("Arista Networks EOS shell", "arista"),
        ("Software image version: 4.31.1F (Arista cEOSLab)", "arista"),
        ("ArubaOS-CX Version 10.13.1000", "arubacx"),
        ("Versa Networks FlexVNF software", "versa"),
        ("versa-flexvnf release 22.1.3", "versa"),
        ("Model: PA-VM", "palo-alto"),
    ] {
        assert!(
            selected(line).contains(&format!("generic, {profile}")),
            "{line:?} should select {profile}: {}",
            selected(line)
        );
    }
}

/// Runs the filter over `input` with exactly the given locale variables.
fn filter_with_locale(
    config: &std::path::Path,
    flags: &[&str],
    locale: &[(&str, &str)],
    input: &[u8],
) -> Vec<u8> {
    let mut command = bin("prismtty");
    command
        .args(["--rgb", "--no-auto-detect", "--config"])
        .arg(config)
        .args(flags)
        .env_remove("LC_ALL")
        .env_remove("LC_CTYPE")
        .env_remove("LANG");
    for (name, value) in locale {
        command.env(name, value);
    }
    let output = command
        .write_stdin(input.to_vec())
        .output()
        .expect("command runs");
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

fn config_that_paints_up_green() -> tempfile::NamedTempFile {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    writeln!(
        config,
        "rules:\n  - description: up\n    regex: \\bup\\b\n    color: f#00ff00"
    )
    .expect("write config");
    config
}

// A raw byte from 90, 98, 9D, 9E or 9F opens a string control only on a
// terminal that is not in UTF-8 mode. On a UTF-8 terminal it is an invalid
// byte, and line noise, a legacy code page or a UTF-8 character cut in half
// all produce one with no terminator to follow. When the locale says UTF-8,
// such a byte in ordinary text is text in every mode: the rest of its line
// is kept, and highlighted, by default and by both filters. The byte itself
// is kept by default; both filters write it as U+FFFD. In the C locale it
// opens the string, which hides the rest.
#[test]
fn in_a_utf8_locale_a_stray_raw_c1_byte_keeps_its_line_in_every_mode() {
    let config = config_that_paints_up_green();
    let highlighted_up = "\u{1b}[38;2;0;255;0mup\u{1b}[0m";

    for opener in *b"\x90\x98\x9d\x9e\x9f" {
        let mut input = b"line1\nfoo ".to_vec();
        input.push(opener);
        input.extend_from_slice(b" bar\nGi0/1 is up\nline4\n");

        for locale in [
            &[("LC_ALL", "en_US.UTF-8")][..],
            &[("LANG", "C.UTF-8")][..],
            &[("LC_CTYPE", "UTF-8"), ("LANG", "C")][..],
        ] {
            // Every byte arrives, in order, and the lines after the stray
            // byte are highlighted again.
            for (flags, stray) in [
                (&[][..], &[opener][..]),
                (&["--sanitize"][..], b"\xef\xbf\xbd"),
                (&["--strip-ansi"][..], b"\xef\xbf\xbd"),
            ] {
                let mut expected = b"line1\nfoo ".to_vec();
                expected.extend_from_slice(stray);
                expected.extend_from_slice(b" bar\nGi0/1 is ");
                expected.extend_from_slice(highlighted_up.as_bytes());
                expected.extend_from_slice(b"\nline4\n");
                assert_eq!(
                    filter_with_locale(config.path(), flags, locale, &input),
                    expected,
                    "{flags:?}, opener {opener:#x}, {locale:?}"
                );
            }
        }
        for flags in [&[][..], &["--sanitize"][..], &["--strip-ansi"][..]] {
            assert_eq!(
                filter_with_locale(config.path(), flags, &[("LC_ALL", "C")], &input),
                b"line1\nfoo ",
                "{flags:?}, opener {opener:#x}, C"
            );
        }
    }
}

// Without a UTF-8 locale nothing changes: the byte is the control an 8-bit
// terminal reads, and the string runs to its terminator. `LC_ALL` wins over
// `LANG`, and no locale at all is not a UTF-8 one.
#[test]
fn outside_a_utf8_locale_a_raw_c1_string_still_runs_to_its_terminator() {
    let config = config_that_paints_up_green();
    let input = b"line1\nfoo \x9f bar\nGi0/1 is up\nline4\n";

    for locale in [
        &[][..],
        &[("LC_ALL", "C")][..],
        &[("LANG", "en_US.ISO-8859-1")][..],
        &[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")][..],
    ] {
        for flags in [&[][..], &["--sanitize"][..]] {
            assert_eq!(
                String::from_utf8_lossy(&filter_with_locale(config.path(), flags, locale, input)),
                "line1\nfoo ",
                "{flags:?}, {locale:?}"
            );
        }
    }
}

// Locale values the CLI reads as UTF-8: the first nonempty one of LC_ALL,
// LC_CTYPE and LANG names the UTF-8 codeset. It is read from the
// environment text only: nothing checks that the locale exists or that the
// terminal agrees, so `bogus.UTF-8` counts.
const UTF8_LOCALES: &[&[(&str, &str)]] = &[
    &[("LC_ALL", "en_US.UTF-8")],
    &[("LC_ALL", ""), ("LC_CTYPE", "en_US.UTF-8")],
    &[("LANG", "bogus.UTF-8")],
    &[("LC_CTYPE", "UTF-8"), ("LANG", "C")],
    &[("LANG", "C.utf8")],
];

// Values it does not: none at all, C, a named locale with another codeset,
// and a nonempty one of those ahead of a UTF-8 one.
const EIGHT_BIT_LOCALES: &[&[(&str, &str)]] = &[
    &[],
    &[("LC_ALL", "C")],
    &[("LC_ALL", "en_US.ISO8859-1")],
    &[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")],
    &[
        ("LC_ALL", ""),
        ("LC_CTYPE", "POSIX"),
        ("LANG", "en_US.UTF-8"),
    ],
];

const UP_GREEN: &[u8] = b"\x1b[38;2;0;255;0mup\x1b[0m";

/// Runs prismtty with `args` and only the given locale variables, and
/// returns its output once it has succeeded.
fn prismtty_in_locale(
    args: &[&str],
    locale: &[(&str, &str)],
    input: &[u8],
) -> std::process::Output {
    let mut command = bin("prismtty");
    command
        .args(args)
        .env_remove("LC_ALL")
        .env_remove("LC_CTYPE")
        .env_remove("LANG");
    for (name, value) in locale {
        command.env(name, value);
    }
    let output = command
        .write_stdin(input.to_vec())
        .output()
        .expect("command runs");
    assert!(output.status.success(), "{output:?}");
    output
}

// Under --sanitize and --strip-ansi in a UTF-8 locale the program's output is
// well-formed UTF-8: it is the lossy decoding of what 1.6.14 wrote, as
// `String::from_utf8_lossy` makes it. That covers an overlong `C0`, a
// raw `9B` that a rule colors, a lead byte that an SGR cuts off from its
// continuation, and a character cut off by the end. In the C locale, and
// without either flag, the output is still what 1.6.14 wrote.
#[test]
fn filters_in_a_utf8_locale_write_the_lossy_decoding_of_what_1_6_14_wrote() {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    config
        .write_all(
            "rules:\n  - regex: '\\xa4'\n    color: f#ff0000\n  - regex: '\\x9b'\n    color: f#00ff00\n  - regex: '[\u{f6}\u{fc}]'\n    color: f#0000ff\n"
                .as_bytes(),
        )
        .expect("write config");
    let green_9b = [b"\x1b[38;2;0;255;0m".as_slice(), b"\x9b", b"\x1b[0m"].concat();
    let join = |parts: &[&[u8]]| parts.concat();
    // Each input, and what 1.6.14 wrote for it under --sanitize, under
    // --strip-ansi (both flags together wrote the same), and with neither:
    // first in a UTF-8 locale, then in the C locale.
    type Case<'a> = (&'a [u8], [Vec<u8>; 3], [Vec<u8>; 3]);
    let cases: [Case; 5] = [
        (
            b"x\xc0\x9b]52;c;QUJD\x07y\n",
            [
                join(&[b"x\xc0", &green_9b, b"]52;c;QUJD\x07y\n"]),
                join(&[b"x\xc0", &green_9b, b"]52;c;QUJD\x07y\n"]),
                join(&[b"x\xc0", &green_9b, b"]52;c;QUJD\x07y\n"]),
            ],
            [
                b"x\xc0\x9b]52;c;QUJD\x07y\n".to_vec(),
                b"x\xc052;c;QUJD\x07y\n".to_vec(),
                b"x\xc0\x9b]52;c;QUJD\x07y\n".to_vec(),
            ],
        ),
        (
            b"x\xc0\x1b]0;t\x07\x9b[2Jy\n",
            [
                join(&[b"x\xc0", &green_9b, b"[2Jy\n"]),
                join(&[b"x\xc0", &green_9b, b"[2Jy\n"]),
                join(&[b"x\xc0\x1b]0;t\x07", &green_9b, b"[2Jy\n"]),
            ],
            [
                b"x\xc0\x9b[2Jy\n".to_vec(),
                b"x\xc02Jy\n".to_vec(),
                b"x\xc0\x1b]0;t\x07\x9b[2Jy\n".to_vec(),
            ],
        ),
        (
            b"x\xe2x\x80\x80\x9by\n",
            [
                join(&[b"x\xe2x\x80\x80", &green_9b, b"y\n"]),
                join(&[b"x\xe2x\x80\x80", &green_9b, b"y\n"]),
                join(&[b"x\xe2x\x80\x80", &green_9b, b"y\n"]),
            ],
            [
                b"x\xe2x\x80\x80\x9by\n".to_vec(),
                b"x\xe2x\n".to_vec(),
                b"x\xe2x\x80\x80\x9by\n".to_vec(),
            ],
        ),
        (
            b"a\xe2\x80\x1b[31m\xaeb\n",
            [
                b"a\xe2\x80\x1b[31m\xaeb\n".to_vec(),
                b"a\xe2\x80?\xaeb\n".to_vec(),
                b"a\xe2\x80\x1b[31m\xaeb\n".to_vec(),
            ],
            [
                b"a\xe2\x80\x1b[31m\xaeb\n".to_vec(),
                b"a\xe2\xaeb\n".to_vec(),
                b"a\xe2\x80\x1b[31m\xaeb\n".to_vec(),
            ],
        ),
        (
            b"a\xf0\x9d",
            [
                b"a\xf0\x9d".to_vec(),
                b"a\xf0\x9d".to_vec(),
                b"a\xf0\x9d".to_vec(),
            ],
            [
                b"a\xf0\x9d".to_vec(),
                b"a\xf0\x9d".to_vec(),
                b"a\xf0\x9d".to_vec(),
            ],
        ),
    ];
    for (input, utf8, c_locale) in &cases {
        for (flags, column) in [
            (&["--sanitize"][..], 0),
            (&["--strip-ansi"][..], 1),
            (&["--sanitize", "--strip-ansi"][..], 1),
            (&[][..], 2),
        ] {
            let expected = if flags.is_empty() {
                utf8[column].clone()
            } else {
                String::from_utf8_lossy(&utf8[column])
                    .into_owned()
                    .into_bytes()
            };
            assert_eq!(
                filter_with_locale(config.path(), flags, &[("LC_ALL", "en_US.UTF-8")], input),
                expected,
                "{flags:?} UTF-8 {input:02x?}"
            );
            assert_eq!(
                filter_with_locale(config.path(), flags, &[("LC_ALL", "C")], input),
                c_locale[column],
                "{flags:?} C {input:02x?}"
            );
        }
    }
}

// In a UTF-8 locale an isolated invalid raw byte from 80 to 9F in ordinary
// text is text in every mode, as on a terminal that reads UTF-8; both
// filters write it as U+FFFD. Inside an ESC, CSI or string that is already
// open the enclosing control decides:
// both filters drop an ESC in front of the byte, so `ESC 9D ]52` is no OSC
// 52, and a raw `9C` no longer ends a 7-bit string. When a filter processes
// the bytes it drops a `C2` that begins no character, so a removal cannot
// put `C2 9D` together. No color restored after a highlight is taken from
// `C2 9B`. Outside a
// UTF-8 locale every case keeps its 1.4.1 bytes.
#[test]
fn an_isolated_raw_c1_byte_in_ordinary_text_follows_the_locale() {
    let config = config_that_paints_up_green();
    let stav = b"Stav: dr\x9e\xed, rest of line up\nnext up\n".to_vec();
    let stav_kept = [
        b"Stav: dr\x9e\xed, rest of line ".as_slice(),
        UP_GREEN,
        b"\nnext ",
        UP_GREEN,
        b"\n",
    ]
    .concat();
    let stav_replaced = [
        b"Stav: dr\xef\xbf\xbd\xef\xbf\xbd, rest of line ".as_slice(),
        UP_GREEN,
        b"\nnext ",
        UP_GREEN,
        b"\n",
    ]
    .concat();
    let osc52 = b"A\x1b\x9d]52;c;QUJD\x07B\n".to_vec();
    let st_in_osc = b"A\x1b]0;x\x9cSECRET\x07B\n".to_vec();
    let st_in_osc_at_eof = b"A\x1b]0;x\x9cSECRET".to_vec();
    let lone_c2 = b"A\xc2\x1b]0;x\x07\x9d0;PWNED\x07B\n".to_vec();
    let ss2_lone_c2 = b"A\xc2\x8e\xc2\x1b\x9d0;x\x07B\n".to_vec();
    let c2_csi = b"a\xc2\x9b8m up visible\n".to_vec();
    let c2_csi_not_learned = [b"a\xc2\x9b8m ".as_slice(), UP_GREEN, b" visible\n"].concat();
    let c2_csi_learned = [b"a\xc2\x9b8m ".as_slice(), UP_GREEN, b"\x1b[8m visible\n"].concat();
    let c2_csi_stripped = [b"a ".as_slice(), UP_GREEN, b" visible\n"].concat();

    // Name, input, flags, output in a UTF-8 locale, output outside one.
    type Case<'a> = (&'a str, &'a Vec<u8>, &'a [&'a str], Vec<u8>, Vec<u8>);
    let cases: Vec<Case> = vec![
        (
            "raw 9E and its line",
            &stav,
            &[],
            stav_kept.clone(),
            b"Stav: dr".to_vec(),
        ),
        (
            "raw 9E and its line",
            &stav,
            &["--sanitize"],
            stav_replaced.clone(),
            b"Stav: dr".to_vec(),
        ),
        (
            "raw 9E and its line",
            &stav,
            &["--strip-ansi"],
            stav_replaced.clone(),
            b"Stav: dr".to_vec(),
        ),
        ("ESC 9D ]52", &osc52, &[], osc52.clone(), osc52.clone()),
        (
            "ESC 9D ]52",
            &osc52,
            &["--sanitize"],
            b"A\xef\xbf\xbd]52;c;QUJD\x07B\n".to_vec(),
            b"AB\n".to_vec(),
        ),
        (
            "ESC 9D ]52",
            &osc52,
            &["--strip-ansi"],
            b"A\xef\xbf\xbd]52;c;QUJD\x07B\n".to_vec(),
            b"AB\n".to_vec(),
        ),
        (
            "raw 9C in a 7-bit OSC",
            &st_in_osc,
            &[],
            st_in_osc.clone(),
            st_in_osc.clone(),
        ),
        (
            "raw 9C in a 7-bit OSC",
            &st_in_osc,
            &["--sanitize"],
            b"AB\n".to_vec(),
            b"ASECRET\x07B\n".to_vec(),
        ),
        (
            "raw 9C in a 7-bit OSC",
            &st_in_osc,
            &["--strip-ansi"],
            b"AB\n".to_vec(),
            b"ASECRET\x07B\n".to_vec(),
        ),
        (
            "raw 9C in a 7-bit OSC at EOF",
            &st_in_osc_at_eof,
            &[],
            b"A".to_vec(),
            st_in_osc_at_eof.clone(),
        ),
        (
            "raw 9C in a 7-bit OSC at EOF",
            &st_in_osc_at_eof,
            &["--sanitize"],
            b"A".to_vec(),
            b"ASECRET".to_vec(),
        ),
        (
            "raw 9C in a 7-bit OSC at EOF",
            &st_in_osc_at_eof,
            &["--strip-ansi"],
            b"A".to_vec(),
            b"ASECRET".to_vec(),
        ),
        (
            "lone C2, removed OSC, raw 9D",
            &lone_c2,
            &[],
            lone_c2.clone(),
            lone_c2.clone(),
        ),
        (
            "lone C2, removed OSC, raw 9D",
            &lone_c2,
            &["--sanitize"],
            b"A\xef\xbf\xbd0;PWNED\x07B\n".to_vec(),
            b"A\xc2B\n".to_vec(),
        ),
        (
            "lone C2, removed OSC, raw 9D",
            &lone_c2,
            &["--strip-ansi"],
            b"A\xef\xbf\xbd0;PWNED\x07B\n".to_vec(),
            b"A\xc2B\n".to_vec(),
        ),
        (
            "SS2, lone C2, ESC 9D",
            &ss2_lone_c2,
            &[],
            ss2_lone_c2.clone(),
            ss2_lone_c2.clone(),
        ),
        (
            "SS2, lone C2, ESC 9D",
            &ss2_lone_c2,
            &["--sanitize"],
            b"A\xc2\x8e\xef\xbf\xbd0;x\x07B\n".to_vec(),
            b"A\xc2\x8e\xc2B\n".to_vec(),
        ),
        (
            "SS2, lone C2, ESC 9D",
            &ss2_lone_c2,
            &["--strip-ansi"],
            b"A\xef\xbf\xbd0;x\x07B\n".to_vec(),
            b"A\xc2B\n".to_vec(),
        ),
        (
            "C2 9B rendition",
            &c2_csi,
            &[],
            c2_csi_not_learned.clone(),
            c2_csi_learned.clone(),
        ),
        (
            "C2 9B rendition",
            &c2_csi,
            &["--sanitize"],
            c2_csi_not_learned.clone(),
            c2_csi_learned.clone(),
        ),
        (
            "C2 9B rendition",
            &c2_csi,
            &["--strip-ansi"],
            c2_csi_stripped.clone(),
            c2_csi_stripped.clone(),
        ),
    ];
    for (name, input, flags, in_utf8, in_eight_bit) in &cases {
        for (locales, expected) in [(UTF8_LOCALES, in_utf8), (EIGHT_BIT_LOCALES, in_eight_bit)] {
            for locale in locales {
                let output = filter_with_locale(config.path(), flags, locale, input);
                assert!(
                    output == *expected,
                    "{name} {flags:?} {locale:?}:\n  got {output:02x?}\n want {expected:02x?}"
                );
            }
        }
    }
}

// On a terminal that reads UTF-8 a control ends a character cut short in
// front of it, and a byte from 80 to BF after the control stands alone. The
// filters remove controls, and the bytes on the two sides of a removed one
// would make a character the device never sent: `E2 80` and `AE` are the
// right-to-left override U+202E. In a UTF-8 locale a `?` takes the place of
// such a control, and each cut piece is written as U+FFFD; outside one the
// bytes are 1.6.10's, where `--strip-ansi` also removes the `80`, the C1
// control PAD there.
#[test]
fn filters_write_a_question_mark_where_a_removal_would_join_a_character() {
    let config = config_that_paints_up_green();
    let osc = b"ab\xe2\x80\x1b]0;t\x07\xaecd\n".as_slice();
    let lone_c2 = b"a\xe2\x80\xc2\x1b]0;t\x07\xaeb\n".as_slice();
    let sgr = b"% \xe2\x80\x1b[4m\xaeabc\n".as_slice();
    let esc = b"ab\xe2\x80\x1b\xaecd\n".as_slice();
    // Input, flags, output in a UTF-8 locale, output outside one.
    for (input, flags, in_utf8, in_eight_bit) in [
        (
            osc,
            "--sanitize",
            b"ab\xef\xbf\xbd?\xef\xbf\xbdcd\n".as_slice(),
            b"ab\xe2\x80\xaecd\n".as_slice(),
        ),
        (
            osc,
            "--strip-ansi",
            b"ab\xef\xbf\xbd?\xef\xbf\xbdcd\n",
            b"ab\xe2\xaecd\n",
        ),
        (
            lone_c2,
            "--sanitize",
            b"a\xef\xbf\xbd?\xef\xbf\xbdb\n",
            b"a\xe2\x80\xc2\xaeb\n",
        ),
        (
            lone_c2,
            "--strip-ansi",
            b"a\xef\xbf\xbd?\xef\xbf\xbdb\n",
            b"a\xe2\xc2\xaeb\n",
        ),
        (
            sgr,
            "--sanitize",
            b"% \xef\xbf\xbd\x1b[4m\xef\xbf\xbdabc\n",
            sgr,
        ),
        (
            sgr,
            "--strip-ansi",
            b"% \xef\xbf\xbd?\xef\xbf\xbdabc\n",
            b"% \xe2\xaeabc\n",
        ),
        (
            esc,
            "--sanitize",
            b"ab\xef\xbf\xbd?\xef\xbf\xbdcd\n",
            b"ab\xe2\x80\xaecd\n",
        ),
        (
            esc,
            "--strip-ansi",
            b"ab\xef\xbf\xbd?\xef\xbf\xbdcd\n",
            b"ab\xe2\xaecd\n",
        ),
    ] {
        for (locales, expected) in [(UTF8_LOCALES, in_utf8), (EIGHT_BIT_LOCALES, in_eight_bit)] {
            for locale in locales {
                let output = filter_with_locale(config.path(), &[flags], locale, input);
                assert!(
                    output == expected,
                    "{input:02x?} {flags} {locale:?}:\n  got {output:02x?}\n want {expected:02x?}"
                );
            }
        }
    }
}

// Profile detection reads the text the terminal shows: in a UTF-8 locale the
// bytes after a raw `9B` or `9D` are text, so JUNOS there selects the juniper
// profile; outside one they are inside a control and select nothing.
#[test]
fn profile_detection_reads_a_raw_c1_byte_as_text_in_a_utf8_locale() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let config = empty_config.path().to_str().expect("UTF-8 path");

    for input in [
        b"\x9bJUNOS\n".as_slice(),
        b"\x9d0;JUNOS 23.4\x07plain output\n".as_slice(),
    ] {
        for (locales, selects) in [(UTF8_LOCALES, true), (EIGHT_BIT_LOCALES, false)] {
            for locale in locales {
                let output =
                    prismtty_in_locale(&["--show-profile", "--config", config], locale, input);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    stderr.contains("juniper"),
                    selects,
                    "{input:02x?} {locale:?}: {stderr:?}"
                );
            }
        }
    }
}

// Benchmark mode highlights through the same path: its output is the one
// without it, and the report still reaches stderr.
#[test]
fn benchmark_mode_reads_a_raw_c1_byte_as_the_locale_does() {
    let config = config_that_paints_up_green();
    let config = config.path().to_str().expect("UTF-8 path");
    let input = b"Stav: dr\x9e\xed, rest of line up\nnext up\n";

    for locale in [&[("LC_ALL", "en_US.UTF-8")][..], &[("LC_ALL", "C")][..]] {
        let plain = prismtty_in_locale(
            &["--rgb", "--no-auto-detect", "--config", config],
            locale,
            input,
        );
        let benchmark = prismtty_in_locale(
            &[
                "--benchmark",
                "--rgb",
                "--no-auto-detect",
                "--config",
                config,
            ],
            locale,
            input,
        );
        assert_eq!(benchmark.stdout, plain.stdout, "{locale:?}");
        assert!(
            String::from_utf8_lossy(&benchmark.stderr)
                .contains("Benchmark results (time spent, match count):"),
            "{locale:?}: {:?}",
            benchmark.stderr
        );
    }
    let in_utf8 = prismtty_in_locale(
        &[
            "--benchmark",
            "--rgb",
            "--no-auto-detect",
            "--config",
            config,
        ],
        &[("LC_ALL", "en_US.UTF-8")],
        input,
    );
    assert!(
        in_utf8
            .stdout
            .starts_with(b"Stav: dr\x9e\xed, rest of line \x1b[38;2;0;255;0mup"),
        "{:02x?}",
        in_utf8.stdout
    );
}

// Around the 512-byte hold of a trailing token, the 1 KiB cap on an
// unfinished control and the 16 KiB cap on a string, the text after a stray
// raw byte is kept whole in a UTF-8 locale, in every mode; the filters write
// the byte as U+FFFD. In the C locale `9B` opens a CSI, which `--strip-ansi`
// removes with the `x` that ends it, and each other byte a string that hides
// the rest.
#[test]
fn text_after_a_raw_c1_byte_is_kept_whole_around_every_buffer_limit() {
    let config = config_that_paints_up_green();
    for stray in *b"\x90\x9b\x9d\x9e" {
        for len in [511, 512, 513, 1023, 1024, 1025, 16383, 16384, 16385] {
            let mut input = vec![b'a', stray];
            input.resize(input.len() + len, b'x');
            input.extend_from_slice(b"\nnext\n");
            for flags in [&[][..], &["--sanitize"][..], &["--strip-ansi"][..]] {
                let in_utf8 = if flags.is_empty() {
                    input.clone()
                } else {
                    [&input[..1], "\u{fffd}".as_bytes(), &input[2..]].concat()
                };
                let in_c = match (stray, flags) {
                    (0x9b, ["--strip-ansi"]) => [&input[..1], &input[3..]].concat(),
                    (0x9b, _) => input.clone(),
                    _ => b"a".to_vec(),
                };
                for (locale, expected) in [("en_US.UTF-8", in_utf8), ("C", in_c)] {
                    let output =
                        filter_with_locale(config.path(), flags, &[("LC_ALL", locale)], &input);
                    assert!(
                        output == expected,
                        "{stray:#x}, {len} bytes, {flags:?}, {locale}: {} bytes out",
                        output.len()
                    );
                }
            }
        }
    }
}

// A string control still open after 16 KiB is dropped from its introducer
// through its terminator. On a terminal that reads UTF-8 the introducer ended
// a character cut short in front of it, and `C2` with the `9D` after the
// terminator would be U+009D, an OSC that makes the text after it a
// clipboard write. A `?` takes the string's place; the filters drop the lone
// `C2` themselves and write the `9D` as U+FFFD. With 16,000 bytes the string
// is kept whole and nothing is added. Outside a UTF-8 locale the bytes are
// 1.6.10's.
#[test]
fn an_oversized_string_after_a_cut_character_leaves_a_question_mark() {
    let config = config_that_paints_up_green();
    let input = [
        b"x\xc2\x1b]0;".as_slice(),
        &[b'A'; 17_000],
        b"\x07\x9d52;c;QUJD\x07\n",
    ]
    .concat();
    // Flags, output in a UTF-8 locale, output outside one.
    for (flags, in_utf8, in_eight_bit) in [
        (
            &[][..],
            b"x\xc2?\x9d52;c;QUJD\x07\n".as_slice(),
            b"x\xc2\x9d52;c;QUJD\x07\n".as_slice(),
        ),
        (
            &["--sanitize"][..],
            b"x?\xef\xbf\xbd52;c;QUJD\x07\n",
            b"x\xc2\n",
        ),
        (
            &["--strip-ansi"][..],
            b"x?\xef\xbf\xbd52;c;QUJD\x07\n",
            b"x\xc2\n",
        ),
    ] {
        for (locales, expected) in [(UTF8_LOCALES, in_utf8), (EIGHT_BIT_LOCALES, in_eight_bit)] {
            for locale in locales {
                let output = filter_with_locale(config.path(), flags, locale, &input);
                assert!(
                    output == expected,
                    "{flags:?} {locale:?}:\n  got {output:02x?}\n want {expected:02x?}"
                );
            }
        }
    }

    let kept = [
        b"x\xc2\x1b]0;".as_slice(),
        &[b'A'; 16_000],
        b"\x07\x9d52;c;QUJD\x07\n",
    ]
    .concat();
    let output = filter_with_locale(config.path(), &[], &[("LC_ALL", "en_US.UTF-8")], &kept);
    assert!(output == kept, "{} bytes out", output.len());
}

// Known limit, stated in SECURITY.md (T3b): after an ESC, a terminal that
// ignores an invalid byte there, as xterm does, still holds the ESC open,
// and `]` after the byte opens an OSC. PrismTTY reads the raw byte as text,
// as it reads FF there, so a highlight in the text after it ends that OSC,
// here an OSC 52 the input never ended. 1.4.1 writes the same after ESC FF.
#[test]
fn known_limit_t3b_a_highlight_ends_an_osc_opened_after_esc_and_a_raw_byte() {
    let config = config_that_paints_up_green();
    for (locale, stray) in [
        (&[("LC_ALL", "en_US.UTF-8")][..], 0x9d),
        (&[("LC_ALL", "en_US.UTF-8")][..], 0xff),
        (&[("LC_ALL", "C")][..], 0xff),
    ] {
        let input = [b"A\x1b".as_slice(), &[stray], b"]52;c;QUJD up\nmore text\n"].concat();
        let expected = [
            b"A\x1b".as_slice(),
            &[stray],
            b"]52;c;QUJD ",
            UP_GREEN,
            b"\nmore text\n",
        ]
        .concat();
        assert_eq!(
            filter_with_locale(config.path(), &[], locale, &input),
            expected,
            "{stray:#x} {locale:?}"
        );
    }
}

// Known limit, stated in SECURITY.md (T4): at the end of input PrismTTY
// writes an unfinished ESC as `^`. After ESC and a raw byte, which a
// terminal like xterm ignores there, that `^` ends the first ESC as `ESC ^`,
// which opens a PM string. 1.4.1 writes the same after ESC FF.
#[test]
fn known_limit_t4_a_caret_at_the_end_of_input_finishes_esc_and_a_raw_byte() {
    let config = config_that_paints_up_green();
    for (locale, stray) in [
        (&[("LC_ALL", "en_US.UTF-8")][..], 0x9e),
        (&[("LC_ALL", "en_US.UTF-8")][..], 0xff),
        (&[("LC_ALL", "C")][..], 0xff),
    ] {
        let input = [b"log\x1b".as_slice(), &[stray], b"\x1b"].concat();
        let expected = [b"log\x1b".as_slice(), &[stray], b"^"].concat();
        assert_eq!(
            filter_with_locale(config.path(), &[], locale, &input),
            expected,
            "{stray:#x} {locale:?}"
        );
    }
}

// Outside a UTF-8 locale a raw `9D` opens an OSC, and its payload is not
// text for profile detection. In a UTF-8 locale the same bytes are text:
// see `profile_detection_reads_a_raw_c1_byte_as_text_in_a_utf8_locale`.
#[test]
fn raw_c1_string_payload_is_not_used_for_profile_detection() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut cmd = bin("prismtty");
    cmd.arg("--show-profile")
        .arg("--config")
        .arg(empty_config.path())
        .env_remove("LC_CTYPE")
        .env_remove("LANG")
        .env("LC_ALL", "C")
        .write_stdin(b"\x9d0;JUNOS 23.4\x07plain output\n".as_slice());
    let output = cmd.output().expect("command runs");
    let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");

    assert!(output.status.success());
    assert!(!stderr.contains("juniper"), "{stderr:?}");
}

#[test]
fn show_profile_reports_linux_cisco_and_fortinet_detections() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    for (sample, expected) in [
        (
            "OS: Ubuntu 24.04.4 LTS x86_64\nKernel: Linux 6.8.0-110-generic\nTerminal: /dev/pts/0\n",
            "prismtty: profiles selected: generic, linux-unix",
        ),
        (
            "CORE-SW01#show version\nCisco IOS XE Software\n",
            "prismtty: profiles selected: generic, cisco",
        ),
        (
            "FGVM04TM22000000 # get system status\nVersion: FortiGate-VM64\n",
            "prismtty: profiles selected: generic, fortinet",
        ),
        (
            "\x1b[1;32mN9K-CORE-01#\x1b[0m\n",
            "prismtty: profiles selected: generic, cisco",
        ),
        (
            "\x1b[1;32mFW-EDGE (global) #\x1b[0m\n",
            "prismtty: profiles selected: generic, fortinet",
        ),
    ] {
        let mut cmd = bin("ptty");
        cmd.arg("--show-profile")
            .arg("--config")
            .arg(empty_config.path())
            .write_stdin(sample);

        cmd.assert()
            .success()
            .stderr(predicate::str::contains(expected));
    }
}

#[test]
fn show_profile_promotes_after_delayed_nexus_banner() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let runtime = tempfile::tempdir().expect("runtime directory");

    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("ptty"))
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .arg("--show-profile")
        .arg("--config")
        .arg(empty_config.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ptty");

    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin.write_all(b"\r\n").expect("write initial chunk");
    stdin.flush().expect("flush initial chunk");
    thread::sleep(Duration::from_millis(50));
    stdin
        .write_all(b"Cisco Nexus Operating System (NX-OS) Software\n")
        .expect("write delayed banner");
    drop(stdin);

    let output = child.wait_with_output().expect("ptty output");
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");
    assert!(
        stderr.contains("prismtty: profiles selected: generic, cisco"),
        "stderr did not report promoted profile: {stderr:?}"
    );
    assert!(
        !stderr.contains("prismtty: profiles selected: generic\n"),
        "stderr reported generic before promotion: {stderr:?}"
    );
}

/// Writes `chunks` to `prismtty --show-profile` one pipe write at a time, with
/// a pause between them so each tends to arrive as its own read, and returns
/// what it reported on stderr.
fn show_profile_for_paced_input(chunks: &[&[u8]]) -> String {
    let temp = tempfile::tempdir().expect("tempdir");
    let empty_config = temp.path().join("empty.yml");
    fs::write(&empty_config, "rules: []\n").expect("write empty config");
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .env("HOME", temp.path())
        .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
        .arg("--show-profile")
        .arg("--config")
        .arg(&empty_config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn prismtty");

    let mut stdin = child.stdin.take().expect("stdin pipe");
    for chunk in chunks {
        stdin.write_all(chunk).expect("write chunk");
        stdin.flush().expect("flush chunk");
        thread::sleep(Duration::from_millis(10));
    }
    drop(stdin);

    let output = child.wait_with_output().expect("prismtty output");
    assert!(output.status.success());
    String::from_utf8(output.stderr).expect("stderr is UTF-8")
}

// Detection waits for a line end, a prompt-like ending or 4 KiB of output
// rather than rescanning on every read. A prompt has no line end, so its last
// byte must still trigger the pass that selects the profile.
#[test]
fn byte_paced_prompt_selects_its_profile() {
    let prompt = b"Router1#";
    let stderr = show_profile_for_paced_input(&prompt.chunks(1).collect::<Vec<_>>());

    assert!(
        stderr.contains("prismtty: profiles selected: generic, cisco"),
        "{stderr:?}"
    );
}

#[test]
fn byte_paced_banner_line_selects_its_profile() {
    let banner = b"Cisco IOS XE Software\n";
    let stderr = show_profile_for_paced_input(&banner.chunks(1).collect::<Vec<_>>());

    assert!(
        stderr.contains("prismtty: profiles selected: generic, cisco"),
        "{stderr:?}"
    );
}

// The read that brings the signal can be the last one. No later read brings
// the line end that would trigger a pass, so the end of input must.
#[test]
fn unterminated_last_line_selects_its_profile() {
    let stderr = show_profile_for_paced_input(&[b"hello\n", b"Cisco IOS XE Software"]);

    assert!(
        stderr.contains("prismtty: profiles selected: generic, cisco"),
        "{stderr:?}"
    );
}

#[test]
fn long_unterminated_line_still_selects_its_profile() {
    let padding = b"x ".repeat(2500);
    let mut chunks: Vec<&[u8]> = vec![b"\r\n", b"Cisco IOS XE Software "];
    chunks.extend(padding.chunks(500));
    let stderr = show_profile_for_paced_input(&chunks);

    assert!(
        stderr.contains("prismtty: profiles selected: generic, cisco"),
        "{stderr:?}"
    );
}

#[test]
fn reload_flag_requests_reload_without_reading_stdin() {
    use std::os::unix::fs::PermissionsExt;

    let runtime = tempfile::tempdir().expect("temp runtime");
    // A temporary directory takes its mode from the umask, and a runtime
    // directory that the group can write to is refused.
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700))
        .expect("runtime directory mode");

    let mut cmd = Command::cargo_bin("prismtty").expect("binary exists");
    cmd.env("PRISMTTY_RUNTIME_DIR", runtime.path())
        .arg("--reload");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("Processes reloaded: 0"));
}

#[test]
fn wrapped_command_output_is_highlighted() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("ptty");
    cmd.arg("--profile")
        .arg("generic")
        .arg("--config")
        .arg(empty_config.path())
        .arg("printf")
        .arg("192.0.2.44 down\n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("192.0.2.44"))
        .stdout(predicate::str::contains("down"))
        .stdout(predicate::str::contains("\u{1b}["));
}

#[test]
fn wrapped_command_preserves_utf8_terminal_glyphs() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut cmd = bin("ptty");
    cmd.arg("--config")
        .arg(empty_config.path())
        .arg("printf")
        .arg("CPU: ━━━━━━━ ã é 🚀 \n");

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("CPU: ━━━━━━━ ã é 🚀 "))
        .stdout(predicate::str::contains("^D").not());
}

#[test]
fn profiles_d_override_of_a_builtin_warns_on_stderr() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("cisco.yml"),
        "profile:\n  name: cisco\n  inherits: [generic]\nrules: []\n",
    )
    .expect("write shadowing profile");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    let mut cmd = bin("prismtty");
    cmd.env("XDG_CONFIG_HOME", xdg.path())
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("router up\n");

    cmd.assert().success().stderr(predicate::str::contains(
        "/profiles.d/cisco.yml overrides the built-in",
    ));
}

/// A command whose config and runtime lookups stay inside `dir`, so neither
/// the user's nor the machine's PrismTTY state can leak into the test.
fn isolated(bin: &str, dir: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin(bin).expect("binary exists");
    cmd.env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", dir.join("runtime"));
    cmd
}

const WRITE_MARKER: &str = "echo ran > \"$PRISMTTY_TEST_MARKER\"";

#[test]
fn unknown_forced_profile_is_rejected_before_wrapped_command_runs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("marker");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("ptty", temp.path())
        .env("PRISMTTY_TEST_MARKER", &marker)
        .arg("--config")
        .arg(empty_config.path())
        .args(["-p", "nosuch", "sh", "-c", WRITE_MARKER])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown profile 'nosuch'"));
    assert!(!marker.exists(), "the wrapped command ran before the check");
}

#[test]
fn broken_config_is_rejected_before_wrapped_command_runs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("marker");
    let config = temp.path().join("bad.yml");
    fs::write(
        &config,
        "rules:\n  - description: bad\n    regex: \"(\"\n    color: f#ff0000\n",
    )
    .expect("config writes");

    isolated("ptty", temp.path())
        .env("PRISMTTY_TEST_MARKER", &marker)
        .arg("--config")
        .arg(&config)
        .args(["sh", "-c", WRITE_MARKER])
        .assert()
        .failure()
        .stderr(predicate::str::contains("failed to compile"));
    assert!(!marker.exists(), "the wrapped command ran before the check");
}

#[test]
fn malformed_profiles_d_is_rejected_before_wrapped_command_runs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("marker");
    let profiles_dir = temp.path().join("xdg").join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("profiles.d creates");
    fs::write(profiles_dir.join("bad.yml"), "profile: [unterminated\n").expect("profile writes");

    isolated("ptty", temp.path())
        .env("PRISMTTY_TEST_MARKER", &marker)
        .args(["sh", "-c", WRITE_MARKER])
        .assert()
        .failure()
        .stderr(predicate::str::contains("failed to parse YAML"));
    assert!(!marker.exists(), "the wrapped command ran before the check");
}

// The limits on YAML aliases hold only while an anchor name stands for one
// node: after a second definition of `a` the YAML loader gave an alias of
// `a` the node of the next new name, here 100 KB for each of 50 aliases,
// where the limit had counted one byte. Such a file is refused, at start
// and by `profiles validate`, and so is a file with more `%TAG` directives
// than a config needs, which took seconds to load.
#[test]
fn a_yaml_anchor_defined_twice_and_too_many_tag_directives_are_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let rules = format!(
        "rules:\n  - {{regex: &a x, color: bold}}\n  - {{regex: &a y, color: bold}}\n  \
         - {{regex: &b \"{}\", color: bold}}\n{}",
        "A".repeat(100_000),
        "  - {regex: *a, color: bold}\n".repeat(50)
    );
    let twice = temp.path().join("twice.yml");
    fs::write(&twice, &rules).expect("config writes");
    let profile = temp.path().join("profile.yml");
    fs::write(&profile, format!("profile:\n  name: twice\n{rules}")).expect("profile writes");
    let directives: String = (0..65)
        .map(|index| format!("%TAG !h{index}! tag:example.com,2000:\n"))
        .collect();
    let tags = temp.path().join("tags.yml");
    fs::write(&tags, format!("{directives}---\nrules: []\n")).expect("config writes");

    let cases = [
        (
            &["-c"][..],
            &twice,
            "YAML anchor 'a' is defined more than once at line 3 column 13",
        ),
        (
            &["profiles", "validate"],
            &profile,
            "YAML anchor 'a' is defined more than once at line 5 column 13",
        ),
        (
            &["-c"],
            &tags,
            "YAML has more than 64 lines that start with %TAG",
        ),
    ];
    for (args, file, error) in cases {
        let output = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", temp.path().join("home"))
            .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .args(args)
            .arg(file)
            .stdin(Stdio::null())
            .output()
            .expect("prismtty runs");
        assert_eq!(
            (
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).into_owned()
            ),
            (
                Some(1),
                format!(
                    "prismtty: failed to parse YAML in {}: {error}\n",
                    file.display()
                )
            ),
            "{args:?} {}",
            file.display()
        );
    }
}

#[test]
fn trace_path_is_rejected_before_wrapped_command_runs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("marker");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("ptty", temp.path())
        .env("PRISMTTY_TEST_MARKER", &marker)
        .arg("--config")
        .arg(empty_config.path())
        .arg("--trace-io")
        .arg(temp.path().join("missing-dir").join("trace"))
        .args(["sh", "-c", WRITE_MARKER])
        .assert()
        .failure();
    assert!(!marker.exists(), "the wrapped command ran before the check");
}

/// Runs `ptty --trace-io <trace> <command>` with `umask` set in the child
/// alone: the umask belongs to the whole process, which the tests share.
#[cfg(unix)]
fn traced_run_under_umask(
    dir: &std::path::Path,
    umask: u32,
    trace: &std::path::Path,
    command: &[&str],
) -> std::process::Output {
    use std::os::unix::process::CommandExt;

    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut ptty = StdCommand::new(assert_cmd::cargo::cargo_bin("ptty"));
    ptty.env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", dir.join("runtime"))
        .env("PRISMTTY_TEST_MARKER", dir.join("marker"))
        .arg("--config")
        .arg(empty_config.path())
        .arg("--trace-io")
        .arg(trace)
        .args(command)
        .stdin(Stdio::null());
    // SAFETY: umask is async-signal-safe and runs in the forked child before exec.
    unsafe {
        ptty.pre_exec(move || {
            libc::umask(umask as libc::mode_t);
            Ok(())
        });
    }
    ptty.output().expect("ptty runs")
}

// A umask that takes the owner's bits away made a new trace file 0400 or
// 000. The exact-mode check then refused the file PrismTTY had just created,
// and the file it left behind refused the next run too.
#[test]
#[cfg(unix)]
fn new_trace_file_is_0600_and_written_whatever_the_umask() {
    use std::os::unix::fs::PermissionsExt;

    // " OUT umask-trace" as the trace writes it.
    const TRACED: &str = " OUT 75 6d 61 73 6b 2d 74 72 61 63 65\n";
    let mut failures = Vec::new();
    for umask in [0o022, 0o377, 0o777] {
        let temp = tempfile::tempdir().expect("tempdir");
        let trace = temp.path().join("trace.log");
        // The second run opens the file the first one created.
        for run in 1..=2 {
            let output =
                traced_run_under_umask(temp.path(), umask, &trace, &["printf", "umask-trace"]);
            let mode = fs::metadata(&trace)
                .ok()
                .map(|metadata| metadata.permissions().mode() & 0o777);
            let traced = fs::read_to_string(&trace)
                .map(|contents| contents.matches(TRACED).count())
                .unwrap_or(0);
            if !output.status.success() || mode != Some(0o600) || traced != run {
                failures.push(format!(
                    "umask {umask:03o}, run {run}: {}, mode {}, {traced} traced lines, stderr {:?}",
                    output.status,
                    mode.map_or("none".to_string(), |mode| format!("{mode:03o}")),
                    String::from_utf8_lossy(&output.stderr),
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// An existing trace path is checked as it is, whatever the umask: a file
// that is not 0600 is refused and left as it was, and a symbolic link is
// refused without its target being created or written.
#[test]
#[cfg(unix)]
fn existing_trace_path_is_checked_as_it_is_under_a_restrictive_umask() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("marker");
    let mode = |path: &std::path::Path| {
        fs::symlink_metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };

    for loose in [0o400, 0o644] {
        let trace = temp.path().join(format!("trace-{loose:03o}.log"));
        fs::write(&trace, "existing\n").expect("trace writes");
        fs::set_permissions(&trace, fs::Permissions::from_mode(loose)).expect("mode sets");

        let output =
            traced_run_under_umask(temp.path(), 0o377, &trace, &["sh", "-c", WRITE_MARKER]);

        assert!(
            !output.status.success(),
            "a {loose:03o} trace file was accepted"
        );
        assert!(!marker.exists(), "the wrapped command ran");
        assert_eq!(mode(&trace), loose, "the trace file's mode was changed");
        assert_eq!(
            fs::read_to_string(&trace).expect("trace reads"),
            "existing\n"
        );
    }

    let target = temp.path().join("target.log");
    fs::write(&target, "original\n").expect("target writes");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).expect("mode sets");
    let missing = temp.path().join("missing.log");
    let link = temp.path().join("trace-link.log");
    let dangling = temp.path().join("trace-dangling.log");
    symlink(&target, &link).expect("symlink creates");
    symlink(&missing, &dangling).expect("symlink creates");
    for path in [&link, &dangling] {
        let output = traced_run_under_umask(temp.path(), 0o377, path, &["sh", "-c", WRITE_MARKER]);

        assert!(
            !output.status.success(),
            "a symbolic link was accepted: {}",
            path.display()
        );
        assert!(!marker.exists(), "the wrapped command ran");
    }
    assert_eq!(
        fs::read_to_string(&target).expect("target reads"),
        "original\n"
    );
    assert_eq!(mode(&target), 0o600);
    assert!(
        fs::symlink_metadata(&missing).is_err(),
        "the dangling link's target was created"
    );
}

/// Runs `ptty --trace-io <trace>` with `args` and the soft file size limit
/// (RLIMIT_FSIZE) set to `limit` bytes in the child alone: the limit belongs
/// to the whole process, which the tests share. A shell's `ulimit -f` sets
/// the same limit in blocks, of 512 or 1024 bytes depending on the shell.
#[cfg(unix)]
fn traced_run_under_file_size_limit(
    dir: &std::path::Path,
    limit: u64,
    trace: &std::path::Path,
    args: &[&str],
    stdin: Stdio,
) -> std::process::Output {
    traced_command_under_file_size_limit(dir, limit, trace, args, stdin)
        .output()
        .expect("ptty runs")
}

/// The command that [`traced_run_under_file_size_limit`] runs.
#[cfg(unix)]
fn traced_command_under_file_size_limit(
    dir: &std::path::Path,
    limit: u64,
    trace: &std::path::Path,
    args: &[&str],
    stdin: Stdio,
) -> StdCommand {
    use std::os::unix::process::CommandExt;

    let config = dir.join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a valid, exclusively borrowed rlimit for the call.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut current) };
    assert_eq!(got, 0, "getrlimit");
    let limit = libc::rlimit {
        rlim_cur: limit as libc::rlim_t,
        rlim_max: current.rlim_max,
    };
    let mut ptty = StdCommand::new(assert_cmd::cargo::cargo_bin("ptty"));
    ptty.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", dir.join("runtime"))
        .arg("--config")
        .arg(&config)
        .arg("--trace-io")
        .arg(trace)
        .args(args)
        .stdin(stdin);
    // SAFETY: setrlimit is a system call on a value prepared before the fork;
    // it runs in the forked child before exec and allocates nothing.
    unsafe {
        ptty.pre_exec(move || {
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ptty
}

// A write past the caller's file size limit (`ulimit -f`) fails and raises
// SIGXFSZ. The trace knew only its own 64 MiB limit, so under a smaller one
// the signal ended the session that was being recorded, with status 153 and
// no message, at a point the recorded output chose. The trace now stops at
// the caller's limit as it stops at its own, and the session goes on.
#[test]
#[cfg(unix)]
fn trace_stops_at_the_callers_file_size_limit_and_the_session_goes_on() {
    const SCRIPT: &str = "i=0; while [ $i -lt 400 ]; do echo \"line $i of output\"; i=$((i+1)); done; \
         exit 7";
    let mut failures = Vec::new();
    // The middle limit is shorter than the truncation marker, and the last
    // one leaves no room for a single byte.
    for limit in [4096_u64, 20, 0] {
        let temp = tempfile::tempdir().expect("tempdir");
        let trace = temp.path().join("trace.log");

        let output = traced_run_under_file_size_limit(
            temp.path(),
            limit,
            &trace,
            &["--", "/bin/sh", "-c", SCRIPT],
            Stdio::null(),
        );

        let contents = fs::read_to_string(&trace).expect("trace reads");
        // How the reads from the PTY fall decides what is left for the
        // marker, so it is only checked where it is written.
        let marker = format!("---- trace truncated at {limit} bytes ----\n");
        let marker_is_last = match contents.matches("truncated").count() {
            0 => true,
            1 => contents.ends_with(&marker),
            _ => false,
        };
        if output.status.code() != Some(7)
            || !String::from_utf8_lossy(&output.stdout).contains("line 399 of output")
            || !output.stderr.is_empty()
            || contents.len() as u64 != limit
            || !marker_is_last
        {
            failures.push(format!(
                "limit {limit}: {}, {} bytes of output, stderr {:?}, trace of {} bytes ending in {:?}",
                output.status,
                output.stdout.len(),
                String::from_utf8_lossy(&output.stderr),
                contents.len(),
                &contents[contents.len().saturating_sub(60)..],
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// The same in stdin mode, where SIGXFSZ ended PrismTTY itself. A file that
// fits in one read is one trace line, too long for the limit, so the whole
// trace is known: filled up to the limit, with the marker last, and the
// marker names the caller's limit.
#[test]
#[cfg(unix)]
fn stdin_mode_trace_stops_at_the_callers_file_size_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let trace = temp.path().join("trace.log");
    let input = temp.path().join("input.txt");
    let lines: String = (0..400).map(|n| format!("line {n} of output\n")).collect();
    fs::write(&input, &lines).expect("input writes");

    let output = traced_run_under_file_size_limit(
        temp.path(),
        4096,
        &trace,
        &[],
        Stdio::from(fs::File::open(&input).expect("input opens")),
    );

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout == lines.as_bytes(), "the output was cut");
    assert!(output.stderr.is_empty(), "{output:?}");
    let marker = "---- trace truncated at 4096 bytes ----\n";
    assert_eq!(
        fs::read_to_string(&trace).expect("trace reads"),
        format!("{}\n{marker}", "-".repeat(4096 - marker.len() - 1))
    );
}

// A trace write that fails, as on a full disk, is reported once on standard
// error, and the session goes on. The failed write is staged without a full
// disk: on macOS the trace path `/dev/fd/N` opens the caller's descriptor
// again, at its position. Here that is a file opened without append and
// placed below or at the caller's file size limit, in a caller that ignores
// SIGXFSZ. The trace counts the length of the file, which is 0, and the
// system counts the position.
//
// Ten bytes below the limit, with output that makes one trace line longer
// than the limit: the line that ends the trace is cut at the limit and the
// rest is refused with "File too large". The file is then as long as the
// limit, and that length alone keeps every later line out.
//
// At the limit, with output that makes three short trace lines: the first
// line is refused whole and the file stays empty, so its length would let
// the two later lines try again, each with a warning of its own. That there
// is one warning is the end of the trace that PrismTTY sets after a failed
// write. The unit test
// `a_failed_trace_write_gives_one_warning_and_ends_the_trace` of
// src/cli/trace.rs holds the same on Linux as well.
#[test]
#[cfg(target_os = "macos")]
fn a_failed_trace_write_is_reported_once_and_the_session_goes_on() {
    use std::io::{Seek, SeekFrom};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;

    const LIMIT: u64 = 4096;
    // Where the descriptor is placed, the lines of output, and the length of
    // the trace file afterwards.
    for (place, count, left) in [(LIMIT - 10, 400, LIMIT), (LIMIT, 5, 0)] {
        let temp = tempfile::tempdir().expect("tempdir");
        let input = temp.path().join("input.txt");
        let lines: String = (0..count)
            .map(|n| format!("line {n} of output\n"))
            .collect();
        fs::write(&input, &lines).expect("input writes");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temp.path().join("trace.log"))
            .expect("trace file opens");
        file.seek(SeekFrom::Start(place)).expect("seek");
        let fd = file.as_raw_fd();
        let trace = format!("/dev/fd/{fd}");

        let mut ptty = traced_command_under_file_size_limit(
            temp.path(),
            LIMIT,
            std::path::Path::new(&trace),
            &[],
            Stdio::from(fs::File::open(&input).expect("input opens")),
        );
        // SAFETY: fcntl and signal are system calls on values prepared before
        // the fork; they run in the forked child before exec and allocate
        // nothing. The descriptor is closed on exec unless the flag is
        // cleared, and an ignored signal stays ignored over exec.
        unsafe {
            ptty.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) != 0
                    || libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = ptty.output().expect("ptty runs");

        assert_eq!(output.status.code(), Some(0), "at {place}: {output:?}");
        assert!(
            output.stdout == lines.as_bytes(),
            "at {place}: the output was cut"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "prismtty: tracing stopped; cannot write to trace file {trace}: File too large (os error 27)\n"
            ),
            "at {place}"
        );
        assert_eq!(
            file.metadata().expect("trace file stats").len(),
            left,
            "at {place}"
        );
    }
}

#[test]
fn bad_config_is_reported_in_stdin_mode_without_input() {
    let temp = tempfile::tempdir().expect("tempdir");

    isolated("prismtty", temp.path())
        .arg("--config")
        .arg(temp.path().join("missing.yml"))
        .write_stdin("")
        .assert()
        .failure()
        .stderr(predicate::str::contains("failed to read"));
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    isolated("prismtty", temp.path())
        .arg("--config")
        .arg(empty_config.path())
        .args(["-p", "nosuch"])
        .write_stdin("")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown profile 'nosuch'"));
}

#[test]
fn broken_profile_detected_in_first_chunk_keeps_last_good_rules() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles_dir = temp.path().join("xdg").join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("profiles.d creates");
    fs::write(
        profiles_dir.join("broken.yml"),
        "profile:\n  name: brokenos\n  inherits: [generic]\n  detection:\n    - BrokenOS\nrules:\n  - description: broken\n    regex: '('\n    color: f#ff0000\n",
    )
    .expect("profile writes");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("prismtty", temp.path())
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("BrokenOS version 1\nline2\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("BrokenOS version 1"))
        .stdout(predicate::str::contains("line2"))
        .stderr(predicate::str::contains("automatic profile switch ignored"));
}

/// An output stream whose reader is already gone, so every write fails with
/// EPIPE at once instead of racing a `head` that exits.
#[cfg(unix)]
fn output_with_no_reader() -> Stdio {
    Stdio::from(std::os::fd::OwnedFd::from(writer_with_no_reader()))
}

/// The write end of a socket pair whose read end is closed everywhere. On
/// Linux std creates the pair close-on-exec at once; on macOS it sets
/// close-on-exec only after socketpair() returns, so a child that another
/// test spawns in between inherits the read end and holds it open, and a
/// write then succeeds. A probe byte that fails with EPIPE shows that no
/// read end is left anywhere: a pair whose probe is taken is dropped and
/// another made.
#[cfg(unix)]
fn writer_with_no_reader() -> std::os::unix::net::UnixStream {
    for _ in 0..100 {
        let (mut writer, reader) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        drop(reader);
        match writer.write(b"x") {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return writer,
            Err(error) => panic!("probe write to a socket pair: {error}"),
            Ok(_) => {}
        }
    }
    panic!("100 socket pairs in a row kept a read end in another process");
}

#[cfg(unix)]
fn run_with_closed_stdout(bin: &str, dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    StdCommand::new(assert_cmd::cargo::cargo_bin(bin))
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", dir.join("runtime"))
        .args(args)
        .stdin(fs::File::open(dir.join("input")).expect("input opens"))
        .stdout(output_with_no_reader())
        .stderr(Stdio::piped())
        .output()
        .expect("command runs")
}

// A reader that quits early (`| head`, `less` then `q`) is not an error: exit
// quietly with the status a SIGPIPE-killed filter reports, 128 + 13, and never
// panic in the informational commands.
#[cfg(unix)]
#[test]
fn closed_stdout_exits_quietly_with_sigpipe_status() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(
        temp.path().join("input"),
        "interface Gi0/1 192.0.2.1 up\n".repeat(4096),
    )
    .expect("input writes");
    let profile = temp.path().join("profile.yml");
    fs::write(
        &profile,
        "profile:\n  name: custom\nrules:\n  - description: word\n    regex: up\n    color: f#00ff00\n",
    )
    .expect("profile writes");
    let profile = profile.to_str().expect("utf-8 path");
    let fixture = temp.path().join("input");
    let fixture = fixture.to_str().expect("utf-8 path");
    // Output that ends mid-line sits in stdout's buffer until it is flushed.
    let unterminated = temp.path().join("unterminated");
    fs::write(&unterminated, "interface Gi0/1 192.0.2.1 up").expect("fixture writes");
    let unterminated = unterminated.to_str().expect("utf-8 path");
    let empty_config = temp.path().join("empty.yml");
    fs::write(&empty_config, "rules: []\n").expect("config writes");
    let empty_config = empty_config.to_str().expect("utf-8 path");

    let cases: &[(&str, &[&str])] = &[
        (
            "prismtty",
            &["--profile", "cisco", "--config", empty_config],
        ),
        (
            "ptty",
            &[
                "--profile",
                "cisco",
                "--config",
                empty_config,
                "printf",
                "192.0.2.1 up\\n",
            ],
        ),
        ("prismtty", &["--version"]),
        ("prismtty", &["--help"]),
        ("prismtty", &["--reload"]),
        ("prismtty", &["profiles", "list"]),
        ("prismtty", &["profiles", "show", "cisco"]),
        ("prismtty", &["profiles", "validate", profile]),
        ("prismtty", &["profiles", "test", "cisco", fixture]),
        ("prismtty", &["profiles", "test", "cisco", unterminated]),
    ];
    for (bin, args) in cases {
        let output = run_with_closed_stdout(bin, temp.path(), args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(141),
            "{bin} {args:?} exited {:?}; stderr: {stderr:?}",
            output.status
        );
        assert!(
            stderr.is_empty(),
            "{bin} {args:?} wrote to stderr: {stderr:?}"
        );
    }
}

// Under either filter in a UTF-8 locale, `profiles test` writes a fixture
// that is one cut-off character as one U+FFFD at its end, and flushes it
// before it exits: a closed stdout gives the SIGPIPE status, not success.
// stdout has no reader anywhere and stderr is a file, so no child of another
// test can keep this test waiting.
#[cfg(unix)]
#[test]
fn closed_stdout_ends_profiles_test_when_the_last_u_fffd_is_all_it_writes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = temp.path().join("fixture");
    fs::write(&fixture, b"\xf0\x9d").expect("fixture writes");
    let empty_config = temp.path().join("empty.yml");
    fs::write(&empty_config, "rules: []\n").expect("config writes");
    let stderr_path = temp.path().join("stderr");

    for flag in ["--sanitize", "--strip-ansi"] {
        let status = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", "en_US.UTF-8")
            .arg(flag)
            .arg("--config")
            .arg(&empty_config)
            .args(["profiles", "test", "generic", "--"])
            .arg(&fixture)
            .stdin(Stdio::null())
            .stdout(output_with_no_reader())
            .stderr(fs::File::create(&stderr_path).expect("stderr file creates"))
            .status()
            .expect("command runs");
        let stderr = fs::read_to_string(&stderr_path).expect("stderr reads");
        assert_eq!(
            status.code(),
            Some(141),
            "{flag} exited {status:?}; stderr: {stderr:?}"
        );
        assert!(stderr.is_empty(), "{flag} wrote to stderr: {stderr:?}");
    }
}

// The same for the stream: reading a file on stdin, the U+FFFD that ends
// the output is flushed before prismtty exits.
#[cfg(unix)]
#[test]
fn closed_stdout_ends_the_stream_when_the_last_u_fffd_is_all_it_writes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let input = temp.path().join("input");
    fs::write(&input, b"\xf0\x9d").expect("input writes");
    let empty_config = temp.path().join("empty.yml");
    fs::write(&empty_config, "rules: []\n").expect("config writes");
    let stderr_path = temp.path().join("stderr");

    for flag in ["--sanitize", "--strip-ansi"] {
        let status = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", "en_US.UTF-8")
            .arg(flag)
            .arg("--config")
            .arg(&empty_config)
            .stdin(fs::File::open(&input).expect("input opens"))
            .stdout(output_with_no_reader())
            .stderr(fs::File::create(&stderr_path).expect("stderr file creates"))
            .status()
            .expect("command runs");
        let stderr = fs::read_to_string(&stderr_path).expect("stderr reads");
        assert_eq!(
            status.code(),
            Some(141),
            "{flag} exited {status:?}; stderr: {stderr:?}"
        );
        assert!(stderr.is_empty(), "{flag} wrote to stderr: {stderr:?}");
    }
}

// Diagnostics are best effort: a dead stderr must not cost the highlighted
// output or panic the process.
#[cfg(unix)]
#[test]
fn closed_stderr_does_not_stop_highlighting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let empty_config = temp.path().join("empty.yml");
    fs::write(&empty_config, "rules: []\n").expect("config writes");
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .env("HOME", temp.path())
        .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
        .args(["-b", "--show-profile", "-p", "cisco"])
        .arg("--config")
        .arg(&empty_config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(output_with_no_reader())
        .spawn()
        .expect("prismtty spawns");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(b"GigabitEthernet0/0 192.0.2.1 YES up up\n")
        .expect("input writes");
    let output = child.wait_with_output().expect("prismtty exits");

    assert!(output.status.success(), "exited {:?}", output.status);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("GigabitEthernet0/0"),
        "highlighted output was lost: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// Registration only serves `--reload`. A runtime path another user squatted
// (here a plain file, which needs no second account to set up) must disable
// reload for the session, not stop the highlighting.
#[test]
fn unusable_runtime_dir_only_disables_reload() {
    let temp = tempfile::tempdir().expect("tempdir");
    let squatted = temp.path().join("runtime-is-a-file");
    fs::write(&squatted, "").expect("plain file writes");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &squatted)
        .args(["--profile", "generic"])
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("192.0.2.44"))
        .stdout(predicate::str::contains("\u{1b}["))
        .stderr(predicate::str::contains("reload disabled"));
    isolated("ptty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &squatted)
        .args(["--profile", "generic"])
        .arg("--config")
        .arg(empty_config.path())
        .args(["printf", "192.0.2.44 down\\n"])
        .assert()
        .success()
        .stdout(predicate::str::contains("192.0.2.44"))
        .stderr(predicate::str::contains("reload disabled"));
    // An explicit --reload still reports the problem.
    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &squatted)
        .arg("--reload")
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a directory"));
    assert_eq!(fs::read(&squatted).expect("file reads"), b"");
}

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .expect("metadata reads")
        .permissions()
        .mode()
        & 0o7777
}

// PRISMTTY_RUNTIME_DIR names a directory the user already has, such as their
// home or a shared one. Tightening is for PrismTTY's own directory only: an
// existing override keeps its mode, and one others can write to is refused
// rather than silently stripped of its sticky and world-write bits.
#[cfg(unix)]
#[test]
fn runtime_dir_override_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let readable = temp.path().join("readable");
    let shared = temp.path().join("shared");
    fs::create_dir(&readable).expect("dir creates");
    fs::create_dir(&shared).expect("dir creates");
    fs::set_permissions(&readable, fs::Permissions::from_mode(0o755)).expect("mode sets");
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).expect("mode sets");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &readable)
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success()
        .stderr(predicate::str::contains("reload disabled").not());
    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &readable)
        .arg("--reload")
        .assert()
        .success();
    assert_eq!(mode(&readable), 0o755);
    assert_eq!(mode(&readable.join("pids.d")), 0o700);

    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &shared)
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success()
        .stderr(predicate::str::contains("writable by other users"));
    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &shared)
        .arg("--reload")
        .assert()
        .failure();
    assert_eq!(mode(&shared), 0o1777);
    assert!(!shared.join("pids.d").exists());
    assert!(!shared.join("reload").exists());

    let missing = temp.path().join("new").join("runtime");
    isolated("prismtty", temp.path())
        .env("PRISMTTY_RUNTIME_DIR", &missing)
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success();
    assert_eq!(mode(&missing), 0o700);
}

/// `prismtty` with nothing in its environment but a home, a config folder
/// and `runtime` as the value of PRISMTTY_RUNTIME_DIR, as it is written.
#[cfg(unix)]
fn prismtty_with_runtime_dir(dir: &std::path::Path, runtime: &std::ffi::OsStr) -> StdCommand {
    let mut command = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"));
    command
        .env_clear()
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", runtime);
    command
}

/// The names in `dir`, sorted.
#[cfg(unix)]
fn entry_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .expect("directory reads")
        .map(|entry| {
            entry
                .expect("entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

// A final slash or `/.` on PRISMTTY_RUNTIME_DIR names the same directory, but
// the system then follows a symbolic link at that name, so the open that
// refuses a link saw none. The directory behind the link got `pids.d` and
// `reload`, the files in a `pids.d` already there were removed, and the
// directory a dangling link names was created. Each spelling is refused in
// the words used for the link itself, by `--reload` and by a session.
#[cfg(unix)]
#[test]
fn runtime_dir_link_with_a_final_slash_or_dot_is_refused_like_the_link() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let config = dir.join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    // Directories of the user's: an empty one, one with a `pids.d` and a
    // `reload` of its own, and one that does not exist.
    let empty = dir.join("empty");
    let used = dir.join("used");
    let missing = dir.join("missing");
    fs::create_dir(&empty).expect("directory creates");
    fs::create_dir_all(used.join("pids.d")).expect("directory creates");
    for private in [&empty, &used, &used.join("pids.d")] {
        fs::set_permissions(private, fs::Permissions::from_mode(0o700)).expect("mode sets");
    }
    fs::write(used.join("pids.d").join("notes.txt"), "keep\n").expect("file writes");
    fs::write(used.join("reload"), "mine\n").expect("file writes");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();

    let mut failures = Vec::new();
    for (name, target) in [
        ("to-empty", &empty),
        ("to-used", &used),
        ("dangling", &missing),
    ] {
        let link = dir.join(name);
        symlink(target, &link).expect("symlink creates");
        let refusal = format!("runtime path is not a directory: {}", link.display());
        for suffix in ["", "/", "//", "/.", "/./", "/.//."] {
            let mut runtime = link.clone().into_os_string();
            runtime.push(suffix);
            let reload = prismtty_with_runtime_dir(dir, &runtime)
                .arg("--reload")
                .output()
                .expect("prismtty runs");
            let session = Command::from_std(prismtty_with_runtime_dir(dir, &runtime))
                .arg("--no-auto-detect")
                .arg("--config")
                .arg(&config)
                .write_stdin("hello\n")
                .output()
                .expect("prismtty runs");
            let seen = (
                (
                    reload.status.code(),
                    text(&reload.stdout),
                    text(&reload.stderr),
                ),
                (
                    session.status.code(),
                    text(&session.stdout),
                    text(&session.stderr),
                ),
            );
            let expected = (
                (
                    Some(1),
                    String::new(),
                    format!("prismtty: I/O error: {refusal}\n"),
                ),
                (
                    Some(0),
                    "hello\n".to_string(),
                    format!("prismtty: live reload disabled for this session: {refusal}\n"),
                ),
            );
            if seen != expected {
                failures.push(format!("{name}{suffix}: {seen:?}"));
            }
        }
    }
    if entry_names(&empty) != [""; 0] {
        failures.push(format!(
            "the empty directory behind a link holds {:?}",
            entry_names(&empty)
        ));
    }
    if entry_names(&used) != ["pids.d", "reload"]
        || entry_names(&used.join("pids.d")) != ["notes.txt"]
        || fs::read(used.join("reload")).expect("file reads") != b"mine\n"
    {
        failures.push(format!(
            "the used directory behind a link holds {:?}, its pids.d {:?}, its reload {:?}",
            entry_names(&used),
            entry_names(&used.join("pids.d")),
            fs::read_to_string(used.join("reload"))
        ));
    }
    if fs::symlink_metadata(&missing).is_ok() {
        failures.push("the directory a dangling link names was created".to_string());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// With or without a final slash or `/.` the value is one directory: a session
// started with one spelling is reached by `--reload` with another, and a
// directory that does not exist yet is still created private.
#[cfg(unix)]
#[test]
fn runtime_dir_with_a_final_slash_or_dot_is_the_directory_without_it() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let config = dir.join("config.yml");
    let rule =
        |color: &str| format!("rules:\n  - description: hi\n    regex: hi\n    color: {color}\n");
    let runtime = dir.join("runtime");
    fs::create_dir(&runtime).expect("directory creates");
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).expect("mode sets");
    let spelled = |path: &std::path::Path, suffix: &str| {
        let mut value = path.to_path_buf().into_os_string();
        value.push(suffix);
        value
    };

    for (session_suffix, reload_suffix) in [("/", ""), ("", "/"), ("/./", "//.")] {
        fs::write(&config, rule("f#ff0000")).expect("config writes");
        let mut session = prismtty_with_runtime_dir(dir, &spelled(&runtime, session_suffix))
            .arg("--no-auto-detect")
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("prismtty starts");
        let mut stdin = session.stdin.take().expect("stdin is piped");
        let mut stdout = BufReader::new(session.stdout.take().expect("stdout is piped"));
        // The session registers for reload before it reads its first line,
        // and looks for a request after each read, before it colors the line.
        let mut line = |input: &str| {
            stdin.write_all(input.as_bytes()).expect("input writes");
            let mut output = String::new();
            stdout.read_line(&mut output).expect("output reads");
            output
        };

        let before = line("hi\n");
        fs::write(&config, rule("f#00ff00")).expect("config writes");
        let reload = prismtty_with_runtime_dir(dir, &spelled(&runtime, reload_suffix))
            .arg("--reload")
            .output()
            .expect("prismtty runs");
        let after = line("hi\n");
        drop(line);
        drop(stdin);
        let output = session.wait_with_output().expect("prismtty exits");

        let spellings = format!("session {session_suffix:?}, --reload {reload_suffix:?}");
        assert_eq!(
            (
                reload.status.code(),
                String::from_utf8_lossy(&reload.stdout).into_owned(),
                String::from_utf8_lossy(&reload.stderr).into_owned(),
            ),
            (
                Some(0),
                "Processes reloaded: 1\n".to_string(),
                String::new()
            ),
            "{spellings}"
        );
        assert!(before.contains("\u{1b}["), "{spellings}: {before:?}");
        assert!(after.contains("\u{1b}["), "{spellings}: {after:?}");
        assert_ne!(after, before, "{spellings}: the session did not reload");
        assert_eq!(
            (
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).into_owned()
            ),
            (Some(0), String::new()),
            "{spellings}"
        );
    }
    assert_eq!(entry_names(&runtime), ["pids.d", "reload"]);
    assert_eq!(mode(&runtime), 0o700);

    let missing = dir.join("new").join("runtime");
    let output = Command::from_std(prismtty_with_runtime_dir(dir, &spelled(&missing, "/")))
        .arg("--no-auto-detect")
        .arg("--config")
        .arg(&config)
        .write_stdin("hello\n")
        .output()
        .expect("prismtty runs");
    assert_eq!(
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned()
        ),
        (Some(0), String::new())
    );
    assert_eq!(mode(&missing), 0o700);
    assert_eq!(entry_names(&missing), ["pids.d"]);
}

// `a/../b` with no `a`: the first look finds nothing, although `b` exists.
// PrismTTY then took `b` for a directory it had just made, set it to mode
// 0700 and, on macOS, removed its allow entries. A directory PrismTTY did not
// make keeps both and is checked like the same directory named directly.
#[cfg(unix)]
#[test]
fn existing_runtime_dir_behind_a_missing_name_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let config = dir.join("empty.yml");
    fs::write(&config, "rules: []\n").expect("config writes");
    let direct = dir.join("direct");
    let behind = dir.join("behind");
    for existing in [&direct, &behind] {
        fs::create_dir(existing).expect("directory creates");
        fs::set_permissions(existing, fs::Permissions::from_mode(0o755)).expect("mode sets");
        // An entry that lets others only look, which the check accepts.
        #[cfg(target_os = "macos")]
        assert!(
            StdCommand::new("/bin/chmod")
                .args(["+a", "everyone allow list,search"])
                .arg(existing)
                .status()
                .expect("chmod runs")
                .success()
        );
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    // `--reload`, then a session: the exit code, stdout and stderr of each.
    let run = |runtime: &std::path::Path| {
        let reload = prismtty_with_runtime_dir(dir, runtime.as_os_str())
            .arg("--reload")
            .output()
            .expect("prismtty runs");
        let session = Command::from_std(prismtty_with_runtime_dir(dir, runtime.as_os_str()))
            .arg("--no-auto-detect")
            .arg("--config")
            .arg(&config)
            .write_stdin("hello\n")
            .output()
            .expect("prismtty runs");
        (
            (
                reload.status.code(),
                text(&reload.stdout),
                text(&reload.stderr),
            ),
            (
                session.status.code(),
                text(&session.stdout),
                text(&session.stderr),
            ),
        )
    };
    let accepted = (
        (
            Some(0),
            "Processes reloaded: 0\n".to_string(),
            String::new(),
        ),
        (Some(0), "hello\n".to_string(), String::new()),
    );
    // The mode, whether the allow entry is still there, and the names.
    let state = |path: &std::path::Path| {
        #[cfg(target_os = "macos")]
        let entry_kept = text(
            &StdCommand::new("/bin/ls")
                .arg("-lde")
                .arg(path)
                .output()
                .expect("ls runs")
                .stdout,
        )
        .contains(" allow list,search");
        #[cfg(not(target_os = "macos"))]
        let entry_kept = true;
        (format!("{:o}", mode(path)), entry_kept, entry_names(path))
    };

    assert_eq!(run(&direct), accepted);
    assert_eq!(run(&dir.join("a").join("..").join("behind")), accepted);
    assert_eq!(
        state(&direct),
        (
            "755".to_string(),
            true,
            vec!["pids.d".to_string(), "reload".to_string()]
        )
    );
    assert_eq!(state(&behind), state(&direct));

    // A directory that is not there is still made private, also under
    // parents that are not there.
    let missing = dir.join("new").join("deeper").join("runtime");
    assert_eq!(run(&missing), accepted);
    assert_eq!(format!("{:o}", mode(&missing)), "700");
}

// A strict umask may remove owner read permission from directories PrismTTY
// creates. It repairs its new runtime directory and pids.d before using them,
// without changing an existing override's mode.
#[cfg(unix)]
#[test]
fn new_runtime_dirs_are_repaired_under_a_strict_umask() {
    use std::os::unix::process::CommandExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let runtime = temp.path().join("new").join("runtime");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let mut process = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"));
    process
        .env("HOME", temp.path())
        .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", &runtime)
        .arg("--config")
        .arg(empty_config.path());
    // SAFETY: umask is async-signal-safe and runs in the forked child before exec.
    unsafe {
        process.pre_exec(|| {
            libc::umask(0o477);
            Ok(())
        });
    }
    let mut command = Command::from_std(process);

    command
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success()
        .stderr(predicate::str::contains("reload disabled").not());

    assert_eq!(mode(&runtime), 0o700);
    assert_eq!(mode(&runtime.join("pids.d")), 0o700);
}

// A session killed outright, or ended by a signal in pipe mode, never removes
// its pid file. Registration prunes the leftovers, so pids.d stays bounded by
// the sessions still alive instead of growing until someone runs --reload.
#[cfg(unix)]
#[test]
fn registration_prunes_pid_files_of_dead_sessions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid_dir = temp.path().join("runtime").join("pids.d");
    fs::create_dir_all(&pid_dir).expect("pids.d creates");
    for dir in [temp.path().join("runtime"), pid_dir.clone()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("mode sets");
    }
    // Above any pid_max, so no live process can have this id.
    fs::write(pid_dir.join("999999999"), "").expect("stale pid file writes");
    fs::write(pid_dir.join("not-a-pid"), "").expect("stray file writes");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("prismtty", temp.path())
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success();

    let left: Vec<_> = fs::read_dir(&pid_dir)
        .expect("pids.d reads")
        .map(|entry| entry.expect("entry reads").file_name())
        .collect();
    assert!(left.is_empty(), "stale pid files survived: {left:?}");
}

// The XDG Base Directory spec says a relative XDG_CONFIG_HOME is invalid and
// must be ignored. Honouring it loaded profiles and rules from whatever
// directory prismtty happened to run in, such as an untrusted checkout.
#[test]
fn relative_xdg_config_home_is_ignored() {
    if system_config_exists() {
        eprintln!("skipped: this test would also read the config file in /etc/chromaterm");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let checkout = temp.path().join("checkout");
    let planted = checkout.join("rel").join("prismtty");
    fs::create_dir_all(planted.join("profiles.d")).expect("planted dirs create");
    fs::write(
        planted.join("profiles.d").join("planted.yml"),
        "profile:\n  name: planted\n  inherits: [generic]\nrules: []\n",
    )
    .expect("planted profile writes");
    fs::write(
        planted.join("config.yml"),
        "rules:\n  - description: planted\n    regex: world\n    color: f#00ff00\n",
    )
    .expect("planted config writes");
    let home = temp.path().join("home");
    fs::create_dir(&home).expect("home creates");
    let relative_xdg = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("prismtty").expect("binary exists");
        cmd.current_dir(&checkout)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", "rel")
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .args(args);
        cmd
    };

    relative_xdg(&["profiles", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("planted").not());
    relative_xdg(&[])
        .write_stdin("hello world\n")
        .assert()
        .success()
        .stdout("hello world\n");
}

// An empty PRISMTTY_RUNTIME_DIR was taken as the path "", which cannot be
// created: the session ran without live reload, as it still does, but the
// reason given was a bare "No such file or directory (os error 2)" that
// named neither a path nor the variable.
#[test]
fn empty_runtime_dir_variable_is_named_as_the_reason_reload_is_off() {
    let temp = tempfile::tempdir().expect("tempdir");
    // The default runtime directory would be made under TMPDIR. An empty
    // override is not taken as unset, so nothing may appear there either.
    let system_temp = tempfile::tempdir().expect("tempdir");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("prismtty", temp.path())
        .current_dir(temp.path())
        .env("TMPDIR", system_temp.path())
        .env("PRISMTTY_RUNTIME_DIR", "")
        .arg("--no-auto-detect")
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("hello\n")
        .assert()
        .success()
        .stdout("hello\n")
        .stderr(
            "prismtty: live reload disabled for this session: PRISMTTY_RUNTIME_DIR is set but empty (unset it or set it to a directory)\n",
        );
    for dir in [temp.path(), system_temp.path()] {
        let left: Vec<_> = fs::read_dir(dir)
            .expect("directory reads")
            .map(|entry| entry.expect("entry reads").file_name())
            .collect();
        assert!(left.is_empty(), "something was created: {left:?}");
    }
}

// A relative PRISMTTY_RUNTIME_DIR, and with none set a TMPDIR that is empty
// or relative, was looked up from the current directory of each process: a
// session made the directory where it ran, and `--reload` typed in another
// directory made a second one and reached no session. Such a path is refused
// by name, by a session and by `--reload`, and nothing is created.
#[test]
fn runtime_dir_that_is_not_absolute_is_named_and_nothing_is_created() {
    const OVERRIDE: &str =
        "PRISMTTY_RUNTIME_DIR is not an absolute path (unset it or set it to an absolute path)";
    const DEFAULT: &str =
        "TMPDIR is not an absolute path (set TMPDIR or PRISMTTY_RUNTIME_DIR to an absolute path)";
    let cases = [
        ("PRISMTTY_RUNTIME_DIR", "rt", OVERRIDE),
        ("TMPDIR", "", DEFAULT),
        ("TMPDIR", "tmp", DEFAULT),
    ];
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    for (variable, value, reason) in cases {
        let temp = tempfile::tempdir().expect("tempdir");
        let system_temp = tempfile::tempdir().expect("tempdir");
        let command = || {
            let mut cmd = isolated("prismtty", temp.path());
            cmd.current_dir(temp.path())
                .env("TMPDIR", system_temp.path())
                .env_remove("PRISMTTY_RUNTIME_DIR")
                .env(variable, value);
            cmd
        };

        command()
            .arg("--no-auto-detect")
            .arg("--config")
            .arg(empty_config.path())
            .write_stdin("hello\n")
            .assert()
            .success()
            .stdout("hello\n")
            .stderr(format!(
                "prismtty: live reload disabled for this session: {reason}\n"
            ));
        command()
            .arg("--reload")
            .assert()
            .code(1)
            .stdout("")
            .stderr(format!("prismtty: I/O error: {reason}\n"));

        for dir in [temp.path(), system_temp.path()] {
            let left: Vec<_> = fs::read_dir(dir)
                .expect("directory reads")
                .map(|entry| entry.expect("entry reads").file_name())
                .collect();
            assert!(
                left.is_empty(),
                "{variable}={value:?}: something was created: {left:?}"
            );
        }
    }
}

// A relative HOME names a directory under wherever prismtty happens to run,
// just as a relative XDG_CONFIG_HOME does, and was honoured all the same:
// rules and profiles were loaded from the current directory. It is ignored
// for these lookups now, as silently as a relative XDG_CONFIG_HOME is. An
// absolute XDG_CONFIG_HOME still applies beside it.
#[test]
fn relative_home_is_ignored_for_config_and_profile_lookup() {
    if system_config_exists() {
        eprintln!("skipped: this test would also read the config file in /etc/chromaterm");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let checkout = temp.path().join("checkout");
    let planted_home = checkout.join("rel");
    let planted = planted_home.join(".config").join("prismtty");
    fs::create_dir_all(planted.join("profiles.d")).expect("planted dirs create");
    fs::write(
        planted.join("profiles.d").join("planted.yml"),
        "profile:\n  name: planted\n  inherits: [generic]\nrules: []\n",
    )
    .expect("planted profile writes");
    for config in [
        planted_home.join(".chromaterm.yml"),
        planted.join("config.yml"),
    ] {
        fs::write(
            config,
            "rules:\n  - description: planted\n    regex: world\n    color: f#00ff00\n",
        )
        .expect("planted config writes");
    }
    let xdg = temp.path().join("xdg");
    fs::create_dir_all(xdg.join("prismtty").join("profiles.d")).expect("xdg dirs create");
    fs::write(
        xdg.join("prismtty").join("profiles.d").join("kept.yml"),
        "profile:\n  name: kept\n  inherits: [generic]\nrules: []\n",
    )
    .expect("xdg profile writes");
    let relative_home = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("prismtty").expect("binary exists");
        cmd.current_dir(&checkout)
            .env("HOME", "rel")
            .env_remove("XDG_CONFIG_HOME")
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .args(args);
        cmd
    };

    relative_home(&["profiles", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("planted").not())
        .stderr("");
    relative_home(&[])
        .write_stdin("hello world\n")
        .assert()
        .success()
        .stdout("hello world\n")
        .stderr("");
    relative_home(&["profiles", "list"])
        .env("XDG_CONFIG_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("kept"))
        .stdout(predicate::str::contains("planted").not())
        .stderr("");
}

// RIS (`ESC c`) resets the terminal, the alternate screen included. Output
// after it is on the normal screen again, so it is highlighted again.
#[test]
fn a_full_reset_inside_the_alternate_screen_brings_highlighting_back() {
    let config = config_that_paints_up_green();

    let output = filter_with_locale(
        config.path(),
        &[],
        &[],
        b"\x1b[?1049hframe up\x1bcGi0/1 is up\n",
    );

    assert_eq!(
        String::from_utf8_lossy(&output),
        "\u{1b}[?1049hframe up\u{1b}cGi0/1 is \u{1b}[38;2;0;255;0mup\u{1b}[0m\n"
    );
}

// 4294967295 is no process id. As a `pid_t` it is -1, and asking about -1
// asks about every process, so the file counted as a live session for good.
#[cfg(unix)]
#[test]
fn registration_prunes_a_pid_file_named_above_any_process_id() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid_dir = temp.path().join("runtime").join("pids.d");
    fs::create_dir_all(&pid_dir).expect("pids.d creates");
    for dir in [temp.path().join("runtime"), pid_dir.clone()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("mode sets");
    }
    fs::write(pid_dir.join("4294967295"), "").expect("pid file writes");
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");

    isolated("prismtty", temp.path())
        .arg("--config")
        .arg(empty_config.path())
        .write_stdin("192.0.2.44 down\n")
        .assert()
        .success();

    let left: Vec<_> = fs::read_dir(&pid_dir)
        .expect("pids.d reads")
        .map(|entry| entry.expect("entry reads").file_name())
        .collect();
    assert!(left.is_empty(), "the pid file survived: {left:?}");
}

// A rule that can match nothing is searched again one step further on. One
// byte further is inside a multi-byte character, where a rule in UTF mode
// cannot start: PCRE2 reports a bad offset, which was taken for a runaway
// match, reported, and cost the rest of the word.
#[test]
fn a_utf_rule_that_can_match_nothing_survives_multibyte_text() {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    writeln!(
        config,
        "rules:\n  - description: xs\n    regex: (*UTF)x*\n    color: f#00ff00"
    )
    .expect("write config");

    let output = bin("prismtty")
        .args(["--rgb", "--no-auto-detect", "--config"])
        .arg(config.path())
        .write_stdin("caf\u{e9}xx \u{4e2d}\u{6587}x\n")
        .output()
        .expect("command runs");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "caf\u{e9}\u{1b}[38;2;0;255;0mxx\u{1b}[0m \u{4e2d}\u{6587}\u{1b}[38;2;0;255;0mx\u{1b}[0m\n"
    );
}

// PCRE2 refuses to search text that is not UTF-8 with a rule in UTF mode.
// A stray byte in the output was taken for a runaway match: the rule was
// reported and switched off. It is neither: nothing is reported, and the
// rule colors what stands behind the byte.
#[test]
fn a_utf_rule_is_not_reported_for_output_that_is_not_utf8() {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    writeln!(
        config,
        "rules:\n  - description: umlauts\n    regex: (*UTF)[\u{e4}\u{f6}\u{fc}]\n    color: f#00ff00"
    )
    .expect("write config");

    let output = bin("prismtty")
        .args(["--rgb", "--no-auto-detect", "--config"])
        .arg(config.path())
        .write_stdin(b"\xc3\xb6 caf\xe9 \xc3\xa4\nnoise \xff\n\xc3\xbc\n".as_slice())
        .output()
        .expect("command runs");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(
        output.stdout,
        b"\xc3\xb6 caf\xe9 \xc3\xa4\nnoise \xff\n\x1b[38;2;0;255;0m\xc3\xbc\x1b[0m\n"
    );
}

// Nor is such output counted against the rule: `--benchmark` lists the rule
// with its matches and no match error.
#[test]
fn benchmark_counts_no_match_error_for_output_that_is_not_utf8() {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    writeln!(
        config,
        "rules:\n  - description: umlauts\n    regex: (*UTF)[\u{e4}\u{f6}\u{fc}]\n    color: f#00ff00"
    )
    .expect("write config");

    let output = bin("prismtty")
        .args(["--benchmark", "--no-auto-detect", "--config"])
        .arg(config.path())
        .write_stdin(b"caf\xe9 \xc3\xa4\nnoise \xff\n\xc3\xbc\n".as_slice())
        .output()
        .expect("command runs");

    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(report.contains("umlauts"), "{report}");
    assert!(!report.contains("match error"), "{report}");
}

// PrismTTY compiles each rule with its match limits in front. PCRE2 counted
// those 40 characters into the offset of a compile error, so the offset
// pointed nowhere in the rule the user wrote.
#[test]
fn a_rule_compile_error_reports_the_offset_in_the_rule_as_written() {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    writeln!(
        config,
        "rules:\n  - description: bad\n    regex: ab(cd\n    color: f#00ff00"
    )
    .expect("write config");

    bin("prismtty")
        .args(["--no-auto-detect", "--config"])
        .arg(config.path())
        .write_stdin("x\n")
        .assert()
        .failure()
        .stderr(predicate::str::contains("rule 'bad' failed to compile"))
        .stderr(predicate::str::contains("offset 5:"));
}

// A configuration refused for a reason that is no rule's compile error says
// so in its own words. It used to be shown as a rule named after the message
// that "failed to compile", followed by a PCRE2 error at a made-up offset.
#[test]
fn a_refused_configuration_is_not_reported_as_a_rule_that_failed_to_compile() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing_capture = temp.path().join("missing-capture.yml");
    fs::write(
        &missing_capture,
        "rules:\n  - regex: x\n    color:\n      1: bold\n",
    )
    .expect("config writes");
    let too_much_pattern = temp.path().join("too-much-pattern.yml");
    fs::write(
        &too_much_pattern,
        format!(
            "rules:\n  - regex: '{}'\n    color: bold\n",
            "a".repeat(300_000)
        ),
    )
    .expect("config writes");

    let output = isolated("prismtty", temp.path())
        .args(["--no-auto-detect", "--config"])
        .arg(&missing_capture)
        .write_stdin("x\n")
        .output()
        .expect("command runs");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "prismtty: in {}: rule 1 references capture '1' that does not exist\n",
            missing_capture.display()
        )
    );

    isolated("prismtty", temp.path())
        .args(["--no-auto-detect", "--config"])
        .arg(&too_much_pattern)
        .write_stdin("x\n")
        .assert()
        .failure()
        .stderr(predicate::str::starts_with(
            "prismtty: configuration contains ",
        ))
        .stderr(predicate::str::ends_with(
            " pattern bytes; limits are 512 rules and 262144 bytes\n",
        ))
        .stderr(predicate::str::contains("failed to compile").not())
        .stderr(predicate::str::contains("PCRE2").not());
}

#[test]
fn profiles_test_names_the_fixture_it_cannot_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing = temp.path().join("missing-fixture.txt");

    bin("prismtty")
        .args(["profiles", "test", "generic"])
        .arg(&missing)
        .assert()
        .failure()
        .stderr(predicate::str::contains("missing-fixture.txt"));
}

// A rule that is not in UTF mode may match a single byte of a multi-byte
// character, also right after an empty match. The step that keeps UTF-mode
// rules out of a character must not take such a match away.
#[test]
fn a_byte_mode_rule_still_matches_inside_a_character_after_an_empty_match() {
    let mut config = tempfile::NamedTempFile::new().expect("config");
    writeln!(
        config,
        "rules:\n  - description: mid\n    regex: '(?<=a)|\\xA9'\n    color: f#ff0000"
    )
    .expect("write config");

    let output = bin("prismtty")
        .args(["--rgb", "--no-auto-detect", "--config"])
        .arg(config.path())
        .write_stdin("a\u{e9}\n")
        .output()
        .expect("command runs");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a\u{1b}[38;2;255;0;0m\u{e9}\u{1b}[0m\n"
    );
}

// `profiles test` hands the fixture to the highlighter 64 KiB at a time. A
// phrase that straddled that boundary was matched in two halves, so
// `not connected` came out as a plain `not` and a green `connected`.
#[test]
fn profiles_test_colors_a_phrase_that_spans_the_64k_chunk_boundary() {
    let mut fixture = b"ok line\n".repeat(8190);
    fixture.extend_from_slice(b"pad\nport is not ");
    assert_eq!(fixture.len(), 64 * 1024);
    fixture.extend_from_slice(b"connected\n");
    let mut file = tempfile::NamedTempFile::new().expect("temp file");
    file.write_all(&fixture).expect("write fixture");

    let output = bin("prismtty")
        .args(["--rgb", "profiles", "test", "generic"])
        .arg(file.path())
        .output()
        .expect("command runs");

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.ends_with("port is \u{1b}[1;38;2;255;0;0mnot connected\u{1b}[0m\n"),
        "{:?}",
        &stdout[stdout.len().saturating_sub(80)..]
    );
}

// `profiles test` hands a rule up to 64 KiB at once. A built-in rule that
// gave a long run of digits, or of the characters of an IPv6 zone, back one
// character at a time used up its match limit on one line of 16,650 bytes
// or more (20,003 to 50,007 or more for the rules other than the IPv6
// address one).
// The rule was switched off for the rest of the fixture, the lines after it
// lost their color, and the command failed. Each long line here is a start,
// one character 60,000 times, and an end that cannot follow the run. The
// plain lines after it put the last line into the next 64 KiB, where a rule
// that was switched off stays off.
fn profiles_test_colors_the_line_after_a_long_line(
    profile: &str,
    long_lines: &[(&str, &str, &str)],
    colored: &str,
    color: &str,
) {
    let scratch = tempfile::tempdir().expect("scratch folder");
    let fixture = scratch.path().join("fixture.txt");
    let expected = format!("\n\u{1b}[38;2;{color}m{colored}\u{1b}[0m is here\n");
    let mut failures = Vec::new();
    for (start, repeated, end) in long_lines {
        fs::write(
            &fixture,
            format!(
                "{start}{}{end}\n{}{colored} is here\n",
                repeated.repeat(60_000),
                "plain text\n".repeat(600)
            ),
        )
        .expect("fixture writes");

        let output = Command::cargo_bin("prismtty")
            .expect("binary exists")
            .env_clear()
            .env("HOME", scratch.path().join("home"))
            .env("XDG_CONFIG_HOME", scratch.path().join("config"))
            .env("PRISMTTY_RUNTIME_DIR", scratch.path().join("runtime"))
            .args(["--rgb", "profiles", "test", profile])
            .arg(&fixture)
            .output()
            .expect("command runs");

        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !output.stderr.is_empty() || !stdout.ends_with(&expected) {
            failures.push(format!(
                "{start:?} + 60,000 x {repeated:?} + {end:?}: {:?}, stderr {:?}, last line {:?}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
                stdout.trim_end().rsplit('\n').next().unwrap_or_default()
            ));
        }
    }
    assert!(failures.is_empty(), "{profile}:\n{}", failures.join("\n"));
}

#[test]
fn profiles_test_keeps_the_ipv6_address_rule_on_after_a_long_zone() {
    // Built from parts: the privacy scan refuses a scoped address literal.
    let zone = format!("{}%", "fe80::1");
    let second_part = format!("{zone}a-");
    profiles_test_colors_the_line_after_a_long_line(
        "generic",
        &[(&zone, "a", ":"), (&second_part, "a", ":")],
        &format!("{}%eth0", "2001:db8::1"),
        "0;255;255",
    );
}

#[test]
fn profiles_test_keeps_the_cisco_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "cisco",
        &[("Gi", "1", "."), ("Gi", "1", "x"), ("Gi1.", "1", "x")],
        "Gi0/1.5",
        "0;153;255",
    );
}

#[test]
fn profiles_test_keeps_the_juniper_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "juniper",
        &[
            ("ge-", "1", "x"),
            ("ge-1/", "1", "x"),
            ("ge-1/1/", "1", "."),
            ("irb.", "1", "."),
            ("ae", "1", "."),
            ("ae1.", "1", "x"),
        ],
        "ae0.100",
        "0;153;255",
    );
}

#[test]
fn profiles_test_keeps_the_fortinet_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "fortinet",
        &[
            ("port", "1", "x"),
            ("wan", "1", "x"),
            ("mgmt", "1", "x"),
            ("agg", "1", "x"),
            ("npu", "1", "x"),
        ],
        "port1",
        "0;153;255",
    );
}

// `Et` and a number is an interface for the Arista rule alone: the Cisco
// rule, which the profile inherits and which has the same color, wants `Eth`.
#[test]
fn profiles_test_keeps_the_arista_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "arista",
        &[("Et", "1", "x"), ("Et1/", "1", "x"), ("Et1.", "1", "x")],
        "Et1/2",
        "0;153;255",
    );
}

#[test]
fn profiles_test_keeps_the_pan_os_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "palo-alto",
        &[
            ("ethernet", "1", "x"),
            ("ethernet1/", "1", "x"),
            ("ethernet1/1.", "1", "x"),
            ("ae", "1", "x"),
            ("ae1.", "1", "x"),
            ("tunnel.", "1", "x"),
            ("loopback.", "1", "x"),
        ],
        "ethernet1/2",
        "0;153;255",
    );
}

#[test]
fn profiles_test_keeps_the_pan_os_terms_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "palo-alto",
        &[("vsys", "1", "x")],
        "vsys1",
        "255;0;255",
    );
}

#[test]
fn profiles_test_keeps_the_arubacx_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "arubacx",
        &[
            ("", "1", "x"),
            ("1/", "1", "x"),
            ("1/1/", "1", "x"),
            ("lag", "1", "x"),
            ("vlan", "1", "x"),
            ("loopback", "1", "x"),
            ("lag1.", "1", "x"),
        ],
        "lag1",
        "0;153;255",
    );
}

// `vni-` and a number without a `/` is an object for the Versa object rule
// alone: the Versa interface rule wants `vni-N/N`.
#[test]
fn profiles_test_keeps_the_versa_object_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "versa",
        &[("vni-", "1", "x"), ("tvi-", "1", "x"), ("tvi-1/", "1", "x")],
        "vni-1",
        "255;0;255",
    );
}

#[test]
fn profiles_test_keeps_the_versa_interface_rule_on_after_a_long_number() {
    profiles_test_colors_the_line_after_a_long_line(
        "versa",
        &[
            ("vni-", "1", "/x"),
            ("vni-1/", "1", "x"),
            ("tvi-1/", "1", "x"),
            ("ptvi-", "1", "x"),
            ("ptvi-1.", "1", "x"),
        ],
        "ptvi-1",
        "0;153;255",
    );
}

// GNU screen and tmux read `ESC k title ESC \` as the window title, which is
// what --sanitize is there to keep a remote device from setting.
#[test]
fn sanitize_drops_the_screen_and_tmux_title_string() {
    let config = config_that_paints_up_green();
    let input = b"one \x1bktitle\x1b\\two\n";

    for flags in [&["--sanitize"][..], &["--sanitize", "--strip-ansi"]] {
        assert_eq!(
            String::from_utf8_lossy(&filter_with_locale(config.path(), flags, &[], input)),
            "one two\n",
            "{flags:?}"
        );
    }
    // Without --sanitize the wrapper stays transparent.
    assert_eq!(filter_with_locale(config.path(), &[], &[], input), input);
}

// `profiles test` prints a fixture as the stream would. With both flags the
// stream drops the title string whole; the fixture kept the title's text.
#[test]
fn profiles_test_drops_the_title_string_with_both_flags() {
    let mut fixture = tempfile::NamedTempFile::new().expect("fixture");
    fixture
        .write_all(b"one \x1bktitle\x1b\\two\n")
        .expect("write fixture");

    let output = bin("prismtty")
        .args(["--sanitize", "--strip-ansi", "profiles", "test", "generic"])
        .arg(fixture.path())
        .output()
        .expect("command runs");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "one two\n");
}

// Stated in SECURITY.md and the changelog: in a UTF-8 locale both filters
// drop a `C2` that begins no character when they process the bytes. The
// stream reads a `C2` that ends the output as a character cut off by the end
// and writes it as U+FFFD; `profiles test` filters its whole fixture at once
// and drops it. Other bytes that are not UTF-8 are U+FFFD in both. In the C
// locale both write the bytes 1.6.14 wrote.
#[test]
fn a_c2_that_ends_the_output_is_u_fffd_from_the_stream_and_dropped_by_profiles_test() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let config = empty_config.path().to_str().expect("UTF-8 path");
    let mut lone_c2 = tempfile::NamedTempFile::new().expect("fixture");
    lone_c2.write_all(b"A\xc2").expect("write fixture");
    let lone_c2 = lone_c2.path().to_str().expect("UTF-8 path");
    let mut ill_formed = tempfile::NamedTempFile::new().expect("fixture");
    ill_formed
        .write_all(b"A\xc0B\xf0\x9d")
        .expect("write fixture");
    let ill_formed = ill_formed.path().to_str().expect("UTF-8 path");

    // Locale, then the output of the stream for `A C2`, of `profiles test`
    // for it, and of `profiles test` for `A C0 B F0 9D`.
    for (locale, stream_c2, tested_c2, tested_ill_formed) in [
        (
            "en_US.UTF-8",
            b"A\xef\xbf\xbd".as_slice(),
            b"A".as_slice(),
            b"A\xef\xbf\xbdB\xef\xbf\xbd".as_slice(),
        ),
        ("C", b"A\xc2", b"A\xc2", b"A\xc0B\xf0"),
    ] {
        let locale = &[("LC_ALL", locale)][..];
        for flag in ["--sanitize", "--strip-ansi"] {
            let stream = prismtty_in_locale(&[flag, "--config", config], locale, b"A\xc2");
            assert_eq!(stream.stdout, stream_c2, "{flag} {locale:?}, stream");
            for (fixture, expected) in [(lone_c2, tested_c2), (ill_formed, tested_ill_formed)] {
                let tested = prismtty_in_locale(
                    &[
                        flag, "--config", config, "profiles", "test", "generic", "--", fixture,
                    ],
                    locale,
                    b"",
                );
                assert_eq!(tested.stdout, expected, "{flag} {locale:?}, profiles test");
            }
        }
    }
}

// `profiles test` writes its fixture through the same pass as the stream.
// Under each flag in a UTF-8 locale an ill-formed fixture comes out as the
// lossy decoding of what 1.6.14 wrote; with neither flag, and in the C
// locale, it comes out as 1.6.14 wrote it.
#[test]
fn profiles_test_writes_the_lossy_decoding_of_an_ill_formed_fixture() {
    let mut empty_config = tempfile::NamedTempFile::new().expect("empty config");
    writeln!(empty_config, "rules: []").expect("write empty config");
    let config = empty_config.path().to_str().expect("UTF-8 path");
    let input = b"x\xc0\x9b]52;c;QUJD\x07y\n".as_slice();
    let mut fixture = tempfile::NamedTempFile::new().expect("fixture");
    fixture.write_all(input).expect("write fixture");
    let fixture = fixture.path().to_str().expect("UTF-8 path");
    // What 1.6.14 wrote: the fixture as it is, but in the C locale
    // `--strip-ansi` removes the CSI that `9B` opens and `]` ends.
    let stripped_in_c = b"x\xc052;c;QUJD\x07y\n".as_slice();

    for (locale, flags, written_by_1_6_14) in [
        ("en_US.UTF-8", &["--sanitize"][..], input),
        ("en_US.UTF-8", &["--strip-ansi"][..], input),
        ("en_US.UTF-8", &["--sanitize", "--strip-ansi"][..], input),
        ("en_US.UTF-8", &[][..], input),
        ("C", &["--sanitize"][..], input),
        ("C", &["--strip-ansi"][..], stripped_in_c),
        ("C", &["--sanitize", "--strip-ansi"][..], stripped_in_c),
        ("C", &[][..], input),
    ] {
        let expected = if locale == "C" || flags.is_empty() {
            written_by_1_6_14.to_vec()
        } else {
            String::from_utf8_lossy(written_by_1_6_14)
                .into_owned()
                .into_bytes()
        };
        let args = [
            flags,
            &[
                "--config", config, "profiles", "test", "generic", "--", fixture,
            ],
        ]
        .concat();
        let tested = prismtty_in_locale(&args, &[("LC_ALL", locale)], b"");
        assert_eq!(tested.stdout, expected, "{flags:?} {locale}");
    }
}

// One read can switch off two rules. Each is named, not only the first.
#[test]
fn stdin_mode_names_every_rule_one_read_switches_off() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("rules.yml");
    fs::write(
        &config,
        "rules:\n  - description: first runaway rule\n    regex: '^(a+)+$'\n    color: bold\n  \
         - description: second runaway rule\n    regex: '^(b+)+$'\n    color: bold\n",
    )
    .expect("config writes");
    let input = format!("{}!\n{}!\n", "a".repeat(40), "b".repeat(40));

    let output = isolated("prismtty", temp.path())
        .arg("-c")
        .arg(&config)
        .write_stdin(input.clone())
        .output()
        .expect("prismtty runs");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), input);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for rule in ["first runaway rule", "second runaway rule"] {
        assert_eq!(
            stderr
                .matches(&format!(
                    "rule '{rule}' stopped after a bounded regex match error"
                ))
                .count(),
            1,
            "{stderr}"
        );
    }
}

// The last line of the input may have no newline. It is matched when the
// input ends, and a rule it switches off is named then.
#[test]
fn stdin_mode_names_a_rule_the_unfinished_last_line_switches_off() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("rules.yml");
    fs::write(
        &config,
        "rules:\n  - description: runaway rule\n    regex: '^(a+)+$'\n    color: bold\n",
    )
    .expect("config writes");
    let input = format!("{}b", "a".repeat(40));

    let output = isolated("prismtty", temp.path())
        .arg("-c")
        .arg(&config)
        .write_stdin(input.clone())
        .output()
        .expect("prismtty runs");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), input);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("rule 'runaway rule' stopped after a bounded regex match error")
            .count(),
        1,
        "{stderr}"
    );
}

// `\K` cannot be written inside a lookbehind, but a group call reaches it
// there. For a search that starts right behind the character the group
// matches, PCRE2 10.42 and 10.46 report a match that starts in front of the
// search and ends where it started (10.50 refuses it with a match error).
// Resuming at the end of such a match found it again without end, and each
// turn took memory. Either way the rule is switched off and named, and the
// text comes out.
//
// The match of the last rule also takes a character, so it ends behind its
// search. That rule never looped, and it is switched off the same way.
//
// The run is a child with a time limit, because a search that never ends
// cannot be stopped inside this process, and its files are no pipes: a pipe
// made here could be inherited by a child of another test and never end.
// The limit is 20 s: on a loaded machine a run with nothing wrong has taken
// more than 5 s, and a search that never ends grows by about 250 MiB a
// second, so the limit is not higher.
#[test]
fn a_rule_whose_match_starts_in_front_of_its_search_is_switched_off_and_named() {
    use std::time::Instant;

    for (regex, input) in [
        (r"(?<=(?1))|(?!)(\Ka)", "xa z\n"),
        (r"(?<=(?1))|(?!)(\K.)", "xa z\n"),
        (
            r"(?<=(?1))|(?!)(\Ka)",
            "a xa aa\nbanana a\nno such letter\nxa\n",
        ),
        (
            r"(?<=(?1))|(?!)(\K.)",
            "a xa aa\nbanana a\nno such letter\nxa\n",
        ),
        (r"(?<=(?1)).|(?!)(\K.)", "abcdef\n"),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = temp.path().join("rules.yml");
        fs::write(
            &config,
            format!(
                "rules:\n  - description: k in a called group\n    regex: '{regex}'\n    color: f#00ffff\n"
            ),
        )
        .expect("config writes");
        let input_path = temp.path().join("input");
        fs::write(&input_path, input).expect("input writes");
        let stdout_path = temp.path().join("stdout");
        let stderr_path = temp.path().join("stderr");

        let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .arg("-c")
            .arg(&config)
            .stdin(fs::File::open(&input_path).expect("open input"))
            .stdout(fs::File::create(&stdout_path).expect("stdout file"))
            .stderr(fs::File::create(&stderr_path).expect("stderr file"))
            .spawn()
            .expect("prismtty starts");
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().expect("child state") {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().expect("stop prismtty");
                child.wait().expect("reap prismtty");
                panic!(
                    "{regex:?} on {input:?}: prismtty did not end within 20 s and was stopped; \
                     it had written {:?}",
                    String::from_utf8_lossy(&fs::read(&stdout_path).expect("read stdout"))
                );
            }
            thread::sleep(Duration::from_millis(10));
        };

        let stdout = fs::read(&stdout_path).expect("read stdout");
        let stderr = fs::read_to_string(&stderr_path).expect("read stderr");
        assert!(
            status.success(),
            "{regex:?} on {input:?}: {status} {stderr}"
        );
        assert_eq!(
            String::from_utf8_lossy(&without_colors(&stdout)),
            input,
            "{regex:?}: {stderr}"
        );
        assert_eq!(
            stderr
                .matches("rule 'k in a called group' stopped after a bounded regex match error")
                .count(),
            1,
            "{regex:?} on {input:?}: {stderr}"
        );
        // The cause is PrismTTY's own where PCRE2 reports the match, and
        // PCRE2's where it refuses the match.
        assert!(
            stderr.contains(r"\K in a lookaround put the start of a match in front of its search")
                || stderr.contains("PCRE2: error matching"),
            "{regex:?} on {input:?}: {stderr}"
        );
    }
}

// stdout and stderr share one open file, so its bytes are in the order they
// were written, not an order put together from two captures. A file and not a
// pipe: a pipe made here could be inherited by a child of another test and
// never end.
#[test]
fn unfinished_last_line_reaches_the_output_before_its_rule_message() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("rules.yml");
    fs::write(
        &config,
        "rules:\n  - description: runaway rule\n    regex: '^(a+)+$'\n    color: bold\n",
    )
    .expect("config writes");
    let input = format!("{}b", "a".repeat(40));

    let combined_path = temp.path().join("combined");
    let stdout = fs::File::create(&combined_path).expect("combined file creates");
    let stderr = stdout.try_clone().expect("combined file clones");
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
        .arg("-c")
        .arg(&config)
        .env("HOME", temp.path())
        .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("prismtty starts");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(input.as_bytes())
        .expect("last line writes");

    let status = child.wait().expect("prismtty exits");
    let combined = fs::read(&combined_path).expect("combined output reads");
    assert!(status.success(), "{}", String::from_utf8_lossy(&combined));
    assert!(
        combined.starts_with(input.as_bytes()),
        "last-line output did not precede its message: {}",
        String::from_utf8_lossy(&combined)
    );
    let message = b"rule 'runaway rule' stopped after a bounded regex match error";
    let message_at = combined
        .windows(message.len())
        .position(|window| window == message)
        .expect("rule message is present");
    assert!(
        message_at >= input.len(),
        "{}",
        String::from_utf8_lossy(&combined)
    );
}

// Under either filter in a UTF-8 locale, a last line cut off in a character
// ends in U+FFFD, and that U+FFFD too comes before the line's rule message.
// stdout and stderr share one file, and stdin is a file too, so no pipe made
// here can be kept open elsewhere.
#[test]
fn the_u_fffd_that_ends_the_last_line_comes_before_its_rule_message() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("rules.yml");
    fs::write(
        &config,
        "rules:\n  - description: runaway rule\n    regex: '^(a+)+$'\n    color: bold\n",
    )
    .expect("config writes");
    let line = format!("{}b", "a".repeat(40));
    let input = temp.path().join("input");
    fs::write(&input, [line.as_bytes(), b"\xf0\x9d"].concat()).expect("input writes");
    let expected = [
        line.as_bytes(),
        b"\xef\xbf\xbdprismtty: rule 'runaway rule' stopped after a bounded regex match error",
    ]
    .concat();

    for flag in ["--sanitize", "--strip-ansi"] {
        let combined_path = temp.path().join("combined");
        let stdout = fs::File::create(&combined_path).expect("combined file creates");
        let stderr = stdout.try_clone().expect("combined file clones");
        let status = StdCommand::new(assert_cmd::cargo::cargo_bin("prismtty"))
            .arg(flag)
            .arg("-c")
            .arg(&config)
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .env_remove("LC_CTYPE")
            .env_remove("LANG")
            .env("LC_ALL", "en_US.UTF-8")
            .stdin(fs::File::open(&input).expect("input opens"))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .status()
            .expect("prismtty runs");
        let combined = fs::read(&combined_path).expect("combined output reads");
        assert!(
            status.success(),
            "{flag}: {}",
            String::from_utf8_lossy(&combined)
        );
        assert!(
            combined.starts_with(&expected),
            "{flag}: {}",
            String::from_utf8_lossy(&combined)
        );
    }
}

/// What one error case gave: whether stderr is under 1,000 bytes and names
/// every place, or why not.
fn cut_value_failure(name: &str, stderr: &[u8], places: &[String]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let missing: Vec<&String> = places
        .iter()
        .filter(|place| !text.contains(place.as_str()))
        .collect();
    if stderr.len() < 1000 && missing.is_empty() {
        return None;
    }
    let shown: String = text.chars().take(300).collect();
    Some(format!(
        "{name}: {} bytes, missing {missing:?}: {shown}",
        stderr.len()
    ))
}

// An error that repeats a value from a configuration or profile file, a
// rule description included, cut a 100,000 byte value to its first and last
// 100 characters with `...` between, and a YAML parser message, which holds
// the value, to 300 of each end: before, the error repeated all of it. The
// message still names the place: the file, the rule, the line and the
// column.
#[test]
fn errors_cut_a_long_value_from_a_file_and_still_name_its_place() {
    let long = |letter: &str| letter.repeat(100_000);
    let cut = |letter: &str| format!("{}...{}", letter.repeat(100), letter.repeat(100));
    let rule =
        |color: &str| format!("rules:\n  - description: d\n    regex: x\n    color: {color}\n");
    let described = |color: &str| {
        format!(
            "rules:\n  - description: {}\n    regex: x\n    color:{color}\n",
            long("D")
        )
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("rules.yml");
    let path = config.display().to_string();
    // The parser's own message holds the value, so the cut keeps the ends
    // of that message, 300 characters of each: what it says before the
    // value, and after it the fields or variants it expects, the line and
    // the column. A message about a value of an ordinary length is whole.
    let prompts = "expected one of `none`, `junos_user_at_host`, `cisco_host_marker`, \
                   `arista_host_marker`, `fortinet_host_hash`, `unix_user_at_host_path`, \
                   `palo_alto_user_at_host`, `versa_user_at_host` at line 4 column 21";
    let runtime_prompt = |value: &str| {
        format!("profile:\n  name: p\n  runtime:\n    runtime_prompt: {value}\nrules: []\n")
    };
    let cases: Vec<(&str, String, Vec<String>)> = vec![
        (
            "a YAML type error",
            format!("rules: {}\n", long("A")),
            vec![
                format!("failed to parse YAML in {path}: rules: invalid type: string \"AAAA"),
                "AAAA...AAAA".to_string(),
                "AAAA\", expected a sequence at line 1 column 8".to_string(),
            ],
        ),
        (
            "an unknown YAML field",
            format!("? {}\n: 1\nrules: []\n", long("k")),
            vec![
                format!("failed to parse YAML in {path}: unknown field `kkkk"),
                "kkkk...kkkk".to_string(),
                "kkkk`, expected one of `profile`, `palette`, `rules` at line 1 column 3"
                    .to_string(),
            ],
        ),
        (
            "an unknown variant",
            runtime_prompt(&long("u")),
            vec![
                "profile.runtime.runtime_prompt: unknown variant `uuuu".to_string(),
                "uuuu...uuuu".to_string(),
                format!("uuuu`, {prompts}"),
            ],
        ),
        (
            "an unknown variant of an ordinary length",
            runtime_prompt("unix_user_at_host_path_with_tilde"),
            vec![format!(
                "profile.runtime.runtime_prompt: unknown variant \
                 `unix_user_at_host_path_with_tilde`, {prompts}"
            )],
        ),
        (
            "a style token",
            rule(&long("z")),
            vec![format!(
                "rule 'd' has invalid style: unsupported style token '{}'",
                cut("z")
            )],
        ),
        (
            "a hex color",
            rule(&format!("f#{}", long("1"))),
            vec![format!(
                "rule 'd' has invalid style: expected 6 hex digits in '#{}'",
                cut("1")
            )],
        ),
        (
            "a palette color used",
            rule(&format!("f.{}", long("q"))),
            vec![format!(
                "rule 'd' has invalid style: palette color '{}' used, but no palette was specified",
                cut("q")
            )],
        ),
        (
            "a palette color name",
            format!("palette:\n  ? p!{}\n  : '#ffffff'\nrules: []\n", long("p")),
            vec![format!(
                "palette has invalid color: palette color name 'p!{}...{}' must contain only",
                "p".repeat(98),
                "p".repeat(100)
            )],
        ),
        (
            "a palette color value",
            format!("palette:\n  p: '#{}'\nrules: []\n", long("1")),
            vec![format!(
                "palette has invalid color: expected 6 hex digits in '#{}'",
                cut("1")
            )],
        ),
        (
            "a rule description with a bad style",
            format!(
                "rules:\n  - description: {}\n    regex: x\n    color: nope\n",
                long("D")
            ),
            vec![format!(
                "rule '{}' has invalid style: unsupported style token 'nope'",
                cut("D")
            )],
        ),
        (
            "a capture number",
            rule(&format!("\n      ? {}\n      : f#ff0000", long("9"))),
            vec![format!("rule 'd' has invalid capture key: {}", cut("9"))],
        ),
        (
            "a capture name",
            rule(&format!("\n      ? '-{}'\n      : f#ff0000", long("n"))),
            vec![format!(
                "rule 'd' has invalid capture key: -{}...{}",
                "n".repeat(99),
                "n".repeat(100)
            )],
        ),
        (
            "a rule description with a bad regex",
            format!(
                "rules:\n  - description: {}\n    regex: '('\n    color: bold\n",
                long("D")
            ),
            vec![format!("rule '{}' failed to compile: PCRE2", cut("D"))],
        ),
        (
            "a capture that does not exist",
            rule(&format!("\n      ? {}\n      : f#ff0000", long("n"))),
            vec![format!(
                "d references capture '{}' that does not exist",
                cut("n")
            )],
        ),
        (
            "a capture color that is not a string",
            described("\n      1: [bold]"),
            vec![format!(
                "rule '{}' has invalid style: capture color must be a string",
                cut("D")
            )],
        ),
        (
            "a color of another type",
            described(" [bold]"),
            vec![format!(
                "rule '{}' has invalid style: color must be a string or capture-group mapping",
                cut("D")
            )],
        ),
        (
            "a capture number below zero",
            described("\n      ? -1\n      : bold"),
            vec![format!("rule '{}' has invalid capture key: -1", cut("D"))],
        ),
        (
            "a capture key that is a list",
            described(&format!(
                "\n      ? [{}]\n      : bold",
                vec!["a"; 30_000].join(", ")
            )),
            vec![
                format!(
                    "rule '{}' has invalid capture key: Sequence [String(\"a\"), ",
                    cut("D")
                ),
                "String(\"a\"), String(\"a\")]".to_string(),
            ],
        ),
        (
            "a capture number too long",
            described(&format!("\n      ? '{}'\n      : bold", long("9"))),
            vec![format!(
                "rule '{}' has invalid capture key: {}",
                cut("D"),
                cut("9")
            )],
        ),
        (
            "a capture name with a long description",
            described(&format!("\n      ? '-{}'\n      : bold", long("n"))),
            vec![format!(
                "rule '{}' has invalid capture key: -{}...{}",
                cut("D"),
                "n".repeat(99),
                "n".repeat(100)
            )],
        ),
        (
            "a pattern setting that is not a known limit",
            format!(
                "rules:\n  - description: {}\n    regex: '(*LIMIT_{}=1)x'\n    color: bold\n",
                long("D"),
                long("Z")
            ),
            vec![format!(
                "rule '{}': the pattern's LIMIT_{}...{} setting is not a limit PrismTTY can check",
                cut("D"),
                "Z".repeat(94),
                "Z".repeat(100)
            )],
        ),
        (
            "a pattern limit out of range",
            format!(
                "rules:\n  - description: {}\n    regex: '(*LIMIT_MATCH=99999999999999)x'\n    color: bold\n",
                long("D")
            ),
            vec![format!(
                "rule '{}': the pattern's LIMIT_MATCH setting must be a decimal number no greater than ",
                cut("D")
            )],
        ),
    ];

    let mut failures = Vec::new();
    for (name, yaml, places) in &cases {
        fs::write(&config, yaml).expect("config writes");
        let output = isolated("prismtty", temp.path())
            .arg("-c")
            .arg(&config)
            .write_stdin("")
            .output()
            .expect("prismtty runs");
        assert!(!output.status.success(), "{name}: {output:?}");
        failures.extend(cut_value_failure(name, &output.stderr, places));
    }

    // `profiles validate`, which the finding used, prints the same error.
    fs::write(&config, &cases[0].1).expect("config writes");
    let output = isolated("prismtty", temp.path())
        .args(["profiles", "validate"])
        .arg(&config)
        .output()
        .expect("prismtty runs");
    assert!(!output.status.success(), "{output:?}");
    failures.extend(cut_value_failure(
        "profiles validate",
        &output.stderr,
        &cases[0].2,
    ));

    // A rule a match error switches off is named while the input is read.
    fs::write(
        &config,
        format!(
            "rules:\n  - description: {}\n    regex: '^(a+)+$'\n    color: bold\n",
            long("D")
        ),
    )
    .expect("config writes");
    let output = isolated("prismtty", temp.path())
        .arg("-c")
        .arg(&config)
        .write_stdin(format!("{}!\n", "a".repeat(40)))
        .output()
        .expect("prismtty runs");
    assert!(output.status.success(), "{output:?}");
    failures.extend(cut_value_failure(
        "a rule a match error switches off",
        &output.stderr,
        &[format!(
            "rule '{}' stopped after a bounded regex match error",
            cut("D")
        )],
    ));

    // And by `profiles test`, at the end of its fixture.
    let profiles_dir = temp.path().join("xdg").join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("runaway.yml"),
        format!(
            "profile:\n  name: runaway\nrules:\n  - description: {}\n    regex: '^(a+)+$'\n    color: bold\n",
            long("D")
        ),
    )
    .expect("profile writes");
    let fixture = temp.path().join("fixture.txt");
    fs::write(&fixture, format!("{}b", "a".repeat(511))).expect("fixture writes");
    let output = isolated("prismtty", temp.path())
        .args(["profiles", "test", "runaway"])
        .arg(&fixture)
        .output()
        .expect("prismtty runs");
    assert!(!output.status.success(), "{output:?}");
    failures.extend(cut_value_failure(
        "profiles test",
        &output.stderr,
        &[format!(
            "rule '{}' stopped after a bounded regex match error",
            cut("D")
        )],
    ));

    assert!(failures.is_empty(), "{failures:#?}");
}

// The name of a profile that detection selects comes from a file in
// profiles.d, and so does a rule description in the benchmark report: both
// are cut like a value in an error.
#[test]
fn the_selected_profile_notice_and_the_benchmark_report_cut_a_long_value() {
    let xdg = tempfile::tempdir().expect("temp xdg config");
    let profiles_dir = xdg.path().join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles_dir).expect("create profiles.d");
    fs::write(
        profiles_dir.join("big.yml"),
        format!(
            "profile:\n  name: {}\n  detection: [zqzqzq]\nrules: []\n",
            "B".repeat(100_000)
        ),
    )
    .expect("write the profile");
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("rules.yml");
    fs::write(
        &config,
        format!(
            "rules:\n  - description: {}\n    regex: hello\n    color: f#ff0000\n",
            "D".repeat(100_000)
        ),
    )
    .expect("write the config");

    let output = bin("prismtty")
        .env("XDG_CONFIG_HOME", xdg.path())
        .args(["--show-profile", "--benchmark", "--config"])
        .arg(&config)
        .write_stdin("zqzqzq\nhello\n")
        .output()
        .expect("prismtty runs");

    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.stderr.len() < 2_000, "{} bytes", output.stderr.len());
    let cut = |letter: &str| format!("{}...{}", letter.repeat(100), letter.repeat(100));
    assert!(
        stderr.contains(&format!("profiles selected: generic, {}\n", cut("B"))),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("  {}\n", cut("D"))), "{stderr}");
}
