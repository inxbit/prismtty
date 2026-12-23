//! An error in the content of a configuration or profile file, a trace file
//! that cannot be opened and an unreadable profiles.d directory name their
//! file; before, the message named none. The notice about a profiles.d
//! profile that replaces another says which one it replaces. A path, a
//! profile name or an argument a message repeats is escaped and cut like any
//! other value from outside.
//!
//! Every run gets its own HOME, XDG_CONFIG_HOME and PRISMTTY_RUNTIME_DIR in a
//! temporary directory, and runs in that directory.

use assert_cmd::Command;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const OK_CONFIG: &str = "rules:\n  - description: hi\n    regex: hi\n    color: bold\n";

const COMPILE_ERROR: &str = "rule 'word' failed to compile: PCRE2: error compiling pattern at offset 6: missing closing parenthesis";

fn isolated(bin: &str, dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin(bin).expect("binary exists");
    cmd.env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", dir.join("runtime"))
        .current_dir(dir);
    cmd
}

/// Runs `bin args` in `dir` with `stdin`; returns the exit code and stderr.
fn run(bin: &str, dir: &Path, args: &[&str], stdin: &str) -> (Option<i32>, String) {
    let output = isolated(bin, dir)
        .args(args)
        .write_stdin(stdin)
        .output()
        .expect("prismtty runs");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn profiles_d(dir: &Path) -> PathBuf {
    let profiles = dir.join("xdg").join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles).expect("profiles.d creates");
    profiles
}

fn os_error(code: i32) -> String {
    std::io::Error::from_raw_os_error(code).to_string()
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Whether this machine has a system configuration file, which a run without
/// `-c` reads after the test's own files.
fn system_config_exists() -> bool {
    let dir = Path::new("/etc/chromaterm");
    dir.join("chromaterm.yml").exists() || dir.join("chromaterm.yaml").exists()
}

// A file name can hold any byte but `/` and NUL. It is written escaped: an
// ESC in it starts no escape sequence and a line feed starts no second line.
// One bad file in profiles.d fails every run, as before, and the error now
// says which file to open.
#[test]
fn an_error_in_a_profiles_d_file_names_the_file_escaped() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    fs::write(
        profiles.join("b\u{1b}]0;T\u{7}\nx.yml"),
        "profile:\n  name: beta\nrules:\n  - description: word\n    regex: beta\n    color: f#00ff0\n",
    )
    .expect("profile writes");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    fs::write(
        temp.path().join("good.yml"),
        "profile:\n  name: good\nrules: []\n",
    )
    .expect("profile writes");
    let expected = format!(
        "prismtty: in {}/b\\x1b]0;T\\x07\\nx.yml: rule 'word' has invalid style: expected 6 hex digits in '#00ff0'\n",
        profiles.display()
    );

    for args in [
        &["-c", "ok.yml"][..],
        &["profiles", "list"],
        &["profiles", "validate", "good.yml"],
    ] {
        assert_eq!(
            run("prismtty", temp.path(), args, "hi\n"),
            (Some(1), expected.clone()),
            "{args:?}"
        );
    }
}

#[test]
fn each_kind_of_error_in_a_profiles_d_file_names_the_file() {
    let cases = [
        (
            "eps.yml",
            "profile:\n  name: eps\nrules:\n  - regex: \"(e)ps\"\n    color:\n      bad-key: bold\n",
            "rule 'rule 1' has invalid capture key: bad-key",
        ),
        (
            "delta.yml",
            "rules:\n  - description: word\n    regex: delta\n    color: bold\n",
            "profile files must include profile.name",
        ),
        (
            "pal.yml",
            "profile:\n  name: pal\npalette:\n  p: \"#12\"\nrules: []\n",
            "palette has invalid color: expected 6 hex digits in '#12'",
        ),
        (
            "runtime.yml",
            "profile:\n  name: r\n  runtime:\n    priority: 5\n    startup_prompt: cisco_host_marker\n    runtime_prompt: cisco_host_marker\n    strong_signals: []\nrules: []\n",
            "the profile.runtime field is reserved for built-in profiles in this PrismTTY version",
        ),
    ];
    for (file, yaml, message) in cases {
        let temp = tempfile::tempdir().expect("tempdir");
        let profiles = profiles_d(temp.path());
        fs::write(profiles.join(file), yaml).expect("profile writes");
        fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");

        assert_eq!(
            run("prismtty", temp.path(), &["-c", "ok.yml"], "hi\n"),
            (
                Some(1),
                format!("prismtty: in {}/{file}: {message}\n", profiles.display())
            ),
            "{file}"
        );
    }
}

// A rule is compiled only when its profile is used, so the error is found
// later than the file is read: when a session starts with the profile, when
// `profiles test` or `profiles validate` uses it, or when the output names
// the device mid-session, where the switch is refused and the run goes on.
#[test]
fn a_profiles_d_rule_that_does_not_compile_names_the_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    fs::write(
        profiles.join("gamma.yml"),
        "profile:\n  name: gamma\n  detection: [GammaOS]\nrules:\n  - description: word\n    regex: \"gam(ma\"\n    color: f#00ff00\n",
    )
    .expect("profile writes");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    fs::write(
        temp.path().join("child.yml"),
        "profile:\n  name: child\n  inherits: [gamma]\nrules: []\n",
    )
    .expect("profile writes");
    fs::write(temp.path().join("fixture.txt"), "gamma\n").expect("fixture writes");
    let error = format!("in {}/gamma.yml: {COMPILE_ERROR}", profiles.display());

    for args in [
        &["-c", "ok.yml", "-p", "gamma"][..],
        &["profiles", "test", "gamma", "fixture.txt"],
        &["profiles", "validate", "child.yml"],
    ] {
        assert_eq!(
            run("prismtty", temp.path(), args, "gamma\n"),
            (Some(1), format!("prismtty: {error}\n")),
            "{args:?}"
        );
    }
    assert_eq!(
        run(
            "prismtty",
            temp.path(),
            &["-c", "ok.yml"],
            "GammaOS v1\ngamma\n"
        ),
        (
            Some(0),
            format!(
                "prismtty: automatic profile switch ignored; keeping last known good rules: {error}\n"
            )
        )
    );
}

// A profiles.d file that turns bad while a session runs: each reload is
// refused with the file named, and the session goes on with the rules it had.
#[test]
fn a_reload_refused_for_a_bad_profiles_d_file_names_the_file() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    let mine = profiles.join("mine.yml");
    let profile = |regex: &str, color: &str| {
        format!(
            "profile:\n  name: mine\nrules:\n  - description: word\n    regex: \"{regex}\"\n    color: {color}\n"
        )
    };
    fs::write(&mine, profile("alpha", "f#00ff00")).expect("profile writes");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let command = || {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("prismtty"));
        command
            .env("HOME", temp.path().join("home"))
            .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .current_dir(temp.path());
        command
    };
    let mut session = command()
        .args(["-c", "ok.yml", "-p", "mine"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("prismtty starts");
    let mut stdin = session.stdin.take().expect("stdin is piped");
    let mut stdout = BufReader::new(session.stdout.take().expect("stdout is piped"));
    // The session registers for reload before it reads its first line, and
    // checks for a request each time it reads.
    let mut line = |input: &str| {
        stdin.write_all(input.as_bytes()).expect("input writes");
        let mut output = String::new();
        stdout.read_line(&mut output).expect("output reads");
        output
    };
    let reload = || {
        let output = command().arg("--reload").output().expect("reload runs");
        assert!(output.status.success(), "{output:?}");
    };

    let before = line("alpha one\n");
    fs::write(&mine, profile("alpha", "f#00ff0")).expect("profile writes");
    reload();
    let after_bad_style = line("alpha one\n");
    fs::write(&mine, profile("gam(ma", "f#00ff00")).expect("profile writes");
    reload();
    let after_bad_rule = line("alpha one\n");
    // One line more than the 64 that may start with %TAG.
    let tag_lines: String = (0..65)
        .map(|n| format!("%TAG !h{n}! tag:example.com,2026:\n"))
        .collect();
    let tagged = format!("{tag_lines}---\n{}", profile("alpha", "f#00ff00"));
    fs::write(&mine, tagged).expect("profile writes");
    reload();
    let after_tag_lines = line("alpha one\n");
    drop(line);
    drop(stdin);
    let output = session.wait_with_output().expect("prismtty exits");

    assert!(before.contains("\u{1b}["), "{before:?}");
    assert_eq!(after_bad_style, before);
    assert_eq!(after_bad_rule, before);
    assert_eq!(after_tag_lines, before);
    assert_eq!(output.status.code(), Some(0));
    let refused = "prismtty: reload ignored; keeping last known good configuration";
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "{refused}: in {p}: rule 'word' has invalid style: expected 6 hex digits in '#00ff0'\n\
             {refused}: in {p}: {COMPILE_ERROR}\n\
             {refused}: failed to parse YAML in {p}: YAML has more than 64 lines that start with %TAG\n",
            p = mine.display()
        )
    );
}

#[test]
fn an_error_in_a_configuration_file_names_the_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    for (file, yaml) in [
        (
            "style.yml",
            "rules:\n  - description: word\n    regex: aaa\n    color: f#00ff0\n",
        ),
        (
            "regex.yml",
            "rules:\n  - description: word\n    regex: \"gam(ma\"\n    color: bold\n",
        ),
        (
            "capture.yml",
            "rules:\n  - regex: x\n    color:\n      1: bold\n",
        ),
        (
            "profile.yml",
            "profile:\n  name: p\nrules:\n  - description: word\n    regex: aaa\n    color: bold blinking\n",
        ),
        (
            "profile-regex.yml",
            "profile:\n  name: p\nrules:\n  - description: word\n    regex: \"gam(ma\"\n    color: bold\n",
        ),
    ] {
        fs::write(temp.path().join(file), yaml).expect("file writes");
    }
    let cases = [
        (
            &["-c", "style.yml"][..],
            "in style.yml: rule 'word' has invalid style: expected 6 hex digits in '#00ff0'"
                .to_string(),
        ),
        (
            &["-c", "regex.yml"],
            format!("in regex.yml: {COMPILE_ERROR}"),
        ),
        (
            &["-c", "capture.yml"],
            "in capture.yml: rule 1 references capture '1' that does not exist".to_string(),
        ),
        (
            &["profiles", "validate", "profile.yml"],
            "in profile.yml: rule 'word' has invalid style: unsupported style token 'blinking'"
                .to_string(),
        ),
        (
            &["profiles", "validate", "profile-regex.yml"],
            format!("in profile-regex.yml: {COMPILE_ERROR}"),
        ),
    ];
    for (args, error) in cases {
        assert_eq!(
            run("prismtty", temp.path(), args, "hi\n"),
            (Some(1), format!("prismtty: {error}\n")),
            "{args:?}"
        );
    }
}

// Without `-c`, every default configuration file that exists is read and
// their rules are merged: the error names the one that is bad.
// Reading stops at the bad file: /etc/chromaterm, searched last, is not read.
#[test]
fn an_error_in_one_of_two_default_configuration_files_names_that_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(temp.path().join("home")).expect("home creates");
    fs::write(
        temp.path().join("home").join(".chromaterm.yml"),
        "rules:\n  - description: word\n    regex: aaa\n    color: f#ff0000\n",
    )
    .expect("config writes");
    let bad = temp.path().join("xdg").join("prismtty").join("config.yml");
    fs::create_dir_all(bad.parent().expect("config has a directory")).expect("config dir creates");
    fs::write(
        &bad,
        "rules:\n  - description: word\n    regex: bbb\n    color: bold blinking\n",
    )
    .expect("config writes");

    assert_eq!(
        run("prismtty", temp.path(), &[], "hi\n"),
        (
            Some(1),
            format!(
                "prismtty: in {}: rule 'word' has invalid style: unsupported style token 'blinking'\n",
                bad.display()
            )
        )
    );
}

// The trace file is opened the same way in stdin mode and for a wrapped
// command. A path longer than 4096 characters, more than any system opens,
// is cut to its first and last 100 characters.
#[test]
fn a_trace_file_that_cannot_be_opened_is_named() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    fs::create_dir(temp.path().join("tr")).expect("directory creates");
    fs::write(temp.path().join("target.log"), "").expect("target writes");
    std::os::unix::fs::symlink(temp.path().join("target.log"), temp.path().join("link.log"))
        .expect("symlink creates");
    let read_only = temp.path().join("ro");
    fs::create_dir(&read_only).expect("directory creates");
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500)).expect("mode sets");
    let long = format!(
        "{}{}{}",
        "a".repeat(100),
        "m".repeat(5_000),
        "z".repeat(100)
    );
    let long_shown = format!("{}...{}", "a".repeat(100), "z".repeat(100));
    let mut cases = vec![
        ("missing/t.log", "missing/t.log", os_error(libc::ENOENT)),
        ("tr", "tr", os_error(libc::EISDIR)),
        ("link.log", "link.log", os_error(libc::ELOOP)),
        (
            long.as_str(),
            long_shown.as_str(),
            os_error(libc::ENAMETOOLONG),
        ),
    ];
    if !is_root() {
        cases.push(("ro/t.log", "ro/t.log", os_error(libc::EACCES)));
    }

    let mut results = Vec::new();
    for (path, shown, error) in &cases {
        let expected = (
            Some(1),
            format!("prismtty: I/O error: cannot open trace file {shown}: {error}\n"),
        );
        let stdin_mode = run(
            "prismtty",
            temp.path(),
            &["-c", "ok.yml", "--trace-io", path],
            "hi\n",
        );
        let wrapped = run(
            "prismtty",
            temp.path(),
            &["-c", "ok.yml", "--trace-io", path, "true"],
            "",
        );
        results.push((shown.to_string(), stdin_mode, wrapped, expected));
    }
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o700)).expect("mode sets");
    for (shown, stdin_mode, wrapped, expected) in results {
        assert_eq!(stdin_mode, expected, "stdin mode, {shown}");
        assert_eq!(wrapped, expected, "wrapped command, {shown}");
    }
}

#[test]
fn an_unreadable_profiles_d_directory_is_named() {
    if is_root() {
        // Root reads the directory whatever its mode.
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o000)).expect("mode sets");

    let list = run("prismtty", temp.path(), &["profiles", "list"], "");
    let session = run("prismtty", temp.path(), &["-c", "ok.yml"], "hi\n");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o755)).expect("mode sets");

    let expected = (
        Some(1),
        format!(
            "prismtty: I/O error: cannot read profiles.d directory {}: {}\n",
            profiles.display(),
            os_error(libc::EACCES)
        ),
    );
    assert_eq!(list, expected);
    assert_eq!(session, expected);
}

// Two files in profiles.d that define the same profile: the later one
// replaces the earlier one, and no built-in profile has that name.
#[test]
fn a_second_profiles_d_file_with_the_same_name_is_said_to_replace_the_first() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    for (file, rule) in [("a.yml", "from a"), ("b.yml", "from b")] {
        fs::write(
            profiles.join(file),
            format!("profile:\n  name: mine\nrules:\n  - description: {rule}\n    regex: x\n    color: bold\n"),
        )
        .expect("profile writes");
    }

    let output = isolated("prismtty", temp.path())
        .args(["profiles", "show", "mine"])
        .output()
        .expect("prismtty runs");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "prismtty: user profile 'mine' from {p}/b.yml overrides the profile of the same name from {p}/a.yml\n",
            p = profiles.display()
        )
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("rules:\n  - from b\n"),
        "{output:?}"
    );
}

#[test]
fn the_override_notice_names_the_file_and_cuts_a_long_profile_name() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    fs::write(
        profiles.join("cisco.yml"),
        "profile:\n  name: cisco\n  inherits: [generic]\nrules: []\n",
    )
    .expect("profile writes");
    assert_eq!(
        run("prismtty", temp.path(), &["profiles", "show", "cisco"], ""),
        (
            Some(0),
            format!(
                "prismtty: user profile 'cisco' from {}/cisco.yml overrides the built-in profile of the same name\n",
                profiles.display()
            )
        )
    );

    // A name of 100,009 characters that opens with a window-title sequence.
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    for file in ["a.yml", "b.yml"] {
        fs::write(
            profiles.join(file),
            format!(
                "profile:\n  name: \"\\e]0;T\\a{}END\"\nrules: []\n",
                "y".repeat(100_000)
            ),
        )
        .expect("profile writes");
    }
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    assert_eq!(
        run("prismtty", temp.path(), &["-c", "ok.yml"], "hi\n"),
        (
            Some(0),
            format!(
                "prismtty: user profile '\\x1b]0;T\\x07{}...{}END' from {p}/b.yml overrides the profile of the same name from {p}/a.yml\n",
                "y".repeat(94),
                "y".repeat(97),
                p = profiles.display()
            )
        )
    );
}

// An argument an error repeats is cut to its first and last 100 characters,
// as a value from a file is, also a profile name that `profiles test` or
// `-p` looks up.
#[test]
fn a_long_argument_an_error_repeats_is_cut() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    fs::write(temp.path().join("f.txt"), "x\n").expect("fixture writes");
    let long = format!(
        "{}{}{}",
        "a".repeat(100),
        "m".repeat(100_000),
        "z".repeat(100)
    );
    let cut = format!("{}...{}", "a".repeat(100), "z".repeat(100));
    for (args, error) in [
        (
            vec!["profiles", "list", long.as_str()],
            format!("profiles list unexpected argument '{cut}'"),
        ),
        (
            vec!["profiles", long.as_str()],
            format!("unknown profiles subcommand '{cut}'"),
        ),
        (
            vec!["profiles", "show", long.as_str()],
            format!("unknown profile '{cut}'"),
        ),
        (
            vec!["profiles", "test", long.as_str(), "f.txt"],
            format!("unknown profile '{cut}'"),
        ),
        (
            vec!["-c", "ok.yml", "-p", long.as_str()],
            format!("unknown profile '{cut}'"),
        ),
    ] {
        assert_eq!(
            run("prismtty", temp.path(), &args, ""),
            (Some(1), format!("prismtty: {error}\n")),
            "{:?}",
            &args[..2]
        );
    }
}

// The library's loaders return an error in a file's content as the variant
// that says what is wrong, as before: only the command line adds the file
// to the message.
#[test]
fn the_library_loaders_keep_their_error_variants() {
    use prismtty::config::{ConfigError, PrismConfig, load_profile_file};

    let temp = tempfile::tempdir().expect("tempdir");
    let file = |name: &str, yaml: &str| {
        let path = temp.path().join(name);
        fs::write(&path, yaml).expect("file writes");
        path
    };
    let profile = "profile:\n  name: p\n";
    let style = "rules:\n  - description: word\n    regex: aaa\n    color: f#00ff0\n";
    let capture_key = "rules:\n  - regex: \"(e)\"\n    color:\n      bad-key: bold\n";
    let palette = "palette:\n  p: \"#12\"\nrules: []\n";
    let runtime = "profile:\n  name: r\n  runtime:\n    priority: 5\n    startup_prompt: cisco_host_marker\n    runtime_prompt: cisco_host_marker\n    strong_signals: []\nrules: []\n";
    let is_style = |error: &ConfigError| matches!(error, ConfigError::InvalidStyle { .. });
    let is_capture_key =
        |error: &ConfigError| matches!(error, ConfigError::InvalidCaptureKey { .. });
    let is_palette = |error: &ConfigError| matches!(error, ConfigError::InvalidPalette(_));
    type IsVariant = fn(&ConfigError) -> bool;
    let cases: [(&str, &str, IsVariant); 3] = [
        ("style.yml", style, is_style),
        ("capture.yml", capture_key, is_capture_key),
        ("palette.yml", palette, is_palette),
    ];
    for (name, yaml, expected) in cases {
        let error = PrismConfig::from_chromaterm_file(file(name, yaml)).expect_err("file is bad");
        assert!(expected(&error), "from_chromaterm_file {name}: {error:?}");
        let error = load_profile_file(file(name, &format!("{profile}{yaml}"))).expect_err("bad");
        assert!(expected(&error), "load_profile_file {name}: {error:?}");
    }
    let error = load_profile_file(file("nameless.yml", "rules: []\n")).expect_err("no name");
    assert!(
        matches!(error, ConfigError::MissingProfileName),
        "{error:?}"
    );
    let error = load_profile_file(file("runtime.yml", runtime)).expect_err("reserved field");
    assert!(
        matches!(error, ConfigError::ReservedProfileRuntime(_)),
        "{error:?}"
    );
}

// The library's fallible highlighting reports a rule whose match failed by
// its description, cut like a description in any other error.
#[test]
fn a_rule_match_error_cuts_a_long_rule_description() {
    let config = prismtty::config::PrismConfig::from_chromaterm_yaml(&format!(
        "rules:\n  - description: {}\n    regex: '^(a+)+$'\n    color: bold\n",
        "D".repeat(100_000)
    ))
    .expect("config parses");
    let highlighter = prismtty::Highlighter::from_config(config).expect("rule compiles");

    let error = highlighter
        .try_highlight_str(&format!("{}!", "a".repeat(8 * 1024)))
        .expect_err("the match limit is reached");

    assert_eq!(
        error.description,
        format!("{}...{}", "D".repeat(100), "D".repeat(100))
    );
}

fn many_rules(count: usize) -> String {
    let mut yaml = "rules:\n".to_string();
    for index in 0..count {
        yaml.push_str(&format!(
            "  - description: r{index}\n    regex: x{index}\n    color: bold\n"
        ));
    }
    yaml
}

fn one_long_pattern(letter: &str, length: usize) -> String {
    format!(
        "rules:\n  - description: {letter}\n    regex: \"{}\"\n    color: bold\n",
        letter.repeat(length)
    )
}

/// The rules and pattern bytes the generic profile and `files` give together.
fn totals(with_generic: bool, files: &[&str]) -> (usize, usize) {
    let mut rules = Vec::new();
    if with_generic {
        let store = prismtty::ProfileStore::builtin();
        rules.extend(
            prismtty::PrismConfig::from_profiles(&store, &["generic"])
                .expect("generic resolves")
                .rules,
        );
    }
    for yaml in files {
        rules.extend(
            prismtty::PrismConfig::from_chromaterm_yaml(yaml)
                .expect("rules parse")
                .rules,
        );
    }
    let bytes = rules.iter().map(|rule| rule.regex.len()).sum();
    (rules.len(), bytes)
}

// The limit on all rules compiled together is not one file's: its counts are
// of every rule the session compiles, so the message stays as it was and
// names no file, also when the rules of one file alone are over the limit.
#[test]
fn the_limit_on_all_rules_together_names_no_file() {
    let limit = |(rules, bytes): (usize, usize)| {
        (
            Some(1),
            format!(
                "prismtty: configuration contains {rules} rules and {bytes} pattern bytes; limits are 512 rules and 262144 bytes\n"
            ),
        )
    };

    let too_many = many_rules(513);
    let too_long = one_long_pattern("a", 300_000);
    for yaml in [&too_many, &too_long] {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("c.yml"), yaml).expect("config writes");
        assert_eq!(
            run("prismtty", temp.path(), &["-c", "c.yml"], "hi\n"),
            limit(totals(true, &[yaml])),
            "{}",
            yaml.len()
        );
    }

    if system_config_exists() {
        eprintln!("skipped: the default runs would also read the config file in /etc/chromaterm");
    } else {
        // Two default files of 150,000 pattern bytes each: each one alone is
        // refused too, by PCRE2, with another error than the session's.
        let temp = tempfile::tempdir().expect("tempdir");
        let (home, xdg) = (
            one_long_pattern("h", 150_000),
            one_long_pattern("x", 150_000),
        );
        fs::create_dir_all(temp.path().join("home")).expect("home creates");
        fs::write(temp.path().join("home").join(".chromaterm.yml"), &home).expect("config writes");
        let config = temp.path().join("xdg").join("prismtty");
        fs::create_dir_all(&config).expect("config dir creates");
        fs::write(config.join("config.yml"), &xdg).expect("config writes");
        assert_eq!(
            run("prismtty", temp.path(), &[], "hi\n"),
            limit(totals(true, &[&home, &xdg]))
        );

        // The first file's rules alone fail with another error, a missing
        // capture: that is not the error that refused the session.
        let home = format!("{home}  - regex: x\n    color:\n      1: bold\n");
        fs::write(temp.path().join("home").join(".chromaterm.yml"), &home).expect("config writes");
        assert_eq!(
            run("prismtty", temp.path(), &[], "hi\n"),
            limit(totals(true, &[&home, &xdg]))
        );
    }

    // A profile without rules: the file's counts are the session's.
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(
        profiles_d(temp.path()).join("empty.yml"),
        "profile:\n  name: empty\nrules: []\n",
    )
    .expect("profile writes");
    fs::write(temp.path().join("c.yml"), &too_many).expect("config writes");
    assert_eq!(
        run(
            "prismtty",
            temp.path(),
            &["-c", "c.yml", "-p", "empty"],
            "hi\n"
        ),
        limit(totals(false, &[&too_many]))
    );
}

// The notice is written as it is made, not escaped on the way out: the path
// escape is all that keeps a control character in a file name off the
// terminal.
#[test]
fn the_override_notice_escapes_both_file_names() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    for file in ["e\u{1b}]0;T\u{7}\nx1.yml", "e\u{1b}]0;T\u{7}\nx2.yml"] {
        fs::write(profiles.join(file), "profile:\n  name: cisco\nrules: []\n")
            .expect("profile writes");
    }
    let p = profiles.display();
    assert_eq!(
        run("prismtty", temp.path(), &["profiles", "show", "cisco"], ""),
        (
            Some(0),
            format!(
                "prismtty: user profile 'cisco' from {p}/e\\x1b]0;T\\x07\\nx1.yml overrides the built-in profile of the same name\n\
                 prismtty: user profile 'cisco' from {p}/e\\x1b]0;T\\x07\\nx2.yml overrides the profile of the same name from {p}/e\\x1b]0;T\\x07\\nx1.yml\n"
            )
        )
    );
}

// Two default files with the same rule that does not compile: the error is
// the first file's, and the first file is named.
#[test]
fn of_two_configuration_files_that_fail_alike_the_first_is_named() {
    if system_config_exists() {
        eprintln!("skipped: this test would also read the config file in /etc/chromaterm");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let bad = "rules:\n  - description: word\n    regex: \"gam(ma\"\n    color: bold\n";
    let first = temp.path().join("home").join(".chromaterm.yml");
    let second = temp.path().join("xdg").join("prismtty").join("config.yml");
    for path in [&first, &second] {
        fs::create_dir_all(path.parent().expect("file has a directory")).expect("dir creates");
        fs::write(path, bad).expect("config writes");
    }
    assert_eq!(
        run("prismtty", temp.path(), &[], "hi\n"),
        (
            Some(1),
            format!("prismtty: in {}: {COMPILE_ERROR}\n", first.display())
        )
    );
}

// The library's `ConfigError::Read` and `ConfigError::YamlFile` write the
// path escaped: a line feed in a file name starts no second line.
#[test]
fn read_and_yaml_errors_escape_the_path() {
    use prismtty::config::PrismConfig;

    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().display();
    let missing = temp.path().join("m\u{1b}\n.yml");
    assert_eq!(
        PrismConfig::from_chromaterm_file(&missing)
            .expect_err("the file is missing")
            .to_string(),
        format!(
            "failed to read {dir}/m\\x1b\\n.yml: {}",
            os_error(libc::ENOENT)
        )
    );
    let unparsable = temp.path().join("y\u{1b}\n.yml");
    fs::write(&unparsable, "rules: [\n").expect("file writes");
    assert_eq!(
        PrismConfig::from_chromaterm_file(&unparsable)
            .expect_err("the YAML does not parse")
            .to_string(),
        format!(
            "failed to parse YAML in {dir}/y\\x1b\\n.yml: did not find expected node content at line 2 column 1, while parsing a flow node"
        )
    );
}

// A path that the message about it repeats, such as a directory given as a
// file or a FIFO given as the trace file, is escaped where the message is
// made: a line feed in it starts no second line.
#[test]
fn a_path_is_escaped_where_the_message_is_made() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let name = "n\u{1b}]0;T\u{7}\nprismtty: forged";
    let shown = "n\\x1b]0;T\\x07\\nprismtty: forged";
    fs::create_dir(temp.path().join(name)).expect("directory creates");
    let fifo = format!("{name}.fifo");
    let fifo_path = std::ffi::CString::new(
        temp.path()
            .join(&fifo)
            .into_os_string()
            .into_encoded_bytes(),
    )
    .expect("path has no NUL");
    // SAFETY: mkfifo reads a NUL-terminated path that outlives the call.
    let made = unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) };
    assert_eq!(made, 0, "mkfifo");

    for args in [&["-c", name][..], &["profiles", "validate", name]] {
        assert_eq!(
            run("prismtty", temp.path(), args, "hi\n"),
            (
                Some(1),
                format!(
                    "prismtty: failed to read {shown}: config path is not a regular file: {shown}\n"
                )
            ),
            "{args:?}"
        );
    }
    assert_eq!(
        run(
            "prismtty",
            temp.path(),
            &["-c", "ok.yml", "--trace-io", &fifo],
            "hi\n"
        ),
        (
            Some(1),
            format!("prismtty: I/O error: trace path is not a regular file: {shown}.fifo\n")
        )
    );
    let log = format!("{name}.log");
    fs::write(temp.path().join(&log), "").expect("trace writes");
    fs::set_permissions(temp.path().join(&log), fs::Permissions::from_mode(0o644))
        .expect("mode sets");
    assert_eq!(
        run(
            "prismtty",
            temp.path(),
            &["-c", "ok.yml", "--trace-io", &log],
            "hi\n"
        ),
        (
            Some(1),
            format!(
                "prismtty: I/O error: trace file permissions must be 0600, found 644: {shown}.log\n"
            )
        )
    );
}

// The trace file checks that refuse a file the system opened name the path
// themselves; it is not named a second time.
#[test]
fn a_trace_file_refused_by_its_own_checks_is_named_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let fifo = std::ffi::CString::new(
        temp.path()
            .join("fifo")
            .into_os_string()
            .into_encoded_bytes(),
    )
    .expect("path has no NUL");
    // SAFETY: mkfifo reads a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "mkfifo");
    fs::write(temp.path().join("t.log"), "").expect("trace writes");
    fs::set_permissions(temp.path().join("t.log"), fs::Permissions::from_mode(0o644))
        .expect("mode sets");

    for (path, error) in [
        ("fifo", "trace path is not a regular file: fifo"),
        (
            "t.log",
            "trace file permissions must be 0600, found 644: t.log",
        ),
    ] {
        assert_eq!(
            run(
                "prismtty",
                temp.path(),
                &["-c", "ok.yml", "--trace-io", path],
                "hi\n"
            ),
            (Some(1), format!("prismtty: I/O error: {error}\n")),
            "{path}"
        );
    }
}

// A profiles.d file whose profile takes the store over a limit on all
// profiles together, here the detection hints, is named.
#[test]
fn a_profiles_d_file_over_a_limit_of_the_store_is_named() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    for file in 0..17 {
        let hints: Vec<String> = (0..32).map(|hint| format!("h{file}_{hint}")).collect();
        fs::write(
            profiles.join(format!("p{file:02}.yml")),
            format!(
                "profile:\n  name: p{file}\n  detection: [{}]\nrules: []\n",
                hints.join(", ")
            ),
        )
        .expect("profile writes");
    }
    let (code, stderr) = run("prismtty", temp.path(), &["profiles", "list"], "");
    assert_eq!(code, Some(1), "{stderr}");
    let named = format!("prismtty: in {}/p", profiles.display());
    assert!(
        stderr.starts_with(&named)
            && stderr.contains(".yml: profile store detection hint count is ")
            && stderr.ends_with("; limit is 512\n")
            && stderr.lines().count() == 1,
        "{stderr}"
    );
}

// The path a spawn error names starts with the working directory, which the
// user did not type: a line feed in its name starts no second line. A message
// of several lines keeps its own. A command name not found in PATH is escaped
// too.
#[test]
fn a_spawn_error_escapes_the_working_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("ok.yml");
    fs::write(&config, OK_CONFIG).expect("config writes");
    let name = "n\u{1b}]0;T\u{7}\nprismtty: forged";
    let cwd = temp.path().join(name);
    fs::create_dir(&cwd).expect("directory creates");
    fs::create_dir(cwd.join("adir")).expect("directory creates");
    fs::create_dir(cwd.join("empty")).expect("directory creates");
    for (file, text, mode) in [
        ("noexec", "", 0o644),
        ("script", "#!/nonexistent/interpreter\n", 0o755),
    ] {
        fs::write(cwd.join(file), text).expect("file writes");
        fs::set_permissions(cwd.join(file), fs::Permissions::from_mode(mode)).expect("mode sets");
    }
    fs::create_dir(cwd.join("bin")).expect("directory creates");
    fs::write(cwd.join("bin").join("tool"), "").expect("file writes");
    fs::set_permissions(
        cwd.join("bin").join("tool"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("mode sets");
    fs::create_dir_all(cwd.join("sub").join("tool")).expect("directory creates");
    // The working directory as the system reports it (`/private/var` on
    // macOS for `/var`).
    let shown = format!(
        "{}/n\\x1b]0;T\\x07\\nprismtty: forged",
        fs::canonicalize(temp.path())
            .expect("tempdir resolves")
            .display()
    );

    for (program, path, expected) in [
        (
            "./missing",
            None,
            (
                Some(127),
                format!(
                    "prismtty: PTY error: Unable to spawn {shown}/./missing because it does not exist\n"
                ),
            ),
        ),
        (
            "./noexec",
            None,
            (
                Some(126),
                format!(
                    "prismtty: PTY error: Unable to spawn {shown}/./noexec because it is not executable\n"
                ),
            ),
        ),
        (
            "./adir",
            None,
            (
                Some(126),
                format!(
                    "prismtty: PTY error: Unable to spawn {shown}/./adir because it is a directory\n"
                ),
            ),
        ),
        (
            "./script",
            None,
            (
                Some(127),
                format!(
                    "prismtty: PTY error: Unable to spawn {shown}/./script because of a bad interpreter \"/nonexistent/interpreter\"\n"
                ),
            ),
        ),
        (
            "tool",
            Some("bin:sub"),
            (
                Some(126),
                format!(
                    "prismtty: PTY error: Unable to spawn tool because:\n\
                     prismtty: {shown}/bin/tool exists but is not executable.\n\
                     prismtty: {shown}/sub/tool exists but is a directory.\n\
                     prismtty: No viable candidates found in PATH \"bin:sub\"\n"
                ),
            ),
        ),
        (
            name,
            Some("empty"),
            (
                Some(127),
                "prismtty: PTY error: Unable to spawn n\\x1b]0;T\\x07\\nprismtty: forged because:\n\
                 prismtty: No viable candidates found in PATH \"empty\"\n"
                    .to_string(),
            ),
        ),
    ] {
        let mut command = isolated("prismtty", temp.path());
        command
            .current_dir(&cwd)
            .arg("-c")
            .arg(&config)
            .arg(program)
            .write_stdin("");
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let output = command.output().expect("prismtty runs");
        assert_eq!(
            (
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).into_owned()
            ),
            expected,
            "{program:?}"
        );
    }
}

// A command whose caller's directory cannot be entered starts in $HOME. A
// $HOME it cannot enter either is named escaped, and so is the command.
#[test]
fn a_home_the_command_cannot_start_in_is_named_escaped() {
    // Root enters a directory of mode 000.
    if is_root() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("ok.yml");
    fs::write(&config, OK_CONFIG).expect("config writes");
    let name = "n\u{1b}]0;T\u{7}\nprismtty: forged";
    let shown = "n\\x1b]0;T\\x07\\nprismtty: forged";
    let dir = temp.path().display();
    fs::create_dir(temp.path().join(name)).expect("directory creates");
    let script = temp.path().join(name).join("ok.sh");
    fs::write(&script, "#!/bin/sh\n").expect("script writes");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("mode sets");
    let locked = temp.path().join("locked");
    fs::create_dir(&locked).expect("directory creates");
    // The shell enters `locked`, takes away the right to enter it, and starts
    // prismtty there.
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            "cd \"$1\" && chmod 0 . && exec \"$2\" -c \"$3\" \"$4\"",
            "sh",
        ])
        .arg(&locked)
        .arg(assert_cmd::cargo::cargo_bin("prismtty"))
        .arg(&config)
        .arg(&script)
        .env("HOME", temp.path().join(format!("home-{name}")))
        .env("XDG_CONFIG_HOME", temp.path().join("xdg"))
        .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
        .write_stdin("")
        .output();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("mode sets");
    let output = output.expect("prismtty runs");
    assert_eq!(
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned()
        ),
        (
            Some(1),
            format!(
                "prismtty: cannot enter the current directory; running the command in $HOME\n\
                 prismtty: PTY error: Unable to enter {dir}/home-{shown} to spawn {dir}/{shown}/ok.sh: {}\n",
                os_error(libc::ENOENT)
            )
        )
    );
}

// `--reload` writes an error line by line, so a runtime directory it cannot
// use is escaped where the message is made. A session writes its notice
// escaped as a whole, as before: escaped twice, the path reads the same. Only
// `--reload` writes the reload file, so only it fails on a directory there.
#[test]
fn a_runtime_directory_that_cannot_be_used_is_named_escaped() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let name = "n\u{1b}]0;T\u{7}\nprismtty: forged";
    let shown = "n\\x1b]0;T\\x07\\nprismtty: forged";
    let dir = temp.path().display();
    // A regular file where the directory should be.
    fs::write(temp.path().join(name), "").expect("file writes");
    // Each case: the runtime directory, the error, whether a session says it.
    let mut cases = vec![(
        temp.path().join(name),
        format!("runtime path is not a directory: {dir}/{shown}"),
        true,
    )];
    // A missing parent that cannot be created.
    let read_only = temp.path().join("ro");
    fs::create_dir(&read_only).expect("directory creates");
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500)).expect("mode sets");
    if !is_root() {
        cases.push((
            read_only.join(name).join("rt"),
            format!(
                "cannot create runtime directory {dir}/ro/{shown}: {}",
                os_error(libc::EACCES)
            ),
            true,
        ));
    }
    // A directory other users can write to.
    let open = temp.path().join("open").join(name);
    fs::create_dir_all(&open).expect("directory creates");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).expect("mode sets");
    cases.push((
        open,
        format!(
            "runtime directory is writable by other users: {dir}/open/{shown} (set PRISMTTY_RUNTIME_DIR to a private directory)"
        ),
        true,
    ));
    // A FIFO where the pid directory should be.
    let fifo = temp.path().join("fifo").join(name);
    fs::create_dir_all(&fifo).expect("directory creates");
    fs::set_permissions(&fifo, fs::Permissions::from_mode(0o700)).expect("mode sets");
    let pids = std::ffi::CString::new(fifo.join("pids.d").as_os_str().as_encoded_bytes())
        .expect("path has no NUL");
    // SAFETY: `pids` is a valid NUL-terminated path in the test's tempdir.
    assert_eq!(unsafe { libc::mkfifo(pids.as_ptr(), 0o600) }, 0, "mkfifo");
    cases.push((
        fifo,
        format!("runtime pid path is not a directory: {dir}/fifo/{shown}/pids.d"),
        true,
    ));
    // A directory where the reload file should be.
    let reload_dir = temp.path().join("reload").join(name);
    fs::create_dir_all(reload_dir.join("reload")).expect("directory creates");
    fs::set_permissions(&reload_dir, fs::Permissions::from_mode(0o700)).expect("mode sets");
    cases.push((
        reload_dir,
        format!("runtime path is not a regular file: {dir}/reload/{shown}/reload"),
        false,
    ));

    let mut results = Vec::new();
    for (runtime, error, said_by_session) in &cases {
        let reload = isolated("prismtty", temp.path())
            .env("PRISMTTY_RUNTIME_DIR", runtime)
            .arg("--reload")
            .output()
            .expect("prismtty runs");
        let session = isolated("prismtty", temp.path())
            .env("PRISMTTY_RUNTIME_DIR", runtime)
            .args(["-c", "ok.yml"])
            .write_stdin("hi\n")
            .output()
            .expect("prismtty runs");
        results.push((runtime, error, said_by_session, reload, session));
    }
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o700)).expect("mode sets");
    for (runtime, error, said_by_session, reload, session) in results {
        assert_eq!(
            (
                reload.status.code(),
                String::from_utf8_lossy(&reload.stderr).into_owned()
            ),
            (Some(1), format!("prismtty: I/O error: {error}\n")),
            "--reload {runtime:?}"
        );
        let notice = if *said_by_session {
            format!("prismtty: live reload disabled for this session: {error}\n")
        } else {
            String::new()
        };
        assert_eq!(
            (
                session.status.code(),
                String::from_utf8_lossy(&session.stderr).into_owned()
            ),
            (Some(0), notice),
            "session {runtime:?}"
        );
    }
}

// The message about an inheritance cycle repeats each profile name cut and
// escaped, as an unknown profile name is: a line feed in the name of a
// profiles.d profile starts no second line, and a name of 250 characters (an
// `inherits` entry in a file can have 256 bytes) is cut. The cycle is found
// when one profile is selected and when two selected profiles inherit each
// other.
#[test]
fn an_inheritance_cycle_cuts_and_escapes_each_profile_name() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profiles = profiles_d(temp.path());
    let forged = "\"n\\e]0;T\\a\\nprismtty: forged\"";
    let long = format!("L{}Z", "m".repeat(248));
    for (file, name, parent) in [
        ("a.yml", "a", forged),
        ("b.yml", forged, "a"),
        ("c.yml", "c", long.as_str()),
        ("l.yml", long.as_str(), "c"),
    ] {
        fs::write(
            profiles.join(file),
            format!("profile:\n  name: {name}\n  inherits: [{parent}]\nrules: []\n"),
        )
        .expect("profile writes");
    }
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let escaped = "a -> n\\x1b]0;T\\x07\\nprismtty: forged -> a".to_string();
    let cut = format!("c -> L{}...{}Z -> c", "m".repeat(99), "m".repeat(99));

    for (args, cycle) in [
        (vec!["-c", "ok.yml", "-p", "a"], escaped.clone()),
        (
            vec![
                "-c",
                "ok.yml",
                "-p",
                "a",
                "-p",
                "n\u{1b}]0;T\u{7}\nprismtty: forged",
            ],
            escaped,
        ),
        (vec!["-c", "ok.yml", "-p", "c"], cut.clone()),
        (vec!["-c", "ok.yml", "-p", "c", "-p", long.as_str()], cut),
    ] {
        assert_eq!(
            run("prismtty", temp.path(), &args, "hi\n"),
            (
                Some(1),
                format!("prismtty: cyclic profile inheritance: {cycle}\n")
            ),
            "{:?}",
            &args[2..]
        );
    }
}

// An unknown profile name is cut and escaped on each route that looks one
// up: `-p NAME`, an `inherits` entry of the selected profile, and a second
// `-p`, which is looked up while the selected profiles are put in order.
#[test]
fn an_unknown_profile_name_is_cut_and_escaped_on_every_route() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(
        profiles_d(temp.path()).join("child.yml"),
        "profile:\n  name: child\n  inherits: [\"n\\e]0;T\\a\\nprismtty: forged\"]\nrules: []\n",
    )
    .expect("profile writes");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let name = "n\u{1b}]0;T\u{7}\nprismtty: forged";
    let shown = "n\\x1b]0;T\\x07\\nprismtty: forged";
    // 24 characters of the name, then 76 of the `m`s, are its first 100.
    let long = format!("{name}{}{}", "m".repeat(100_000), "z".repeat(100));
    let long_shown = format!("{shown}{}...{}", "m".repeat(76), "z".repeat(100));

    for (route, args, error) in [
        ("-p", vec!["-c", "ok.yml", "-p", name], shown.to_string()),
        (
            "inherits",
            vec!["-c", "ok.yml", "-p", "child"],
            shown.to_string(),
        ),
        (
            "second -p",
            vec!["-c", "ok.yml", "-p", "generic", "-p", long.as_str()],
            long_shown,
        ),
    ] {
        assert_eq!(
            run("prismtty", temp.path(), &args, "hi\n"),
            (Some(1), format!("prismtty: unknown profile '{error}'\n")),
            "{route}"
        );
    }
}

// The profiles.d directory is named escaped when the configuration directory
// the environment names holds a line feed.
#[test]
fn an_unreadable_profiles_d_directory_under_a_hostile_config_home_is_escaped() {
    if is_root() {
        // Root reads the directory whatever its mode.
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let xdg = temp.path().join("n\u{1b}]0;T\u{7}\nprismtty: forged");
    let profiles = xdg.join("prismtty").join("profiles.d");
    fs::create_dir_all(&profiles).expect("profiles.d creates");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o000)).expect("mode sets");

    let output = isolated("prismtty", temp.path())
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["profiles", "list"])
        .output()
        .expect("prismtty runs");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o755)).expect("mode sets");

    assert_eq!(
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned()
        ),
        (
            Some(1),
            format!(
                "prismtty: I/O error: cannot read profiles.d directory {}/n\\x1b]0;T\\x07\\nprismtty: forged/prismtty/profiles.d: {}\n",
                temp.path().display(),
                os_error(libc::EACCES)
            )
        )
    );
}

// A trace file with a second hard link is refused, and named escaped.
#[test]
fn a_trace_file_with_a_second_hard_link_is_named_escaped() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let trace = "n\u{1b}]0;T\u{7}\nprismtty: forged.log";
    fs::write(temp.path().join(trace), "").expect("trace writes");
    fs::set_permissions(temp.path().join(trace), fs::Permissions::from_mode(0o600))
        .expect("mode sets");
    fs::hard_link(temp.path().join(trace), temp.path().join("second.log")).expect("link creates");

    assert_eq!(
        run(
            "prismtty",
            temp.path(),
            &["-c", "ok.yml", "--trace-io", trace],
            "hi\n"
        ),
        (
            Some(1),
            "prismtty: I/O error: trace file has more than one hard link: n\\x1b]0;T\\x07\\nprismtty: forged.log\n"
                .to_string()
        )
    );
}

// YAML that does not parse names its file as it always has, once.
#[test]
fn a_yaml_error_keeps_its_text() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("c.yml"), "rules: [\n").expect("config writes");
    assert_eq!(
        run("prismtty", temp.path(), &["-c", "c.yml"], "hi\n"),
        (
            Some(1),
            "prismtty: failed to parse YAML in c.yml: did not find expected node content at line 2 column 1, while parsing a flow node\n".to_string()
        )
    );
}

// The YAML parser repeats a key it does not know as the file has it, and a
// profile file can come from someone else. Its message is escaped where the
// error text is made, so a line feed in the key starts no second line, in a
// configuration file, a profiles.d file and the library's own error text.
#[test]
fn a_key_the_yaml_parser_repeats_is_escaped() {
    use prismtty::config::{PrismConfig, parse_profile_yaml};

    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    // A double-quoted YAML key: `\e` is ESC, `\a` is BEL, `\n` is a line feed.
    let key = r#""x\e]0;T\a\nprismtty: forged""#;
    let shown = "x\\x1b]0;T\\x07\\nprismtty: forged";
    let rule_key =
        format!("rules:\n  - description: d\n    regex: r\n    color: bold\n    {key}: 1\n");
    let top_key = format!("{key}: 1\nrules: []\n");
    let profile = "profile:\n  name: evil\n";
    let rule_fields = "expected one of `description`, `regex`, `color`, `exclusive`";
    let top_fields = "expected one of `profile`, `palette`, `rules`";
    let rule_error = format!("rules[0]: unknown field `{shown}`, {rule_fields}");
    let top_error = format!("unknown field `{shown}`, {top_fields}");

    // The parser gives no position for line 1 column 1.
    for (file, yaml, error) in [
        (
            "rule.yml",
            &rule_key,
            format!("{rule_error} at line 5 column 5"),
        ),
        ("top.yml", &top_key, top_error.clone()),
    ] {
        fs::write(temp.path().join(file), yaml).expect("config writes");
        assert_eq!(
            run("prismtty", temp.path(), &["-c", file], "hi\n"),
            (
                Some(1),
                format!("prismtty: failed to parse YAML in {file}: {error}\n")
            ),
            "-c {file}"
        );
    }
    let evil = profiles_d(temp.path()).join("evil.yml");
    for (yaml, error) in [
        (&rule_key, format!("{rule_error} at line 7 column 5")),
        (&top_key, format!("{top_error} at line 3 column 1")),
    ] {
        fs::write(&evil, format!("{profile}{yaml}")).expect("profile writes");
        assert_eq!(
            run("prismtty", temp.path(), &["-c", "ok.yml"], "hi\n"),
            (
                Some(1),
                format!(
                    "prismtty: failed to parse YAML in {}: {error}\n",
                    evil.display()
                )
            ),
            "profiles.d {error}"
        );
    }
    assert_eq!(
        PrismConfig::from_chromaterm_yaml(&rule_key)
            .expect_err("unknown key")
            .to_string(),
        format!("failed to parse YAML: {rule_error} at line 5 column 5"),
        "PrismConfig::from_chromaterm_yaml"
    );
    assert_eq!(
        parse_profile_yaml(&format!("{profile}{top_key}"))
            .expect_err("unknown key")
            .to_string(),
        format!("failed to parse YAML: {top_error} at line 3 column 1"),
        "parse_profile_yaml"
    );
}

// The parser of the command line repeats an argument it cannot use as it
// was typed: an unknown flag, in the error and in the tip under it, and a
// value given to a flag that takes none. A line feed in it started a second
// `prismtty:` line, and the parser's own clean-up dropped an escape sequence
// from it, so the message named an argument nobody typed. The argument is
// now escaped where the parser writes it, and the message keeps its lines.
#[test]
fn an_argument_the_usage_error_repeats_is_escaped() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let unknown = |shown: &str, usage: &str| {
        format!(
            "prismtty: error: unexpected argument '{shown}' found\nprismtty: \nprismtty:   tip: to pass '{shown}' as a value, use '-- {shown}'\nprismtty: \nprismtty: Usage: prismtty {usage} [COMMAND]...\n"
        )
    };

    for (arg, error) in [
        ("--bo\ngus", unknown("--bo\\ngus", "--config <FILE>")),
        (
            "--bo\u{1b}]0;T\u{7}gus",
            unknown("--bo\\x1b]0;T\\x07gus", "--config <FILE>"),
        ),
        ("-b\n", unknown("-\\n", "[OPTIONS]")),
        (
            "--benchmar\n",
            "prismtty: error: unexpected argument '--benchmar\\n' found\nprismtty: \nprismtty:   tip: a similar argument exists: '--benchmark'\nprismtty:   tip: to pass '--benchmar\\n' as a value, use '-- --benchmar\\n'\nprismtty: \nprismtty: Usage: prismtty --config <FILE> --benchmark [COMMAND]...\n".to_string(),
        ),
        (
            "--benchmark=x\ny",
            "prismtty: error: unexpected value 'x\\ny' for '--benchmark' found; no more were expected\nprismtty: \nprismtty: Usage: prismtty --benchmark [COMMAND]...\n".to_string(),
        ),
    ] {
        assert_eq!(
            run("prismtty", temp.path(), &["-c", "ok.yml", arg], ""),
            (Some(1), error),
            "{arg:?}"
        );
    }
}

// With no control character in the arguments, the usage error is the
// parser's, as in 1.6.11, byte for byte, and a long argument is repeated
// whole, not cut.
#[test]
fn the_usage_error_for_printable_arguments_is_unchanged() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("ok.yml"), OK_CONFIG).expect("config writes");
    let long = format!("--{}", "x".repeat(300));
    let long_error = format!(
        "prismtty: error: unexpected argument '{long}' found\nprismtty: \nprismtty:   tip: to pass '{long}' as a value, use '-- {long}'\nprismtty: \nprismtty: Usage: prismtty --config <FILE> [COMMAND]...\n"
    );

    for (args, error) in [
        (vec!["-c", "ok.yml", long.as_str()], long_error.as_str()),
        (
            vec!["-c", "ok.yml", "--bo'gus"],
            "prismtty: error: unexpected argument '--bo'gus' found\nprismtty: \nprismtty:   tip: to pass '--bo'gus' as a value, use '-- --bo'gus'\nprismtty: \nprismtty: Usage: prismtty --config <FILE> [COMMAND]...\n",
        ),
        (
            vec!["-c", "ok.yml", "--benchmar"],
            "prismtty: error: unexpected argument '--benchmar' found\nprismtty: \nprismtty:   tip: a similar argument exists: '--benchmark'\nprismtty:   tip: to pass '--benchmar' as a value, use '-- --benchmar'\nprismtty: \nprismtty: Usage: prismtty --config <FILE> --benchmark [COMMAND]...\n",
        ),
        (
            vec!["-c", "ok.yml", "-bx"],
            "prismtty: error: unexpected argument '-x' found\nprismtty: \nprismtty:   tip: to pass '-x' as a value, use '-- -x'\nprismtty: \nprismtty: Usage: prismtty [OPTIONS] [COMMAND]...\n",
        ),
        (
            vec!["-c", "ok.yml", "--benchmark=x"],
            "prismtty: error: unexpected value 'x' for '--benchmark' found; no more were expected\nprismtty: \nprismtty: Usage: prismtty --benchmark [COMMAND]...\n",
        ),
        (
            vec!["--config"],
            "prismtty: error: a value is required for '--config <FILE>' but none was supplied\n",
        ),
        (
            vec!["-c", "ok.yml", "-c", "ok.yml"],
            "prismtty: error: the argument '--config <FILE>' cannot be used multiple times\nprismtty: \nprismtty: Usage: prismtty [OPTIONS] [COMMAND]...\n",
        ),
    ] {
        assert_eq!(
            run("prismtty", temp.path(), &args, ""),
            (Some(1), error.to_string()),
            "{args:?}"
        );
    }
}
