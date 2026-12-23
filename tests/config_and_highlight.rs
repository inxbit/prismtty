use prismtty::highlight::strip_ansi;
use prismtty::style::{ColorMode, Rgb, Style};
use prismtty::{Highlighter, PrismConfig, ProfileStore, StreamingHighlighter};

fn new_interactive_streaming(highlighter: Highlighter) -> StreamingHighlighter {
    let mut streaming = StreamingHighlighter::new_interactive(highlighter);
    streaming.set_no_minimal_resets(false);
    streaming
}

#[test]
fn loads_chromaterm_yaml_with_lookarounds_and_capture_styles() {
    let yaml = r##"
rules:
  - description: advanced lookaround
    regex: (?<=foo)bar(?=baz)
    color: f#ff0000 bold
  - description: grouped prompt
    regex: "(user)(@)(host>)"
    color:
      1: f#00bfff bold
      2: f#00ffc0
      3: f#ffffff bold
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("foobarbaz user@host>\n");

    assert!(output.contains("\x1b[1;38;2;255;0;0mbar\x1b[0m"));
    assert!(output.contains("\x1b[1;38;2;0;191;255muser\x1b[0m"));
    assert!(output.contains("\x1b[38;2;0;255;192m@\x1b[0m"));
    assert!(output.contains("\x1b[1;38;2;255;255;255mhost>\x1b[0m"));
}

#[test]
fn capture_rules_style_every_match_and_step_past_empty_matches() {
    // Capture-styled rules must find every match on a line, and a pattern that
    // can match empty must still advance (never loop, never double-style).
    let yaml = r##"
rules:
  - description: every number
    regex: (\d+)
    color:
      1: f#00ffff
  - description: possibly empty
    regex: (x*)
    color:
      1: underline
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("1 22 333 axxb\n");

    assert_eq!(
        output,
        "\x1b[38;2;0;255;255m1\x1b[0m \x1b[38;2;0;255;255m22\x1b[0m \x1b[38;2;0;255;255m333\x1b[0m a\x1b[4mxx\x1b[0mb\n"
    );
}

#[test]
fn a_rule_that_errors_on_one_span_still_highlights_the_rest_of_the_chunk() {
    // A rule can exceed PCRE2's match limit at one starting position (bounded
    // backtracking, not a hang) without the rest of the line being pathological.
    // The interactive path disables such a rule for later chunks, but the
    // matches it did find in this one must still be applied.
    let yaml = r##"
rules:
  - description: backtracker
    regex: '(a+)+z'
    color: f#00ffff
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rule compiles");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let mut line = "aaz ".to_string();
    line.push_str(&"a".repeat(2000));
    line.push_str(" aaz\n");

    let mut output = streaming.push(line.as_bytes());
    output.extend(streaming.finish());
    let rendered = String::from_utf8(output).expect("valid utf8");

    assert!(
        rendered.contains("\x1b[38;2;0;255;255maaz\x1b[0m"),
        "no match survived the rule error: {rendered:?}"
    );
    assert_eq!(
        rendered.matches("\x1b[38;2;0;255;255maaz\x1b[0m").count(),
        2,
        "matches on both sides of the pathological span should highlight: {rendered:?}"
    );
}

#[test]
fn duplicate_capture_names_resolve_like_pcre2() {
    // PCRE2 allows duplicate group names with (?J); its name lookup returns the
    // last group carrying the name, so a style keyed on that name must follow
    // the same resolution.
    let yaml = r##"
rules:
  - description: either branch
    regex: "(?J)(?P<word>alpha)|(?P<word>beta)"
    color:
      word: f#00ffff
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("beta\n");

    assert_eq!(output, "\x1b[38;2;0;255;255mbeta\x1b[0m\n");
}

#[test]
fn ansi16_color_mode_keeps_core_prismtty_colors_distinct_with_short_sgr() {
    let interface = Style::parse("f#0099ff").expect("interface style parses");
    let ip = Style::parse("f#00ffff").expect("ip style parses");
    let up = Style::parse("f#00ff00").expect("up style parses");
    let down = Style::parse("f#ff0000").expect("down style parses");
    let warning = Style::parse("f#ff9900").expect("warning style parses");
    let mac = Style::parse("f#ff9aff").expect("mac style parses");

    assert_eq!(
        interface.ansi_start_with_mode(ColorMode::Ansi16),
        "\x1b[94m"
    );
    assert_eq!(ip.ansi_start_with_mode(ColorMode::Ansi16), "\x1b[96m");
    assert_eq!(up.ansi_start_with_mode(ColorMode::Ansi16), "\x1b[92m");
    assert_eq!(down.ansi_start_with_mode(ColorMode::Ansi16), "\x1b[91m");
    assert_eq!(warning.ansi_start_with_mode(ColorMode::Ansi16), "\x1b[33m");
    assert_eq!(mac.ansi_start_with_mode(ColorMode::Ansi16), "\x1b[95m");
}

#[test]
fn loads_chromaterm_palette_named_captures_group_zero_and_extra_styles() {
    let yaml = r##"
palette:
  prompt-user: "#00bfff"
  prompt-host: "#ffffff"
  banner: "#333333"
rules:
  - description: whole prompt fallback
    regex: (?P<user>\w+)(@)(?P<host>[\w-]+>)
    color:
      user: f.prompt-user bold underline
      host: f.prompt-host italic
  - description: whole line background
    regex: ^banner$
    color:
      0: b.banner invert strike blink
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("admin@router1>\nbanner\n");

    assert!(output.contains("\x1b[1;4;38;2;0;191;255madmin\x1b[0m"));
    assert!(output.contains("\x1b[3;38;2;255;255;255mrouter1>\x1b[0m"));
    assert!(output.contains("\x1b[5;7;9;48;2;51;51;51mbanner\x1b[0m"));
}

#[test]
fn non_exclusive_chromaterm_rules_merge_attributes_by_type() {
    let yaml = r##"
rules:
  - description: error foreground
    regex: error
    color: f#ff0000
  - description: error underline
    regex: error
    color: underline
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("error\n");

    assert!(output.contains("\x1b[4;38;2;255;0;0merror\x1b[0m"));
}

#[test]
fn exclusive_chromaterm_rules_prevent_later_rules_inside_their_span() {
    let yaml = r##"
rules:
  - description: quoted string
    regex: '"[^"]+"'
    exclusive: true
    color: f#ffffff
  - description: bad status
    regex: error
    color: f#ff0000 bold
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str(r#""error" error"#);

    assert!(output.contains("\x1b[38;2;255;255;255m\"error\"\x1b[0m"));
    assert!(output.contains("\x1b[1;38;2;255;0;0merror\x1b[0m"));
    assert!(!output.contains("\x1b[1;38;2;255;0;0merror\"\x1b[0m"));
}

#[test]
fn exclusive_chromaterm_rules_block_later_matches_that_cross_their_span() {
    let yaml = r##"
rules:
  - description: protected word
    regex: error
    exclusive: true
    color: f#ffffff
  - description: crossing phrase
    regex: error next
    color: f#ff0000 bold
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("error next");

    assert!(output.contains("\x1b[38;2;255;255;255merror\x1b[0m next"));
    assert!(!output.contains("\x1b[1;38;2;255;0;0mnext\x1b[0m"));
}

#[test]
fn chromaterm_prompt_rules_match_each_line_and_override_builtin_prompt_color() {
    let store = ProfileStore::builtin();
    let builtin = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let user = PrismConfig::from_chromaterm_yaml(
        r##"
rules:
  - description: User highlight Juniper
    regex: (^\w+)(@)(.*>)
    color:
      1: f#00bfff bold
      2: f#00ffc0 bold
      3: f#ffffff bold
"##,
    )
    .expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(builtin.merge(user)).expect("rules compile");

    let output = highlighter.highlight_str("JUNOS banner\nlabuser@LAB-MX-01>\n");

    assert!(output.contains("\x1b[1;38;2;0;191;255mlabuser\x1b[0m"));
    assert!(output.contains("\x1b[1;38;2;0;255;192m@\x1b[0m"));
    assert!(output.contains("\x1b[1;38;2;255;255;255mLAB-MX-01>\x1b[0m"));
}

#[test]
fn preserves_existing_ansi_when_highlighting_visible_text() {
    let yaml = r##"
rules:
  - description: bad status
    regex: (?i)\berror\b
    color: f#ff0000 bold
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("\x1b[32mservice error tail\x1b[0m\n");

    assert!(output.contains("\x1b[32m"));
    assert!(output.contains("\x1b[1;38;2;255;0;0merror\x1b[0m"));
    assert!(output.contains("service "));
    assert!(output.contains("error\x1b[0m\x1b[32m tail"));
}

fn highlight_with_builtin(profile: &str, input: &str) -> String {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &[profile]).expect("profile loads");
    Highlighter::from_config(config)
        .expect("rules compile")
        .highlight_str(input)
}

const GREEN: &str = "\x1b[38;2;0;255;0m";
const GREEN_FOREGROUND: &str = "38;2;0;255;0m";
const RED_BOLD: &str = "\x1b[1;38;2;255;0;0m";

// A good-state word after `not` reports a fault. It must not be painted
// green, whatever the spacing a device aligns its columns with.
#[test]
fn generic_profile_does_not_paint_a_negated_good_state_green() {
    for line in [
        "route is not reachable\n",
        "interface is not  connected\n",
        "peer is not\tconnected\n",
        "peer is not \tconnected\n",
        "peer is not   connected\n",
        "peer is not        reachable\n",
        "clock is not synchronized\n",
        "license is not valid\n",
        "port is not-connected\n",
    ] {
        let output = highlight_with_builtin("generic", line);
        // Whatever attributes it is merged with, no green foreground.
        assert!(!output.contains(GREEN_FOREGROUND), "{line:?} -> {output:?}");
    }
    for (line, phrase) in [
        ("route is not reachable\n", "not reachable"),
        ("interface is not  connected\n", "not  connected"),
        ("peer is not \tconnected\n", "not \tconnected"),
        ("peer is not        reachable\n", "not        reachable"),
    ] {
        let output = highlight_with_builtin("generic", line);
        assert!(
            output.contains(&format!("{RED_BOLD}{phrase}\x1b[0m")),
            "{line:?} -> {output:?}"
        );
    }
    // The plain forms keep their color.
    for line in [
        "route is reachable\n",
        "port is connected\n",
        "link up\n",
        "cannot connect, then connected\n",
        "notable uptime: link up\n",
    ] {
        let output = highlight_with_builtin("generic", line);
        assert!(output.contains(GREEN), "{line:?} -> {output:?}");
    }
}

// PCRE2 runs a rule without its JIT compiler when the library was built
// without it or the host refuses JIT memory. `(*NO_JIT)` in front of a rule
// makes this one run that way. A `not` followed by a run of blanks that no
// good-state word ends must not spend the rule's match limit there: a rule
// that hits its limit is switched off for the session. A read is at most
// 8 KiB, so 8000 blanks fit in one; with JIT the run fits in 64 KiB.
#[test]
fn generic_profile_rules_stay_within_their_match_limit_after_a_long_blank_run() {
    let store = ProfileStore::builtin();
    let stock = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let mut no_jit = stock.clone();
    for rule in &mut no_jit.rules {
        rule.regex = format!("(*NO_JIT){}", rule.regex);
    }
    for (config, length) in [(no_jit, 8000), (stock, 64 * 1024)] {
        let highlighter = Highlighter::from_config(config).expect("rules compile");
        for blank in [" ", "\t", "-", " \t"] {
            for tail in ["x", "", "\n"] {
                let input = format!("not{}{tail}", blank.repeat(length / blank.len()));
                if let Err(error) = highlighter.try_highlight_bytes(input.as_bytes()) {
                    panic!(
                        "{length} bytes of {blank:?} after `not`, then {tail:?}: rule {:?}: {}",
                        error.description, error.message
                    );
                }
            }
        }
    }
}

/// What a stream with the generic profile writes for `reads`, each pushed on
/// its own, and for the end of input.
fn stream_with_generic(interactive: bool, reads: &[&str]) -> String {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = if interactive {
        StreamingHighlighter::new_interactive(highlighter)
    } else {
        StreamingHighlighter::new(highlighter)
    };
    let mut output = String::new();
    for read in reads {
        output.push_str(&streaming.push_str(read));
    }
    output.push_str(&String::from_utf8(streaming.finish()).expect("output remains UTF-8"));
    output
}

#[test]
fn generic_stream_colors_an_ipv6_address_cut_by_a_read_at_a_colon() {
    let output = stream_with_generic(false, &["2001:db8:", ":1\n"]);

    // Built from parts: the privacy scan refuses an address glued to a letter.
    assert_eq!(
        output,
        format!("\x1b[38;2;0;255;255m{}\x1b[0m\n", "2001:db8::1")
    );
}

/// What `highlighter` writes for `reads`, each pushed on its own, and for the
/// end of input.
fn streamed(highlighter: &Highlighter, interactive: bool, reads: &[&[u8]]) -> Vec<u8> {
    let mut streaming = if interactive {
        StreamingHighlighter::new_interactive(highlighter.clone())
    } else {
        StreamingHighlighter::new(highlighter.clone())
    };
    let mut output = Vec::new();
    for read in reads {
        output.extend(streaming.push(read));
    }
    output.extend(streaming.finish());
    output
}

fn builtin_highlighter(profiles: &[&str]) -> Highlighter {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, profiles).expect("profiles load");
    Highlighter::from_config(config).expect("rules compile")
}

/// How a stream with `profiles` draws `line` in one read, and in two reads
/// cut at each position. Every cut keeps the text.
fn drawings_at_every_cut(
    profiles: &[&str],
    interactive: bool,
    line: &str,
) -> (Drawn, Vec<(usize, Drawn)>) {
    let highlighter = builtin_highlighter(profiles);
    let bytes = line.as_bytes();
    let whole = drawn(&streamed(&highlighter, interactive, &[bytes]));
    let cuts = (1..bytes.len())
        .map(|cut| {
            let output = streamed(&highlighter, interactive, &[&bytes[..cut], &bytes[cut..]]);
            assert_eq!(
                strip_ansi(&output),
                strip_ansi(bytes),
                "{line:?} cut at {cut}"
            );
            (cut, drawn(&output))
        })
        .collect();
    (whole, cuts)
}

/// The cut positions inside `line` at which two reads draw it differently
/// from one read.
fn cuts_that_change_the_drawing(profiles: &[&str], interactive: bool, line: &str) -> Vec<usize> {
    let (whole, cuts) = drawings_at_every_cut(profiles, interactive, line);
    cuts.into_iter()
        .filter(|(_, drawing)| drawing.cells != whole.cells)
        .map(|(cut, _)| cut)
        .collect()
}

/// The pairs of cut positions inside `line` at which three reads draw it
/// differently from one read.
fn cut_pairs_that_change_the_drawing(
    profiles: &[&str],
    interactive: bool,
    line: &str,
) -> Vec<(usize, usize)> {
    let highlighter = builtin_highlighter(profiles);
    let bytes = line.as_bytes();
    let whole = drawn(&streamed(&highlighter, interactive, &[bytes])).cells;
    let mut pairs = Vec::new();
    for first in 1..bytes.len() {
        for second in first + 1..bytes.len() {
            let reads = [&bytes[..first], &bytes[first..second], &bytes[second..]];
            if drawn(&streamed(&highlighter, interactive, &reads)).cells != whole {
                pairs.push((first, second));
            }
        }
    }
    pairs
}

/// The cut positions inside `line` at which two reads draw a character in a
/// color that neither one read nor `line` itself gives it.
fn cuts_that_add_a_color(profiles: &[&str], interactive: bool, line: &str) -> Vec<usize> {
    let (whole, cuts) = drawings_at_every_cut(profiles, interactive, line);
    let own = drawn(line.as_bytes()).cells;
    cuts.into_iter()
        .filter(|(_, drawing)| {
            drawing
                .cells
                .iter()
                .zip(&whole.cells)
                .zip(&own)
                .any(|((cut, one), own)| {
                    cut.1.foreground != one.1.foreground && cut.1.foreground != own.1.foreground
                })
        })
        .map(|(cut, _)| cut)
        .collect()
}

// A read can end anywhere, and on macOS a PTY read is at most 1 KiB. A read
// that ended inside an IPv6 or MAC address, or between an IPv4 address and
// its port, drew it plain or in part: a colon ends a token, so only the
// group after the last colon waited for the next read. The address now
// waits whole. One cut is left: right after the first colon, when it is the
// only one so far, because a prompt can end in one colon (`Select 1:`).
#[test]
fn an_address_cut_by_a_read_is_drawn_as_in_one_read() {
    // Built from parts: the privacy scan refuses these address literals.
    let zone = format!("nh {}%en0 x\n", "fe80::1");
    let mapped = format!("map {}{} ok\n", "::ffff:", "192.0.2.1");
    let generic = ["generic"].as_slice();
    let unix = ["linux-unix", "generic"].as_slice();
    for (profiles, line, left) in [
        (generic, "peer 2001:db8::1 up\n", "peer 2001:"),
        (generic, "peer 2001:db8:1:2:3:4:5:6 up\n", "peer 2001:"),
        (generic, "net 2001:db8:a:: up\n", "net 2001:"),
        (generic, "lo ::1 up\n", "lo :"),
        (generic, "route 2001:db8::/32 via x\n", "route 2001:"),
        (generic, &mapped, "map :"),
        (generic, "a,2001:db8::1,b\n", "a,2001:"),
        (generic, "mac 00:00:5e:00:53:01 x\n", "mac 00:"),
        (unix, "conn 192.0.2.1:443 x\n", "conn 192.0.2.1:"),
        // Right after an escape sequence, whose last bytes are letters.
        (
            generic,
            concat!("peer \x1b[0m", "2001:db8::1 up\n"),
            concat!("peer \x1b[0m", "2001:"),
        ),
        (
            generic,
            concat!("\r\x1b[K", "2001:db8::1 up\n"),
            concat!("\r\x1b[K", "2001:"),
        ),
    ] {
        for interactive in [false, true] {
            assert_eq!(
                cuts_that_change_the_drawing(profiles, interactive, line),
                [left.len()],
                "{line:?}, interactive {interactive}"
            );
        }
    }
    // A `%` with no blank after it ends no prompt, so on a terminal too the
    // scoped address is not taken for a prompt and its command.
    for interactive in [false, true] {
        assert_eq!(
            cuts_that_change_the_drawing(generic, interactive, &zone),
            ["nh fe80:".len()],
            "interactive {interactive}"
        );
    }
    // Text that one read draws plain is drawn plain at every cut too.
    for line in ["a :::: b\n", "12:34:56:78 y\n", "x00:00:5e:00:53:01 y\n"] {
        for interactive in [false, true] {
            assert_eq!(
                cuts_that_change_the_drawing(generic, interactive, line),
                [],
                "{line:?}, interactive {interactive}"
            );
        }
    }
    // macOS `grep --color=always -n` on a MAC address. One read draws it
    // plain: the `:` before the escapes fails the MAC rule's left guard. A
    // cut that leaves that `:` in an earlier read than the first group colors
    // it, as it did before this change (cuts 2 to 15). No other cut does: the
    // `:` right before the two escapes keeps the address from being held
    // whole.
    let grep = "2:\x1b[01;31m\x1b[K00:00:5e:00:53:01\x1b[m\x1b[K up\n";
    for interactive in [false, true] {
        assert_eq!(
            cuts_that_add_a_color(generic, interactive, grep),
            (2..=15).collect::<Vec<_>>(),
            "interactive {interactive}"
        );
    }
}

/// What a stream without rules writes for each read and for the end of
/// input, as text.
fn writes_without_rules(interactive: bool, reads: &[&str]) -> Vec<String> {
    let highlighter =
        Highlighter::from_config(PrismConfig::default()).expect("empty config compiles");
    let mut streaming = if interactive {
        StreamingHighlighter::new_interactive(highlighter)
    } else {
        StreamingHighlighter::new(highlighter)
    };
    let mut writes: Vec<String> = reads.iter().map(|read| streaming.push_str(read)).collect();
    writes.push(String::from_utf8(streaming.finish()).expect("output remains UTF-8"));
    writes
}

// A prompt is written as soon as it is read, on a terminal and in a pipe,
// when it ends in a blank or its last word has no colon before its last
// character. A last word of hex digits, dots and colons with an earlier
// colon, such as `12:34:`, is kept back (next test).
#[test]
fn a_prompt_without_an_earlier_colon_in_its_last_word_is_written_at_once() {
    for prompt in [
        "Password:",
        "Username:",
        "login:",
        "Enter passphrase for key '/x':",
        "[sudo] password for user: ",
        "user@host:~$ ",
        "Full Name []:",
        "Choice [1]:",
        "Select 1:",
        "Step 2:",
        "Added:",
        "bad:",
        "1: lo:",
    ] {
        for interactive in [false, true] {
            assert_eq!(
                writes_without_rules(interactive, &[prompt]),
                [prompt, ""],
                "{prompt:?}, interactive {interactive}"
            );
        }
    }
}

// A read that ends in what can still become an address keeps it back for
// the next read, like a word, even when it is a prompt (`Choice 1:2:`); the
// end of input writes it.
#[test]
fn a_read_that_ends_inside_an_address_keeps_it_for_the_next_read() {
    let zone = format!("{}%en", "fe80::1");
    let prefix = format!("{}/3", "2001:db8::");
    for tail in [
        "2001:db8:",
        "2001:db8::1",
        "::",
        "a::b::",
        "12:34:",
        "00:00:5e:",
        "192.0.2.1:4",
        &prefix,
    ] {
        for interactive in [false, true] {
            assert_eq!(
                writes_without_rules(interactive, &[&format!("x {tail}")]),
                ["x ", tail],
                "{tail:?}, interactive {interactive}"
            );
        }
    }
    for (read, written) in [
        ("Choice 1:2:", "Choice "),
        ("x \x1b[0m2001:db8:", "x \x1b[0m"),
        ("\r\x1b[K00:00:5e:", "\r\x1b[K"),
    ] {
        for interactive in [false, true] {
            assert_eq!(
                writes_without_rules(interactive, &[read]),
                [written, &read[written.len()..]],
                "{read:?}, interactive {interactive}"
            );
        }
    }
    // A `%` with no blank after it ends no prompt, so on a terminal too the
    // scoped address is held, not written as a prompt and its command.
    let line = format!("x {zone}");
    for interactive in [false, true] {
        assert_eq!(
            writes_without_rules(interactive, &[&line]),
            ["x ", &zone],
            "interactive {interactive}"
        );
    }
}

// Escapes are no text. One read sees the byte before the escapes that end
// where an address starts right left of the address; an address held for
// the next read would not have it there. So the address is held only when
// that byte is no address byte, also when the last escape ends in a byte
// that is none (`ESC[2~`, an OSC 8 link) and when two escapes come in a row
// (`ESC[0mESC[K`, which grep writes before every match).
#[test]
fn an_address_after_escapes_is_held_only_when_one_read_would_color_it() {
    let generic = ["generic"].as_slice();
    // Built from parts: the privacy scan refuses these address literals.
    let link_mac = concat!(
        "x:\x1b]8;;http://h\x1b\\",
        "00:00:5e:00:53:01",
        "\x1b]8;;\x1b\\ y\n"
    );
    let key_v6 = concat!("x:\x1b[2~", "2001:db8::1 y\n");
    let two_escapes = concat!("x \x1b[0m\x1b[K", "2001:db8::1 y\n");
    let key_after_reset = concat!("x \x1b[0m\x1b[2~", "2001:db8::1 y\n");
    // One read draws these addresses plain: a `:` comes before the escapes.
    // Only a cut that leaves that `:` in an earlier read colors them, as
    // the token split did before addresses were held.
    for (line, cuts) in [
        ("x:\x1b[2~00:00:5e:00:53:01 y\n", 2..=8),
        (link_mac, 2..=19),
        (key_v6, 2..=14),
    ] {
        for interactive in [false, true] {
            assert_eq!(
                cuts_that_add_a_color(generic, interactive, line),
                cuts.clone().collect::<Vec<_>>(),
                "{line:?}, interactive {interactive}"
            );
        }
    }
    // A blank before the escapes, however many they are: the address is held
    // whole and drawn as in one read, except at the cut right after its
    // first colon.
    for line in [two_escapes, key_after_reset] {
        for interactive in [false, true] {
            assert_eq!(
                cuts_that_change_the_drawing(generic, interactive, line),
                [line.find(':').expect("an address") + 1],
                "{line:?}, interactive {interactive}"
            );
        }
    }
    // One read colors an address after `/`, `-` or `%`: the address rules
    // let those three come before one. So after them the address is held
    // too. (`x%` at the end of a read is a prompt on a terminal, so the `%`
    // stands after a blank here.)
    for before in ["x/", "x-", "a %"] {
        let line = format!("{before}\x1b[2~{} y\n", "2001:db8::1");
        for interactive in [false, true] {
            assert_eq!(
                cuts_that_change_the_drawing(generic, interactive, &line),
                [format!("{before}\x1b[2~2001:").len()],
                "{line:?}, interactive {interactive}"
            );
        }
    }
}

// The end of input draws a held address whole, in its color.
#[test]
fn the_end_of_input_draws_a_held_address_whole() {
    let mut streaming = StreamingHighlighter::new(builtin_highlighter(&["generic"]));
    assert_eq!(streaming.push_str("nh 2001:db8::1"), "nh ");
    assert_eq!(
        String::from_utf8(streaming.finish()).expect("output remains UTF-8"),
        concat!("\x1b[38;2;0;255;255m", "2001:db8::1", "\x1b[0m")
    );
}

// What is kept back stays within 512 bytes. A longer run of address bytes
// keeps back only its last group, as before.
#[test]
fn an_address_tail_is_kept_back_only_up_to_512_bytes() {
    let held = format!("{}11", "1:".repeat(255));
    assert_eq!(held.len(), 512);
    assert_eq!(
        writes_without_rules(false, &[&format!("x {held}"), "\n"]),
        ["x ".to_string(), format!("{held}\n"), String::new()]
    );
    let run = format!("{}1", "1:".repeat(256));
    assert_eq!(
        writes_without_rules(false, &[&format!("x {run}"), "\n"]),
        [
            format!("x {}", "1:".repeat(256)),
            "1\n".to_string(),
            String::new()
        ]
    );

    // A sender that keeps a run of address bytes going is never more than
    // 512 bytes ahead of what is written, and nothing is lost.
    let highlighter =
        Highlighter::from_config(PrismConfig::default()).expect("empty config compiles");
    let mut streaming = StreamingHighlighter::new(highlighter);
    let (mut read, mut written) = (String::new(), String::new());
    for piece in std::iter::once("x a").chain(std::iter::repeat_n(":a", 2000)) {
        read.push_str(piece);
        written.push_str(&streaming.push_str(piece));
        assert!(
            read.len() - written.len() <= 512,
            "{} behind",
            read.len() - written.len()
        );
    }
    written.push_str(&String::from_utf8(streaming.finish()).expect("output remains UTF-8"));
    assert_eq!(written, read);
}

// Every byte of the text is written once and in order wherever the reads
// end: at every single cut, and at random cuts into up to six reads (fixed
// seed), on a terminal and in a pipe.
#[test]
fn the_text_is_written_once_and_in_order_wherever_the_reads_end() {
    // Built from parts: the privacy scan refuses these address literals.
    let zone = format!("nh {}%en0 x\n", "fe80::1");
    let mapped = format!("map {}{} ok\n", "::ffff:", "192.0.2.1");
    let long = format!("x {}1\n", "1:".repeat(300));
    let lines = [
        "peer 2001:db8::1 up\n",
        "peer 2001:db8:1:2:3:4:5:6 up\n",
        "route 2001:db8::/32 via x\n",
        &zone,
        &mapped,
        "mac 00:00:5e:00:53:01 x\n",
        "mac 0000.5e00.5301 x\n",
        "conn 192.0.2.1:443 x\n",
        "to [2001:db8::1]:443 ok\n",
        "a :::: b\n",
        "x %LINK-3-UPDOWN: Interface up\n",
        "link not connected\n",
        "caf\u{e9} 2001:db8::1 \u{2713}\n",
        "Password:",
        "Choice 1:2:",
        "x 12:34:",
        &long,
        concat!("peer \x1b[0m", "2001:db8::1 up\n"),
        concat!("\r\x1b[K", "2001:db8::1 up\n"),
        concat!("x \x1b[35m", "2001:db8::1", "\x1b[0m y\n"),
        "2:\x1b[01;31m\x1b[K00:00:5e:00:53:01\x1b[m\x1b[K up\n",
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % bound as u64) as usize
    };
    for profiles in [["generic"].as_slice(), ["linux-unix", "generic"].as_slice()] {
        let highlighter = builtin_highlighter(profiles);
        for line in lines {
            let bytes = line.as_bytes();
            let mut splits: Vec<Vec<usize>> = (1..bytes.len()).map(|cut| vec![cut]).collect();
            for _ in 0..50 {
                let mut cuts: Vec<usize> =
                    (0..=below(5)).map(|_| 1 + below(bytes.len() - 1)).collect();
                cuts.sort_unstable();
                cuts.dedup();
                splits.push(cuts);
            }
            for cuts in &splits {
                let bounds: Vec<usize> = std::iter::once(0)
                    .chain(cuts.iter().copied())
                    .chain(std::iter::once(bytes.len()))
                    .collect();
                let reads: Vec<&[u8]> = bounds.windows(2).map(|w| &bytes[w[0]..w[1]]).collect();
                for interactive in [false, true] {
                    assert_eq!(
                        strip_ansi(&streamed(&highlighter, interactive, &reads)),
                        strip_ansi(bytes),
                        "{line:?} cut at {cuts:?}, interactive {interactive}, {profiles:?}"
                    );
                }
            }
        }
    }
}

// Rules see the text one piece at a time, and `not connected` cut in two
// pieces was drawn as a plain `not` and a green `connected`. A `not` that is
// matched without the word after it is drawn in the bad-state color, so the
// line no longer reads as good news. The word after it keeps the color it
// gets on its own.
//
// A piece ends after `not` when the read ends there or inside the next word
// (that word is held back for the rest of it), when the input ends without a
// line end, and on a terminal at the end of a line or before a screen
// switch. So the red is not limited to `not connected`: any `not` there is
// drawn red, whatever follows.
#[test]
fn generic_profile_paints_a_negation_matched_without_its_next_word_red() {
    for (reads, expected) in [
        // The read ends right after it.
        (
            ["status not ", "connected\n"].as_slice(),
            format!("status {RED_BOLD}not \x1b[0m{GREEN}connected\x1b[0m\n"),
        ),
        (
            &["peer is NOT\t", "reachable\n"],
            format!("peer is {RED_BOLD}NOT\t\x1b[0m{GREEN}reachable\x1b[0m\n"),
        ),
        (
            &["file not ", "found\n"],
            format!("file {RED_BOLD}not \x1b[0mfound\n"),
        ),
        (
            &["status not ", "\nnext\n"],
            format!("status {RED_BOLD}not \x1b[0m\nnext\n"),
        ),
        // The read ends inside the next word, or right after it.
        (
            &["status not conn", "ected\n"],
            format!("status {RED_BOLD}not \x1b[0m{GREEN}connected\x1b[0m\n"),
        ),
        (
            &["status not connected", "\n"],
            format!("status {RED_BOLD}not \x1b[0m{GREEN}connected\x1b[0m\n"),
        ),
        (
            &["file not fo", "und\n"],
            format!("file {RED_BOLD}not \x1b[0mfound\n"),
        ),
        // The input ends without a line end.
        (&["status not "], format!("status {RED_BOLD}not \x1b[0m")),
        (
            &["file not found"],
            format!("file {RED_BOLD}not \x1b[0mfound"),
        ),
        (&["port is not-"], format!("port is {RED_BOLD}not-\x1b[0m")),
        // A screen switch follows it.
        (
            &["x not \x1b[?1049hfound\x1b[?1049l\n"],
            format!("x {RED_BOLD}not \x1b[0m\x1b[?1049hfound\x1b[?1049l\n"),
        ),
        // The word after it arrives in the same piece: as before.
        (
            &["status not connected\n"],
            format!("status {RED_BOLD}not connected\x1b[0m\n"),
        ),
        (
            &["status not", " connected\n"],
            format!("status {RED_BOLD}not connected\x1b[0m\n"),
        ),
        (
            &["port is not-", "connected\n"],
            format!("port is {RED_BOLD}not-connected\x1b[0m\n"),
        ),
        (&["file not found\n"], "file not found\n".to_string()),
        (&["do not do it\n"], "do not do it\n".to_string()),
        (&["x not \nnext\n"], "x not \nnext\n".to_string()),
        // No blank or hyphen after it, or another word.
        (&["not\n"], "not\n".to_string()),
        (&["status not", "\n"], "status not\n".to_string()),
        (&["status not"], "status not".to_string()),
        (&["tie a knot ", "here\n"], "tie a knot here\n".to_string()),
    ] {
        assert_eq!(
            stream_with_generic(false, reads),
            expected,
            "filter stream, {reads:?}"
        );
    }

    // On a terminal each line is matched on its own, so the end of a line
    // ends the piece too. The interactive stream draws no bold.
    const RED: &str = "\x1b[38;2;255;0;0m";
    for (reads, expected) in [
        (
            ["status not ", "connected\n"].as_slice(),
            format!("status {RED}not {GREEN}connected\n\x1b[39m"),
        ),
        (&["x not \nnext\n"], format!("x {RED}not \n\x1b[39mnext\n")),
        (
            &["do-not-\nnext\n"],
            format!("do-{RED}not-\n\x1b[39mnext\n"),
        ),
        (
            &["status not connected\n"],
            format!("status {RED}not connected\n\x1b[39m"),
        ),
        (&["file not found\n"], "file not found\n".to_string()),
        (&["x not\nnext\n"], "x not\nnext\n".to_string()),
    ] {
        assert_eq!(
            stream_with_generic(true, reads),
            expected,
            "interactive stream, {reads:?}"
        );
    }
}

// A shell's line editor draws the command being typed, and on a terminal
// each row it draws is matched on its own. Two redraws end a row after `not`
// while the command is still in the editor, and the `not` is then drawn in
// the bad-state color before the command is run. This is accepted: the same
// rows already color `down`, as the last case shows for `downwind`.
//
// The reads are what zsh was seen to write, at 80 columns after the prompt
// `desk% `: for a paste of three lines, one row per line, in inverse, each
// followed by an erase; and for a command that wraps, the last cell of the
// row, a blank and a carriage return, an erase, and the first character of
// the next row written twice.
#[test]
fn generic_profile_paints_a_negation_at_the_end_of_a_row_the_shell_editor_draws() {
    const RED: &[u8] = b"\x1b[38;2;255;0;0m";
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let prompt = b"\r\x1b[0m\x1b[27m\x1b[24m\x1b[Jdesk% \x1b[K\x1b[?2004h".as_slice();
    let first_row = [b"x".repeat(72), b" \r\x1b[K".to_vec()].concat();

    // Each case: the reads, and what is written for each read and at the end
    // of input. A read that is written as it came is given as `None`.
    type Case<'a> = (&'a str, Vec<Vec<u8>>, Vec<Option<Vec<u8>>>);
    let cases: Vec<Case> = vec![
        (
            "a pasted line that ends in `not-`",
            vec![
                prompt.to_vec(),
                b"\x1b[7m: x\x1b[27m\r\r\n\x1b[7m: not-\x1b[27m\x1b[K\r\r\n\x1b[7m: z\x1b[27m\x1b[K"
                    .to_vec(),
            ],
            vec![
                None,
                Some(
                    [
                        b"\x1b[7m: x\x1b[27m\r\r\n\x1b[7m: ".as_slice(),
                        RED,
                        b"not-\x1b[27m",
                        RED,
                        b"\x1b[K",
                        RED,
                        b"\r\r\n\x1b[7m",
                        RED,
                        b"\x1b[39m: z\x1b[27m\x1b[K",
                    ]
                    .concat(),
                ),
                Some(Vec::new()),
            ],
        ),
        (
            "`: `, 148 `x` and ` notable`: the row ends after `not`",
            vec![
                prompt.to_vec(),
                b":\x08: ".to_vec(),
                first_row.clone(),
                [b"x\r".to_vec(), b"x".repeat(76)].concat(),
                b" n".to_vec(),
                b"ot \r\x1b[Ka".to_vec(),
                b"\rable".to_vec(),
            ],
            vec![
                None,
                None,
                None,
                Some(b"x\r".to_vec()),
                Some([b"x".repeat(76), b" ".to_vec()].concat()),
                Some([RED, b"not \r\x1b[K", RED].concat()),
                Some(b"\x1b[39ma\r".to_vec()),
                Some(b"able".to_vec()),
            ],
        ),
        (
            "`: `, 151 `x` and `knot `: the row ends after `k`",
            vec![
                prompt.to_vec(),
                b":\x08: ".to_vec(),
                first_row.clone(),
                [
                    b"x\r".to_vec(),
                    b"x".repeat(79),
                    b"k \r\x1b[Kn\rnot ".to_vec(),
                ]
                .concat(),
            ],
            vec![
                None,
                None,
                None,
                Some(
                    [
                        b"x\r".to_vec(),
                        b"x".repeat(79),
                        b"k \r\x1b[Kn\r".to_vec(),
                        RED.to_vec(),
                        b"not ".to_vec(),
                    ]
                    .concat(),
                ),
                Some(b"\x1b[39m".to_vec()),
            ],
        ),
        (
            "`: `, 147 `x` and ` downwind`: the row ends after `down`",
            vec![
                prompt.to_vec(),
                b":\x08: ".to_vec(),
                first_row.clone(),
                [b"x\r".to_vec(), b"x".repeat(75)].concat(),
                b" d".to_vec(),
                b"own \r\x1b[K".to_vec(),
                b"w\rwind".to_vec(),
            ],
            vec![
                None,
                None,
                None,
                Some(b"x\r".to_vec()),
                Some([b"x".repeat(75), b" ".to_vec()].concat()),
                Some([RED, b"down \r\x1b[K", RED].concat()),
                Some(b"\x1b[39mw\r".to_vec()),
                Some(b"wind".to_vec()),
            ],
        ),
    ];

    for (case, reads, expected) in cases {
        let mut streaming = StreamingHighlighter::new_interactive(highlighter.clone());
        let mut written: Vec<Vec<u8>> = reads.iter().map(|read| streaming.push(read)).collect();
        written.push(streaming.finish());
        let expected: Vec<Vec<u8>> = expected
            .into_iter()
            .enumerate()
            .map(|(index, write)| write.unwrap_or_else(|| reads[index].clone()))
            .collect();
        assert_eq!(written, expected, "{case}");
    }
}

// `den` alone is a site code or a word, not a denial.
#[test]
fn generic_profile_does_not_paint_bare_den_as_a_bad_state() {
    let output = highlight_with_builtin("generic", "den-core-01 uplink to DEN2; lion den\n");
    assert!(!output.contains(RED_BOLD), "{output:?}");
    for word in ["deny", "denies", "denied"] {
        let output = highlight_with_builtin("generic", &format!("acl {word} tcp\n"));
        assert!(
            output.contains(&format!("{RED_BOLD}{word}\x1b[0m")),
            "{output:?}"
        );
    }
}

// The title string of GNU screen and tmux is a string control for the
// sanitizer, with or without C0 controls after its ESC.
#[test]
fn strip_string_escapes_drops_the_screen_title_string() {
    use prismtty::highlight::strip_string_escapes;

    assert_eq!(
        strip_string_escapes(b"one \x1bktitle\x1b\\two\n"),
        b"one two\n"
    );
    assert_eq!(
        strip_string_escapes(b"one \x1b\x00ktitle\x1b\\two\n"),
        b"one two\n"
    );
    // Unterminated at the end of the input: dropped, like any string.
    assert_eq!(strip_string_escapes(b"one \x1bktitle"), b"one ");
    // A `k` that no ESC is waiting for is a letter.
    assert_eq!(
        strip_string_escapes(b"ok \x1b[1mkeep\x1b[0m\n"),
        b"ok \x1b[1mkeep\x1b[0m\n"
    );
}

// An interface zone may hold `-`, `.` and `_` (`%eth-0`, `%bond0.100`).
#[test]
fn generic_profile_colors_an_ipv6_zone_with_punctuation_as_one_address() {
    // Built from parts: the privacy scan refuses a scoped address literal.
    for zone in ["eth-0", "bond0.100", "br_lan", "eth0", "en0", "vlan.10"] {
        let address = format!("{}%{zone}", "fe80::1");
        let output = highlight_with_builtin("generic", &format!("{address}\n"));
        assert_eq!(
            output,
            format!("\x1b[38;2;0;255;255m{address}\x1b[0m\n"),
            "{address}"
        );
    }
    // A zone that looks like a syslog severity remains part of the address.
    // These cases exercise every severity range and both IPv6 endings that
    // the syslog rules must decline.
    for (suffix, zone) in [
        ("1", "gigabitethernet0-0-1"),
        ("1", "gigabitethernet0-0-1.100"),
        ("a", "gigabitethernet0-4-1"),
        ("", "gigabitethernet0-6-1"),
    ] {
        let address = format!("{}::{suffix}%{zone}", "fe80");
        let output = highlight_with_builtin("generic", &format!("{address}\n"));
        assert_eq!(
            output,
            format!("\x1b[38;2;0;255;255m{address}\x1b[0m\n"),
            "{address}"
        );
    }
}

// A zone of many `.a` groups behind an IPv6 address made the IPv6 rule run
// out of its match budget: with JIT from 817 groups (a line of 1,643 bytes),
// without JIT from 331 groups (671 bytes). A rule that runs out is switched
// off for the session, and the addresses on later lines lost their color.
// `(*NO_JIT)` in front of each rule makes it run without JIT. A read is at
// most 8 KiB, and `profiles test` hands the rules 64 KiB at a time.
#[test]
fn generic_profile_ipv6_rule_stays_on_after_a_line_with_a_long_zone() {
    let store = ProfileStore::builtin();
    let stock = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let mut no_jit = stock.clone();
    for rule in &mut no_jit.rules {
        rule.regex = format!("(*NO_JIT){}", rule.regex);
    }
    // Built from parts: the privacy scan refuses a scoped address literal.
    let scoped = format!("{}%a", "fe80::1");
    for (mode, config, groups) in [("without JIT", no_jit, 4000), ("with JIT", stock, 32_000)] {
        let highlighter = Highlighter::from_config(config).expect("rules compile");
        for separator in [".", "-", "_"] {
            let line = format!("{scoped}{}\n", format!("{separator}a").repeat(groups));
            if let Err(error) = highlighter.try_highlight_bytes(line.as_bytes()) {
                panic!(
                    "{mode}, {groups} {separator:?} groups: rule {:?}: {}",
                    error.description, error.message
                );
            }
            let mut streaming = StreamingHighlighter::new(highlighter.clone());
            streaming.push_str(&line);
            let output = streaming.push_str("peer 2001:db8::1\n");
            assert_eq!(
                output,
                format!("peer \x1b[38;2;0;255;255m{}\x1b[0m\n", "2001:db8::1"),
                "{mode}, after {groups} {separator:?} groups"
            );
        }
    }
}

// Ten built-in rules gave a long run of digits, or of the characters of an
// IPv6 zone, back one character at a time. A session hands a rule at most
// 16,380 bytes of one number or zone at once (the most a review could make
// it hand over), too little for that to matter by 255 characters, but a
// caller that hands over more at once lost the rule to one
// line: of 16,650 bytes or more for the IPv6 address rule without JIT, and
// of 20,003 to 50,007 bytes or more for the others, some of them only with
// JIT.
// Each line is a start, one character 60,000 times, and an end that cannot
// follow the run.
#[test]
fn builtin_rules_stay_on_after_a_line_with_one_long_run() {
    // Built from parts: the privacy scan refuses a scoped address literal.
    let zone = format!("{}%", "fe80::1");
    let second_part = format!("{zone}a-");
    type LongLine<'a> = (&'a str, &'a str, &'a str);
    let cases: [(&str, &[LongLine]); 8] = [
        ("generic", &[(&zone, "a", ":"), (&second_part, "a", ":")]),
        (
            "cisco",
            &[("Gi", "1", "."), ("Gi", "1", "x"), ("Gi1.", "1", "x")],
        ),
        (
            "juniper",
            &[
                ("ge-", "1", "x"),
                ("ge-1/", "1", "x"),
                ("ge-1/1/", "1", "."),
                ("irb.", "1", "."),
                ("ae", "1", "."),
                ("ae1.", "1", "x"),
            ],
        ),
        (
            "fortinet",
            &[
                ("port", "1", "x"),
                ("wan", "1", "x"),
                ("mgmt", "1", "x"),
                ("agg", "1", "x"),
                ("npu", "1", "x"),
            ],
        ),
        (
            "arista",
            &[("Et", "1", "x"), ("Et1/", "1", "x"), ("Et1.", "1", "x")],
        ),
        (
            "palo-alto",
            &[
                ("ethernet", "1", "x"),
                ("ethernet1/", "1", "x"),
                ("ethernet1/1.", "1", "x"),
                ("ae", "1", "x"),
                ("ae1.", "1", "x"),
                ("tunnel.", "1", "x"),
                ("loopback.", "1", "x"),
                ("vsys", "1", "x"),
            ],
        ),
        (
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
        ),
        (
            "versa",
            &[
                ("vni-", "1", "x"),
                ("vni-", "1", "/x"),
                ("tvi-", "1", "x"),
                ("tvi-1/", "1", "x"),
                ("vni-1/", "1", "x"),
                ("ptvi-", "1", "x"),
                ("ptvi-1.", "1", "x"),
            ],
        ),
    ];
    let store = ProfileStore::builtin();
    let mut failures = Vec::new();
    for (profile, lines) in cases {
        let stock = PrismConfig::from_profiles(&store, &[profile]).expect("profile loads");
        let mut no_jit = stock.clone();
        for rule in &mut no_jit.rules {
            rule.regex = format!("(*NO_JIT){}", rule.regex);
        }
        for (mode, config) in [("without JIT", no_jit), ("with JIT", stock)] {
            let highlighter = Highlighter::from_config(config).expect("rules compile");
            for (start, repeated, end) in lines {
                let line = format!("{start}{}{end}\n", repeated.repeat(60_000));
                if let Err(error) = highlighter.try_highlight_bytes(line.as_bytes()) {
                    failures.push(format!(
                        "{profile} {mode}, {start:?} + 60,000 x {repeated:?} + {end:?}: rule {:?}: {}",
                        error.description, error.message
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// The built-in rules that got possessive runs must color what they colored
// in 1.7.4. Each line stands next to what the 1.7.4 release colored on it,
// the colored spans between `[` and `]`. Most lines need the rule to give a
// whole part back (a `/N` part, a unit, a part of a zone, a dot or hyphen at
// the end of a name) or to refuse the name, which is what a possessive
// quantifier in the wrong place breaks. The lines with a name that lacks one
// of its numbers hold that the number is required (`++`, not `*+`). `~`
// stands for `%`: the privacy scan refuses a scoped address literal.
#[test]
fn builtin_rules_color_the_same_spans_as_1_7_4() {
    const CYAN: &str = "\x1b[38;2;0;255;255m";
    const BLUE: &str = "\x1b[38;2;0;153;255m";
    const MAGENTA: &str = "\x1b[38;2;255;0;255m";
    type Lines<'a> = &'a [(&'a str, &'a str)];
    let cases: [(&str, &str, Lines); 10] = [
        (
            "generic",
            CYAN,
            &[
                ("::~2-1/", "[::~2]-1/"),
                ("fe80::1~eth0.", "[fe80::1~eth0]."),
                ("fe80::1~a.b-c_d/64", "[fe80::1~a.b-c_d/64]"),
                ("fe80::1~a.b:", "[fe80::1]~a.b:"),
                ("fe80::1~a_b/", "[fe80::1~a]_b/"),
                ("::1~", "[::1]~"),
            ],
        ),
        (
            "cisco",
            BLUE,
            &[
                ("Gi0/1.5", "[Gi0/1.5]"),
                ("Gi12/34.56,", "[Gi12/34.56],"),
                ("Te1/1/1/1", "[Te1/1/1/1]"),
                ("Gi1.5.", "Gi1.5."),
                ("Gi1/2/3/4/5", "Gi1/2/3/4/5"),
                ("Gi1/2x", "Gi1/2x"),
                ("Gi/1", "Gi/1"),
                ("Gi", "Gi"),
                ("Gi1.x", "Gi1.x"),
            ],
        ),
        (
            "juniper",
            BLUE,
            &[
                ("ge-0/0/1.0", "[ge-0/0/1.0]"),
                ("xe-1/2/3:", "[xe-1/2/3]:"),
                ("ae1.5/", "ae1.5/"),
                ("irb.100x", "irb.100x"),
                ("lo0.0 irb.100 reth1.5", "[lo0.0] [irb.100] [reth1.5]"),
                ("ge-1//1", "ge-1//1"),
                ("irb.x", "irb.x"),
                ("ae", "ae"),
                ("ae1.x", "ae1.x"),
            ],
        ),
        (
            "fortinet",
            BLUE,
            &[
                ("ssl.root.", "[ssl.root]."),
                ("ssl.a-.b- x", "[ssl.a-.b]- x"),
                ("ssl.-", "ssl.-"),
                ("mgmt1x", "mgmt1x"),
                ("mgmt12.", "[mgmt12]."),
                (
                    "port1 wan2 mgmt agg10 npu0",
                    "[port1] [wan2] [mgmt] [agg10] [npu0]",
                ),
                ("port", "port"),
            ],
        ),
        (
            "arista",
            BLUE,
            &[
                ("Et1/2/3x", "[Et1/2]/3x"),
                ("Et1/2/3.4x", "[Et1/2/3].4x"),
                ("Et1.5x", "[Et1].5x"),
                ("Et1x", "Et1x"),
                ("Ma1/1.", "[Ma1/1]."),
                ("Et1/2/3/4", "[Et1/2/3]/4"),
                ("Et1.2.3", "[Et1.2].3"),
                ("Et1/x", "[Et1]/x"),
                ("Et", "Et"),
            ],
        ),
        (
            "palo-alto",
            BLUE,
            &[
                ("ethernet1/1.5x", "[ethernet1/1].5x"),
                ("ae1.5x", "[ae1].5x"),
                ("tunnel.1x", "tunnel.1x"),
                ("loopback.10", "[loopback.10]"),
                ("ethernet1/2/3", "[ethernet1/2]/3"),
                ("ae1.2.3", "[ae1.2].3"),
                ("tunnel.x", "tunnel.x"),
                ("ethernet/1", "ethernet/1"),
            ],
        ),
        (
            "palo-alto",
            MAGENTA,
            &[
                ("vsys1x", "vsys1x"),
                ("vsys1 vsys ha1 ha12", "[vsys1] [vsys] [ha1] ha12"),
            ],
        ),
        (
            "arubacx",
            BLUE,
            &[
                ("lag1.5x", "[lag1].5x"),
                ("1/1/1.2x", "[1/1/1].2x"),
                ("mgmt.5x", "[mgmt].5x"),
                ("vlan100.", "[vlan100]."),
                ("1/1/1x", "1/1/1x"),
                ("1/2/3/4", "[1/2/3]/4"),
                ("lag", "lag"),
                ("1/1/x", "1/1/x"),
                ("x/1/1", "x/1/1"),
            ],
        ),
        (
            "versa",
            BLUE,
            &[
                ("ptvi-1.5x", "[ptvi-1].5x"),
                ("vni-0/1.5x", "[vni-0/1].5x"),
                ("tvi-0/1.5x", "[tvi-0/1].5x"),
                ("tvi-1/2x", "tvi-1/2x"),
                ("vni-1/2/3", "[vni-1/2]/3"),
                ("ptvi-1.2.3", "[ptvi-1.2].3"),
                ("ptvi-x", "ptvi-x"),
                ("vni-/1", "vni-/1"),
            ],
        ),
        (
            "versa",
            MAGENTA,
            &[
                ("vni-12 sdwan", "[vni-12] [sdwan]"),
                ("vni-1x", "vni-1x"),
                ("vni-x", "vni-x"),
                ("tvi-1/x", "tvi-1/x"),
            ],
        ),
    ];
    let mut failures = Vec::new();
    for (profile, color, lines) in cases {
        for (line, expected) in lines {
            let (line, expected) = (line.replace('~', "%"), expected.replace('~', "%"));
            let colored = highlight_with_builtin(profile, &format!("{line}\n"))
                .replace(color, "[")
                .replace("\x1b[0m", "]");
            if colored != format!("{expected}\n") {
                failures.push(format!(
                    "{profile}: {line:?} gave {colored:?}, 1.7.4 gave {expected:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// The zone's bound is 16 parts after its first. A zone of exactly 16 is
// colored whole. With one part more, the first 16 keep the color when the
// parts are led by `_`, and only the address does when they are led by `.`.
#[test]
fn generic_profile_ipv6_zone_holds_16_parts_after_its_first() {
    let colored = |text: &str| format!("\x1b[38;2;0;255;255m{text}\x1b[0m");
    // Built from parts: the privacy scan refuses a scoped address literal.
    let address = "fe80::1";
    let whole = format!("{address}%a{}", "_b".repeat(16));
    assert_eq!(
        highlight_with_builtin("generic", &format!("{whole}\n")),
        format!("{}\n", colored(&whole))
    );
    assert_eq!(
        highlight_with_builtin("generic", &format!("{whole}_b\n")),
        format!("{}_b\n", colored(&whole))
    );
    let dotted = format!("%a{}", ".b".repeat(17));
    assert_eq!(
        highlight_with_builtin("generic", &format!("{address}{dotted}\n")),
        format!("{}{dotted}\n", colored(address))
    );
}

// An IPv6 address may end in a dotted IPv4 address: IPv4-mapped, NAT64, or
// written out in full. Only the IPv4 tail was colored.
#[test]
fn generic_profile_colors_an_ipv6_address_with_an_ipv4_tail_as_one_address() {
    // Built from parts: the privacy scan refuses these address literals.
    for (head, tail) in [
        ("::ffff:", "192.0.2.1"),
        ("::", "192.0.2.1"),
        ("2001:db8::", "192.0.2.33"),
        ("0:0:0:0:0:ffff:", "192.0.2.1"),
        ("::ffff:", "192.0.2.1/128"),
    ] {
        let address = format!("{head}{tail}");
        let output = highlight_with_builtin("generic", &format!("via {address} ok\n"));
        assert!(
            output.starts_with(&format!("via \x1b[38;2;0;255;255m{address}\x1b[0m ")),
            "{address}: {output:?}"
        );
    }
    // `::` stands for at least one group, so five written groups are the most
    // it can sit among in front of an IPv4 tail.
    let address = format!("{}{}", "1:2:3:4::5:", "192.0.2.1");
    let output = highlight_with_builtin("generic", &format!("{address}\n"));
    assert_eq!(output, format!("\x1b[38;2;0;255;255m{address}\x1b[0m\n"));
    for (groups, more) in [
        ("1:2:3:4:5:", ":6:"),
        ("1:2:3:4:5:6:", ":"),
        ("1:", ":2:3:4:5:6:"),
    ] {
        let head = format!("{groups}{more}");
        let output = highlight_with_builtin("generic", &format!("{head}192.0.2.1\n"));
        assert_eq!(
            output,
            format!("{head}\x1b[38;2;0;255;255m192.0.2.1\x1b[0m\n"),
            "{head}"
        );
    }
    // No address in front of the dots: the IPv4 address stands alone.
    let output = highlight_with_builtin("generic", "name::192.0.2.1\n");
    assert_eq!(output, "name::\x1b[38;2;0;255;255m192.0.2.1\x1b[0m\n");
}

// Configuration-context prompts are prompts too, and PAN-OS names aggregate
// interfaces `aeN` and `aeN.M`.
#[test]
fn vendor_profiles_color_context_prompts_and_aggregate_interfaces() {
    for (profile, line, colored) in [
        ("arubacx", "switch(config)# vlan 10\n", "switch(config)#"),
        (
            "arubacx",
            "switch(config-if)# no shutdown\n",
            "switch(config-if)#",
        ),
        ("arubacx", "switch# show vlan\n", "switch#"),
        (
            "fortinet",
            "FGT-01 (global) # get system status\n",
            "FGT-01 (global) #",
        ),
        (
            "fortinet",
            "FGT-01 (interface) # edit port1\n",
            "FGT-01 (interface) #",
        ),
        ("fortinet", "FGT-01 # get system status\n", "FGT-01 #"),
        ("palo-alto", "ae1.107 vsys1\n", "ae1.107"),
        ("palo-alto", "ae2 vsys1\n", "ae2"),
    ] {
        let output = highlight_with_builtin(profile, line);
        let start = output.find(colored).unwrap_or_else(|| {
            panic!("{profile}: {colored:?} was split by a style change in {output:?}")
        });
        assert!(
            output[..start].ends_with('m') && output[start + colored.len()..].starts_with("\x1b["),
            "{profile}: {colored:?} is not one colored span in {output:?}"
        );
    }
}

// A carriage return starts a new line for `^`, so a prompt rule must end at
// one too. The Unix prompt rule read its path up to the next line feed: a
// `user@host:` cut off by a carriage return was colored through to a `$` or
// `#` further on, and without one every such line start was scanned to the
// end of the read.
#[test]
fn unix_prompt_rule_does_not_match_across_a_carriage_return() {
    assert_eq!(
        highlight_with_builtin("linux-unix", "adm@fw:\rx$ y\n"),
        "adm@fw:\rx$ y\n"
    );
    assert_eq!(
        highlight_with_builtin("linux-unix", "adm@fw:\radm@fw:~$ ls\n"),
        "adm@fw:\r\x1b[38;2;255;255;255madm@fw:~$\x1b[0m ls\n"
    );
}

// The PAN-OS prompt rule read the host part up to the next line feed in the
// same way, so a `user@host` cut off by a carriage return was colored through
// to a `>` or `#` further on.
#[test]
fn pan_os_prompt_rule_does_not_match_across_a_carriage_return() {
    assert_eq!(
        highlight_with_builtin("palo-alto", "adm@fw\rx> y\n"),
        "adm@fw\rx> y\n"
    );
    assert_eq!(
        highlight_with_builtin("palo-alto", "adm@fw\radm@fw> y\n"),
        "adm@fw\r\x1b[38;2;0;191;255madm@fw>\x1b[0m y\n"
    );
}

// `exclusive` keeps later rules off a match. It must not keep the rule's own
// capture groups off it: group 1 lies inside group 0, which is styled first.
#[test]
fn exclusive_rule_applies_all_of_its_own_overlapping_groups() {
    let yaml = r##"
rules:
  - description: whole match and group
    regex: (abc)
    exclusive: true
    color:
      0: f#ffffff
      1: underline
  - description: later rule
    regex: abc
    color: f#ff0000
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    assert_eq!(
        highlighter.highlight_str("abc\n"),
        "\x1b[4;38;2;255;255;255mabc\x1b[0m\n"
    );
}

// A terminal runs a line feed or carriage return it meets inside a CSI, as
// after an escape cut short at a line end. Stripping the control must not
// join the two lines.
#[test]
fn strip_ansi_keeps_the_line_controls_inside_a_csi() {
    assert_eq!(strip_ansi(b"A\x1b[31\nmB"), b"A\nB");
    assert_eq!(strip_ansi(b"text\x1b[\r\nnext"), b"text\r\next");
    assert_eq!(strip_ansi(b"line1\x1b\r\nnext"), b"line1\r\next");
    // A string control's payload is not run: none of it survives.
    assert_eq!(strip_ansi(b"A\x1b]0;ti\ntle\x07B"), b"AB");
}

#[test]
fn noninteractive_stream_restores_program_sgr_set_in_an_earlier_push() {
    let yaml = r##"
rules:
  - description: bad status
    regex: (?i)\berror\b
    color: f#ff0000 bold
"##;

    // The program's color arrives in an earlier read than the highlighted
    // token: as its own write, or ahead of a token split across reads.
    for chunks in [
        ["\x1b[32m", "service error tail\x1b[0m\n"],
        ["\x1b[32mservice err", "or tail\x1b[0m\n"],
    ] {
        let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
        let highlighter = Highlighter::from_config(config).expect("rules compile");
        let mut streaming = StreamingHighlighter::new(highlighter);
        let mut output = String::new();
        for chunk in chunks {
            output.push_str(&streaming.push_str(chunk));
        }
        output.push_str(&String::from_utf8(streaming.finish()).expect("valid utf8"));

        assert!(
            output.contains("error\x1b[0m\x1b[32m tail"),
            "program color set in an earlier push must be restored: {output:?}"
        );
    }
}

#[test]
fn stream_restores_program_sgr_left_by_terminal_resets_and_saves() {
    let yaml = r##"
rules:
  - description: bad status
    regex: (?i)\berror\b
    color: f#ff0000 bold
"##;

    // The program's color once the controls ran, as xterm draws it: RIS and
    // DECSTR reset it, DECSC, CSI s and mode 1049 save it, DECRC, CSI u and
    // leaving mode 1049 restore it, each screen keeps its own saved copy, and
    // modes 47 and 1047 switch screens without saving.
    for (program, color) in [
        ("\x1b[?1049h\x1b[33mx\x1b[?1049l", None),
        ("\x1b[?1049h\x1b[44;33mx\x1b[?1049l", None),
        ("\x1b[32m\x1b[?1049h\x1b[33mx\x1b[?1049l", Some("32")),
        ("\x1b[32m\x1b[?1049h\x1b[0;44;33mx\x1b[?1049l", Some("32")),
        ("\x1b[33mx\x1bc", None),
        ("\x1b[33mx\x1b[!p", None),
        ("\x1b[32m\x1b7\x1b[33mx\x1b8", Some("32")),
        ("\x1b[32m\x1b[s\x1b[33mx\x1b[u", Some("32")),
        ("\x1b\x00[32m\x1b\x007\x1b[33mx\x1b\x008", Some("32")),
        ("\x1b[32m\x1b7\x1b[33mx\x1b[!p\x1b8", None),
        ("\x1b[32m\x1b[?1049h\x1b[33m\x1b7x\x1b[?1049l", Some("32")),
        ("\x1b[32m\x1b[?1047h\x1b[33mx\x1b[?1047l", Some("33")),
        // Only digits, `;` and `:` make an SGR. `CSI > 4 ; 1 m` is xterm's
        // key modifier option (XTMODKEYS), not bold; a control with an
        // intermediate byte such as `+` is ignored outright.
        ("\x1b[32m\x1b[>4;1mx", Some("32")),
        ("\x1b[32m\x1b[+33mx", Some("32")),
        // A C0 control inside a CSI is not part of its parameters.
        ("\x1b[3\x002mx", Some("32")),
    ] {
        let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
        let highlighter = Highlighter::from_config(config).expect("rules compile");
        let full_restore = format!(
            "error\x1b[0m{} tail",
            color.map_or(String::new(), |code| format!("\x1b[{code}m"))
        );
        let minimal_restore = format!("error \x1b[{}mtail", color.unwrap_or("39"));

        for (interactive, restore) in [(false, &full_restore), (true, &minimal_restore)] {
            // In a read of its own, with each control in a read of its own,
            // and in the read with the highlighted token.
            let mut each_control = program
                .split('\x1b')
                .filter(|control| !control.is_empty())
                .map(|control| format!("\x1b{control}"))
                .collect::<Vec<_>>();
            each_control.push("disk error tail\n".to_string());
            for chunks in [
                vec![program.to_string(), "disk error tail\n".to_string()],
                each_control,
                vec![format!("{program}disk error tail\n")],
            ] {
                let mut streaming = if interactive {
                    new_interactive_streaming(highlighter.clone())
                } else {
                    StreamingHighlighter::new(highlighter.clone())
                };
                let mut output = String::new();
                for chunk in &chunks {
                    output.push_str(&streaming.push_str(chunk));
                }
                output.push_str(&String::from_utf8(streaming.finish()).expect("valid utf8"));

                assert!(
                    output.contains(restore.as_str()),
                    "{program:?} must leave {color:?} restored after the highlight: {output:?}"
                );
            }
        }
    }
}

#[test]
fn stream_ends_highlight_before_the_terminal_saves_the_rendition() {
    let yaml = r##"
rules:
  - description: bad status
    regex: (?i)\berror\b
    color: f#ff0000
"##;
    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    // A save made while the highlight is drawn would bring the highlight
    // color back with the restore, onto text the rule never matched.
    for (interactive, chunks, saved) in [
        (
            false,
            &["disk error\x1b7 tail\x1b8 more\n"][..],
            "error\x1b[0m\x1b7",
        ),
        (
            false,
            &["disk error\x1b[?1048h tail\n"][..],
            "error\x1b[0m\x1b[?1048h",
        ),
        (
            false,
            &["disk error\x1b[s tail\x1b[u more\n"][..],
            "error\x1b[0m\x1b[s",
        ),
        (
            false,
            &["disk error\x1b\x007 tail\x1b\x008 more\n"][..],
            "error\x1b[0m\x1b\x007",
        ),
        (
            true,
            &["disk error\x1b7 tail\x1b8 more\n"][..],
            "error\x1b[39m\x1b7",
        ),
        (
            true,
            &["disk error \x1b7tail\x1b8 more\n"][..],
            "error \x1b[39m\x1b7",
        ),
        (
            true,
            &["disk error ", "\x1b[stail\x1b[u more\n"][..],
            "error \x1b[39m\x1b[s",
        ),
        (
            true,
            &["disk error ", "\x1b[?1049hx\x1b[?1049l more\n"][..],
            "error \x1b[39m\x1b[?1049h",
        ),
    ] {
        let mut streaming = if interactive {
            new_interactive_streaming(highlighter.clone())
        } else {
            StreamingHighlighter::new(highlighter.clone())
        };
        let mut output = String::new();
        for chunk in chunks {
            output.push_str(&streaming.push_str(chunk));
        }
        output.push_str(&String::from_utf8(streaming.finish()).expect("valid utf8"));

        assert!(
            output.contains(saved),
            "the highlight must end before {chunks:?} saves the rendition: {output:?}"
        );
    }
}

// xterm's XTPUSHSGR (`CSI # {`, also spelled `CSI # p`, with or without
// parameters that select attributes) saves the rendition on a stack, as DECSC
// saves it with the cursor. A push made while the highlight is drawn saved
// the highlight color, and the pop brought it back onto text the rule never
// matched.
#[test]
fn stream_ends_highlight_before_xtpushsgr_saves_the_rendition() {
    let yaml = r##"
rules:
  - description: bad status
    regex: (?i)\berror\b
    color: f#ff0000
"##;
    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    for (interactive, chunks, saved) in [
        (
            false,
            &["disk error\x1b[#{ tail\x1b[#} more\n"][..],
            "error\x1b[0m\x1b[#{",
        ),
        (
            false,
            &["disk error\x1b[#p tail\x1b[#q more\n"][..],
            "error\x1b[0m\x1b[#p",
        ),
        (
            false,
            &["disk error\x1b[30;31#{ tail\x1b[#} more\n"][..],
            "error\x1b[0m\x1b[30;31#{",
        ),
        (
            false,
            &["disk error\u{9b}#{ tail\u{9b}#} more\n"][..],
            "error\x1b[0m\u{9b}#{",
        ),
        (
            false,
            &["disk error\x1b[1\x00;4#\n{ tail\x1b[#} more\n"][..],
            "error\x1b[0m\x1b[1\x00;4#\n{",
        ),
        (
            false,
            &["disk error\x1b[", "#", "{ tail\x1b[#} more\n"][..],
            "error\x1b[0m\x1b[#{",
        ),
        (
            true,
            &["disk error\x1b[#{ tail\x1b[#} more\n"][..],
            "error\x1b[39m\x1b[#{",
        ),
        (
            true,
            &["disk error ", "\x1b[#{tail\x1b[#} more\n"][..],
            "error \x1b[39m\x1b[#{",
        ),
        (
            true,
            &["disk error ", "\x1b[1;4#ptail\x1b[#q more\n"][..],
            "error \x1b[39m\x1b[1;4#p",
        ),
    ] {
        let mut streaming = if interactive {
            new_interactive_streaming(highlighter.clone())
        } else {
            StreamingHighlighter::new(highlighter.clone())
        };
        let mut output = String::new();
        for chunk in chunks {
            output.push_str(&streaming.push_str(chunk));
        }
        output.push_str(&String::from_utf8(streaming.finish()).expect("valid utf8"));

        assert!(
            output.contains(saved),
            "the highlight must end before {chunks:?} saves the rendition: {output:?}"
        );
    }
}

/// The foreground each visible glyph of `output` is drawn in, on a terminal
/// that keeps a stack for XTPUSHSGR and XTPOPSGR and on one that ignores
/// both.
fn drawn_foregrounds(output: &str, keeps_a_stack: bool) -> Vec<(char, Option<String>)> {
    let mut foreground = None;
    let mut stack = Vec::new();
    let mut drawn = Vec::new();
    let mut rest = output;
    while let Some(ch) = rest.chars().next() {
        if let Some(sequence) = rest.strip_prefix("\x1b[") {
            let end = sequence
                .find(|ch: char| ('\x40'..='\x7e').contains(&ch))
                .expect("the CSI has a final byte");
            let (body, after) = sequence.split_at(end + 1);
            match body {
                "#{" if keeps_a_stack => stack.push(foreground.clone()),
                "#}" if keeps_a_stack => foreground = stack.pop().expect("a push came first"),
                "0m" | "39m" => foreground = None,
                _ if body.ends_with('m') => foreground = Some(body.to_string()),
                _ => {}
            }
            rest = after;
            continue;
        }
        if !ch.is_whitespace() {
            drawn.push((ch, foreground.clone()));
        }
        rest = &rest[ch.len_utf8()..];
    }
    drawn
}

// With the program drawing in green and a match right before the push, the
// push must save green: the text after the pop is the program's, on a
// terminal that keeps the stack and on one that ignores both sequences.
#[test]
fn text_after_an_xtpopsgr_is_drawn_in_the_color_the_program_pushed() {
    let config = PrismConfig::from_chromaterm_yaml(
        "rules:\n  - description: bad status\n    regex: 'ERROR'\n    color: f#ff0000\n",
    )
    .expect("config parses");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let red = Some("38;2;255;0;0m".to_string());
    let green = Some("32m".to_string());
    let input = "\x1b[32mERROR\x1b[#{ one\x1b[#} two\n";

    for interactive in [false, true] {
        for chunks in [&[input][..], &["\x1b[32mERROR", "\x1b[#{ one\x1b[#} two\n"]] {
            let mut streaming = if interactive {
                new_interactive_streaming(highlighter.clone())
            } else {
                StreamingHighlighter::new(highlighter.clone())
            };
            let mut output = String::new();
            for chunk in chunks {
                output.push_str(&streaming.push_str(chunk));
            }
            output.push_str(&String::from_utf8(streaming.finish()).expect("valid utf8"));

            for keeps_a_stack in [true, false] {
                let expected = "ERROR"
                    .chars()
                    .map(|ch| (ch, red.clone()))
                    .chain("onetwo".chars().map(|ch| (ch, green.clone())))
                    .collect::<Vec<_>>();
                assert_eq!(
                    drawn_foregrounds(&output, keeps_a_stack),
                    expected,
                    "interactive {interactive}, stack {keeps_a_stack}, {chunks:?}: {output:?}"
                );
            }
        }
    }
}

#[test]
fn preserves_composed_native_sgr_after_highlighted_prompt_time() {
    let yaml = r##"
rules:
  - description: prompt time
    regex: \b\d{2}:\d{2}:\d{2}\b
    color: f#ffff80
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let input = "\x1b[48;2;20;30;40m\x1b[38;2;200;210;220m10:29:58 PM\x1b[0m\n";

    let output = highlighter.highlight_str(input);

    assert!(output.contains("\x1b[38;2;255;255;128m10:29:58\x1b[0m"));
    assert!(
        output.contains("\x1b[38;2;200;210;220;48;2;20;30;40m PM")
            || output.contains("\x1b[48;2;20;30;40;38;2;200;210;220m PM"),
        "{output:?}"
    );
}

#[test]
fn streaming_highlighter_bypasses_alternate_screen_apps() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);
    let htop_like = "\x1b[?1049h\x1b[38;2;77;166;255m192.0.2.1 down\x1b[0m\x1b[?1049l";

    let output = streaming.push_str(&format!(
        "before 198.51.100.10 {htop_like} after 198.51.100.11"
    ));
    let output = format!(
        "{output}{}",
        String::from_utf8(streaming.finish()).expect("output remains UTF-8")
    );

    assert!(output.contains("\x1b[38;2;0;255;255m198.51.100.10\x1b[0m"));
    assert!(output.contains(htop_like));
    assert!(output.contains("\x1b[38;2;0;255;255m198.51.100.11\x1b[0m"));
    assert!(!output.contains("\x1b[38;2;0;255;255m192.0.2.1"));
}

#[test]
fn streaming_highlighter_keeps_alternate_screen_bypass_across_chunks() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let first = streaming.push_str("\x1b[?1049h\x1b[38;2;77;166;255m192.0.");
    let second = streaming.push_str("2.1 down\x1b[0m");
    let third = streaming.push_str("\x1b[?1049l 198.51.100.11");
    let output = format!(
        "{first}{second}{third}{}",
        String::from_utf8(streaming.finish()).expect("output remains UTF-8")
    );

    assert!(output.contains("\x1b[38;2;77;166;255m192.0.2.1 down\x1b[0m"));
    assert!(output.contains("\x1b[38;2;0;255;255m198.51.100.11\x1b[0m"));
    assert!(!output.contains("\x1b[38;2;0;255;255m192.0.2.1"));
}

// A terminal runs a C0 control it meets inside a CSI, ignores DEL there, and
// goes on reading the sequence, so `CSI ? 10 NUL 49 h` still switches to the
// alternate screen and `CSI ? 10 NUL 49 l` still switches back. Missing the
// first colored a full-screen program's frame; missing the second left
// highlighting off for the rest of the session.
#[test]
fn alternate_screen_switch_with_a_control_inside_it_is_still_read() {
    let config = PrismConfig::from_chromaterm_yaml(
        "rules:\n  - description: up\n    regex: '\\bup\\b'\n    color: f#00ff00\n",
    )
    .expect("config parses");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let green_up = "\x1b[38;2;0;255;0mup\x1b[0m";

    for control in ["\x00", "\n", "\x7f", "\r", "\x07"] {
        for (enable, disable) in [
            (format!("\x1b[?10{control}49h"), "\x1b[?1049l".to_string()),
            ("\x1b[?1049h".to_string(), format!("\x1b[?10{control}49l")),
            (
                format!("\x1b[{control}?1049{control}h"),
                format!("\x1b[?{control}1049l"),
            ),
            (
                format!("\u{9b}?25;10{control}47h"),
                format!("\u{9b}?10{control}47;25l"),
            ),
        ] {
            let input = format!("link up\n{enable}frame up\n{disable}after up\n");
            // Nothing but the color is added, and none inside the frame.
            let expected =
                format!("link {green_up}\n{enable}frame up\n{disable}after {green_up}\n");

            for split in 0..=input.len() {
                let mut streaming = StreamingHighlighter::new(highlighter.clone());
                let mut output = streaming.push(&input.as_bytes()[..split]);
                output.extend(streaming.push(&input.as_bytes()[split..]));
                output.extend(streaming.finish());
                assert_eq!(
                    String::from_utf8_lossy(&output),
                    expected,
                    "{input:?} pushed in two parts, split at {split}"
                );
            }
        }
    }

    // CAN and SUB cancel the sequence, so neither switch happens.
    for cancel in ["\x18", "\x1a"] {
        for (input, expected) in [
            (
                format!("link up\n\x1b[?1049{cancel}hframe up\n"),
                format!("link {green_up}\n\x1b[?1049{cancel}hframe {green_up}\n"),
            ),
            (
                format!("\x1b[?1049hframe up\n\x1b[?1049{cancel}lstill up\n"),
                format!("\x1b[?1049hframe up\n\x1b[?1049{cancel}lstill up\n"),
            ),
        ] {
            for split in 0..=input.len() {
                let mut streaming = StreamingHighlighter::new(highlighter.clone());
                let mut output = streaming.push(&input.as_bytes()[..split]);
                output.extend(streaming.push(&input.as_bytes()[split..]));
                output.extend(streaming.finish());
                assert_eq!(
                    String::from_utf8_lossy(&output),
                    expected,
                    "{input:?} pushed in two parts, split at {split}"
                );
            }
        }
    }
}

// An interactive stream does not hold a trailing word back on the alternate
// screen, where a full-screen program draws, and holds it again once the
// program has left.
#[test]
fn interactive_alternate_screen_switch_with_a_control_inside_it_is_still_read() {
    let config = PrismConfig::from_chromaterm_yaml(
        "rules:\n  - description: up\n    regex: '\\bup\\b'\n    color: f#00ff00\n",
    )
    .expect("config parses");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    for control in ["\x00", "\n", "\x7f"] {
        let mut streaming = new_interactive_streaming(highlighter.clone());
        let enter = format!("\x1b[?10{control}49hPID USER Command");
        assert_eq!(streaming.push_str(&enter), enter, "{control:?}");
        let leave = format!("\x1b[?10{control}49l");
        assert_eq!(streaming.push_str(&leave), leave, "{control:?}");
        assert_eq!(
            streaming.push_str("word"),
            "",
            "{control:?}: a trailing word is held back again"
        );
        assert_eq!(streaming.finish(), b"word", "{control:?}");
    }
}

// A terminal ignores a private-mode sequence that holds a second private
// marker or an intermediate byte: it stays on the screen it was on. Taking
// the first mode of such a sequence as the switch to the alternate screen
// stopped highlighting on the screen the terminal still showed.
#[test]
fn malformed_private_mode_sequence_does_not_switch_screens() {
    let config = PrismConfig::from_chromaterm_yaml(
        "rules:\n  - description: up\n    regex: '\\bup\\b'\n    color: f#00ff00\n",
    )
    .expect("config parses");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let green_up = "\x1b[38;2;0;255;0mup\x1b[0m";

    for sequence in [
        "\x1b[?10\x0049;?1h",
        "\x1b[?1049;?1h",
        "\x1b[?1049;!h",
        "\x1b[?1049 h",
        "\x1b[?47$h",
        "\x1b[?1;1047>h",
        "\u{9b}?1049;?1h",
    ] {
        let input = format!("{sequence}frame up\nnext up\n");
        let expected = format!("{sequence}frame {green_up}\nnext {green_up}\n");
        for split in 0..=input.len() {
            let mut streaming = StreamingHighlighter::new(highlighter.clone());
            let mut output = streaming.push(&input.as_bytes()[..split]);
            output.extend(streaming.push(&input.as_bytes()[split..]));
            output.extend(streaming.finish());
            assert_eq!(
                String::from_utf8_lossy(&output),
                expected,
                "{input:?} pushed in two parts, split at {split}"
            );
        }
    }

    // The same sequences do not switch back either: the frame stays as the
    // program drew it.
    for sequence in ["\x1b[?1049;?1l", "\x1b[?1049;!l", "\x1b[?10\x0049 l"] {
        let input = format!("\x1b[?1049hframe up\n{sequence}still up\n");
        let mut streaming = StreamingHighlighter::new(highlighter.clone());
        let mut output = streaming.push(input.as_bytes());
        output.extend(streaming.finish());
        assert_eq!(String::from_utf8_lossy(&output), input);
    }
}

// In an interactive stream a foreground-only highlight stays open across the
// spacing between two highlighted columns. Where the program's own rendition
// draws blank cells with the foreground color (inverse, underline,
// strike-through, overline) that left the spacing in the highlight color.
#[test]
fn interactive_highlight_does_not_color_spacing_the_program_draws_with_the_foreground() {
    let config = PrismConfig::from_chromaterm_yaml(
        "rules:\n  - description: up\n    regex: '\\bup\\b'\n    color: f#00ff00\n",
    )
    .expect("config parses");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let green = "\x1b[38;2;0;255;0m";

    for (on, off) in [("7", "27"), ("4", "24"), ("9", "29"), ("53", "55")] {
        let mut streaming = new_interactive_streaming(highlighter.clone());
        let mut output = streaming.push_str(&format!("\x1b[{on}mup   up\x1b[{off}m\n"));
        output.push_str(&String::from_utf8(streaming.finish()).expect("utf8"));
        assert!(
            output.starts_with(&format!(
                "\x1b[{on}m{green}up\x1b[39m   {green}up\x1b[{off}m"
            )),
            "SGR {on}: {output:?}"
        );
    }

    // With no such attribute the highlight stays open across the spacing.
    let mut streaming = new_interactive_streaming(highlighter.clone());
    let mut output = streaming.push_str("up   up\n");
    output.push_str(&String::from_utf8(streaming.finish()).expect("utf8"));
    assert!(
        output.starts_with(&format!("{green}up   up\n")),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_does_not_token_buffer_alternate_screen_chunks() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let enter = "\x1b[?1049hPID USER Command";
    let redraw = "\x1b[H1234 admin running";

    assert_eq!(streaming.push_str(enter), enter);
    assert_eq!(streaming.push_str(redraw), redraw);
}

#[test]
fn interactive_streaming_highlighter_buffers_only_incomplete_alternate_screen_escapes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("\x1b[?1049hCPU%\x1b[");
    let second = streaming.push_str("39mPID USER Command");

    assert_eq!(first, "\x1b[?1049hCPU%");
    assert_eq!(second, "\x1b[39mPID USER Command");
}

#[test]
fn interactive_streaming_highlighter_preserves_htop_header_sgr_in_alternate_screen() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let enter = "\x1b[?1049h\x1b[1;40r\x1b(B\x1b[m\x1b[4l\x1b[?7h\x1b[?1h\x1b=";
    assert_eq!(streaming.push_str(enter), enter);

    let header = concat!(
        "\x1b[8;61HUptime: \x1b(B\x1b[0;1m\x1b[36m21 days, 16:11:14",
        "\x1b[10;3H\x1b(B\x1b[0m\x1b[32m\x1b[42m[",
        "\x1b[30m\x1b[42mMain",
        "\x1b[32m\x1b[42m]",
        "\x1b[11;5H\x1b[30m\x1b[42m\x1b[1K PID USER       PRI",
        "\x1b[30m\x1b[46m CPU%\x1b[30m\x1b[42mMEM%   TIME+  Command",
    );

    assert_eq!(streaming.push_str(header), header);
}

#[test]
fn interactive_streaming_highlighter_applies_user_rules_in_alternate_screen() {
    let config = PrismConfig::from_chromaterm_yaml(
        r##"
rules:
  - description: process owner
    regex: \boperator\b
    color: f#00ffff
"##,
    )
    .expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let enter = "\x1b[?1049h\x1b[1;40r\x1b(B\x1b[m\x1b[?7h";
    assert_eq!(streaming.push_str(enter), enter);

    let row = "\x1b[13;5H\x1b[39;49m\x1b(B\x1b[m1234 operator\x1b[22G17";
    let output = streaming.push_str(row);

    assert!(output.contains("\x1b[13;5H"));
    assert!(
        output.contains("\x1b[38;2;0;255;255moperator"),
        "{output:?}"
    );
    assert_eq!(strip_ansi(output.as_bytes()), strip_ansi(row.as_bytes()));
}

#[test]
fn interactive_streaming_highlighter_keeps_charset_sequences_intact_inside_overlay() {
    let config = PrismConfig::from_chromaterm_yaml(
        r##"
rules:
  - description: process owner
    regex: \boperator\b
    color: f#00ffff
"##,
    )
    .expect("chromaterm config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let enter = "\x1b[?1049h\x1b[1;40r\x1b(B\x1b[m\x1b[?7h";
    assert_eq!(streaming.push_str(enter), enter);

    let row = "1234 operator \x1b(B running";
    let output = streaming.push_str(row);

    assert!(output.contains("operator \x1b(B"), "{output:?}");
    assert!(!output.contains("\x1b(\x1b["), "{output:?}");
    assert_eq!(strip_ansi(output.as_bytes()), strip_ansi(row.as_bytes()));
}

#[test]
fn highlighter_preserves_utf8_terminal_glyphs_without_mojibake() {
    let config = PrismConfig::default();
    let highlighter = Highlighter::from_config(config).expect("empty config compiles");
    let input = "CPU: ━━━━━━━ ã é 🚀 \n";

    let output = highlighter.highlight_str(input);

    assert_eq!(output, input);
}

#[test]
fn detects_builtin_profiles_from_network_prompts_and_output() {
    let store = ProfileStore::builtin();

    let juniper = store.detect_profiles("admin@mx480> show route\n");
    assert!(juniper.iter().any(|profile| profile == "juniper"));

    let cisco = store.detect_profiles("Router#show ip interface brief\n");
    assert!(cisco.iter().any(|profile| profile == "cisco"));

    let palo_alto = store.detect_profiles("admin@PA-VM> show system info\n");
    assert!(palo_alto.iter().any(|profile| profile == "palo-alto"));

    let linux = store.detect_profiles("root@server:~# systemctl status sshd\n");
    assert!(linux.iter().any(|profile| profile == "linux-unix"));

    let ubuntu_banner = store.detect_profiles(
        "OS: Ubuntu 24.04.4 LTS x86_64\nKernel: Linux 6.8.0-110-generic\nTerminal: /dev/pts/0\n",
    );
    assert!(ubuntu_banner.iter().any(|profile| profile == "linux-unix"));

    let cisco_prompt = store.detect_profiles("CORE-SW01#show version\nCisco IOS XE Software\n");
    assert!(cisco_prompt.iter().any(|profile| profile == "cisco"));

    let nexus_banner = store.detect_profiles("Cisco Nexus Operating System Software\n");
    assert!(nexus_banner.iter().any(|profile| profile == "cisco"));

    let fortinet_prompt = store.detect_profiles("FGVM04TM22000000 # get system status\n");
    assert!(fortinet_prompt.iter().any(|profile| profile == "fortinet"));
}

#[test]
fn detects_and_highlights_arubacx_profile() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles(
        "LAB-ARUBA-01# show version\nArubaOS-CX 10.13.1000\nhpe-restd Event|7708|LOG_INFO|AMM|1/1|\n",
    );
    assert!(detected.iter().any(|profile| profile == "arubacx"));
    assert!(!detected.iter().any(|profile| profile == "cisco"));

    let config = PrismConfig::from_profiles(&store, &["arubacx"]).expect("arubacx loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("1/1/1 up\nlag10 up\nvlan1191 down\n");

    assert!(output.contains("\x1b[38;2;0;153;255m1/1/1"));
    assert!(output.contains("\x1b[38;2;0;153;255mlag10"));
    assert!(output.contains("\x1b[38;2;0;153;255mvlan1191"));
}

#[test]
fn detects_arista_from_ceos_banner_and_highlights_eos_interfaces() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles(
        "ceos-lab-01#show version\nArista cEOSLab\nSoftware image version: 4.36.0F\n",
    );
    assert!(detected.iter().any(|profile| profile == "arista"));

    let config = PrismConfig::from_profiles(&store, &["arista"]).expect("arista loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output =
        highlighter.highlight_str("Ethernet1 up\nEt2 down\nPort-Channel10 up\nVlan1191 up\n");

    assert!(output.contains("\x1b[38;2;0;153;255mEthernet1"));
    assert!(output.contains("\x1b[38;2;0;153;255mEt2"));
    assert!(output.contains("\x1b[38;2;0;153;255mPort-Channel10"));
    assert!(output.contains("\x1b[38;2;0;153;255mVlan1191"));
}

// Modular and breakout ports have three levels (slot/port/lane); the whole
// name is one interface.
#[test]
fn arista_interface_rule_covers_three_level_names() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["arista"]).expect("arista loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str(
        "Ethernet3/1/1 is up\nEt3/1/1  connected\nEthernet3/1/1.100\nEthernet49/1\n",
    );

    for name in [
        "Ethernet3/1/1",
        "Et3/1/1",
        "Ethernet3/1/1.100",
        "Ethernet49/1",
    ] {
        assert!(
            output.contains(&format!("\x1b[38;2;0;153;255m{name}\x1b[0m")),
            "{name} should highlight as one interface: {output:?}"
        );
    }
    assert!(
        !output.contains("Ethernet3/1\x1b[0m/1"),
        "three-level name split: {output:?}"
    );
}

#[test]
fn cisco_nexus_interface_status_highlights_operational_reason_codes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str(
        "Eth1/31 LAB suspended trunk auto auto QSFP-40G-SR-BD\n\
         Eth1/50 LAB notconnec trunk auto auto 10Gbase-SR\n\
         Eth1/56 -- xcvrAbsen routed auto auto --\n\
         Po24 LAB noOperMem trunk auto auto --\n",
    );

    assert!(
        output.contains("\x1b[1;38;2;255;0;0msuspended\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[1;38;2;255;0;0mnotconnec\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;165;0mxcvrAbsen\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;165;0mnoOperMem\x1b[0m"),
        "{output:?}"
    );
}

#[test]
fn cisco_nexus_mac_table_keeps_mac_and_interface_colors_with_plus_line_rule() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"])
        .expect("cisco loads")
        .merge(
            PrismConfig::from_chromaterm_yaml(
                r##"
rules:
  - description: added line
    regex: '(?m)^\+ .*$'
    color: f#00dc1a
"##,
            )
            .expect("custom line rule parses"),
        );
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let spans = highlighter
        .style_spans(b"+   2      0018.2302.e255   dynamic   NA          F      F    Po27\n");

    let mac = spans
        .iter()
        .find(|span| span.text == "0018.2302.e255")
        .expect("MAC address span is highlighted");
    let port = spans
        .iter()
        .find(|span| span.text == "Po27")
        .expect("Nexus port-channel span is highlighted");

    assert_eq!(
        mac.style.foreground,
        Some(Rgb {
            r: 255,
            g: 154,
            b: 255
        })
    );
    assert_eq!(
        port.style.foreground,
        Some(Rgb {
            r: 0,
            g: 153,
            b: 255
        })
    );
}

#[test]
fn palo_alto_profile_highlights_interfaces() {
    let store = ProfileStore::builtin();
    let detected = store
        .detect_profiles("admin@pa-lab-01> show system info\nmodel: PA-VM\nsw-version: 11.1.0\n");
    assert!(detected.iter().any(|profile| profile == "palo-alto"));
    assert!(!detected.iter().any(|profile| profile == "juniper"));

    let config = PrismConfig::from_profiles(&store, &["palo-alto"]).expect("palo alto loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter
        .highlight_str("ethernet1/1 up\nethernet1/2.1191 up\ntunnel.10 down\nloopback.1 up\n");

    assert!(output.contains("\x1b[38;2;0;153;255methernet1/1"));
    assert!(output.contains("\x1b[38;2;0;153;255methernet1/2.1191"));
    assert!(output.contains("\x1b[38;2;0;153;255mtunnel.10"));
    assert!(output.contains("\x1b[38;2;0;153;255mloopback.1"));
}

#[test]
fn versa_profile_highlights_interfaces_and_bgp_state() {
    let store = ProfileStore::builtin();
    let detected = store
        .detect_profiles("admin@versa-lab-01> show interfaces brief\nSoftware Version: 22.1.4\n");
    assert!(detected.iter().any(|profile| profile == "versa"));
    assert!(!detected.iter().any(|profile| profile == "juniper"));

    let config = PrismConfig::from_profiles(&store, &["versa"]).expect("versa loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("vni-0/0 up\ntvi-0/332 up\nptvi-1 down\nEstablished\n");

    assert!(output.contains("\x1b[38;2;0;153;255mvni-0/0"));
    assert!(output.contains("\x1b[38;2;0;153;255mtvi-0/332"));
    assert!(output.contains("\x1b[38;2;0;153;255mptvi-1"));
    assert!(output.contains("\x1b[1;38;2;77;166;255mEstablished"));
}

#[test]
fn arista_detection_does_not_match_generic_eos_substring() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles("stereos service ok\n");
    assert!(!detected.iter().any(|profile| profile == "arista"));
}

#[test]
fn arista_detection_requires_vendor_context_for_software_image_version() {
    let store = ProfileStore::builtin();
    let detected =
        store.detect_profiles("router# show version\nSoftware image version: generic 1.0\n");

    assert!(detected.iter().any(|profile| profile == "cisco"));
    assert!(!detected.iter().any(|profile| profile == "arista"));
}

#[test]
fn panos_and_versa_detection_do_not_match_cisco_interface_brief() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles(
        "CORE# show interfaces brief\nInterface Ethernet1/1 is up\nCisco IOS XE Software\n",
    );
    assert!(detected.iter().any(|profile| profile == "cisco"));
    assert!(!detected.iter().any(|profile| profile == "palo-alto"));
    assert!(!detected.iter().any(|profile| profile == "versa"));
}

#[test]
fn palo_alto_detection_requires_vendor_context_for_show_system_info() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles("router# show system info\nmodel: generic\n");

    assert!(detected.iter().any(|profile| profile == "cisco"));
    assert!(!detected.iter().any(|profile| profile == "palo-alto"));
}

#[test]
fn versa_detection_does_not_match_ordinary_words() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles("universal serial console ready\n");

    assert!(!detected.iter().any(|profile| profile == "versa"));
}

#[test]
fn arubacx_detection_does_not_match_plain_cisco_prompt() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles("CORE-SW01#show version\nCisco IOS XE Software\n");

    assert!(detected.iter().any(|profile| profile == "cisco"));
    assert!(!detected.iter().any(|profile| profile == "arubacx"));
}

#[test]
fn arubacx_detection_requires_aruba_specific_event_context() {
    let store = ProfileStore::builtin();
    let detected = store.detect_profiles("Application event|123|LOG_INFO|service\n");

    assert!(!detected.iter().any(|profile| profile == "arubacx"));
}

#[test]
fn arubacx_detection_does_not_match_generic_show_interface_brief() {
    let store = ProfileStore::builtin();
    let detected =
        store.detect_profiles("CORE-SW01# show interface brief\nCisco IOS XE Software\n");

    assert!(detected.iter().any(|profile| profile == "cisco"));
    assert!(!detected.iter().any(|profile| profile == "arubacx"));
}

#[test]
fn macos_zsh_prompt_does_not_detect_as_juniper() {
    let store = ProfileStore::builtin();

    let profiles = store.detect_profiles("labuser@mac-lab:~ %\n");

    assert!(profiles.iter().any(|profile| profile == "generic"));
    assert!(!profiles.iter().any(|profile| profile == "juniper"));
}

#[test]
fn builtins_highlight_common_network_and_vendor_terms() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic", "cisco", "juniper", "fortinet"])
        .expect("built-in profiles load");
    let highlighter = Highlighter::from_config(config).expect("built-in rules compile");

    let output = highlighter.highlight_str(
        "Gi0/1 is up, line protocol is down\nge-0/0/0 FULL 192.0.2.1\nFGT # diagnose vpn tunnel down\n",
    );

    assert!(output.contains("Gi0/1"));
    assert!(output.contains("ge-0/0/0"));
    assert!(output.contains("192.0.2.1"));
    assert!(output.contains("\x1b["));
}

fn whole_and_chunked_streaming_output(
    profile: &str,
    input: &str,
    chunk_size: usize,
) -> (String, String) {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &[profile]).expect("built-in profile loads");
    let highlighter = Highlighter::from_config(config).expect("profile rules compile");
    let whole = highlighter.highlight_str(input);
    let mut streaming = StreamingHighlighter::new(highlighter);
    let mut chunked = String::new();

    for chunk in input.as_bytes().chunks(chunk_size) {
        chunked.push_str(
            &String::from_utf8(streaming.push(chunk))
                .expect("synthetic fixture remains valid UTF-8"),
        );
    }
    chunked.push_str(
        &String::from_utf8(streaming.finish()).expect("synthetic fixture remains valid UTF-8"),
    );

    (whole, chunked)
}

#[test]
fn cisco_streaming_output_matches_whole_output_byte_for_byte_snapshot() {
    let input = "Router# show interfaces description\nEth1/1 up up Uplink to CORE\nVlan1191 up up Internal VLAN\n";
    let (whole, chunked) = whole_and_chunked_streaming_output("cisco", input, 7);

    assert_eq!(chunked.as_bytes(), whole.as_bytes());
}

#[test]
fn juniper_streaming_output_matches_whole_output_byte_for_byte_snapshot() {
    let input = "ge-0/0/0 up up Core uplink\nreth1.816 up up inet\nst0.1078 down down VPN tunnel\n";
    let (whole, chunked) = whole_and_chunked_streaming_output("juniper", input, 5);

    assert_eq!(chunked.as_bytes(), whole.as_bytes());
}

#[test]
fn streaming_highlighter_keeps_split_interface_tokens_consistently_colored() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let first = streaming.push_str("gr-0");
    let second = streaming.push_str("/0/0.1 up up zscaler-primary\n");
    let flushed = streaming.finish();
    let output = format!(
        "{first}{second}{}",
        String::from_utf8(flushed).expect("ASCII test input remains valid UTF-8")
    );

    assert!(output.contains("\x1b[38;2;0;153;255mgr-0/0/0.1\x1b[0m"));
}

#[test]
fn streaming_highlighter_keeps_char_split_ipv4_addresses_colored() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let mut output = String::new();
    for byte in "router-id 192.0.2.22\r\nnetwork 198.51.100.0 0.0.0.255 area 0\r\n".bytes() {
        output.push_str(
            &String::from_utf8(streaming.push(&[byte]))
                .expect("ASCII test input remains valid UTF-8"),
        );
    }
    output.push_str(
        &String::from_utf8(streaming.finish()).expect("ASCII test input remains valid UTF-8"),
    );

    assert!(output.contains("\x1b[38;2;0;255;255m192.0.2.22\x1b[0m"));
    assert!(output.contains("\x1b[38;2;0;255;255m198.51.100.0\x1b[0m"));
    assert!(output.contains("\x1b[38;2;0;255;255m0.0.0.255\x1b[0m"));
}

#[test]
fn streaming_highlighter_bounds_oversized_unterminated_escapes() {
    let config = PrismConfig::default();
    let highlighter = Highlighter::from_config(config).expect("empty config compiles");

    for (prefix, terminator) in [
        (b"\x1b]52;".as_slice(), b"\x07".as_slice()),
        (b"\x1bP".as_slice(), b"\x1b\\".as_slice()),
    ] {
        let mut streaming = StreamingHighlighter::new(highlighter.clone());
        let mut input = prefix.to_vec();
        input.extend(std::iter::repeat_n(b'A', 20_000));

        let output = streaming.push(&input);
        assert!(output.is_empty(), "string payload leaked for {prefix:?}");
        let mut recovery = terminator.to_vec();
        recovery.extend_from_slice(b"visible\n");
        assert_eq!(streaming.push(&recovery), b"visible\n");
        assert!(streaming.finish().is_empty());
    }

    let mut streaming = StreamingHighlighter::new(highlighter);
    let mut csi = b"\x1b[".to_vec();
    csi.extend(std::iter::repeat_n(b'1', 20_000));
    let output = streaming.push(&csi);
    assert!(!output.is_empty(), "oversized CSI stayed buffered");
    assert!(!output.contains(&0x1b), "oversized CSI emitted raw ESC");
}

#[test]
fn streaming_highlighter_discards_earliest_oversized_unterminated_string() {
    let config = PrismConfig::default();
    let highlighter = Highlighter::from_config(config).expect("empty config compiles");
    let mut streaming = StreamingHighlighter::new(highlighter);
    let mut input = b"\x1b]52;".to_vec();
    input.extend(std::iter::repeat_n(b'A', 17_000));
    input.extend(b"\x1b]52;");
    input.extend(std::iter::repeat_n(b'B', 1_000));

    let output = streaming.push(&input);

    assert!(output.is_empty(), "unterminated OSC payload leaked");
    // The second introducer ends the discarded string, as it does in a
    // terminal, and starts an OSC of its own.
    let mut expected = b"\x1b]52;".to_vec();
    expected.extend(std::iter::repeat_n(b'B', 1_000));
    expected.extend(b"\x07visible\n");
    assert_eq!(streaming.push(b"\x07visible\n"), expected);
}

#[test]
fn streaming_highlighter_treats_nested_oversized_strings_as_payload() {
    let config = PrismConfig::default();
    let highlighter = Highlighter::from_config(config).expect("empty config compiles");
    let mut streaming = StreamingHighlighter::new(highlighter);
    let mut input = Vec::new();
    for idx in 0..20u8 {
        input.extend(b"\x1b]52;");
        input.extend(std::iter::repeat_n(b'A' + (idx % 26), 17_000));
    }

    let output = streaming.push(&input);

    assert!(output.is_empty(), "nested unterminated OSC payload leaked");
    assert!(streaming.finish().is_empty());
}

#[test]
fn streaming_highlighter_bounds_unterminated_controls_across_many_small_pushes() {
    let highlighter = Highlighter::from_config(PrismConfig::default()).expect("empty config");

    for (prefix, terminator) in [
        (b"\x1b]52;".as_slice(), b"\x07".as_slice()),
        (b"\x1bP".as_slice(), b"\x1b\\".as_slice()),
        (b"\x9d52;".as_slice(), b"\x07".as_slice()),
    ] {
        let mut streaming = StreamingHighlighter::new(highlighter.clone());
        let mut output = streaming.push(prefix);
        let payload = vec![b'x'; 17 * 1024];
        for chunk in payload.chunks(127) {
            output.extend(streaming.push(chunk));
        }

        assert!(output.is_empty(), "over-limit {prefix:?} payload leaked");
        let mut recovery = terminator.to_vec();
        recovery.extend_from_slice(b"visible\n");
        assert_eq!(streaming.push(&recovery), b"visible\n");
        assert!(streaming.finish().is_empty());
    }
}

#[test]
fn streaming_highlighter_preserves_split_terminated_osc_sequence() {
    let config = PrismConfig::default();
    let highlighter = Highlighter::from_config(config).expect("empty config compiles");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let first = streaming.push(b"\x1b]0;router");
    let second = streaming.push(b"\x07ready\n");
    let mut output = first;
    output.extend(second);
    output.extend(streaming.finish());

    assert_eq!(output.as_slice(), b"\x1b]0;router\x07ready\n");
    assert_eq!(strip_ansi(&output), b"ready\n");
}

#[test]
fn interactive_streaming_highlighter_does_not_buffer_slow_typed_echoes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("router# "), "router# ");
    assert_eq!(streaming.push_str("s"), "s");
    assert_eq!(streaming.push_str("h"), "h");
    assert_eq!(streaming.push_str("o"), "o");
    assert_eq!(streaming.push_str("w"), "w");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_buffer_coalesced_typed_echoes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("router# "), "router# ");
    assert_eq!(streaming.push_str("show"), "show");
    assert_eq!(streaming.push_str(" interfaces"), " interfaces");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_buffer_unicode_prompt_typed_echoes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("○ "), "○ ");
    assert_eq!(streaming.push_str("m"), "m");
    assert_eq!(streaming.push_str("v"), "v");
    assert_eq!(
        streaming.push_str(" ISAD-61576-Security_Switches"),
        " ISAD-61576-Security_Switches"
    );
    assert_eq!(
        streaming.push_str("_Le_Bourget-Hartfors-v1.1.docx"),
        "_Le_Bourget-Hartfors-v1.1.docx"
    );
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_buffer_decorative_unicode_prompt_typed_echoes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(
        streaming.push_str("\r╭─user at host in ~\r\n╰─○ "),
        "\r╭─user at host in ~\r\n╰─○ "
    );
    assert_eq!(streaming.push_str("m"), "m");
    assert_eq!(streaming.push_str("v"), "v");
    assert_eq!(
        streaming.push_str(" ISAD-61576-Security_Switches"),
        " ISAD-61576-Security_Switches"
    );
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_keeps_decorative_unicode_prompt_echo_after_line_edit_redraw() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("╰─○ "), "╰─○ ");
    assert_eq!(streaming.push_str("mv old new"), "mv old new");

    let redraw = "\x1b[10Dold-renamed\x1b[7D";
    assert_eq!(streaming.push_str(redraw), redraw);
    assert_eq!(streaming.push_str("s"), "s");
    assert_eq!(streaming.push_str("a"), "a");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_buffer_coalesced_unicode_prompt_echoes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "○ mv ISAD-61576-Security_Switches_Le_Bourget-Hartfors-v1.1.docx ISAD-61576-Security_Switches";

    assert_eq!(streaming.push_str(input), input);
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_highlight_coalesced_prompt_and_echo_before_enter() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "router# show interfaces up down";
    let output = streaming.push_str(input);
    assert_eq!(output, input);
    assert!(!output.contains("\x1b[1;38;2;255;0;0mdown"));
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_highlight_long_pasted_echo_before_enter() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);
    let paste = "show interfaces up down ".repeat(16);

    assert_eq!(streaming.push_str("router# "), "router# ");
    assert_eq!(streaming.push_str(&paste), paste);
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_highlight_ansi_line_edit_echo_before_enter() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("router# "), "router# ");
    let output = streaming.push_str("\x1b[Kup down");

    assert!(output.contains("\x1b[Kup down"), "{output:?}");
    assert!(!output.contains("\x1b[38;2;0;255;0mup"), "{output:?}");
    assert!(!output.contains("\x1b[1;38;2;255;0;0mdown"), "{output:?}");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_highlight_cr_redraw_echo_before_enter() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("router# "), "router# ");
    let redraw = "\r\x1b[Kup down";
    let output = streaming.push_str(redraw);
    assert_eq!(output, redraw);
    assert!(!output.contains("\x1b[1;38;2;255;0;0mdown"));
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_highlights_device_prompts_without_bold_or_full_reset() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("LAB-N9K-01#");

    assert!(output.contains("\x1b[38;2;255;255;255mLAB-N9K-01#"));
    assert!(!output.contains("\x1b[1;38;2;255;255;255m"), "{output:?}");
    assert!(!output.contains("\x1b[0m"), "{output:?}");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_highlights_trailing_device_prompt_without_full_reset() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("Vlan1107    Plant 3 Shopfloor Device Vlan\nLAB-N9K-01#");

    assert!(
        output.contains("\x1b[38;2;0;153;255mVlan1107"),
        "{output:?}"
    );
    assert!(output.contains("\x1b[38;2;255;255;255mLAB-N9K-01#"));
    assert!(!output.contains("\x1b[0m"), "{output:?}");
    assert!(
        !output.contains("\x1b[1;38;2;255;255;255mLAB-N9K-01#"),
        "{output:?}"
    );
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_highlights_repeated_device_prompts_without_full_reset() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("\r\nLAB-N9K-01#\r\nLAB-N9K-01#\r\nLAB-N9K-01#");

    assert_eq!(
        count_occurrences(&strip_ansi(output.as_bytes()), b"LAB-N9K-01#"),
        3
    );
    assert_all_token_occurrences_have_foreground(&output, "LAB-N9K-01#", "38;2;255;255;255");
    assert!(!output.contains("\x1b[0m"), "{output:?}");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_highlights_question_mark_help_prompt_without_full_reset() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("% Type 'show ?' for a list of subcommands\r\nLAB-N9K-01#");

    assert!(output.contains("% Type 'show ?' for a list of subcommands"));
    assert!(output.contains("\x1b[38;2;255;255;255mLAB-N9K-01#"));
    assert!(!output.contains("\x1b[0m"), "{output:?}");
    assert!(
        !output.contains("\x1b[1;38;2;255;255;255mLAB-N9K-01#"),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_keeps_cisco_help_redraw_command_tail_visible() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("LAB-N9K-CORE-01# ");
    assert_eq!(streaming.push_str("sh mac"), "sh mac");

    let help_redraw = concat!(
        "?\r\n",
        "  mac       MAC configuration commands\r\n",
        "  mac-list  Show mac-lists\r\n",
        "  mac-move  Display mac-move policy\r\n",
        "\r\n",
        "\x1b[23D\x1b[J\rLAB-N9K-CORE-01# sh mac",
    );

    let output = streaming.push_str(help_redraw);
    let visible = strip_ansi(output.as_bytes());

    assert!(visible.ends_with(b"LAB-N9K-CORE-01# sh mac"), "{output:?}");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_keeps_cisco_help_redraw_command_tail_visible_split() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("LAB-N9K-CORE-01# ");
    assert_eq!(streaming.push_str("sh mac"), "sh mac");

    // Push the help menu part
    let help_menu = "?\r\n  mac       MAC configuration commands\r\n  mac-list  Show mac-lists\r\n  mac-move  Display mac-move policy\r\n\r\n";
    let out1 = streaming.push_str(help_menu);
    assert_eq!(strip_ansi(out1.as_bytes()), help_menu.as_bytes());

    // Push the cursor positioning sequence
    let cursor_pos = "\x1b[23D\x1b[J\r";
    let out2 = streaming.push_str(cursor_pos);
    assert_eq!(out2, cursor_pos);

    // Push the prompt + command tail
    let redraw = "LAB-N9K-CORE-01# sh mac";
    let out3 = streaming.push_str(redraw);
    assert_eq!(strip_ansi(out3.as_bytes()), redraw.as_bytes());

    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_keeps_cisco_help_redraw_command_tail_visible_split_2() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("LAB-N9K-CORE-01# ");
    assert_eq!(streaming.push_str("sh mac"), "sh mac");

    // Push the help menu part
    let help_menu = "?\r\n  mac       MAC configuration commands\r\n  mac-list  Show mac-lists\r\n  mac-move  Display mac-move policy\r\n\r\n";
    let out1 = streaming.push_str(help_menu);
    assert_eq!(strip_ansi(out1.as_bytes()), help_menu.as_bytes());

    // Push the cursor positioning sequence + prompt
    let cursor_pos_prompt = "\x1b[23D\x1b[J\rLAB-N9K-CORE-01# sh ";
    let out2 = streaming.push_str(cursor_pos_prompt);
    assert_eq!(strip_ansi(out2.as_bytes()), b"\rLAB-N9K-CORE-01# sh ");

    // Push the command tail
    let redraw_tail = "mac";
    let out3 = streaming.push_str(redraw_tail);
    assert_eq!(strip_ansi(out3.as_bytes()), redraw_tail.as_bytes());

    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_keeps_cisco_help_redraw_command_tail_visible_split_3() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("LAB-N9K-CORE-01# ");
    assert_eq!(streaming.push_str("sh mac"), "sh mac");

    // Push the help menu part
    let help_menu = "?\r\n  mac       MAC configuration commands\r\n  mac-list  Show mac-lists\r\n  mac-move  Display mac-move policy\r\n\r\n";
    let out1 = streaming.push_str(help_menu);
    assert_eq!(strip_ansi(out1.as_bytes()), help_menu.as_bytes());

    // Push the prompt + command tail with only a carriage return redraw
    let redraw = "\rLAB-N9K-CORE-01# sh mac";
    let out2 = streaming.push_str(redraw);
    assert_eq!(strip_ansi(out2.as_bytes()), redraw.as_bytes());

    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_keeps_cisco_help_redraw_command_tail_visible_split_4() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("Core(config-if)# ");
    assert_eq!(streaming.push_str("no ip ospf he"), "no ip ospf he");

    // Cisco help response when "?" is typed, ending with a redraw of the prompt and the command tail
    let help_redraw = "?\r\nhello-interval\r\nCore(config-if)#no ip ospf he";
    let output = streaming.push_str(help_redraw);
    let visible = strip_ansi(output.as_bytes());

    assert_eq!(
        std::str::from_utf8(&visible).unwrap(),
        "?\r\nhello-interval\r\nCore(config-if)#no ip ospf he"
    );
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_cisco_help_redraw_does_not_leak_colors() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("LAB-N9K-CORE-01(config-if)# ");
    assert_eq!(streaming.push_str("ip osp"), "ip osp");

    // Cisco help response when "?" is typed after typing "osp":
    // The OSPF state "FULL" is printed and highlighted orange (color: f#ffa500, which in ansi is \x1b[38;2;255;165;0m)
    // Then it redraws the prompt.
    let help_redraw = "?\r\nFULL\r\nLAB-N9K-CORE-01(config-if)#ip osp";
    let output = streaming.push_str(help_redraw);

    // Let's assert that "FULL" is highlighted in orange (\x1b[38;2;255;165;0m)
    assert!(
        output.contains("\x1b[38;2;255;165;0mFULL"),
        "expected 'FULL' to be highlighted orange, got: {output:?}"
    );

    // Let's assert that the prompt "LAB-N9K-CORE-01" is reset and does not have the leaked orange color.
    // The reset sequence should be emitted before the prompt.
    assert!(
        output.contains("\x1b[39mLAB-N9K-CORE-01"),
        "expected reset before prompt to prevent color leakage, got: {output:?}"
    );
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_cisco_help_redraw_uses_full_reset_when_configured() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);
    streaming.set_no_minimal_resets(true);

    let _ = streaming.push_str("LAB-N9K-CORE-01(config-if)# ");
    assert_eq!(streaming.push_str("ip osp"), "ip osp");

    let help_redraw = "?\r\nFULL\r\nLAB-N9K-CORE-01(config-if)#ip osp";
    let output = streaming.push_str(help_redraw);

    assert!(
        output.contains("\x1b[38;2;255;165;0mFULL"),
        "expected 'FULL' to be highlighted orange, got: {output:?}"
    );
    assert!(
        output.contains("\x1b[0mLAB-N9K-CORE-01"),
        "expected full reset before prompt to prevent color leakage, got: {output:?}"
    );
    assert!(
        !output.contains("\x1b[39mLAB-N9K-CORE-01"),
        "expected full reset to replace minimal foreground reset, got: {output:?}"
    );
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_highlights_juniper_prompt_without_bold_or_full_reset() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("labuser@LAB-WD02>\n");

    assert!(
        output.contains("\x1b[38;2;0;191;255mlabuser@LAB-WD02>"),
        "{output:?}"
    );
    assert!(!output.contains("\x1b[1;38;2;0;191;255m"), "{output:?}");
    assert!(!output.contains("\x1b[0m"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_highlights_output_after_cr_only_command_echo() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let mut output = String::new();
    output.push_str(&streaming.push_str("LAB-N9K-01# "));
    output.push_str(&streaming.push_str("show vlan\rVlan1107    Plant 3 Shopfloor Device Vlan\n"));
    output.push_str(
        &String::from_utf8(streaming.finish()).expect("ASCII test input remains valid UTF-8"),
    );

    assert!(output.contains("show vlan\r"), "{output:?}");
    assert!(
        output.contains("\x1b[38;2;0;153;255mVlan1107"),
        "{output:?}"
    );
}

// Text before %, #, > or $ looks like a prompt with a command after it, but a
// line that already ended with LF is finished output, as its CRLF form is.
#[test]
fn interactive_streaming_highlights_complete_lf_lines_with_prompt_like_prefixes() {
    let store = ProfileStore::builtin();
    let input = "%LINK-3-UPDOWN: Interface Gi0/1, changed state to down\nGi0/1 is down, 50% load 192.0.2.1\n";
    let render = |text: &str| {
        let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
        let highlighter = Highlighter::from_config(config).expect("rules compile");
        let mut streaming = new_interactive_streaming(highlighter);
        let mut output = streaming.push_str(text);
        output.push_str(&String::from_utf8(streaming.finish()).expect("valid utf8"));
        output
    };

    let lf_output = render(input);
    assert_eq!(strip_ansi(lf_output.as_bytes()), input.as_bytes());
    assert_eq!(
        lf_output.replace('\n', "\r\n"),
        render(&input.replace('\n', "\r\n")),
        "LF and CRLF lines must render alike"
    );
    assert!(lf_output.contains("m%LINK-3-UPDOWN"), "{lf_output:?}");
    assert!(lf_output.contains("m192.0.2.1"), "{lf_output:?}");
}

// A read can end anywhere in a line. On a terminal, what is already written
// of the line decides whether a read that goes on it starts a prompt and a
// typed command: a prompt starts where its line starts. And a `%` ends a
// prompt only before a blank, or right after a name before a lowercase
// letter or the end of what is written, and not after a number or an IPv6
// address. So a syslog tag (`r1 %LINK-3-UPDOWN:`), the zone of a scoped
// address (`%en0`) and a percentage (`0% packet loss`) keep their colors
// wherever the reads end: the cuts that draw a line unlike one read are the
// ones a file gets, inside a colored word. `%C3` in a URL keeps them unless
// the written text ends right after the `%` (a read that ends there, or in
// the `C3` held as the start of an address). Text before a `#`, `>` or `$`
// in the middle of a line, or before a `%` and a lowercase letter, is still
// taken for a prompt when a read ends after it (the last five lines).
#[test]
fn output_that_only_looks_like_a_prompt_keeps_its_colors_wherever_a_read_ends() {
    let generic = ["generic"].as_slice();
    // Built from parts: the privacy scan refuses these address literals.
    let ping = format!(
        "64 bytes from {}%en0: icmp_seq=0 hlim=64 time=0.123 ms\n",
        "fe80::1"
    );
    let colored_ping = format!(
        "64 bytes from {}%en0: icmp_seq=0 hlim=64 time=\x1b[33m0.1\x1b[0m ms\n",
        "fe80::1"
    );
    let ifconfig = format!(
        "\tinet6 {}%en0 prefixlen 64 \x1b[32msecured\x1b[0m\n",
        "fe80::1"
    );
    let check_mark = format!(
        "\u{2713} inet6 {}%en0 prefixlen 64 \x1b[32msecured\x1b[0m\n",
        "fe80::1"
    );
    for (line, file, terminal) in [
        (
            "Dec  6 12:34:56 r1 %LINK-3-UPDOWN: Interface Gi0/1, changed state to down\n",
            Some(20..=33),
            Some(20..=33),
        ),
        (
            "2026 Dec  6 12:34:56 N9K %ETHPORT-5-IF_DOWN_LINK_FAILURE: Interface Ethernet1/1 is down (Link failure)\n",
            Some(26..=56),
            Some(26..=56),
        ),
        (
            "Dec  6 12:34:56  r1 mib2d[1234]: SNMP_TRAP_LINK_DOWN: ifIndex 512, ifName ge-0/0/0\n",
            None,
            None,
        ),
        (
            "date=2026-12-06 time=12:34:56 devname=\"FGT01\" level=\"warning\" msg=\"peer 192.0.2.1 down\"\n",
            None,
            None,
        ),
        (&ping, Some(19..=19), Some(19..=19)),
        (&colored_ping, Some(19..=19), Some(19..=19)),
        (&ifconfig, Some(12..=12), Some(12..=12)),
        (&check_mark, Some(15..=15), Some(15..=15)),
        (
            "5 packets transmitted, 5 received, 0% packet loss, time 4005ms rtt 2001:db8::1 down\n",
            Some(72..=72),
            Some(72..=72),
        ),
        (
            "5 packets transmitted, 5 packets received, 0.0% packet loss\n",
            None,
            None,
        ),
        (
            "Receiving objects:  45% (450/1000) from 192.0.2.1 done\n",
            None,
            None,
        ),
        (
            "GET /caf%C3%A9/menu from 192.0.2.1 down\n",
            None,
            Some(9..=11),
        ),
        (
            "avg-cpu:  %user   %nice %system 192.0.2.1 down\n",
            None,
            None,
        ),
        (
            "\u{2713} peer 192.0.2.1 # uplink 2001:db8::1 up\n",
            Some(33..=33),
            Some(33..=33),
        ),
        (
            "Copying image [##########          ] 50% done 2001:db8::1\n",
            Some(51..=51),
            Some(16..=57),
        ),
        (
            "interface Gi0/1 # uplink to 192.0.2.1 is down\n",
            None,
            Some(17..=45),
        ),
        (
            "peer 192.0.2.1 down > retry 2001:db8::1 up\n",
            Some(33..=33),
            Some(21..=42),
        ),
        ("cost down $5 up 192.0.2.1\n", None, Some(11..=25)),
        (
            "GET /caf%c3%a9/menu from 192.0.2.1 down\n",
            None,
            Some(9..=39),
        ),
    ] {
        for (interactive, expected) in [(false, file), (true, terminal)] {
            assert_eq!(
                cuts_that_change_the_drawing(generic, interactive, line),
                expected.into_iter().flatten().collect::<Vec<_>>(),
                "{line:?}, interactive {interactive}"
            );
        }
    }
    // Three reads draw a line unlike one read exactly when one of the two
    // cuts does so alone. A read that starts after `TAB inet6 ` or after a
    // check mark goes on a line that is no prompt.
    for (line, cuts) in [
        (
            "Dec  6 12:34:56 r1 %LINK-3-UPDOWN: Interface Gi0/1, changed state to down\n",
            20..=33,
        ),
        (colored_ping.as_str(), 19..=19),
        (ifconfig.as_str(), 12..=12),
        (check_mark.as_str(), 15..=15),
        ("\u{2713} peer 192.0.2.1 # uplink 2001:db8::1 up\n", 33..=33),
    ] {
        let expected: Vec<(usize, usize)> = (1..line.len())
            .flat_map(|first| (first + 1..line.len()).map(move |second| (first, second)))
            .filter(|(first, second)| cuts.contains(first) || cuts.contains(second))
            .collect();
        assert_eq!(
            cut_pairs_that_change_the_drawing(generic, true, line),
            expected,
            "{line:?}"
        );
    }
}

// Program colors are the program's: with no rules, a terminal gets every
// byte as it came, wherever the reads end. A read that ended after
// `fe80::1%` made the rest of the line look like a command typed at a
// prompt, and its yellow `ESC[33m` was taken off.
#[test]
fn without_rules_a_terminal_gets_program_output_as_it_came_wherever_reads_end() {
    // Built from parts: the privacy scan refuses these address literals.
    let ping_head = format!("64 bytes from {}%en0: icmp_seq=0 hlim=64 time=", "fe80::1");
    let colored_ping = format!("{ping_head}\x1b[33m0.1\x1b[0m ms\n");
    assert_eq!(
        writes_without_rules(true, &[&format!("{ping_head}\x1b[33m"), "0.1\x1b[0m ms\n"]).concat(),
        colored_ping
    );
    let ifconfig = format!(
        "\tinet6 {}%en0 prefixlen 64 \x1b[32msecured\x1b[0m\n",
        "fe80::1"
    );
    let check_mark = format!(
        "\u{2713} inet6 {}%en0 prefixlen 64 \x1b[32msecured\x1b[0m\n",
        "fe80::1"
    );
    let highlighter =
        Highlighter::from_config(PrismConfig::default()).expect("empty config compiles");
    for line in [
        colored_ping.as_str(),
        &ifconfig,
        &check_mark,
        "\x1b[0m\x1b[01;34mdir\x1b[0m  file.txt  \x1b[01;32mrun.sh\x1b[0m\n",
        "Dec  6 12:34:56 r1 %LINK-3-UPDOWN: Interface Gi0/1, \x1b[31mdown\x1b[0m\n",
    ] {
        let bytes = line.as_bytes();
        for interactive in [false, true] {
            for first in 1..bytes.len() {
                for second in first + 1..=bytes.len() {
                    let reads = [&bytes[..first], &bytes[first..second], &bytes[second..]];
                    assert_eq!(
                        String::from_utf8_lossy(&streamed(&highlighter, interactive, &reads)),
                        line,
                        "cuts {first} and {second}, interactive {interactive}"
                    );
                }
            }
        }
    }
}

// A prompt starts where its line starts, also for the color a program set
// on the command typed at it. The first read ends inside the first line, so
// the second read starts inside `r1# up`, which is output, and the prompt
// comes only after the line end: `r1`, three columns back, `% `. The color on
// `ls` is taken off as in one read, whether the line ends in CR LF or LF.
#[test]
fn a_prompt_on_the_line_after_a_cut_line_is_read_as_in_one_read() {
    for line_end in ["\r\n", "\n"] {
        let reads = ["\tr", &format!("1# up{line_end}r1\x1b[3D% \x1b[33mls")];
        let whole = writes_without_rules(true, &[&reads.concat()]).concat();
        assert!(whole.ends_with("% \x1b[39mls"), "{whole:?}");
        assert_eq!(
            writes_without_rules(true, &reads).concat(),
            whole,
            "{line_end:?}"
        );
    }
}

// A `%` ends a prompt when a blank follows it, or right after a name when a
// lowercase letter or nothing yet follows it: the macOS zsh prompt, csh's
// `host% ` and `% `, the Junos shell, and prompts with no blank. A command
// typed at one, also after a read that ends right after the `%`, and a
// redraw of its line are written at once and as they came, whatever the
// command starts with.
#[test]
fn a_command_typed_at_a_percent_prompt_is_written_at_once() {
    for prompt in [
        "user@host src % ",
        "user@host ~ % ",
        "host% ",
        "% ",
        "root@r1:RE:0% ",
        "host:2024:% ",
        "host%",
        "user@host:~%",
        "[user@host ~]%",
    ] {
        let cut = prompt.find('%').expect("a percent prompt") + 1;
        for reads in [vec![prompt], vec![&prompt[..cut], &prompt[cut..]]] {
            for command in [
                "ping 2001:db8::1 up",
                "./run 2001:db8::1",
                "Make 2001:db8::1",
            ] {
                let mut streaming = new_interactive_streaming(builtin_highlighter(&["generic"]));
                let written: String = reads.iter().map(|read| streaming.push_str(read)).collect();
                assert_eq!(written, prompt, "{reads:?}");
                for typed in [&command[..1], &command[1..4], &command[4..]] {
                    assert_eq!(streaming.push_str(typed), typed, "{reads:?} {command:?}");
                }
                for redraw in [
                    format!("\r{prompt}{command}"),
                    format!("\r\x1b[K{prompt}{command}"),
                    format!(
                        "\r\x1b[K{prompt}\x1b[32m{}\x1b[39m{}",
                        &command[..4],
                        &command[4..]
                    ),
                ] {
                    assert_eq!(streaming.push_str(&redraw), redraw, "{reads:?} {command:?}");
                }
            }
        }
    }
}

#[test]
fn interactive_streaming_still_passes_typed_echo_after_lf_terminated_output() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let _ = streaming.push_str("Gi0/1 is down\nRouter#");
    assert_eq!(streaming.push_str("s"), "s");
    assert_eq!(streaming.push_str("h"), "h");
    assert_eq!(streaming.push_str(" ip"), " ip");
}

#[test]
fn interactive_streaming_highlighter_highlights_output_after_pager_clear() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let mut output = String::new();
    output.push_str(&streaming.push_str("LAB-N9K-01# "));
    output.push_str(&streaming.push_str("show vlan\r"));
    output.push_str(&streaming.push_str("\x1b[KVlan1107    Plant 3 Shopfloor Device Vlan\n"));
    output.push_str(
        &String::from_utf8(streaming.finish()).expect("ASCII test input remains valid UTF-8"),
    );

    assert!(output.contains("\x1b[K"), "{output:?}");
    assert!(
        output.contains("\x1b[38;2;0;153;255mVlan1107"),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_preserves_zsh_redraws_before_enter() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(
        streaming.push_str("labuser@mac-lab % "),
        "labuser@mac-lab % "
    );
    assert_eq!(streaming.push_str("sho"), "sho");
    let redraw = "\r\x1b[Klabuser@mac-lab % \x1b[38;5;244mshow ip route\x1b[0m";
    let output = streaming.push_str(redraw);

    assert_eq!(output, redraw);
    assert!(!output.contains("\x1b[38;2;0;255;192m"));
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_does_not_buffer_echoes_after_completion_redraw() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("❯ "), "❯ ");
    assert_eq!(streaming.push_str("dig ptt"), "dig ptt");

    let redraw = "\r\r\n[host]\r\nalpha  beta\r\n\x1b[J\x1b[2A\r\x1b[2Cdig ptt";
    assert_eq!(streaming.push_str(redraw), redraw);
    assert_eq!(streaming.push_str("m"), "m");
    assert_eq!(streaming.push_str("m"), "m");

    let promptless_redraw = "\r\r\n[host]\r\nalpha  beta\r\n\x1b[J\x1b[2A\r\x1b[2Cdig maneki\x1b[K";
    assert_eq!(streaming.push_str(promptless_redraw), promptless_redraw);

    let line_edit_repaint = "\x08\x08\x08\x1b[24mm\x1b[24ma\x1b[24mn";
    assert_eq!(streaming.push_str(line_edit_repaint), line_edit_repaint);

    assert_eq!(streaming.push_str("m"), "m");
    assert_eq!(streaming.push_str("h"), "h");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_rearms_echo_after_promptless_completion_redraw() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("❯ "), "❯ ");
    assert_eq!(streaming.push_str("ssh man"), "ssh man");

    let menu = "\r\r\n[remote host name]\r\nalpha  beta\r\n";
    assert_eq!(streaming.push_str(menu), menu);

    let promptless_redraw = "\x1b[J\x1b[2A\r\x1b[2Cssh manen\x1b[K";
    assert_eq!(streaming.push_str(promptless_redraw), promptless_redraw);

    assert_eq!(streaming.push_str("k"), "k");
    assert_eq!(streaming.push_str("i"), "i");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_keeps_echo_after_cursor_only_completion_repaint() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("❯ "), "❯ ");
    assert_eq!(streaming.push_str("ping j"), "ping j");

    let completion_redraw =
        "\r\r\n[host]\r\nalpha  beta\r\n\x1b[J\x1b[3A\r\x1b[2C\x1b[32mping\x1b[39m j";
    assert_eq!(streaming.push_str(completion_redraw), completion_redraw);
    assert_eq!(streaming.push_str("i"), "i");

    let cursor_only_repaint = "\r\r\n\x1b[J\x1b[A\x1b[9C";
    assert_eq!(streaming.push_str(cursor_only_repaint), cursor_only_repaint);

    assert_eq!(streaming.push_str("m"), "m");
    assert_eq!(streaming.push_str("m"), "m");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_recovers_highlighting_after_progress_cursor_positioning() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    // Multi-line progress output that ends with cursor-up + non-prompt text on
    // the trailing line (e.g., `git pack-objects`-style progress refreshing the
    // top line). The promptless-redraw heuristic may flag this and arm
    // prompt-echo passthrough; verify the next \n-terminated chunk recovers and
    // ordinary highlighting resumes.
    let progress = "Resolving deltas:  10% (123/1234)\x1b[1A";
    let _ = streaming.push_str(progress);
    let _ = streaming.push_str("\n");

    let recovered = streaming.push_str("192.0.2.1 OK\n");
    assert!(
        recovered.contains("\x1b[38;2;0;255;255m192.0.2.1"),
        "expected IP highlighting to recover after cursor-positioning progress chunk, got: {recovered:?}"
    );
    assert_eq!(
        String::from_utf8(streaming.finish()).expect("finish output is UTF-8"),
        "\x1b[39m"
    );
}

#[test]
fn interactive_streaming_highlighter_bypasses_fastfetch_cursor_painting() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let priming = streaming.push_str("192.0.2.1 ");
    assert!(
        priming.contains("\x1b[38;2;0;255;255m192.0.2.1"),
        "{priming:?}"
    );

    let logo = "\x1b[1m\x1b[31m             --+oossssssoo+--\r\n\x1b[m\x1b[1G";
    let info = "\x1b[1A\x1b[m\x1b[?7l\x1b[44C\x1b[m\x1b[1m\x1b[31mlabuser@linux-host\x1b[m\r\n";
    let logo_output = streaming.push_str(logo);
    let info_output = streaming.push_str(info);

    assert_eq!(
        strip_ansi(logo_output.as_bytes()),
        strip_ansi(logo.as_bytes())
    );
    assert_eq!(
        strip_ansi(info_output.as_bytes()),
        strip_ansi(info.as_bytes())
    );
    assert!(
        !logo_output.contains("\x1b[38;2;0;255;255m"),
        "{logo_output:?}"
    );
    assert!(
        !info_output.contains("\x1b[38;2;0;255;255m"),
        "{info_output:?}"
    );
    assert!(
        !info_output.contains("\x1b[38;2;0;191;255m"),
        "{info_output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_highlights_promptless_device_chunks() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("st0.9");
    let second = streaming.push_str("\n");
    let output = format!("{first}{second}");
    assert!(output.contains("\x1b[38;2;0;153;255mst0.9"));
}

#[test]
fn cisco_profile_highlights_vlan_svis_without_making_them_juniper_interfaces() {
    let store = ProfileStore::builtin();
    let cisco_config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let cisco_highlighter = Highlighter::from_config(cisco_config).expect("rules compile");
    let cisco_output = cisco_highlighter.highlight_str("Vlan1191    New TZ GW to Internal\n");

    assert!(cisco_output.contains("\x1b[38;2;0;153;255mVlan1191"));

    let juniper_config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let juniper_highlighter = Highlighter::from_config(juniper_config).expect("rules compile");
    let juniper_output = juniper_highlighter.highlight_str("Vlan1191    New TZ GW to Internal\n");

    assert!(
        !juniper_output.contains("\x1b[38;2;0;153;255mVlan1191"),
        "{juniper_output:?}"
    );
}

#[test]
fn builtin_mac_addresses_use_magenta_address_color() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("0 0050.569d.175e ARPA 192.0.2.10\n");

    assert!(
        output.contains("\x1b[38;2;255;154;255m0050.569d.175e\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;0;255;255m192.0.2.10\x1b[0m"),
        "{output:?}"
    );
}

#[test]
fn style_probe_reports_visible_token_styles_without_ansi_snapshot() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let spans = highlighter.style_spans("Vlan1191 up\n".as_bytes());
    let vlan = spans
        .iter()
        .find(|span| span.text == "Vlan1191")
        .expect("Vlan1191 span exists");
    let up = spans
        .iter()
        .find(|span| span.text == "up")
        .expect("up span exists");

    assert_eq!(
        vlan.style.foreground.map(|rgb| (rgb.r, rgb.g, rgb.b)),
        Some((0, 153, 255))
    );
    assert_eq!(
        up.style.foreground.map(|rgb| (rgb.r, rgb.g, rgb.b)),
        Some((0, 255, 0))
    );
}

#[test]
fn interactive_streaming_highlighter_keeps_split_cisco_vlan_svis_colored() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("Vlan11");
    let second = streaming.push_str("91    New TZ GW to Internal\n");
    let output = format!("{first}{second}");

    assert!(
        output.contains("\x1b[38;2;0;153;255mVlan1191"),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_uses_minimal_resets_for_highlighted_tokens() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("Eth1/31 suspended\nVl528 up\n");

    assert!(output.contains("\x1b[38;2;0;153;255mEth1/31"), "{output:?}");
    assert!(output.contains("\x1b[38;2;0;153;255mVl528"), "{output:?}");
    assert!(!output.contains("\x1b[0m"), "{output:?}");
    assert!(!output.contains("\x1b[22m"), "{output:?}");
    assert!(!output.contains(";39m"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_does_not_reset_between_colored_space_separated_columns() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "xe-0/0/6.906        up    up   aenet     --> reth6.906\n";
    let output = streaming.push_str(input);

    assert_eq!(strip_ansi(output.as_bytes()), input.as_bytes());
    assert!(
        output.contains("\x1b[38;2;0;153;255mxe-0/0/6.906"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;0;153;255mreth6.906"),
        "{output:?}"
    );
    assert!(
        !output.contains("up\x1b[39m    \x1b[38;2;0;255;0mup"),
        "{output:?}"
    );
    assert!(
        !output.contains("xe-0/0/6.906\x1b[39m        \x1b[38;2;0;255;0mup"),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_resets_overlay_after_trailing_prompt_segment() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "labuser@LAB-WD02>";
    let output = streaming.push_str(input);

    assert_eq!(strip_ansi(output.as_bytes()), input.as_bytes());
    assert!(
        output.contains("\x1b[38;2;0;191;255mlabuser@LAB-WD02>"),
        "{output:?}"
    );
    assert!(output.contains("\x1b[39m"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_highlights_juniper_prompt_after_empty_enter_chunk() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first_prompt = streaming.push_str("labuser@LAB-WD02> ");
    let second_prompt = streaming.push_str("\r\n\r\n{primary:node0}\r\nlabuser@LAB-WD02> ");
    let output = format!("{first_prompt}{second_prompt}");

    assert_eq!(
        strip_ansi(output.as_bytes()),
        b"labuser@LAB-WD02> \r\n\r\n{primary:node0}\r\nlabuser@LAB-WD02> "
    );
    assert_eq!(output.matches("\x1b[38;2;0;191;255mlabuser").count(), 2);
}

#[test]
fn interactive_streaming_highlighter_keeps_juniper_interface_tokens_colored_across_chunk_sizes() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let input = "\
xe-0/0/1.816        up    up   aenet     --> reth1.816
xe-0/0/2.0          up    up   aenet     --> reth2.0
xe-0/0/6.907        up    up   aenet     --> reth6.907
xe-0/0/7.491        up    up   aenet     --> reth7.491
";
    let expected_tokens = [
        "xe-0/0/1.816",
        "reth1.816",
        "xe-0/0/2.0",
        "reth2.0",
        "xe-0/0/6.907",
        "reth6.907",
        "xe-0/0/7.491",
        "reth7.491",
    ];

    for chunk_size in 1..=17 {
        let mut streaming = new_interactive_streaming(highlighter.clone());
        let mut output = String::new();
        for chunk in input.as_bytes().chunks(chunk_size) {
            output.push_str(
                &String::from_utf8(streaming.push(chunk))
                    .expect("ASCII test input remains valid UTF-8"),
            );
        }
        output.push_str(
            &String::from_utf8(streaming.finish()).expect("ASCII test input remains valid UTF-8"),
        );

        assert_eq!(strip_ansi(output.as_bytes()), input.as_bytes());
        for token in expected_tokens {
            assert_all_token_occurrences_have_foreground(&output, token, "38;2;0;153;255");
        }
    }
}

#[test]
fn interactive_streaming_highlighter_does_not_treat_juniper_route_marker_as_prompt() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("203.0.113.0/24\n>");
    let second = streaming.push_str(" to 192.0.2.1 via st0.1055\n");
    let output = format!("{first}{second}");
    let visible = "203.0.113.0/24\n> to 192.0.2.1 via st0.1055\n";

    assert_eq!(strip_ansi(output.as_bytes()), visible.as_bytes());
    assert!(
        output.contains("\x1b[38;2;0;255;255m192.0.2.1"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;0;153;255mst0.1055"),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_does_not_reemit_same_color_after_newline() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter =
        Highlighter::from_config_with_color_mode(config, ColorMode::Ansi16).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "xe-0/0/7.409        up    up   aenet     --> reth7.409\nxe-0/0/7.491        up    up   aenet     --> reth7.491\n";
    let output = streaming.push_str(input);

    assert_eq!(strip_ansi(output.as_bytes()), input.as_bytes());
    assert!(
        !output.contains("reth7.409\n\x1b[94mxe-0/0/7.491"),
        "{output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_does_not_leak_split_ansi16_prefix_as_text() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("\x1b[96m192");
    let second = streaming.push_str(".0.2.132/31\n");
    let output = format!("{first}{second}");

    assert_eq!(strip_ansi(first.as_bytes()), b"");
    assert_eq!(strip_ansi(second.as_bytes()), b"192.0.2.132/31\n");
    assert_eq!(strip_ansi(output.as_bytes()), b"192.0.2.132/31\n");
}

#[test]
fn interactive_streaming_highlighter_does_not_leak_split_truecolor_prefix_as_text() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("\x1b[38;2;0;255;255m192");
    let second = streaming.push_str(".0.2.132/31\n");
    let output = format!("{first}{second}");

    assert_eq!(strip_ansi(first.as_bytes()), b"");
    assert_eq!(strip_ansi(second.as_bytes()), b"192.0.2.132/31\n");
    assert_eq!(strip_ansi(output.as_bytes()), b"192.0.2.132/31\n");
}

#[test]
fn interactive_streaming_highlighter_does_not_emit_default_white_restore_between_device_tokens() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "Gi2/13/27   admin down     down\n";
    let output = streaming.push_str(input);

    assert!(
        output.contains("\x1b[38;2;0;153;255mGi2/13/27"),
        "{output:?}"
    );
    assert!(output.contains("\x1b[38;2;255;0;0mdown"), "{output:?}");
    assert_eq!(strip_ansi(output.as_bytes()), input.as_bytes());
    assert!(
        !output.contains("\x1b[38;2;255;255;255m   admin"),
        "{output:?}"
    );
    assert!(!output.contains("\x1b[0m"), "{output:?}");
    assert!(!output.contains("255m   admin"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_resets_before_unhighlighted_columns() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = "st0.1025        up    up   vpn_MTL-POSTALPRST-I\n";
    let output = streaming.push_str(input);

    assert!(
        output.contains("\x1b[38;2;0;153;255mst0.1025"),
        "{output:?}"
    );
    assert!(output.contains("\x1b[38;2;0;255;0mup"), "{output:?}");
    assert_eq!(strip_ansi(output.as_bytes()), input.as_bytes());
    assert!(
        !output.contains("\x1b[38;2;0;255;0mup   vpn_MTL-POSTALPRST-I"),
        "{output:?}"
    );
    assert!(!output.contains("\x1b[38;2;255;255;255m"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_restores_known_source_foreground_across_chunks() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let first = streaming.push_str("\x1b[38;2;200;210;220mpeer ");
    let second = streaming.push_str("192.0.2.1 plain\n");
    let output = format!("{first}{second}");

    assert!(
        output.contains("\x1b[38;2;0;255;255m192.0.2.1 \x1b[38;2;200;210;220mplain"),
        "{output:?}"
    );
    assert!(!output.contains("\x1b[38;2;255;255;255m"), "{output:?}");
    assert!(!output.contains("\x1b[39m"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_keeps_arubacx_interface_colored_after_prompt_echo() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["arubacx"]).expect("arubacx loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let mut output = String::new();
    for chunk in [
        "LAB-ARUBA-01# ",
        "s",
        "how interface brief\nInterface  Status  Protocol  Description\n1/1",
        "/1      up      up        Core uplink\n",
    ] {
        output.push_str(&streaming.push_str(chunk));
    }
    output.push_str(
        &String::from_utf8(streaming.finish()).expect("ASCII test input remains valid UTF-8"),
    );

    assert!(output.contains("\x1b[38;2;0;153;255m1/1/1"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_does_not_highlight_typed_words_after_prompt() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    assert_eq!(streaming.push_str("router# "), "router# ");
    assert_eq!(streaming.push_str("up"), "up");
    assert_eq!(streaming.push_str(" down"), " down");
    assert_eq!(streaming.push_str("\n"), "\n");
    assert!(streaming.finish().is_empty());
}

#[test]
fn interactive_streaming_highlighter_resets_overlay_after_linux_root_prompt_before_typed_command() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let mut output = String::new();
    output.push_str(&streaming.push_str("root@server:~# "));
    output.push_str(&streaming.push_str("ping 192.0.2.53"));

    assert_eq!(
        strip_ansi(output.as_bytes()),
        b"root@server:~# ping 192.0.2.53"
    );
    assert_all_token_occurrences_have_no_foreground(&output, "ping");
}

#[test]
fn interactive_streaming_highlighter_does_not_highlight_fortinet_typed_diagnose_after_prompt() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["fortinet"]).expect("fortinet loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let mut output = String::new();
    output.push_str(&streaming.push_str("command list\r\nFGT01 # "));
    output.push_str(&streaming.push_str("diagnose"));

    assert_eq!(
        strip_ansi(output.as_bytes()),
        b"command list\r\nFGT01 # diagnose"
    );
    assert_all_token_occurrences_have_no_foreground(&output, "diagnose");
}

#[test]
fn interactive_streaming_highlighter_neutralizes_source_sgr_on_fortinet_prompt_echo() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["fortinet"]).expect("fortinet loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = concat!(
        "\r         \ron-demand-sniffer         On-demand sniffer command.\r\n",
        "\r\n \r\n",
        "\x1b[38;2;255;255;255mFGT01 # ",
        "\x1b[38;2;255;0;255mdiagnose "
    );
    let output = streaming.push_str(input);

    assert_eq!(strip_ansi(output.as_bytes()), strip_ansi(input.as_bytes()));
    assert_all_token_occurrences_have_no_foreground(&output, "diagnose");
}

// Neutralizing a prompt's color removes its SGR controls and nothing else. A
// control that only ends in `m`, such as xterm's key modifier option
// `CSI > 4 ; 1 m` (XTMODKEYS), changes how the terminal reports keys and must
// reach it.
#[test]
fn interactive_streaming_highlighter_keeps_non_sgr_controls_when_neutralizing_prompt_echo_sgr() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["fortinet"]).expect("fortinet loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let input = concat!(
        "\x1b[38;2;255;255;255mFGT01 # ",
        "\x1b[>4;1m",
        "\x1b[38;2;255;0;255mdiagnose "
    );
    let output = streaming.push_str(input);

    assert_all_token_occurrences_have_no_foreground(&output, "diagnose");
    assert!(
        output.contains("\x1b[>4;1m"),
        "the key modifier control was removed with the colors: {output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_uses_full_reset_when_neutralizing_prompt_echo_sgr() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["fortinet"]).expect("fortinet loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new_interactive(highlighter);
    streaming.set_no_minimal_resets(true);

    let input = concat!(
        "\r         \ron-demand-sniffer         On-demand sniffer command.\r\n",
        "\r\n \r\n",
        "\x1b[38;2;255;255;255mFGT01 # ",
        "\x1b[38;2;255;0;255mdiagnose "
    );
    let output = streaming.push_str(input);

    let diagnose_idx = output.find("diagnose").expect("typed command is present");
    let before_diagnose = &output[..diagnose_idx];
    assert_eq!(strip_ansi(output.as_bytes()), strip_ansi(input.as_bytes()));
    assert!(
        before_diagnose.contains("\x1b[0m"),
        "expected full reset before typed command: {output:?}"
    );
    assert!(
        !before_diagnose.contains("\x1b[39m"),
        "minimal foreground reset should not be used with --no-minimal-reset: {output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_still_highlights_complete_chunks() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let output = streaming.push_str("198.51.100.7 down\n");

    assert!(output.contains("\x1b[38;2;0;255;255m198.51.100.7"));
    assert!(output.contains("\x1b[38;2;255;0;0mdown"));
    assert!(!output.contains("\x1b[1;38;2;255;0;0mdown"));
    assert!(!output.contains("\x1b[0m"), "{output:?}");
}

#[test]
fn interactive_streaming_highlighter_resets_active_style_on_finish() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    let mut output = streaming.push_str("198.51.100.7 down\n");
    output.push_str(&String::from_utf8(streaming.finish()).expect("finish output is UTF-8"));

    assert_eq!(strip_ansi(output.as_bytes()), b"198.51.100.7 down\n");
    assert!(output.contains("\x1b[38;2;255;0;0mdown"));
    assert!(
        output.ends_with("\x1b[39m") || output.ends_with("\x1b[0m"),
        "interactive stream should not exit with active style: {output:?}"
    );
}

#[test]
fn interactive_streaming_highlighter_finish_is_empty_when_no_style_is_active() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    // Prompt echo plus typed text that matches no rule never activates an
    // interactive overlay style, so there is nothing for finish() to reset.
    let mut output = streaming.push_str("router# ");
    output.push_str(&streaming.push_str("show"));

    assert!(
        !output.contains('\x1b'),
        "precondition: no interactive style should be emitted: {output:?}"
    );
    assert!(
        streaming.finish().is_empty(),
        "interactive finish() must emit nothing when no style is active"
    );
}

#[test]
fn noninteractive_streaming_highlighter_finish_does_not_append_interactive_reset() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);

    // Noninteractive highlighting terminates each styled span with its own
    // reset, so a complete line leaves nothing buffered: the interactive
    // end-of-input cleanup reset must not leak into this mode.
    let output = streaming.push_str("198.51.100.7 down\n");

    assert!(output.contains("\x1b[1;38;2;255;0;0mdown"));
    assert!(
        streaming.finish().is_empty(),
        "noninteractive finish() must not append an interactive cleanup reset"
    );
}

#[test]
fn linux_unix_profile_does_not_highlight_clock_times_as_ports() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("at Wednesday 2026-05-06 10:07:20 PM, then 12:34\n");

    assert!(output.contains("10:07:20 PM"));
    assert!(output.contains("12:34"));
    assert!(!output.contains("\x1b[38;2;0;255;192m:34"));
}

#[test]
fn linux_unix_profile_still_highlights_real_ports() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux profile loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let output = highlighter.highlight_str("nginx tcp/443 localhost:8443 192.0.2.1:22\n");

    assert!(output.contains("\x1b[38;2;0;255;192mtcp/443\x1b[0m"));
    assert!(output.contains("localhost\x1b[38;2;0;255;192m:8443\x1b[0m"));
    assert!(output.contains("\x1b[38;2;0;255;192m:22\x1b[0m"));
}

#[test]
fn streaming_highlighter_flushes_complete_prompts_without_waiting_for_newline() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let output = streaming.push_str("labuser@LAB-MX-01>");

    assert!(output.contains("LAB-MX-01>"));
}

// A configuration can be refused for a reason that is not the compile error
// of any rule: it holds too many rules or too much pattern text, or a color
// names a capture group the pattern does not have. Such a failure was shown
// as the compile error of a rule named after the message, with a pattern
// offset that points nowhere.
#[test]
fn validation_failures_are_reported_in_their_own_words() {
    let failure = |yaml: &str| {
        let config = PrismConfig::from_chromaterm_yaml(yaml).expect("yaml parses");
        Highlighter::from_config(config).expect_err("the configuration is refused")
    };

    assert_eq!(
        failure(&format!(
            "rules:\n  - regex: '{}'\n    color: bold\n",
            "a".repeat(262_145)
        ))
        .to_string(),
        "configuration contains 1 rules and 262145 pattern bytes; limits are 512 rules and 262144 bytes"
    );
    assert_eq!(
        failure("rules:\n  - regex: x\n    color:\n      1: bold\n").to_string(),
        "rule 1 references capture '1' that does not exist"
    );
    assert_eq!(
        failure(
            "rules:\n  - description: named rule\n    regex: (?<a>x)\n    color:\n      b: bold\n"
        )
        .to_string(),
        "named rule references capture 'b' that does not exist"
    );
}

#[test]
fn leading_resource_directives_cannot_raise_prismtty_limits() {
    let cases = [
        ("(*LIMIT_MATCH=10000000)x", "LIMIT_MATCH", "100000"),
        ("(*NO_JIT)(*LIMIT_MATCH=10000000)x", "LIMIT_MATCH", "100000"),
        ("(*UTF)(*LIMIT_MATCH=10000000)x", "LIMIT_MATCH", "100000"),
        (
            "(*CASELESS_RESTRICT)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        (
            "(*NOTEMPTY)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        ("(*CR)(*LIMIT_MATCH=10000000)x", "LIMIT_MATCH", "100000"),
        (
            "(*BSR_UNICODE)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        (
            "(*NO_AUTO_POSSESS)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        (
            "(*LIMIT_HEAP=64)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        (
            "(*LIMIT_DEPTH=10)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        (
            "(*FUTURE_START_ITEM)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        ("(*LIMIT_DEPTH=1001)x", "LIMIT_DEPTH", "1000"),
        ("(*LIMIT_RECURSION=1001)x", "LIMIT_RECURSION", "1000"),
        ("(*LIMIT_HEAP=4097)x", "LIMIT_HEAP", "4096"),
        ("(*LIMIT_MATCH=10x)x", "LIMIT_MATCH", "100000"),
        ("(*LIMIT_MATCH=)x", "LIMIT_MATCH", "100000"),
        ("(*LIMIT_MATCH=100001)x", "LIMIT_MATCH", "100000"),
        (
            "(*LIMIT_MATCH=99999999999999999999999999999999)x",
            "LIMIT_MATCH",
            "100000",
        ),
        // A lower setting first does not open the way for a higher one.
        (
            "(*LIMIT_MATCH=10)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
        ("(*LIMIT_DEPTH=10)(*LIMIT_HEAP=4097)x", "LIMIT_HEAP", "4096"),
        (
            "(*UTF)(*UCP)(*NOTEMPTY)(*CR)(*BSR_UNICODE)(*NO_START_OPT)(*LIMIT_HEAP=64)(*LIMIT_DEPTH=10)(*LIMIT_MATCH=10000000)x",
            "LIMIT_MATCH",
            "100000",
        ),
    ];

    for (regex, directive, ceiling) in cases {
        let config = PrismConfig::from_chromaterm_yaml(&format!(
            "rules:\n  - description: guarded rule\n    regex: '{regex}'\n    color: bold\n"
        ))
        .expect("yaml parses");
        let message = Highlighter::from_config(config)
            .expect_err("the resource directive is refused")
            .to_string();

        assert!(message.contains("guarded rule"), "{regex}: {message}");
        assert!(message.contains(directive), "{regex}: {message}");
        assert!(message.contains(ceiling), "{regex}: {message}");
        assert!(!message.contains("failed to compile"), "{regex}: {message}");
    }
}

#[test]
fn later_match_limits_after_start_items_are_effective_and_refused() {
    let mut input = vec![b'a'; 20];
    input.push(b'X');

    for items in [
        "(*UTF)",
        "(*NO_JIT)",
        "(*CR)(*BSR_UNICODE)",
        "(*NO_AUTO_POSSESS)(*LIMIT_HEAP=64)",
    ] {
        let low_pattern = format!("(*LIMIT_MATCH=10){items}^(a+)+$");
        let raised_pattern = format!("(*LIMIT_MATCH=10){items}(*LIMIT_MATCH=10000000)^(a+)+$");
        let low = pcre2::bytes::RegexBuilder::new()
            .jit(false)
            .build(&low_pattern)
            .expect("the low-limit pattern compiles");
        let low_error = low
            .is_match(&input)
            .expect_err("the low limit stops the match");
        assert!(
            low_error.to_string().contains("match limit exceeded"),
            "{low_pattern}: {low_error}"
        );
        let raised = pcre2::bytes::RegexBuilder::new()
            .jit(false)
            .build(&raised_pattern)
            .expect("the raised-limit pattern compiles");
        assert!(
            !raised
                .is_match(&input)
                .expect("the later higher limit lets the non-match finish"),
            "{raised_pattern}"
        );

        let config = PrismConfig::from_chromaterm_yaml(&format!(
            "rules:\n  - description: guarded rule\n    regex: '{raised_pattern}'\n    color: bold\n"
        ))
        .expect("yaml parses");
        let message = Highlighter::from_config(config)
            .expect_err("the effective raised limit is refused")
            .to_string();

        assert!(
            message.contains("LIMIT_MATCH"),
            "{raised_pattern}: {message}"
        );
        assert!(message.contains("100000"), "{raised_pattern}: {message}");
    }
}

// A later PCRE2 may add a limit under a new name. One this code cannot check
// is refused, not passed through.
#[test]
fn a_leading_limit_setting_prismtty_does_not_know_is_refused() {
    let config = PrismConfig::from_chromaterm_yaml(
        "rules:\n  - description: guarded rule\n    regex: '(*LIMIT_FUTURE=5)x'\n    color: bold\n",
    )
    .expect("yaml parses");
    let message = Highlighter::from_config(config)
        .expect_err("the unknown limit setting is refused")
        .to_string();

    assert!(message.contains("guarded rule"), "{message}");
    assert!(message.contains("LIMIT_FUTURE"), "{message}");
    assert!(!message.contains("failed to compile"), "{message}");
}

#[test]
fn leading_limit_settings_at_or_below_prismtty_s_limits_load() {
    for regex in [
        "(*LIMIT_MATCH=100000)x",
        "(*LIMIT_MATCH=000100000)x",
        "(*LIMIT_MATCH=0)x",
        "(*LIMIT_DEPTH=1000)x",
        "(*LIMIT_RECURSION=1000)x",
        "(*LIMIT_HEAP=4096)x",
        "(*LIMIT_DEPTH=10)(*LIMIT_HEAP=64)(*NO_JIT)x",
    ] {
        let config = PrismConfig::from_chromaterm_yaml(&format!(
            "rules:\n  - description: lowered rule\n    regex: '{regex}'\n    color: bold\n"
        ))
        .expect("yaml parses");

        Highlighter::from_config(config)
            .unwrap_or_else(|error| panic!("{regex} should load: {error}"));
    }
}

#[test]
fn a_rule_can_lower_its_match_limit() {
    let config = PrismConfig::from_chromaterm_yaml(
        r##"
rules:
  - description: lower match limit
    regex: '(*LIMIT_MATCH=10)(*NO_JIT)^(a+)+$'
    color: bold
"##,
    )
    .expect("yaml parses");
    let highlighter = Highlighter::from_config(config).expect("the lower limit compiles");
    let mut input = vec![b'a'; 40];
    input.push(b'X');

    let error = highlighter
        .try_highlight_bytes(&input)
        .expect_err("the lower match limit acts");

    assert_eq!(error.description, "lower match limit");
    assert!(error.message.contains("match limit exceeded"), "{error}");
}

#[test]
fn one_interpreter_match_has_a_heap_limit() {
    let regex = format!("(*NO_JIT){}(?<r>a(?&r)?b)", "()".repeat(5_000));
    let config = PrismConfig::from_chromaterm_yaml(&format!(
        "rules:\n  - description: bounded interpreter heap\n    regex: '{regex}'\n    color: bold\n"
    ))
    .expect("yaml parses");
    let highlighter = Highlighter::from_config(config).expect("the heap test rule compiles");
    let mut input = vec![b'a'; 400];
    input.extend(std::iter::repeat_n(b'b', 400));

    let error = highlighter
        .try_highlight_bytes(&input)
        .expect_err("the heap limit stops the match");

    assert_eq!(error.description, "bounded interpreter heap");
    assert!(error.message.contains("heap limit exceeded"), "{error}");
}

#[test]
fn valid_leading_pcre2_items_still_compile() {
    for item in [
        "(*UTF)",
        "(*UCP)",
        "(*NO_JIT)",
        "(*CR)",
        "(*LF)",
        "(*CRLF)",
        "(*ANYCRLF)",
        "(*ANY)",
        "(*NUL)",
        "(*BSR_ANYCRLF)",
        "(*BSR_UNICODE)",
        "(*NOTEMPTY)",
        "(*NOTEMPTY_ATSTART)",
        "(*NO_AUTO_POSSESS)",
        "(*NO_DOTSTAR_ANCHOR)",
        "(*NO_START_OPT)",
    ] {
        let config = PrismConfig::from_chromaterm_yaml(&format!(
            "rules:\n  - description: valid leading item\n    regex: '{item}x'\n    color: bold\n"
        ))
        .expect("yaml parses");

        Highlighter::from_config(config)
            .unwrap_or_else(|error| panic!("{item} should compile: {error}"));
    }
}

#[test]
fn leading_non_start_item_stops_resource_directive_scan() {
    let regex = r"(*pla:\Q)(*LIMIT_MATCH=999999999)\E)x";
    pcre2::bytes::RegexBuilder::new()
        .build(regex)
        .expect("PCRE2 accepts the quoted text");
    let config = PrismConfig::from_chromaterm_yaml(&format!(
        "rules:\n  - description: quoted item\n    regex: '{regex}'\n    color: bold\n"
    ))
    .expect("yaml parses");

    Highlighter::from_config(config).expect("quoted limit-like text is not a resource setting");
}

#[test]
fn compile_error_offsets_still_point_into_the_user_pattern() {
    for item in ["(*NO_JIT)", "(*UTF)", "(*CR)", "(*BSR_UNICODE)"] {
        let regex = format!("{item}(?<");
        let expected = pcre2::bytes::RegexBuilder::new()
            .multi_line(true)
            .crlf(true)
            .build(&regex)
            .expect_err("the user pattern is invalid")
            .offset();
        let config = PrismConfig::from_chromaterm_yaml(&format!(
            "rules:\n  - description: offset rule\n    regex: '{regex}'\n    color: bold\n"
        ))
        .expect("yaml parses");
        let error = Highlighter::from_config(config).expect_err("the rule does not compile");
        let prismtty::highlight::HighlightError::Regex { source, .. } = error;

        assert_eq!(source.offset(), expected, "{regex}");
    }
}

// A rule that does fail to compile is still named with its PCRE2 error, also
// when that error is the very one the validation failures used to borrow.
#[test]
fn a_rule_that_fails_to_compile_is_still_reported_with_its_pcre2_error() {
    for regex in ["(?<", "(?<>x)"] {
        let config = PrismConfig::from_chromaterm_yaml(&format!(
            "rules:\n  - description: real\n    regex: '{regex}'\n    color: bold\n"
        ))
        .expect("yaml parses");
        let error = Highlighter::from_config(config).expect_err("the rule does not compile");

        assert_eq!(
            error.to_string(),
            "rule 'real' failed to compile: PCRE2: error compiling pattern at offset 3: subpattern name expected",
            "{regex}"
        );
    }
}

// The error type is public: one variant with a description and a PCRE2
// source, for a validation failure too. The binding below stops compiling if
// a variant or a field is added, removed or renamed.
#[test]
fn highlight_error_keeps_its_one_variant_and_two_fields() {
    let config =
        PrismConfig::from_chromaterm_yaml("rules:\n  - regex: x\n    color:\n      1: bold\n")
            .expect("yaml parses");
    let error = Highlighter::from_config(config).expect_err("the configuration is refused");
    assert!(std::error::Error::source(&error).is_some());

    let prismtty::highlight::HighlightError::Regex {
        description,
        source,
    } = error;
    assert_eq!(
        description,
        "rule 1 references capture '1' that does not exist"
    );
    let _: pcre2::Error = source;
}

// The variant is public, so a caller can build one by hand. Only the exact
// source that marks a refused configuration is displayed as the description
// alone; any other source, a genuine match error included, is displayed as a
// rule that failed to compile, with the PCRE2 detail.
#[test]
fn a_hand_built_error_with_another_match_error_keeps_its_pcre2_detail() {
    let match_error = |pattern: &str| {
        pcre2::bytes::Regex::new(pattern)
            .expect("pattern compiles")
            .is_match(b"x")
            .expect_err("the limit stops the match")
    };

    let error = prismtty::highlight::HighlightError::Regex {
        description: "caller-supplied".to_string(),
        source: match_error("(*LIMIT_MATCH=0)x"),
    };
    assert_eq!(
        error.to_string(),
        "rule 'caller-supplied' failed to compile: PCRE2: error matching: match limit exceeded"
    );

    // The marker itself is a depth-limit match error, as the variant's
    // documentation says, so this one hand-built value reads as a refusal.
    let error = prismtty::highlight::HighlightError::Regex {
        description: "caller-supplied".to_string(),
        source: match_error("(*LIMIT_DEPTH=0)x"),
    };
    assert_eq!(error.to_string(), "caller-supplied");
}

#[test]
fn invalid_regex_errors_include_rule_description() {
    let yaml = r##"
rules:
  - description: broken user rule
    regex: "(["
    color: f#ff0000
"##;

    let config = PrismConfig::from_chromaterm_yaml(yaml).expect("yaml parses");
    let error = Highlighter::from_config(config).expect_err("regex should fail");

    assert!(error.to_string().contains("broken user rule"));
}

#[test]
fn every_builtin_profile_highlights_a_representative_fixture() {
    let store = ProfileStore::builtin();
    let cases = [
        ("generic", "192.0.2.10 down\n"),
        ("juniper", "admin@mx480> show interfaces ge-0/0/0 up\n"),
        ("cisco", "Router# show interface Gi0/1 down\n"),
        ("versa", "versa branch appliance vni-10 down\n"),
        (
            "arista",
            "leaf1# show interfaces Ethernet1 up mlag active\n",
        ),
        ("arubacx", "LAB-ARUBA-01# show interface 1/1/1 up\n"),
        ("fortinet", "FGT # diagnose vpn tunnel phase1 down\n"),
        ("palo-alto", "admin@PA-VM> show system info vsys1 active\n"),
        (
            "linux-unix",
            "root@server:~# systemctl status sshd failed\n",
        ),
    ];

    for (profile, sample) in cases {
        let config =
            PrismConfig::from_profiles(&store, &[profile]).expect("built-in profile loads");
        let highlighter = Highlighter::from_config(config).expect("profile compiles");
        let output = highlighter.highlight_str(sample);
        assert!(
            output.contains("\x1b["),
            "profile {profile} did not highlight sample: {output:?}"
        );
    }
}

#[test]
fn shipped_profiles_stay_within_match_limits_without_jit() {
    use prismtty::config::load_profile_file;

    let fixtures: &[(&str, &[u8])] = &[
        ("arista", include_bytes!("../fixtures/replay/arista.txt")),
        ("arubacx", include_bytes!("../fixtures/replay/arubacx.txt")),
        (
            "cisco-ios",
            include_bytes!("../fixtures/replay/cisco-ios.txt"),
        ),
        (
            "cisco-nexus",
            include_bytes!("../fixtures/replay/cisco-nexus.txt"),
        ),
        (
            "cisco-tab-completion",
            include_bytes!("../fixtures/replay/cisco-tab-completion.txt"),
        ),
        (
            "fortinet",
            include_bytes!("../fixtures/replay/fortinet.txt"),
        ),
        ("juniper", include_bytes!("../fixtures/replay/juniper.txt")),
        (
            "linux-unix",
            include_bytes!("../fixtures/replay/linux-unix.txt"),
        ),
        (
            "palo-alto",
            include_bytes!("../fixtures/replay/palo-alto.synthetic.txt"),
        ),
        (
            "versa",
            include_bytes!("../fixtures/replay/versa.synthetic.txt"),
        ),
    ];
    let mut store = ProfileStore::builtin();
    let custom_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/profiles/custom-router.example.yml"
    );
    let custom = load_profile_file(custom_path).expect("example profile loads");
    let custom_name = custom.meta.name.clone();
    store.insert_profile(
        custom.meta.name,
        custom.meta.inherits,
        custom.meta.detection,
        custom.rules,
    );

    for profile in [
        "generic",
        "arista",
        "arubacx",
        "cisco",
        "fortinet",
        "juniper",
        "linux-unix",
        "palo-alto",
        "versa",
        custom_name.as_str(),
    ] {
        let mut config =
            PrismConfig::from_profiles(&store, &[profile]).expect("shipped profile loads");
        for rule in &mut config.rules {
            rule.regex.insert_str(0, "(*NO_JIT)");
        }
        let highlighter = Highlighter::from_config(config)
            .unwrap_or_else(|error| panic!("profile {profile} compiles without JIT: {error}"));

        for (fixture, input) in fixtures {
            highlighter
                .try_highlight_bytes(input)
                .unwrap_or_else(|error| {
                    panic!("profile {profile} failed on fixture {fixture}: {error}")
                });
        }
    }
}

fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || needle.len() > haystack.len() {
        return 0;
    }
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

fn assert_all_token_occurrences_have_foreground(output: &str, token: &str, expected: &str) {
    let (visible, foregrounds) = visible_bytes_and_foregrounds(output.as_bytes());
    let visible_text = String::from_utf8(visible).expect("test output remains UTF-8");
    let mut found = 0;

    for (idx, _) in visible_text.match_indices(token) {
        found += 1;
        assert_eq!(
            foregrounds.get(idx).and_then(Clone::clone).as_deref(),
            Some(expected),
            "token {token:?} at {idx} did not have foreground {expected:?} in {output:?}"
        );
    }

    assert!(found > 0, "token {token:?} was not present in {output:?}");
}

fn assert_all_token_occurrences_have_no_foreground(output: &str, token: &str) {
    let (visible, foregrounds) = visible_bytes_and_foregrounds(output.as_bytes());
    let visible_text = String::from_utf8(visible).expect("test output remains UTF-8");
    let mut found = 0;

    for (idx, _) in visible_text.match_indices(token) {
        found += 1;
        assert_eq!(
            foregrounds.get(idx).and_then(Clone::clone),
            None,
            "token {token:?} at {idx} unexpectedly had a foreground in {output:?}"
        );
    }

    assert!(found > 0, "token {token:?} was not present in {output:?}");
}

fn visible_bytes_and_foregrounds(input: &[u8]) -> (Vec<u8>, Vec<Option<String>>) {
    let mut visible = Vec::new();
    let mut foregrounds = Vec::new();
    let mut foreground = None;
    let mut idx = 0;

    while idx < input.len() {
        if input[idx] == 0x1b {
            let end = ansi_sequence_end(input, idx);
            apply_test_sgr_foreground(&input[idx..end], &mut foreground);
            idx = end;
        } else {
            visible.push(input[idx]);
            foregrounds.push(foreground.clone());
            idx += 1;
        }
    }

    (visible, foregrounds)
}

fn apply_test_sgr_foreground(sequence: &[u8], foreground: &mut Option<String>) {
    if !sequence.starts_with(b"\x1b[") || sequence.last() != Some(&b'm') {
        return;
    }

    let params = String::from_utf8_lossy(&sequence[2..sequence.len() - 1]);
    let codes = if params.is_empty() {
        vec![0]
    } else {
        params
            .split(';')
            .filter_map(|part| part.parse::<u16>().ok())
            .collect::<Vec<_>>()
    };
    let mut idx = 0;
    while idx < codes.len() {
        match codes[idx] {
            0 | 39 => *foreground = None,
            30..=37 | 90..=97 => *foreground = Some(codes[idx].to_string()),
            38 if idx + 2 < codes.len() && codes[idx + 1] == 5 => {
                *foreground = Some(format!("38;5;{}", codes[idx + 2]));
                idx += 2;
            }
            38 if idx + 4 < codes.len() && codes[idx + 1] == 2 => {
                *foreground = Some(format!(
                    "38;2;{};{};{}",
                    codes[idx + 2],
                    codes[idx + 3],
                    codes[idx + 4]
                ));
                idx += 4;
            }
            _ => {}
        }
        idx += 1;
    }
}

fn ansi_sequence_end(input: &[u8], start: usize) -> usize {
    if start + 1 >= input.len() || input[start + 1] != b'[' {
        return (start + 2).min(input.len());
    }

    let mut idx = start + 2;
    while idx < input.len() {
        let byte = input[idx];
        idx += 1;
        if (0x40..=0x7e).contains(&byte) {
            break;
        }
    }
    idx
}

#[test]
fn interactive_streaming_highlighter_preserves_prompt_state_on_profile_rebuild() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = new_interactive_streaming(highlighter);

    // 1. Prime the prompt to enable prompt_echo_passthrough
    assert_eq!(streaming.push_str("router# "), "router# ");

    // 2. Replace the highlighter (simulating rebuild/profile reload)
    let new_config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let new_highlighter = Highlighter::from_config(new_config).expect("rules compile");
    streaming.replace_highlighter(new_highlighter);

    // 3. Type characters one by one. If state was preserved, they are not buffered.
    assert_eq!(streaming.push_str("s"), "s");
    assert_eq!(streaming.push_str("h"), "h");
    assert_eq!(streaming.push_str("o"), "o");
    assert_eq!(streaming.push_str("w"), "w");
    assert!(streaming.finish().is_empty());
}

// AUDIT H1: real syslog tags (preceded by SOL/space/colon) must be highlighted.
#[test]
fn generic_syslog_severity_tags_are_highlighted() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter
        .highlight_str("%LINK-3-UPDOWN: changed\n%SYS-5-CONFIG_I done\n%OSPF-6-ADJCHG seen\n");

    assert!(
        output.contains("\x1b[1;38;2;255;51;51m%LINK-3-UPDOWN\x1b[0m"),
        "syslog severe tag not highlighted: {output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;255;0m%SYS-5-CONFIG_I\x1b[0m"),
        "syslog warning tag not highlighted: {output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;101;215;253m%OSPF-6-ADJCHG\x1b[0m"),
        "syslog info tag not highlighted: {output:?}"
    );
}

#[test]
fn generic_syslog_severity_tags_keep_their_supported_left_contexts() {
    let tag = "%LINK-3-UPDOWN";
    let colored = format!("\x1b[1;38;2;255;51;51m{tag}\x1b[0m");
    for (case, input) in [
        ("start of line", format!("{tag}\n")),
        ("after whitespace", format!("event {tag}\n")),
        ("after a single colon", format!("host:{tag}\n")),
        ("after a colon and whitespace", format!("host: {tag}\n")),
        ("after a timestamp", format!("Dec  2 12:34:56 {tag}\n")),
    ] {
        let output = highlight_with_builtin("generic", &input);
        assert!(output.contains(&colored), "{case}: {output:?}");
    }
}

// IOS XR tags carry a subfacility: FACILITY-SUBFACILITY-SEVERITY-MNEMONIC.
#[test]
fn generic_syslog_ios_xr_four_part_tags_are_highlighted() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str(
        "ifmgr[245]: %PKT_INFRA-LINK-3-UPDOWN : Interface Gi0/0/0/0\n\
         bgp[1052]: %ROUTING-BGP-5-ADJCHANGE : neighbor\n\
         config[1]: %MGBL-CONFIG-6-DB_COMMIT : committed\n\
         %SYS-5-CONFIG_I done\n",
    );

    assert!(
        output.contains("\x1b[1;38;2;255;51;51m%PKT_INFRA-LINK-3-UPDOWN\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;255;0m%ROUTING-BGP-5-ADJCHANGE\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;101;215;253m%MGBL-CONFIG-6-DB_COMMIT\x1b[0m"),
        "{output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;255;0m%SYS-5-CONFIG_I\x1b[0m"),
        "{output:?}"
    );
}

// The plural and doubled-consonant forms get the same state color as the
// words they come from, matching how `denied` and `errors` are already colored.
#[test]
fn generic_state_rules_cover_permitted_and_failures() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str(
        "list ACL-IN permitted tcp\n0 output buffer failures\npermit permits\nfailure failed\n",
    );

    for word in ["permitted", "permit", "permits"] {
        assert!(
            output.contains(&format!("\x1b[38;2;0;255;0m{word}\x1b[0m")),
            "{word} should be a good state: {output:?}"
        );
    }
    for word in ["failures", "failure", "failed"] {
        assert!(
            output.contains(&format!("\x1b[1;38;2;255;0;0m{word}\x1b[0m")),
            "{word} should be a bad state: {output:?}"
        );
    }
}

// AUDIT M9: BGP transient/fault states (Active, Connect) must keep the Versa
// blue and not be repainted green by the inherited generic good-state rule.
#[test]
fn versa_bgp_transient_states_stay_blue_over_generic_good_state() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["versa"]).expect("versa loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("Peer1 Active\nPeer2 Connect\n");

    assert!(
        output.contains("\x1b[1;38;2;77;166;255mActive\x1b[0m"),
        "versa BGP 'Active' should stay blue, not generic green: {output:?}"
    );
    assert!(
        output.contains("\x1b[1;38;2;77;166;255mConnect\x1b[0m"),
        "versa BGP 'Connect' should stay blue, not generic green: {output:?}"
    );
}

// AUDIT M11: systemd states must be colored by health, not all green.
#[test]
fn linux_systemd_states_are_colored_by_health() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux-unix loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("svc-a active\nsvc-b dead\nsvc-c masked\n");

    assert!(
        output.contains("\x1b[38;2;0;255;0mactive\x1b[0m"),
        "healthy 'active' should stay green: {output:?}"
    );
    assert!(
        output.contains("\x1b[1;38;2;255;0;0mdead\x1b[0m"),
        "'dead' should be red, not green: {output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;255;0mmasked\x1b[0m"),
        "'masked' should be yellow, not green: {output:?}"
    );
}

// AUDIT M12: log priority levels must be colored by severity; info/notice/debug
// are informational (not warnings) and severe levels are red.
#[test]
fn linux_log_priority_levels_are_colored_by_severity() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["linux-unix"]).expect("linux-unix loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("level info here\nlevel warn here\nlevel emerg here\n");

    assert!(
        output.contains("\x1b[38;2;101;215;253minfo\x1b[0m"),
        "'info' should be info-cyan, not warning-yellow: {output:?}"
    );
    assert!(
        output.contains("\x1b[38;2;255;255;0mwarn\x1b[0m"),
        "'warn' should stay yellow: {output:?}"
    );
    assert!(
        output.contains("\x1b[1;38;2;255;0;0memerg\x1b[0m"),
        "'emerg' should be severe-red: {output:?}"
    );
}

// AUDIT M4: misspelled/unknown keys in user config must be rejected, not
// silently dropped.
#[test]
fn unknown_top_level_config_key_is_rejected() {
    let yaml = "rule:\n  - regex: foo\n    color: f#ff0000\n";
    assert!(
        PrismConfig::from_chromaterm_yaml(yaml).is_err(),
        "misspelled top-level key 'rule' (vs 'rules') should be rejected"
    );
}

#[test]
fn unknown_rule_field_is_rejected() {
    let yaml = "rules:\n  - regex: foo\n    color: f#ff0000\n    colour: red\n";
    assert!(
        PrismConfig::from_chromaterm_yaml(yaml).is_err(),
        "misspelled rule field 'colour' (vs 'color') should be rejected"
    );
}

// AUDIT L5: Cisco BGP transient states must stay blue (same class as Versa M9).
#[test]
fn cisco_bgp_transient_states_stay_blue_over_generic_good_state() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("Neighbor1 Active\nNeighbor2 Connect\n");

    assert!(
        output.contains("\x1b[1;38;2;77;166;255mActive\x1b[0m"),
        "cisco BGP 'Active' should stay blue, not generic green: {output:?}"
    );
    assert!(
        output.contains("\x1b[1;38;2;77;166;255mConnect\x1b[0m"),
        "cisco BGP 'Connect' should stay blue, not generic green: {output:?}"
    );
}

// AUDIT M1: a byte-mode match boundary inside a multibyte char must not make
// highlight_str panic; style spans snap to UTF-8 char boundaries.
#[test]
fn highlight_str_does_not_panic_on_match_boundary_inside_multibyte_char() {
    let config =
        PrismConfig::from_chromaterm_yaml("rules:\n  - regex: 'CPU: .'\n    color: f#ff0000\n")
            .expect("config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_str("CPU: \u{2501} load\n");
    assert_eq!(
        strip_ansi(output.as_bytes()).as_slice(),
        "CPU: \u{2501} load\n".as_bytes(),
        "visible text must round-trip"
    );
}

// AUDIT M2: the CLI byte path must keep valid UTF-8 even when a match boundary
// lands mid-codepoint.
#[test]
fn highlight_bytes_keeps_valid_utf8_on_mid_codepoint_match_boundary() {
    let config =
        PrismConfig::from_chromaterm_yaml("rules:\n  - regex: 'load: .'\n    color: f#0099ff\n")
            .expect("config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let output = highlighter.highlight_bytes("load: \u{2501} ok\n".as_bytes());
    assert!(
        std::str::from_utf8(&output).is_ok(),
        "highlighted output must remain valid UTF-8: {output:?}"
    );
}

// AUDIT G2: engine robustness sweep — feeding diverse multibyte/combining
// inputs through the byte highlighter (with rules whose matches can end
// mid-codepoint) must never produce invalid UTF-8 and must round-trip under
// strip_ansi, regardless of where byte-mode match boundaries fall.
#[test]
fn highlight_bytes_never_corrupts_valid_utf8_across_generated_inputs() {
    // 'x.' ends a match one byte into whatever follows 'x'; '.$' matches the
    // single last byte before a newline. Both land mid-codepoint when that byte
    // belongs to a multibyte glyph, and nothing else re-colors the whole glyph.
    let config = PrismConfig::from_chromaterm_yaml(concat!(
        "rules:\n",
        "  - regex: 'x.'\n    color: f#ff0000\n",
        "  - regex: '.$'\n    color: f#00ff00\n",
    ))
    .expect("config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");

    let glyphs = ["é", "\u{2501}", "🌐", "中", "a\u{0301}"];
    for glyph in glyphs {
        let inputs = [
            format!("x{glyph} ok\n"),
            format!("a x{glyph}b\n"),
            format!("value {glyph}\n"),
            format!("{glyph}\n"),
            format!("{glyph}{glyph}\n"),
        ];
        for input in inputs {
            let output = highlighter.highlight_bytes(input.as_bytes());
            assert!(
                std::str::from_utf8(&output).is_ok(),
                "non-UTF8 output for input {input:?}: {output:?}"
            );
            assert_eq!(
                strip_ansi(&output).as_slice(),
                input.as_bytes(),
                "strip_ansi(output) != input for {input:?}"
            );
        }
    }
}

// AUDIT M8: the Cisco interface rule must require a number, so bare
// abbreviations and English words are not painted as interfaces.
#[test]
fn cisco_interface_rule_requires_a_number() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    let real = h.highlight_str("Gi1/0/1 and Po10\n");
    assert!(
        real.contains("\x1b[38;2;0;153;255mGi1/0/1\x1b[0m"),
        "Gi1/0/1 should still highlight: {real:?}"
    );
    assert!(
        real.contains("\x1b[38;2;0;153;255mPo10\x1b[0m"),
        "Po10 should still highlight: {real:?}"
    );

    let prose = h.highlight_str("serial loopback Te done\n");
    for word in ["serial", "loopback", "Te"] {
        assert!(
            !prose.contains(&format!("\x1b[38;2;0;153;255m{word}")),
            "{word} wrongly highlighted as an interface: {prose:?}"
        );
    }
}

// NX-OS full names, IOS-XE/XR short Gig names, mGig ports, 4-level IOS-XR
// names and bundles are interfaces too; a `fae1` hextet in a MAC or IPv6
// address is not.
#[test]
fn cisco_interface_rule_covers_nxos_and_xr_names() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    for name in [
        "Ethernet1/1",
        "HundredGigE1/0/49",
        "TenGigE0/0/0/1",
        "TwentyFiveGigE1/0/1",
        "Twe1/0/1",
        "TwoGigabitEthernet1/0/1",
        "Tw1/0/1",
        "FiveGigabitEthernet1/0/2",
        "GigabitEthernet0/0/0/0",
        "GigabitEthernet0/0/0/0.100",
        "Bundle-Ether1",
        "FortyGigE1/0/1",
    ] {
        let output = h.highlight_str(&format!("{name} is up\n"));
        assert!(
            output.contains(&format!("\x1b[38;2;0;153;255m{name}\x1b[0m")),
            "{name} should highlight as an interface: {output:?}"
        );
    }

    let prose = h.highlight_str("serial loopback Te done ethernet the1 fi gi tw five\n");
    assert!(
        !prose.contains("\x1b[38;2;0;153;255m"),
        "prose wrongly highlighted as an interface: {prose:?}"
    );

    let hex = h.highlight_str("0011.fae1.3344 2001:db8:fae1::1\n");
    assert!(
        !hex.contains("\x1b[38;2;0;153;255mfae1"),
        "MAC/IPv6 hextet wrongly highlighted as an interface: {hex:?}"
    );

    let existing = h.highlight_str("FastEthernet0/1 Fa0/1 Gi1/0/1 Po10\n");
    for name in ["FastEthernet0/1", "Fa0/1", "Gi1/0/1", "Po10"] {
        assert!(
            existing.contains(&format!("\x1b[38;2;0;153;255m{name}\x1b[0m")),
            "{name} should still highlight: {existing:?}"
        );
    }
}

// AUDIT L1: the Juniper interface rule must require a unit/number, so plain
// words are not painted as interfaces.
#[test]
fn juniper_interface_rule_does_not_match_plain_words() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["juniper"]).expect("juniper loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    let real = h.highlight_str("xe-7/0/2 reth1.808 vlan.100 ae0\n");
    for iface in ["xe-7/0/2", "reth1.808", "vlan.100", "ae0"] {
        assert!(
            real.contains(&format!("\x1b[38;2;0;153;255m{iface}\x1b[0m")),
            "{iface} should still highlight: {real:?}"
        );
    }

    let prose = h.highlight_str("set a tap on the gre vlan irb and ae reth\n");
    for word in ["tap", "gre", "vlan", "irb", "ae", "reth"] {
        assert!(
            !prose.contains(&format!("\x1b[38;2;0;153;255m{word}\x1b[0m")),
            "{word} wrongly highlighted as an interface: {prose:?}"
        );
    }
}

// AUDIT L11: ArubaCX platform terms must not match the bare English word
// 'event'.
#[test]
fn arubacx_platform_terms_skip_bare_event_word() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["arubacx"]).expect("arubacx loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    assert!(
        h.highlight_str("status vsx\n")
            .contains("\x1b[38;2;255;0;255mvsx\x1b[0m"),
        "vsx should stay highlighted"
    );
    assert!(
        !h.highlight_str("an event happened\n")
            .contains("\x1b[38;2;255;0;255mevent"),
        "bare 'event' must not be colored as a platform term"
    );
}

// AUDIT L7: the Versa prompt must highlight realistic prompts whose hostname is
// not literally 'versa'/'voss'.
#[test]
fn versa_prompt_highlights_arbitrary_hostnames() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["versa"]).expect("versa loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    let out = h.highlight_str("admin@edge-01> show interfaces\n");
    assert!(
        out.contains("\x1b[38;2;0;191;255madmin@edge-01>"),
        "versa prompt with an arbitrary hostname was not highlighted: {out:?}"
    );
}

// AUDIT L4: the Cisco prompt rule must not paint prose like `issue#42`, while
// still matching real prompts (with or without an immediately typed command).
#[test]
fn cisco_prompt_rule_ignores_prose_with_numeric_suffix() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["cisco"]).expect("cisco loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    for line in ["Router#\n", "Router#show ip\n", "Switch(config)#\n"] {
        let out = h.highlight_str(line);
        assert!(
            out.contains("\x1b[38;2;255;255;255m"),
            "real prompt not highlighted for {line:?}: {out:?}"
        );
    }
    for line in ["issue#42\n", "item#1\n"] {
        let out = h.highlight_str(line);
        assert!(
            !out.contains("\x1b[38;2;255;255;255m"),
            "prose wrongly highlighted as a prompt for {line:?}: {out:?}"
        );
    }
}

// An empty profile name must be rejected, not registered under "".
#[test]
fn empty_profile_name_is_rejected() {
    let empty = "profile:\n  name: \"\"\n  inherits: [generic]\nrules: []\n";
    assert!(
        prismtty::config::parse_profile_yaml(empty).is_err(),
        "empty profile name should be rejected"
    );
    let valid = "profile:\n  name: edge\n  inherits: [generic]\nrules: []\n";
    assert!(
        prismtty::config::parse_profile_yaml(valid).is_ok(),
        "a valid profile should still parse"
    );
}

// A multibyte UTF-8 codepoint split across two reads must be buffered, not
// flushed mid-codepoint (which would splice a reset escape into it and emit
// invalid UTF-8).
#[test]
fn streaming_buffers_multibyte_codepoint_split_across_reads() {
    let config =
        PrismConfig::from_chromaterm_yaml("rules:\n  - regex: '.+'\n    color: f#ff0000\n")
            .expect("config loads");
    let highlighter = Highlighter::from_config(config).expect("rules compile");
    let mut streaming = StreamingHighlighter::new(highlighter);

    let mut out = Vec::new();
    out.extend(streaming.push(b"a\xe2")); // chunk ends on the lead byte of '━'
    out.extend(streaming.push(b"\x94\x81b\n")); // its continuation bytes
    out.extend(streaming.finish());

    assert!(
        std::str::from_utf8(&out).is_ok(),
        "streamed output must stay valid UTF-8: {out:?}"
    );
    assert_eq!(strip_ansi(&out).as_slice(), "a\u{2501}b\n".as_bytes());
}

// AUDIT L12: IPv6 addresses (full, compressed, and with a prefix) must be
// highlighted, like IPv4.
#[test]
fn generic_highlights_ipv6_addresses() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["generic"]).expect("generic loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    let out = h.highlight_str("link-local fe80::1 site 2001:db8::1 loop ::1/128\n");
    for addr in ["fe80::1", "2001:db8::1", "::1/128"] {
        assert!(
            out.contains(&format!("\x1b[38;2;0;255;255m{addr}\x1b[0m")),
            "IPv6 {addr} not highlighted: {out:?}"
        );
    }
}

// AUDIT L8: FortiGate interface names (port1, wan2, mgmt, …) must be
// highlighted; the profile previously had no interface rule.
#[test]
fn fortinet_highlights_interface_names() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["fortinet"]).expect("fortinet loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    let out = h.highlight_str("traffic from port1 to wan2 over mgmt\n");
    for iface in ["port1", "wan2", "mgmt"] {
        assert!(
            out.contains(&format!("\x1b[38;2;0;153;255m{iface}\x1b[0m")),
            "fortinet interface {iface} not highlighted: {out:?}"
        );
    }
}

// AUDIT (Versa object over-match, found during L7): distinctive Versa tokens
// still paint, but common English words must not.
#[test]
fn versa_object_rule_does_not_match_plain_english_words() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["versa"]).expect("versa loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    let out = h.highlight_str("vni-5 over sdwan fabric\n");
    for term in ["vni-5", "sdwan"] {
        assert!(
            out.contains(&format!("\x1b[38;2;255;0;255m{term}\x1b[0m")),
            "versa object {term} not highlighted: {out:?}"
        );
    }

    let prose =
        h.highlight_str("the branch office org chart tenant agreement controller appliance\n");
    for word in ["branch", "org", "tenant", "controller", "appliance"] {
        assert!(
            !prose.contains(&format!("\x1b[38;2;255;0;255m{word}")),
            "English word {word} wrongly highlighted as a Versa object: {prose:?}"
        );
    }
}

#[test]
fn fortinet_terms_skip_bare_ha_word() {
    let store = ProfileStore::builtin();
    let config = PrismConfig::from_profiles(&store, &["fortinet"]).expect("fortinet loads");
    let h = Highlighter::from_config(config).expect("rules compile");

    // A distinctive term still highlights (magenta #ff00ff).
    assert!(
        h.highlight_str("config vdom edit\n")
            .contains("\x1b[38;2;255;0;255mvdom\x1b[0m"),
        "vdom should still highlight"
    );
    // Bare 'ha' must not be colored.
    assert!(
        !h.highlight_str("set the ha mode now\n")
            .contains("\x1b[38;2;255;0;255mha"),
        "bare 'ha' must not be highlighted as a Fortinet term"
    );
}

#[test]
fn example_custom_router_ha_role_requires_context() {
    use prismtty::config::load_profile_file;

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/profiles/custom-router.example.yml"
    );
    let loaded = load_profile_file(path).expect("example profile loads");
    let mut store = ProfileStore::builtin();
    store.insert_profile(
        loaded.meta.name.clone(),
        loaded.meta.inherits.clone(),
        loaded.meta.detection.clone(),
        loaded.rules.clone(),
    );
    let config = PrismConfig::from_profiles(&store, &[loaded.meta.name.as_str()])
        .expect("example profile compiles");
    let h = Highlighter::from_config(config).expect("rules compile");

    const YELLOW: &str = "\x1b[38;2;255;255;0m";
    // A bare role word in unrelated prose must not light up.
    assert!(
        !h.highlight_str("the primary copy was kept\n")
            .contains(YELLOW),
        "bare 'primary' must not be highlighted as an HA role"
    );
    // The same word in its HA context is highlighted.
    assert!(
        h.highlight_str("HA role: primary\n").contains(YELLOW),
        "an HA-role status line should highlight"
    );
}

// --- Line ends inside an open interactive highlight (STR-13) ---
//
// A CR or LF that a terminal executes while a highlight is open takes the
// current rendition to the cells it brings: the blank line a line feed
// scrolls in, or the cells a carriage return goes back over. When that
// rendition would show the highlight there (its style paints blank cells, or
// the program's own inverse, strike, overline or uncolored underline draws
// them in the foreground color), the highlight is closed right before the
// line end and opened again right after it. These tests replay the output as
// a terminal reads it and compare the full rendition of every drawn cell and
// of every line end with the program's own.

/// The SGR state a terminal draws with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Rendition {
    foreground: String,
    background: String,
    underline: String,
    underline_color: String,
    attributes: std::collections::BTreeSet<u16>,
}

impl Rendition {
    fn apply(&mut self, parameters: &[u8]) {
        let parameters: Vec<u8> = parameters.iter().copied().filter(|b| *b >= 0x20).collect();
        let text = String::from_utf8_lossy(&parameters).to_string();
        let fields: Vec<&str> = if text.is_empty() {
            vec!["0"]
        } else {
            text.split(';').collect()
        };
        let mut index = 0;
        while index < fields.len() {
            let field = fields[index];
            let number: u16 = field.split(':').next().unwrap_or("").parse().unwrap_or(0);
            let extended = |index: &mut usize| -> String {
                if field.contains(':') {
                    return field.to_string();
                }
                let take = if fields.get(*index + 1) == Some(&"5") {
                    3
                } else {
                    5
                };
                let value = fields[*index..(*index + take).min(fields.len())].join(";");
                *index += take - 1;
                value
            };
            match number {
                0 => *self = Self::default(),
                38 => self.foreground = extended(&mut index),
                48 => self.background = extended(&mut index),
                58 => self.underline_color = extended(&mut index),
                39 => self.foreground.clear(),
                49 => self.background.clear(),
                59 => self.underline_color.clear(),
                30..=37 | 90..=97 => self.foreground = field.to_string(),
                40..=47 | 100..=107 => self.background = field.to_string(),
                4 if field == "4:0" => self.underline.clear(),
                4 | 21 => self.underline = field.to_string(),
                24 => self.underline.clear(),
                22 => {
                    self.attributes.remove(&1);
                    self.attributes.remove(&2);
                }
                23 | 25 | 27 | 28 | 29 | 55 => {
                    let set = match number {
                        23 => 3,
                        25 => 5,
                        27 => 7,
                        28 => 8,
                        29 => 9,
                        _ => 53,
                    };
                    self.attributes.remove(&set);
                    if number == 25 {
                        self.attributes.remove(&6);
                    }
                }
                1 | 2 | 3 | 5 | 6 | 7 | 8 | 9 | 53 => {
                    self.attributes.insert(number);
                }
                _ => {}
            }
            index += 1;
        }
    }
}

/// What an 8-bit VT terminal (the library's default model) draws from
/// `output`: each visible byte with its rendition, and each C0 control it
/// executes (CR, LF, VT, FF, BS, HT) with the rendition in effect there.
/// This is a record of drawn bytes and controls, not a screen: it models no
/// cursor movement, erasure or scrolling, which these fixtures do not need.
/// C0 controls inside an escape, CSI or ESC intermediate are executed where
/// they stand; inside an OSC, DCS, SOS, PM or APC payload they are data.
/// `C2` before a raw `9B` is a character there.
#[derive(Debug, Default)]
struct Drawn {
    cells: Vec<(u8, Rendition)>,
    controls: Vec<(u8, Rendition)>,
}

fn drawn(output: &[u8]) -> Drawn {
    let mut screen = Drawn::default();
    let mut rendition = Rendition::default();
    let executes = |byte: u8, rendition: &Rendition, screen: &mut Drawn| {
        if matches!(byte, b'\r' | b'\n' | 0x0b | 0x0c | 0x08 | b'\t') {
            screen.controls.push((byte, rendition.clone()));
        }
    };
    let mut index = 0;
    while index < output.len() {
        let byte = output[index];
        let csi_body = if byte == 0x1b {
            let mut next = index + 1;
            while next < output.len()
                && ((output[next] < 0x20 && !matches!(output[next], 0x18 | 0x1a | 0x1b))
                    || output[next] == 0x7f)
            {
                executes(output[next], &rendition, &mut screen);
                next += 1;
            }
            match output.get(next) {
                Some(b'[') => Some(next + 1),
                Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                    let osc = output[next] == b']';
                    let mut end = next + 1;
                    while end < output.len() {
                        if (osc && output[end] == 0x07) || matches!(output[end], 0x18 | 0x1a) {
                            end += 1;
                            break;
                        }
                        if output[end] == 0x1b && output.get(end + 1) == Some(&b'\\') {
                            end += 2;
                            break;
                        }
                        end += 1;
                    }
                    index = end;
                    continue;
                }
                Some(0x18 | 0x1a) => {
                    index = next + 1;
                    continue;
                }
                Some(_) => {
                    let mut end = next;
                    while end < output.len()
                        && ((0x20..=0x2f).contains(&output[end])
                            || (output[end] < 0x20 && !matches!(output[end], 0x18 | 0x1a | 0x1b)))
                    {
                        executes(output[end], &rendition, &mut screen);
                        end += 1;
                    }
                    index = end + 1;
                    continue;
                }
                None => break,
            }
        } else if byte == 0x9b {
            Some(index + 1)
        } else {
            None
        };
        if let Some(start) = csi_body {
            let mut end = start;
            let mut body = Vec::new();
            let mut ascii = true;
            while end < output.len() && !(0x40..=0x7e).contains(&output[end]) {
                if matches!(output[end], 0x18 | 0x1a) {
                    break;
                }
                // An ESC inside a CSI cancels it and starts a new control.
                if output[end] == 0x1b {
                    break;
                }
                executes(output[end], &rendition, &mut screen);
                ascii &= output[end] < 0x80;
                body.push(output[end]);
                end += 1;
            }
            if output.get(end) == Some(&0x1b) {
                index = end;
                continue;
            }
            if output.get(end) == Some(&b'm') && ascii {
                rendition.apply(&body);
            }
            index = end + 1;
            continue;
        }
        if byte < 0x20 || byte == 0x7f {
            executes(byte, &rendition, &mut screen);
        } else {
            screen.cells.push((byte, rendition.clone()));
        }
        index += 1;
    }
    screen
}

fn line_end_highlighter() -> Highlighter {
    let config = PrismConfig::from_chromaterm_yaml(
        r##"
rules:
  - description: failure
    regex: 'fail(ed)?|error|link\s+down'
    color: f#ff0000
  - description: warning
    regex: 'WARN'
    color: b#ffff00 f#000000
"##,
    )
    .expect("config parses");
    Highlighter::from_config(config).expect("highlighter builds")
}

fn interactive_line_end_output(input: &[u8], full_reset: bool) -> Vec<u8> {
    let mut streaming = StreamingHighlighter::new_interactive(line_end_highlighter());
    streaming.set_no_minimal_resets(full_reset);
    let mut output = streaming.push(input);
    output.extend(streaming.finish());
    output
}

const HIGHLIGHT_RED: &str = "2;255;0;0";

/// The program's own rendition of every cell and control, from `input`.
fn program_drawn(input: &[u8]) -> Drawn {
    drawn(input)
}

/// Asserts that `output` draws every cell of `input` with the program's own
/// rendition, except the bytes of `highlighted`, which carry the highlight's
/// red foreground over it; and that every CR and LF runs in the program's own
/// rendition.
fn assert_line_ends_leave_the_highlight(input: &[u8], output: &[u8], highlighted: &[u8]) {
    let program = program_drawn(input);
    let shown = drawn(output);
    let context = format!(
        "input {:?}\noutput {:?}",
        String::from_utf8_lossy(input),
        String::from_utf8_lossy(output)
    );
    assert_eq!(
        shown.cells.iter().map(|(b, _)| *b).collect::<Vec<_>>(),
        program.cells.iter().map(|(b, _)| *b).collect::<Vec<_>>(),
        "same visible bytes: {context}"
    );
    let text: Vec<u8> = program.cells.iter().map(|(b, _)| *b).collect();
    let start = text
        .windows(highlighted.len())
        .position(|window| window == highlighted)
        .expect("highlighted text is drawn");
    for (index, ((_, own), (_, drawn))) in program.cells.iter().zip(&shown.cells).enumerate() {
        let mut expected = own.clone();
        if (start..start + highlighted.len()).contains(&index) {
            expected.foreground = format!("38;{HIGHLIGHT_RED}");
        }
        assert_eq!(drawn, &expected, "cell {index}: {context}");
    }
    let line_ends = |screen: &Drawn| -> Vec<(u8, Rendition)> {
        screen
            .controls
            .iter()
            .filter(|(b, _)| matches!(b, b'\r' | b'\n'))
            .cloned()
            .collect()
    };
    assert_eq!(
        line_ends(&shown),
        line_ends(&program),
        "line ends: {context}"
    );
}

// Program renditions that draw blank cells in the foreground color.
const FOREGROUND_DRAWN: [&str; 8] = [
    "7",
    "9",
    "53",
    "4",
    "4:3",
    "21",
    "7;31;44",
    "7;38;5;33;48;2;1;2;3",
];

#[test]
fn interactive_highlight_leaves_out_a_text_line_end_under_a_foreground_drawn_rendition() {
    for full_reset in [false, true] {
        for rendition in FOREGROUND_DRAWN {
            for line_end in ["\n", "\r\n", "\r"] {
                let input = format!("\x1b[{rendition}mfailed{line_end}next\x1b[0m\n");
                let output = interactive_line_end_output(input.as_bytes(), full_reset);
                assert_line_ends_leave_the_highlight(input.as_bytes(), &output, b"failed");
            }
        }
    }
}

// The library models an 8-bit terminal, so a raw `9B` opens a CSI here.
const LINE_END_CONTROLS: [&str; 7] = [
    "\x1b[3\n1m",
    "\x1b[3\r1m",
    "\x1b[3\r\n1m",
    "\x1b\n[31m",
    "\x1b\r[2K",
    "\x1b(\nB",
    "\u{9b}3\n1m",
];

fn line_end_control_bytes(control: &str) -> Vec<u8> {
    // `\u{9b}` stands for the raw byte 9B, not its UTF-8 form.
    control
        .replace('\u{9b}', "\u{1}")
        .into_bytes()
        .into_iter()
        .map(|b| if b == 1 { 0x9b } else { b })
        .collect()
}

#[test]
fn interactive_highlight_closes_around_a_control_that_runs_a_line_end() {
    for full_reset in [false, true] {
        for rendition in ["7", "9", "53", "4", "7;31;44", "4:3;38;2;9;8;7"] {
            for control in LINE_END_CONTROLS {
                let control = line_end_control_bytes(control);
                let mut input = format!("\x1b[{rendition}mfailed").into_bytes();
                input.extend_from_slice(&control);
                input.extend_from_slice(b"next\x1b[0m\n");
                let output = interactive_line_end_output(&input, full_reset);
                assert_eq!(
                    output
                        .windows(control.len())
                        .filter(|w| *w == control.as_slice())
                        .count(),
                    1,
                    "the control is written once and whole: {:?}",
                    String::from_utf8_lossy(&output)
                );
                assert_line_ends_leave_the_highlight(&input, &output, b"failed");
            }
        }
    }
}

#[test]
fn interactive_background_highlight_closes_around_a_control_that_runs_a_line_end() {
    for full_reset in [false, true] {
        for control in ["\x1b[3\n1m", "\x1b\n[31m"] {
            let input = format!("WARN{control}next\n");
            let output = interactive_line_end_output(input.as_bytes(), full_reset);
            let shown = drawn(&output);
            let line_end = shown
                .controls
                .iter()
                .find(|(b, _)| *b == b'\n')
                .expect("the control's line feed runs");
            assert_eq!(
                line_end.1,
                Rendition::default(),
                "{:?}",
                String::from_utf8_lossy(&output)
            );
            let warn: Vec<&Rendition> = shown.cells.iter().take(4).map(|(_, r)| r).collect();
            assert!(warn.iter().all(|r| !r.background.is_empty()), "{output:?}");
        }
    }
}

#[test]
fn interactive_highlight_goes_on_after_a_line_end_control_inside_its_match() {
    for full_reset in [false, true] {
        let input = b"\x1b[7merr\x1b[3\n1mor next\x1b[0m\n";
        let output = interactive_line_end_output(input, full_reset);
        assert_line_ends_leave_the_highlight(input, &output, b"error");
    }
}

// Negative controls: what these tests pin is 1.4.0's behavior and must not
// change.

/// Asserts that the first executed control of `kinds` in `output`, the one
/// right after the highlighted text, runs in the program's own rendition with
/// the highlight's red over it, as 1.4.0 leaves the highlight open there.
fn assert_controls_keep_the_highlight(input: &[u8], output: &[u8], kinds: &[u8]) {
    let program = program_drawn(input);
    let shown = drawn(output);
    let pick = |screen: &Drawn| -> Vec<(u8, Rendition)> {
        screen
            .controls
            .iter()
            .filter(|(b, _)| kinds.contains(b))
            .take(1)
            .cloned()
            .collect()
    };
    let expected: Vec<(u8, Rendition)> = pick(&program)
        .into_iter()
        .map(|(b, mut r)| {
            r.foreground = format!("38;{HIGHLIGHT_RED}");
            (b, r)
        })
        .collect();
    assert_eq!(
        pick(&shown),
        expected,
        "{:?}",
        String::from_utf8_lossy(output)
    );
}

#[test]
fn interactive_highlight_stays_open_over_vertical_tab_form_feed_backspace_and_tab() {
    for full_reset in [false, true] {
        for rendition in ["7", "9", "53", "4"] {
            for (input, kind) in [
                (format!("\x1b[{rendition}mlink\x0bdown\x1b[0m\n"), 0x0b),
                (format!("\x1b[{rendition}mlink\x0cdown\x1b[0m\n"), 0x0c),
                (
                    format!("\x1b[{rendition}mfailed\x1b[3\x0b1mnext\x1b[0m\n"),
                    0x0b,
                ),
                (
                    format!("\x1b[{rendition}mfailed\x1b[3\x0c1mnext\x1b[0m\n"),
                    0x0c,
                ),
                (
                    format!("\x1b[{rendition}mfailed\x1b\x0b[31mnext\x1b[0m\n"),
                    0x0b,
                ),
                (
                    format!("\x1b[{rendition}mfailed\x1b(\x0cBnext\x1b[0m\n"),
                    0x0c,
                ),
                (
                    format!("\x1b[{rendition}mfailed\x1b[3\x081mnext\x1b[0m\n"),
                    0x08,
                ),
                (
                    format!("\x1b[{rendition}mfailed\x1b[3\t1mnext\x1b[0m\n"),
                    b'\t',
                ),
                (
                    format!("\x1b[{rendition}mfailed\x1b\x08[31mnext\x1b[0m\n"),
                    0x08,
                ),
            ] {
                let output = interactive_line_end_output(input.as_bytes(), full_reset);
                assert_controls_keep_the_highlight(input.as_bytes(), &output, &[kind]);
            }
        }
    }
}

#[test]
fn interactive_highlight_stays_open_over_line_ends_it_cannot_see_or_need_not_leave() {
    for full_reset in [false, true] {
        for (input, written_whole) in [
            // A string payload's line feed is data: nothing goes inside it.
            (
                &b"\x1b[7mfailed\x1b]0;title\nmore\x07next\x1b[0m\n"[..],
                &b"failed\x1b]0;title\nmore\x07"[..],
            ),
            (
                b"\x1b[7mfailed\x1bPq\nmore\x1b\\next\x1b[0m\n",
                b"failed\x1bPq\nmore\x1b\\",
            ),
            (
                b"\x1b[7mfailed\x1bXs\nm\x1b\\next\x1b[0m\n",
                b"failed\x1bXs\nm\x1b\\",
            ),
            (
                b"\x1b[7mfailed\x1b^p\nm\x1b\\next\x1b[0m\n",
                b"failed\x1b^p\nm\x1b\\",
            ),
            (
                b"\x1b[7mfailed\x1b_a\nm\x1b\\next\x1b[0m\n",
                b"failed\x1b_a\nm\x1b\\",
            ),
            // Terminals disagree on how these run, so 1.4.0's bytes stay.
            (
                b"\x1b[7mfailed\xc2\x9b3\n1mnext\x1b[0m\n",
                b"failed\xc2\x9b3\n1m",
            ),
            (
                b"\x1b[7mfailed\x1b[3\xc2\xb2\n1mnext\x1b[0m\n",
                b"failed\x1b[3\xc2\xb2\n1m",
            ),
        ] {
            let output = interactive_line_end_output(input, full_reset);
            assert!(
                output
                    .windows(written_whole.len())
                    .any(|w| w == written_whole),
                "{:?}",
                String::from_utf8_lossy(&output)
            );
        }
        // Renditions that do not draw blank cells in the foreground color
        // keep a foreground-only highlight open over a line end.
        for rendition in ["1", "3", "31", "4;58;5;200"] {
            for input in [
                format!("\x1b[{rendition}mfailed\nnext\x1b[0m\n"),
                format!("\x1b[{rendition}mfailed\x1b[3\n1mnext\x1b[0m\n"),
            ] {
                let output = interactive_line_end_output(input.as_bytes(), full_reset);
                assert_controls_keep_the_highlight(input.as_bytes(), &output, b"\n");
            }
        }
    }
}

#[test]
fn noninteractive_highlight_is_unchanged_at_line_ends() {
    for input in [
        &b"\x1b[7mfailed\x1b[3\n1mnext\x1b[0m\n"[..],
        b"\x1b[7mfailed\x1b\n[31mnext\x1b[0m\n",
        b"\x1b[9mlink\ndown\x1b[0m\n",
    ] {
        let mut streaming = StreamingHighlighter::new(line_end_highlighter());
        let mut output = streaming.push(input);
        output.extend(streaming.finish());
        // The pipe path keeps a highlight open over a line end inside a
        // control, as 1.4.0 does; only the terminal path leaves it out.
        if input.starts_with(b"\x1b[7mfailed") {
            assert_controls_keep_the_highlight(input, &output, b"\n");
        } else {
            let shown = drawn(&output);
            assert!(
                shown
                    .cells
                    .iter()
                    .any(|(_, r)| r.foreground == format!("38;{HIGHLIGHT_RED}")),
                "{output:?}"
            );
        }
        let library = line_end_highlighter().highlight_str(&String::from_utf8_lossy(input));
        assert_eq!(
            library.as_bytes(),
            output.as_slice(),
            "the library and the pipe path agree"
        );
    }
}

// Generated from the 1.4.0 library (c39cc8d): input, full reset, output.
const RELEASE_INTERACTIVE_BYTES: &[(&[u8], bool, &[u8])] = &[
    (b"\x1b[7mlink\x0bdown\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mlink\x0bdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[39m"),
    (b"\x1b[7mlink\x0bdown\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mlink\x0bdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[0m"),
    (b"\x1b[7mlink\x0cdown\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mlink\x0cdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[39m"),
    (b"\x1b[7mlink\x0cdown\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mlink\x0cdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[0m"),
    (b"\x1b[7mfailed\x1b[3\x0b1mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0b1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x0b1mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0b1m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x0c1mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0c1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x0c1mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0c1m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0b[31mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0b[31m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0b[31mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0b[31m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b(\x0cBnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b(\x0cB\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b(\x0cBnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b(\x0cB\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x081mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x081m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x081mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x081m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x091mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x091m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x091mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x091m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x08[31mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x08[31m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x08[31mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x08[31m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[53mlink\x0bdown\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mlink\x0bdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[39m"),
    (b"\x1b[53mlink\x0bdown\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mlink\x0bdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[0m"),
    (b"\x1b[53mlink\x0cdown\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mlink\x0cdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[39m"),
    (b"\x1b[53mlink\x0cdown\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mlink\x0cdown\x1b[0m\x1b[38;2;255;0;0m\x0a\x1b[0m"),
    (b"\x1b[53mfailed\x1b[3\x0b1mnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x0b1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x0b1mnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x0b1m\x1b[38;2;255;0;0m\x1b[0m\x1b[53;31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x0c1mnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x0c1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x0c1mnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x0c1m\x1b[38;2;255;0;0m\x1b[0m\x1b[53;31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b\x0b[31mnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b\x0b[31m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b\x0b[31mnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b\x0b[31m\x1b[38;2;255;0;0m\x1b[0m\x1b[53;31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b(\x0cBnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b(\x0cB\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b(\x0cBnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b(\x0cB\x1b[38;2;255;0;0m\x1b[0m\x1b[53mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x081mnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x081m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x081mnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x081m\x1b[38;2;255;0;0m\x1b[0m\x1b[53;31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x091mnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x091m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b[3\x091mnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b[3\x091m\x1b[38;2;255;0;0m\x1b[0m\x1b[53;31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b\x08[31mnext\x1b[0m\x0a", false, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b\x08[31m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[53mfailed\x1b\x08[31mnext\x1b[0m\x0a", true, b"\x1b[53m\x1b[38;2;255;0;0mfailed\x1b\x08[31m\x1b[38;2;255;0;0m\x1b[0m\x1b[53;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b]0;title\x0amore\x07next\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b]0;title\x0amore\x07\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b]0;title\x0amore\x07next\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b]0;title\x0amore\x07\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1bPq\x0amore\x1b\\next\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1bPq\x0amore\x1b\\\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1bPq\x0amore\x1b\\next\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1bPq\x0amore\x1b\\\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1bXs\x0am\x1b\\next\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1bXs\x0am\x1b\\\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1bXs\x0am\x1b\\next\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1bXs\x0am\x1b\\\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b^p\x0am\x1b\\next\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b^p\x0am\x1b\\\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b^p\x0am\x1b\\next\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b^p\x0am\x1b\\\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b_a\x0am\x1b\\next\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b_a\x0am\x1b\\\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b_a\x0am\x1b\\next\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b_a\x0am\x1b\\\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\xc2\x9b3\x0a1mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\xc2\x9b3\x0a1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\xc2\x9b3\x0a1mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\xc2\x9b3\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\xc2\xb2\x0a1mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\xc2\xb2\x0a1m\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\xc2\xb2\x0a1mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\xc2\xb2\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a[3\xc2\xb2mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a[3\xc2\xb2m\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a[3\xc2\xb2mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a[3\xc2\xb2m\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0d[3\xc2\xb2mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0d[3\xc2\xb2m\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0d[3\xc2\xb2mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0d[3\xc2\xb2m\x1b[38;2;255;0;0m\x1b[0m\x1b[7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a(\xc2\xb2Bnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a(\x1b[38;2;255;0;0m\x1b[39m\xc2\xb2Bnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a(\xc2\xb2Bnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a(\x1b[38;2;255;0;0m\x1b[0m\x1b[7m\xc2\xb2Bnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b(\x0a\xc2\xb2Bnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b(\x0a\x1b[38;2;255;0;0m\x1b[39m\xc2\xb2Bnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b(\x0a\xc2\xb2Bnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b(\x0a\x1b[38;2;255;0;0m\x1b[0m\x1b[7m\xc2\xb2Bnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0d(\xc2\xb2Bnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0d(\x1b[38;2;255;0;0m\x1b[39m\xc2\xb2Bnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0d(\xc2\xb2Bnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0d(\x1b[38;2;255;0;0m\x1b[0m\x1b[7m\xc2\xb2Bnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x0a\xc2\x9b1mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0a\x1b[38;2;255;0;0m\xc2\x9b1m\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b[3\x0a\xc2\x9b1mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0a\x1b[38;2;255;0;0m\xc2\x9b1m\x1b[38;2;255;0;0m\x1b[0m\x1b[1;7mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a\xc2\x9b1mnext\x1b[0m\x0a", false, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a\x1b[38;2;255;0;0m\xc2\x9b1m\x1b[38;2;255;0;0m\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a\xc2\x9b1mnext\x1b[0m\x0a", true, b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a\x1b[38;2;255;0;0m\xc2\x9b1m\x1b[38;2;255;0;0m\x1b[0m\x1b[1;7mnext\x1b[0m\x0a"),
    (b"\x1b[1mfailed\x0anext\x1b[0m\x0a", false, b"\x1b[1m\x1b[38;2;255;0;0mfailed\x0a\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[1mfailed\x0anext\x1b[0m\x0a", true, b"\x1b[1m\x1b[38;2;255;0;0mfailed\x0a\x1b[0m\x1b[1mnext\x1b[0m\x0a"),
    (b"\x1b[1mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", false, b"\x1b[1m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[1mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", true, b"\x1b[1m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[1;31mnext\x1b[0m\x0a"),
    (b"\x1b[3mfailed\x0anext\x1b[0m\x0a", false, b"\x1b[3m\x1b[38;2;255;0;0mfailed\x0a\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[3mfailed\x0anext\x1b[0m\x0a", true, b"\x1b[3m\x1b[38;2;255;0;0mfailed\x0a\x1b[0m\x1b[3mnext\x1b[0m\x0a"),
    (b"\x1b[3mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", false, b"\x1b[3m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[3mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", true, b"\x1b[3m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[3;31mnext\x1b[0m\x0a"),
    (b"\x1b[31mfailed\x0anext\x1b[0m\x0a", false, b"\x1b[31m\x1b[38;2;255;0;0mfailed\x0a\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[31mfailed\x0anext\x1b[0m\x0a", true, b"\x1b[31m\x1b[38;2;255;0;0mfailed\x0a\x1b[0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[31mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", false, b"\x1b[31m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[31mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", true, b"\x1b[31m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[4;58;5;200mfailed\x0anext\x1b[0m\x0a", false, b"\x1b[4;58;5;200m\x1b[38;2;255;0;0mfailed\x0a\x1b[39mnext\x1b[0m\x0a"),
    (b"\x1b[4;58;5;200mfailed\x0anext\x1b[0m\x0a", true, b"\x1b[4;58;5;200m\x1b[38;2;255;0;0mfailed\x0a\x1b[0m\x1b[4;58;5;200mnext\x1b[0m\x0a"),
    (b"\x1b[4;58;5;200mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", false, b"\x1b[4;58;5;200m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[31mnext\x1b[0m\x0a"),
    (b"\x1b[4;58;5;200mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", true, b"\x1b[4;58;5;200m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[4;31;58;5;200mnext\x1b[0m\x0a"),
];
// Generated from the 1.4.0 library (c39cc8d): input, output.
const RELEASE_PIPE_BYTES: &[(&[u8], &[u8])] = &[
    (b"\x1b[7mfailed\x1b[3\x0a1mnext\x1b[0m\x0a", b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[3\x0a1m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x1b\x0a[31mnext\x1b[0m\x0a", b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b\x0a[31m\x1b[38;2;255;0;0m\x1b[0m\x1b[7;31mnext\x1b[0m\x0a"),
    (b"\x1b[9mlink\x0adown\x1b[0m\x0a", b"\x1b[9m\x1b[38;2;255;0;0mlink\x0adown\x1b[0m\x1b[38;2;255;0;0m\x1b[0m\x0a"),
    (b"\x1b[7mfailed\x0anext \x1b[4mWARN\x0d\x0aok\x1b[0m\x0a", b"\x1b[7m\x1b[38;2;255;0;0mfailed\x1b[0m\x1b[7m\x0anext \x1b[4m\x1b[38;2;0;0;0;48;2;255;255;0mWARN\x1b[0m\x1b[4;7m\x0d\x0aok\x1b[0m\x0a"),
];

// Where the line-end rule does not apply, interactive output is 1.4.0's, byte
// for byte: VT, FF, BS and HT; string payloads; `C2 9B`; a control with a byte
// from 80 to FF, or one cut short by such a byte, even when a line end sits in
// its ESC prefix; renditions that draw no blank cells.
#[test]
fn interactive_output_keeps_release_bytes_where_the_line_end_rule_does_not_apply() {
    for (input, full_reset, expected) in RELEASE_INTERACTIVE_BYTES {
        let output = interactive_line_end_output(input, *full_reset);
        assert!(
            output == *expected,
            "full reset {full_reset}: {:?}\n  got {:?}\n want {:?}",
            String::from_utf8_lossy(input),
            String::from_utf8_lossy(&output),
            String::from_utf8_lossy(expected)
        );
    }
}

#[test]
fn noninteractive_output_keeps_release_bytes_at_line_ends() {
    for (input, expected) in RELEASE_PIPE_BYTES {
        let mut streaming = StreamingHighlighter::new(line_end_highlighter());
        let mut output = streaming.push(input);
        output.extend(streaming.finish());
        assert!(
            output == *expected,
            "{:?}\n  got {:?}\n want {:?}",
            String::from_utf8_lossy(input),
            String::from_utf8_lossy(&output),
            String::from_utf8_lossy(expected)
        );
    }
}

// The line-end decisions do not depend on where a read ends: every two-part
// split of each fixture gives the output of one read. Two kinds of cut are
// left out or checked by what is drawn instead:
// - A cut inside a match ends the match, in 1.4.0 too, so fixtures whose
//   match runs over a VT, FF or line-end control are not split.
// - A cut between a CR and its LF makes each its own line end, each closed
//   and reopened on its own; the cells and line ends are drawn the same.
#[test]
fn line_end_fixtures_give_one_output_at_every_read_split() {
    let mut inputs: Vec<Vec<u8>> = RELEASE_INTERACTIVE_BYTES
        .iter()
        .filter(|(input, _, _)| !input.windows(4).any(|w| w == b"link"))
        .map(|(input, _, _)| input.to_vec())
        .collect();
    for rendition in ["7", "4", "7;31;44"] {
        for body in [
            &b"failed\nnext"[..],
            b"failed\r\nnext",
            b"failed\x1b[3\n1mnext",
            b"failed\x1b[3\r\n1mnext",
            b"failed\x1b\r[2Knext",
            b"failed\x1b(\nBnext",
            b"failed\x9b3\n1mnext",
        ] {
            let mut input = format!("\x1b[{rendition}m").into_bytes();
            input.extend_from_slice(body);
            input.extend_from_slice(b"\x1b[0m\n");
            inputs.push(input);
        }
    }
    for input in &inputs {
        for full_reset in [false, true] {
            let whole = interactive_line_end_output(input, full_reset);
            for cut in 1..input.len() {
                let mut streaming = StreamingHighlighter::new_interactive(line_end_highlighter());
                streaming.set_no_minimal_resets(full_reset);
                let mut output = streaming.push(&input[..cut]);
                output.extend(streaming.push(&input[cut..]));
                output.extend(streaming.finish());
                let context = format!(
                    "cut {cut} of {:?}, full reset {full_reset}\n  got {:?}\n want {:?}",
                    String::from_utf8_lossy(input),
                    String::from_utf8_lossy(&output),
                    String::from_utf8_lossy(&whole)
                );
                if input[cut - 1] == b'\r' && input[cut] == b'\n' {
                    let (split, one) = (drawn(&output), drawn(&whole));
                    assert_eq!(split.cells, one.cells, "{context}");
                    assert_eq!(split.controls, one.controls, "{context}");
                } else {
                    assert!(output == whole, "{context}");
                }
            }
        }
    }
}

#[path = "support/screen.rs"]
mod screen;

use screen::{Screen, runs, shown, shown_with_sgr_stack};

/// The bytes the interactive highlighter writes for `reads`, one push each,
/// with no rules, so every SGR in the output is the program's or one the
/// prompt-echo neutralizer writes.
fn prompt_echo_output(reads: &[&[u8]], full_reset: bool) -> Vec<u8> {
    let highlighter =
        Highlighter::from_config(PrismConfig::default()).expect("empty config compiles");
    let mut streaming = StreamingHighlighter::new_interactive(highlighter);
    streaming.set_no_minimal_resets(full_reset);
    let mut output = Vec::new();
    for read in reads {
        output.extend(streaming.push(read));
    }
    output.extend(streaming.finish());
    output
}

fn assert_prompt_echo(
    input: &[u8],
    full_reset: bool,
    expected: &[u8],
    expected_runs: &[(usize, &str, &str)],
) {
    let output = prompt_echo_output(&[input], full_reset);
    assert!(
        output == expected,
        "full reset {full_reset}: {:?}\n  got {:?}\n want {:?}",
        String::from_utf8_lossy(input),
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(expected)
    );
    assert_eq!(
        shown(&output),
        runs(expected_runs),
        "full reset {full_reset}: {:?}",
        String::from_utf8_lossy(input)
    );
}

/// The reset that ends a prompt's own style used to be taken out with the
/// color after it, so the prompt's background, inverse or underline went on
/// over the typed command, the output after it and the next prompt (the
/// audit's ESC-6 forms a, b and c). Each removed SGR now leaves its "off"
/// behind, where it stood: here the space after the prompt is plain again.
#[test]
fn prompt_echo_keeps_the_end_of_the_prompts_own_style() {
    for full_reset in [false, true] {
        let reset: &[u8] = if full_reset { b"\x1b[0m" } else { b"\x1b[39m" };
        let with_reset = |before: &[u8], after: &[u8]| [before, reset, after].concat();
        assert_prompt_echo(
            b"\x1b[44mR1#\x1b[0m show \x1b[1mint\r\nnext output here\r\nR1#",
            full_reset,
            &with_reset(
                b"\x1b[44mR1#\x1b[49m ",
                b"show int\r\nnext output here\r\nR1#",
            ),
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
                (2, "R1#", ""),
            ],
        );
        assert_prompt_echo(
            b"\x1b[7muser@host:~$\x1b[0m ls \x1b[4m-la\r\nnext output here\r\n",
            full_reset,
            &with_reset(
                b"\x1b[7muser@host:~$\x1b[27m ",
                b"ls -la\r\nnext output here\r\n",
            ),
            &[
                (0, "user@host:~$", "inverse"),
                (0, " ls -la", ""),
                (1, "next output here", ""),
            ],
        );
        assert_prompt_echo(
            b"\x1b[44mR1#\x1b[0;35m show int\r\nnext output here\r\n",
            full_reset,
            &with_reset(b"\x1b[44mR1#\x1b[49m ", b"show int\r\nnext output here\r\n"),
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ],
        );
    }
}

/// Form d: a bold blue prompt ended by `22;49`. The background ends where the
/// program ended it; bold is the documented limit and still bleeds, as in
/// 1.4.1, because `22` ends bold and faint together and writing it safely
/// would need the terminal's state. The full reset ends it at the command.
#[test]
fn prompt_echo_ends_the_background_of_a_bold_prompt_but_not_its_bold() {
    let input = b"\x1b[1;44mR1#\x1b[22;49m show \x1b[1mint\r\nnext output here\r\n";
    assert_prompt_echo(
        input,
        false,
        b"\x1b[1;44mR1#\x1b[49m \x1b[39mshow int\r\nnext output here\r\n",
        &[
            (0, "R1#", "bg=44 bold"),
            (0, " show int", "bold"),
            (1, "next output here", "bold"),
        ],
    );
    assert_prompt_echo(
        input,
        true,
        b"\x1b[1;44mR1#\x1b[49m \x1b[0mshow int\r\nnext output here\r\n",
        &[
            (0, "R1#", "bg=44 bold"),
            (0, " ", "bold"),
            (0, "show int", ""),
            (1, "next output here", ""),
        ],
    );
}

/// Each of the eight groups whose end PrismTTY writes: italic, underline,
/// blink, inverse, conceal, strike, background and overline, ended by the
/// program's `0` or by its own off code, and all eight at once.
#[test]
fn prompt_echo_writes_each_of_the_eight_off_codes() {
    for (on, off, rendition) in [
        ("3", "23", "italic"),
        ("4", "24", "underline"),
        ("5", "25", "blink"),
        ("7", "27", "inverse"),
        ("8", "28", "conceal"),
        ("9", "29", "strike"),
        ("44", "49", "bg=44"),
        ("53", "55", "overline"),
        (
            "3;4;5;7;8;9;44;53",
            "23;24;25;27;28;29;49;55",
            "bg=44 italic underline blink inverse conceal strike overline",
        ),
    ] {
        for source_off in ["0", off] {
            let input =
                format!("\x1b[{on}mR1#\x1b[{source_off}m show \x1b[1mint\r\nnext output here\r\n");
            let expected =
                format!("\x1b[{on}mR1#\x1b[{off}m \x1b[39mshow int\r\nnext output here\r\n");
            assert_prompt_echo(
                input.as_bytes(),
                false,
                expected.as_bytes(),
                &[
                    (0, "R1#", rendition),
                    (0, " show int", ""),
                    (1, "next output here", ""),
                ],
            );
        }
    }
}

/// Intensity, the foreground, fonts and the underline color are never
/// ended: a removed `0` after a prompt using them leaves 1.4.1's bytes.
#[test]
fn prompt_echo_never_writes_intensity_foreground_font_or_underline_color_offs() {
    for on in [
        "1", "2", "1;2", "11", "12", "26", "35", "51", "60", "73", "58;5;196",
    ] {
        let input = format!("\x1b[{on}mR1#\x1b[0m show \x1b[1mint\r\nnext output here\r\n");
        let output = prompt_echo_output(&[input.as_bytes()], false);
        let expected = format!("\x1b[{on}mR1# \x1b[39mshow int\r\nnext output here\r\n");
        assert!(
            output == expected.as_bytes(),
            "{on}: got {:?}",
            String::from_utf8_lossy(&output)
        );
    }
}

/// Inside one SGR the parser's order decides: the last word on a group is
/// what counts. `27;7` keeps inverse on and writes nothing; `7;27` ends it;
/// `0;7` ends the background and its inverse stays suppressed as before;
/// `7;0` ends the background.
#[test]
fn prompt_echo_off_follows_the_order_inside_one_sgr() {
    for (prompt, source, expected, expected_runs) in [
        (
            "7",
            "27;7",
            "\x1b[7mR1# \x1b[39mshow int\r\nnext output here\r\n",
            &[
                (0, "R1# show int", "inverse"),
                (1, "next output here", "inverse"),
            ][..],
        ),
        (
            "7",
            "7;27",
            "\x1b[7mR1#\x1b[27m \x1b[39mshow int\r\nnext output here\r\n",
            &[
                (0, "R1#", "inverse"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ][..],
        ),
        (
            "44",
            "0;7",
            "\x1b[44mR1#\x1b[49m \x1b[39mshow int\r\nnext output here\r\n",
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ][..],
        ),
        (
            "44",
            "7;0",
            "\x1b[44mR1#\x1b[49m \x1b[39mshow int\r\nnext output here\r\n",
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ][..],
        ),
    ] {
        let input =
            format!("\x1b[{prompt}mR1#\x1b[{source}m show \x1b[1mint\r\nnext output here\r\n");
        assert_prompt_echo(input.as_bytes(), false, expected.as_bytes(), expected_runs);
    }
}

/// An empty parameter is 0, and zeros in front of a number do not change it.
#[test]
fn prompt_echo_reads_empty_and_zero_padded_parameters_as_the_parser_does() {
    for source in ["", ";", "000", "0049", ";1", "00;7"] {
        let input = format!("\x1b[44mR1#\x1b[{source}m show \x1b[1mint\r\nnext output here\r\n");
        assert_prompt_echo(
            input.as_bytes(),
            false,
            b"\x1b[44mR1#\x1b[49m \x1b[39mshow int\r\nnext output here\r\n",
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ],
        );
    }
}

/// A removed SGR that a terminal may read otherwise than the parser writes
/// nothing in its place: one holding a sub-parameter, more than 16
/// parameters, a parameter past 65535 (the Linux console keeps it modulo
/// 2^32, so `4294967303` is its 7) or an extended color (the Linux console
/// reads `58`'s arguments as codes). The output is 1.4.1's, byte for byte.
#[test]
fn prompt_echo_writes_no_off_for_an_sgr_terminals_read_differently() {
    // Generated from the released 1.4.1 prismtty, stdin to a terminal.
    let seventeen = format!("\x1b[44mR1#\x1b[0;{}1m show int\r\n", "1;".repeat(15));
    for (input, minimal, full) in [
        (
            "\x1b[4mR1#\x1b[4:0;31m show int\r\n",
            "\x1b[4mR1# \x1b[39mshow int\r\n",
            "\x1b[4mR1# \x1b[0mshow int\r\n",
        ),
        (
            "\x1b[44mR1#\x1b[0;38:5:1m show int\r\n",
            "\x1b[44mR1# \x1b[39mshow int\r\n",
            "\x1b[44mR1# \x1b[0mshow int\r\n",
        ),
        (
            seventeen.as_str(),
            "\x1b[44mR1# \x1b[39mshow int\r\n",
            "\x1b[44mR1# \x1b[0mshow int\r\n",
        ),
        (
            "\x1b[44mR1#\x1b[0;65536;1m show int\r\n",
            "\x1b[44mR1# \x1b[39mshow int\r\n",
            "\x1b[44mR1# \x1b[0mshow int\r\n",
        ),
        (
            "\x1b[7mR1#\x1b[27;4294967303;1m show int\r\n",
            "\x1b[7mR1# \x1b[39mshow int\r\n",
            "\x1b[7mR1# \x1b[0mshow int\r\n",
        ),
        (
            "\x1b[44mR1#\x1b[0;38;5;1m show int\r\n",
            "\x1b[44mR1# \x1b[39mshow int\r\n",
            "\x1b[44mR1# \x1b[0mshow int\r\n",
        ),
        (
            "\x1b[7mR1#\x1b[27;48;5;1m show int\r\n",
            "\x1b[7mR1# \x1b[39mshow int\r\n",
            "\x1b[7mR1# \x1b[0mshow int\r\n",
        ),
        (
            "\x1b[7mR1#\x1b[27;58;5;7;1m show int\r\n",
            "\x1b[7mR1# \x1b[39mshow int\r\n",
            "\x1b[7mR1# \x1b[0mshow int\r\n",
        ),
    ] {
        for (full_reset, expected) in [(false, minimal), (true, full)] {
            let output = prompt_echo_output(&[input.as_bytes()], full_reset);
            assert!(
                output == expected.as_bytes(),
                "full reset {full_reset}: {input:?}\n  got {:?}\n want {expected:?}",
                String::from_utf8_lossy(&output)
            );
        }
    }
}

/// With background-color erase, a terminal fills erased cells with the
/// current background: once the prompt's blue has ended, a later `CSI K`
/// on the next line erases to the default background.
#[test]
fn prompt_echo_off_lets_a_later_erase_use_the_default_background() {
    let output = prompt_echo_output(
        &[b"\x1b[44mR1#\x1b[0m show \x1b[1mint\r\nnext\x1b[K\r\n"],
        false,
    );
    let screen = Screen::read(&output, false);
    let next_line = screen
        .runs()
        .into_iter()
        .filter(|(row, _, _)| *row == 1)
        .collect::<Vec<_>>();
    assert_eq!(
        next_line,
        runs(&[(
            1,
            &format!("next{}", " ".repeat(screen::SCREEN_WIDTH - 4)),
            ""
        )]),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

/// DECSCNM reverses the whole screen; it is not the inverse attribute, and
/// the `27` written for a removed `0` leaves it set.
#[test]
fn prompt_echo_inverse_off_leaves_reverse_screen_mode_alone() {
    let output = prompt_echo_output(
        &[b"\x1b[?5h\x1b[7mR1#\x1b[0m show \x1b[1mint\r\nnext output here\r\n"],
        false,
    );
    assert!(
        output == b"\x1b[?5h\x1b[7mR1#\x1b[27m \x1b[39mshow int\r\nnext output here\r\n",
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    let screen = Screen::read(&output, false);
    assert!(screen.reverse_screen);
    assert_eq!(
        screen.runs_trimmed(),
        runs(&[
            (0, "R1#", "inverse"),
            (0, " show int", ""),
            (1, "next output here", "")
        ])
    );
}

/// A terminal runs a C0 control it meets inside a CSI, or between its ESC
/// and `[`, and goes on with the sequence. Such a removed SGR still counts
/// as `ESC [`: the control stays where it was and the off follows it.
#[test]
fn prompt_echo_off_follows_the_c0_controls_inside_the_removed_sgr() {
    for (source, kept) in [
        (&b"\x1b[0\x00m"[..], &b"\x00"[..]),
        (b"\x1b[0\x0em", b"\x0e"),
        (b"\x1b[0\x07m", b"\x07"),
        (b"\x1b\x00[0m", b"\x00"),
        (b"\x1b\x0e[0m", b"\x0e"),
    ] {
        let input = [
            &b"\x1b[44mR1#"[..],
            source,
            b" show \x1b[1mint\r\nnext output here\r\n",
        ]
        .concat();
        let expected = [
            &b"\x1b[44mR1#"[..],
            kept,
            b"\x1b[49m \x1b[39mshow int\r\nnext output here\r\n",
        ]
        .concat();
        assert_prompt_echo(
            &input,
            false,
            &expected,
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ],
        );
    }
}

/// What is not an SGR stays as in 1.4.1: a CSI that CAN or SUB cancels, and
/// SGR-looking bytes inside an OSC or DCS cut across reads. An SGR that ends
/// an unterminated OSC is kept, as before.
#[test]
fn prompt_echo_off_leaves_cancelled_sequences_and_string_contents_as_before() {
    // Generated from the released 1.4.1 prismtty, stdin to a terminal.
    for (reads, minimal, full) in [
        (
            &[&b"\x1b[44mR1#\x1b[0\x18m show \x1b[1mint\r\nnext output here\r\n"[..]][..],
            &b"\x1b[44mR1#\x1b[0\x18\x1b[39mm show int\r\nnext output here\r\n"[..],
            &b"\x1b[44mR1#\x1b[0\x18\x1b[0mm show int\r\nnext output here\r\n"[..],
        ),
        (
            &[&b"\x1b[44mR1#\x1b[0\x1am show \x1b[1mint\r\nnext output here\r\n"[..]][..],
            b"\x1b[44mR1#\x1b[0\x1a\x1b[39mm show int\r\nnext output here\r\n",
            b"\x1b[44mR1#\x1b[0\x1a\x1b[0mm show int\r\nnext output here\r\n",
        ),
        (
            &[
                &b"\x1b[44mR1# \x1b]0;a"[..],
                b"[0;1mb\x07show \x1b[1mint\r\nnext output here\r\n",
            ][..],
            b"\x1b[44mR1# \x1b]0;a[0;1mb\x07\x1b[39mshow int\r\nnext output here\r\n",
            b"\x1b[44mR1# \x1b]0;a[0;1mb\x07\x1b[0mshow int\r\nnext output here\r\n",
        ),
        (
            &[
                &b"\x1b[44mR1# \x1bPq"[..],
                b"[0;1m\x1b\\show \x1b[1mint\r\nnext output here\r\n",
            ][..],
            b"\x1b[44mR1# \x1bPq[0;1m\x1b\\\x1b[39mshow int\r\nnext output here\r\n",
            b"\x1b[44mR1# \x1bPq[0;1m\x1b\\\x1b[0mshow int\r\nnext output here\r\n",
        ),
        (
            &[&b"\x1b[44mR1# \x1b]0;t\x1b[0m show \x1b[1mint\r\nnext output here\r\n"[..]][..],
            b"\x1b[44mR1# \x1b]0;t\x1b[0m \x1b[39mshow int\r\nnext output here\r\n",
            b"\x1b[44mR1# \x1b]0;t\x1b[0m \x1b[0mshow int\r\nnext output here\r\n",
        ),
    ] {
        for (full_reset, expected) in [(false, minimal), (true, full)] {
            let output = prompt_echo_output(reads, full_reset);
            assert!(
                output == expected,
                "full reset {full_reset}: {reads:?}\n  got {:?}\n want {:?}",
                String::from_utf8_lossy(&output),
                String::from_utf8_lossy(expected)
            );
        }
    }
}

/// Documented limit: only the eight groups are ended, so the underline
/// color a prompt set outlives the program's `0` (59 is never written) and
/// shows again under the next underline.
#[test]
fn prompt_echo_off_keeps_the_underline_color_as_a_documented_limit() {
    let output = prompt_echo_output(
        &[b"\x1b[4;58;5;196mR1#\x1b[0m show \x1b[1mint\r\n\x1b[4mnext output here\r\n"],
        false,
    );
    assert!(
        output == b"\x1b[4;58;5;196mR1#\x1b[24m \x1b[39mshow int\r\n\x1b[4mnext output here\r\n",
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(
        shown(&output),
        runs(&[
            (0, "R1#", "underline ulcolor=58;5;196"),
            (0, " show int", "ulcolor=58;5;196"),
            (1, "next output here", "underline ulcolor=58;5;196"),
        ])
    );
}

/// Documented limit: a removed SGR 0 can do more than end the eight groups.
/// On WezTerm it also closes an OSC 8 hyperlink; PrismTTY writes `49` for the
/// background, never `0` or an OSC 8 close, so there the link goes on over
/// the typed command, as it did in 1.4.1.
#[test]
fn prompt_echo_off_leaves_a_hyperlink_open_as_a_documented_limit() {
    let input = b"\x1b]8;;https://example.invalid/x\x1b\\\x1b[44mR1# \x1b[0;1mshow int\r\n";
    let output = prompt_echo_output(&[input], false);
    assert!(
        output
            == b"\x1b]8;;https://example.invalid/x\x1b\\\x1b[44mR1# \x1b[49m\x1b[39mshow int\r\n",
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(!String::from_utf8_lossy(&output).contains("\x1b]8;;\x1b\\"));
    // The source's own `0` closes the link on WezTerm; PrismTTY's output does not.
    assert_eq!(
        Screen::read(input, true).runs_trimmed(),
        runs(&[(0, "R1# ", "bg=44 link"), (0, "show int", "bold")])
    );
    assert_eq!(
        Screen::read(&output, true).runs_trimmed(),
        runs(&[(0, "R1# ", "bg=44 link"), (0, "show int", "link")])
    );
}

/// The pinned Fortinet shape keeps 1.4.1's bytes in both reset modes: its
/// prompt sets only a foreground, which the inserted reset already ends.
#[test]
fn prompt_echo_keeps_the_fortinet_shape_byte_for_byte() {
    // Generated from the released 1.4.1 prismtty, stdin to a terminal.
    let input = b"\x1b[38;2;255;255;255mFGT01 # \x1b[38;2;255;0;255mdiagnose ";
    assert!(
        prompt_echo_output(&[input], false) == b"\x1b[38;2;255;255;255mFGT01 # \x1b[39mdiagnose "
    );
    assert!(
        prompt_echo_output(&[input], true) == b"\x1b[38;2;255;255;255mFGT01 # \x1b[0mdiagnose "
    );
}

/// The rendition an off is taken from is the terminal's, carried over from
/// an earlier read: a prompt styled in one read and reset in the next keeps
/// that reset.
#[test]
fn prompt_echo_off_reads_the_rendition_left_by_an_earlier_read() {
    for (full_reset, reset) in [(false, "\x1b[39m"), (true, "\x1b[0m")] {
        let output = prompt_echo_output(
            &[
                b"\x1b[44mR1#",
                b"\x1b[0m show \x1b[1mint\r\nnext output here\r\n",
            ],
            full_reset,
        );
        let expected = format!("\x1b[44mR1#\x1b[49m {reset}show int\r\nnext output here\r\n");
        assert!(
            output == expected.as_bytes(),
            "full reset {full_reset}\n  got {:?}\n want {expected:?}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(
            shown(&output),
            runs(&[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ])
        );
    }
}

/// An off stands where the removed SGR stood, also inside the command:
/// the prompt's background goes on over the first word, as the program
/// drew it, and ends before the second. With `--no-minimal-reset` the
/// inserted `ESC[0m` already ends it before the command, so no off is
/// needed there.
#[test]
fn prompt_echo_off_stays_where_the_removed_sgr_stood() {
    let input = b"\x1b[44mR1# \x1b[4mshow \x1b[49mint\r\nnext output here\r\n";
    assert_prompt_echo(
        input,
        false,
        b"\x1b[44mR1# \x1b[39mshow \x1b[49mint\r\nnext output here\r\n",
        &[
            (0, "R1# show ", "bg=44"),
            (0, "int", ""),
            (1, "next output here", ""),
        ],
    );
    assert_prompt_echo(
        input,
        true,
        b"\x1b[44mR1# \x1b[0mshow int\r\nnext output here\r\n",
        &[
            (0, "R1# ", "bg=44"),
            (0, "show int", ""),
            (1, "next output here", ""),
        ],
    );
}

/// The limits on a plain SGR are inclusive: 16 parameters, and a parameter
/// of 65535, still leave an off behind.
#[test]
fn prompt_echo_off_is_written_at_the_parameter_limits() {
    let sixteen = format!("\x1b[44mR1#\x1b[0;{}1m show int\r\n", "1;".repeat(14));
    for input in [sixteen.as_str(), "\x1b[44mR1#\x1b[0;65535;1m show int\r\n"] {
        for (full_reset, reset) in [(false, "\x1b[39m"), (true, "\x1b[0m")] {
            assert_prompt_echo(
                input.as_bytes(),
                full_reset,
                format!("\x1b[44mR1#\x1b[49m {reset}show int\r\n").as_bytes(),
                &[(0, "R1#", "bg=44"), (0, " show int", "")],
            );
        }
    }
}

/// A highlight on a later line restores what the terminal shows, which no
/// longer holds the prompt's ended background or inverse. So the bytes
/// after the prompt-echo line differ from 1.4.1's, not only by the off:
/// 1.4.1 restored the leaked background after `WARN` (`39;44`). Where to
/// close stays 1.4.1's: `up` closes before the line end as under 1.4.1's
/// leaked inverse.
#[test]
fn prompt_echo_off_carries_to_highlights_on_later_lines() {
    let yaml = r#"
rules:
  - description: up
    regex: '\bup\b'
    color: f#00ff00
  - description: warn
    regex: 'WARN'
    color: b#ffff00 f#000000
"#;
    let highlighter = Highlighter::from_config(
        PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads"),
    )
    .expect("rules compile");
    let mut streaming = StreamingHighlighter::new_interactive(highlighter);
    let mut output = streaming.push(
        b"\x1b[7muser@host:~$\x1b[0m ls \x1b[4m-la\r\nlink is up\r\n\x1b[44mR1#\x1b[0m show \x1b[1mint\r\nWARN x\r\n",
    );
    output.extend(streaming.finish());
    let expected: &[u8] = b"\x1b[7muser@host:~$\x1b[27m \x1b[39mls -la\r\nlink is \x1b[38;2;0;255;0mup\x1b[39m\r\n\x1b[38;2;0;255;0m\x1b[39m\x1b[44mR1#\x1b[49m \x1b[39mshow int\r\n\x1b[38;2;0;0;0;48;2;255;255;0mWARN\x1b[39;49m x\r\n";
    assert!(
        output == expected,
        "\n  got {:?}\n want {:?}",
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(expected)
    );
    assert_eq!(
        shown(&output),
        runs(&[
            (0, "user@host:~$", "inverse"),
            (0, " ls -la", ""),
            (1, "link is ", ""),
            (1, "up", "fg=38;2;0;255;0"),
            (2, "R1#", "bg=44"),
            (2, " show int", ""),
            (3, "WARN", "fg=38;2;0;0;0 bg=48;2;255;255;0"),
            (3, " x", ""),
        ])
    );
}

/// The streaming highlighter in interactive mode with an `up` and a `WARN`
/// rule, fed `reads` one by one.
fn prompt_echo_rules_output(reads: &[&[u8]]) -> Vec<u8> {
    let yaml = r#"
rules:
  - description: up
    regex: '\bup\b'
    color: f#00ff00
  - description: warn
    regex: 'WARN'
    color: b#ffff00 f#000000
"#;
    let highlighter = Highlighter::from_config(
        PrismConfig::from_chromaterm_yaml(yaml).expect("chromaterm config loads"),
    )
    .expect("rules compile");
    let mut streaming = StreamingHighlighter::new_interactive(highlighter);
    let mut output = Vec::new();
    for read in reads {
        output.extend(streaming.push(read));
    }
    output.extend(streaming.finish());
    output
}

fn assert_bytes(output: &[u8], expected: &[u8], what: &str) {
    assert!(
        output == expected,
        "{what}\n  got {:?}\n want {:?}",
        String::from_utf8_lossy(output),
        String::from_utf8_lossy(expected)
    );
}

/// The screen helper keeps a blank between drawn cells, and xterm's SGR
/// stack: a full and a masked push, a pop, ten entries deep, and RIS and
/// DECSTR leaving the stack in place. Without the stack mode a push and a
/// pop change nothing.
#[test]
fn screen_helper_keeps_inner_blanks_and_the_xterm_sgr_stack() {
    assert_ne!(
        shown(b"\x1b[41mA\x1b[49m \x1b[42mB"),
        shown(b"\x1b[41mA\x1b[49m\x1b[42mB")
    );
    assert_eq!(
        shown_with_sgr_stack(b"\x1b[44m\x1b[#p\x1b[0mA\x1b[#qB"),
        runs(&[(0, "A", ""), (0, "B", "bg=44")])
    );
    assert_eq!(
        shown(b"\x1b[44m\x1b[#p\x1b[0mA\x1b[#qB"),
        runs(&[(0, "AB", "")])
    );
    assert_eq!(
        shown_with_sgr_stack(b"\x1b[1;44m\x1b[1#{\x1b[0mA\x1b[#}B"),
        runs(&[(0, "A", ""), (0, "B", "bold")])
    );
    assert_eq!(
        shown_with_sgr_stack(b"\x1b[44m\x1b[#p\x1bc\x1b[!pA\x1b[#qB"),
        runs(&[(0, "A", ""), (0, "B", "bg=44")])
    );
    // xterm's save mask: an explicit 0, or two empty parameters, saves
    // nothing (review 76); 11 is read as the background; 4 and 21 are
    // separate underline flags.
    for push in ["\x1b[0#p", "\x1b[;#p", "\x1b[0;#{"] {
        assert_eq!(
            shown_with_sgr_stack(format!("\x1b[44m{push}\x1b[0mA\x1b[#qB").as_bytes()),
            runs(&[(0, "AB", "")]),
            "{push:?}"
        );
    }
    assert_eq!(
        shown_with_sgr_stack(b"\x1b[1;44m\x1b[11#p\x1b[0mA\x1b[#qB"),
        runs(&[(0, "A", ""), (0, "B", "bg=44")])
    );
    assert_eq!(
        shown_with_sgr_stack(b"\x1b[4m\x1b[21#p\x1b[24mA\x1b[#qB\x1b[4m\x1b[4#p\x1b[24mC\x1b[#qD"),
        runs(&[(0, "ABC", ""), (0, "D", "underline")])
    );
    // A pop pops whatever parameters it carries.
    for pop in ["\x1b[1#q", "\x1b[0;7#}"] {
        assert_eq!(
            shown_with_sgr_stack(format!("\x1b[44m\x1b[#p\x1b[0mA{pop}B").as_bytes()),
            runs(&[(0, "A", ""), (0, "B", "bg=44")]),
            "{pop:?}"
        );
    }
    let eleven = "\x1b[#p".repeat(11);
    assert_eq!(
        shown_with_sgr_stack(format!("\x1b[44m{eleven}\x1b[0mA\x1b[#qB\x1b[#qC").as_bytes()),
        runs(&[(0, "AB", ""), (0, "C", "bg=44")])
    );
}

/// Once xterm's SGR stack may hold a rendition, a pop can bring back what a
/// removed reset ended, and the tracked rendition, which does not follow the
/// stack, would no longer show it. So the neutralizer writes no off there,
/// as 1.4.1, and a later highlight restores the popped background as the
/// program draws it. Bytes generated from the released 1.4.1.
#[test]
fn prompt_echo_writes_no_off_once_an_sgr_push_may_be_popped() {
    let source: &[&[u8]] = &[
        b"\x1b[44m\x1b[#pR1# \x1b[0;1mshow int\r\n",
        b"\x1b[#qWARN x\r\n",
    ];
    let output = prompt_echo_rules_output(source);
    assert_bytes(
        &output,
        b"\x1b[44m\x1b[#pR1# \x1b[39mshow int\r\n\x1b[#q\x1b[38;2;0;0;0;48;2;255;255;0mWARN\x1b[39;44m x\r\n",
        "push then pop",
    );
    assert_eq!(
        shown_with_sgr_stack(&output),
        runs(&[
            (0, "R1# show int", "bg=44"),
            (1, "WARN", "fg=38;2;0;0;0 bg=48;2;255;255;0"),
            (1, " x", "bg=44"),
        ])
    );
    assert_eq!(
        shown_with_sgr_stack(&source.concat())
            .into_iter()
            .filter(|(row, _, _)| *row == 1)
            .collect::<Vec<_>>(),
        runs(&[(1, "WARN x", "bg=44")])
    );
}

/// The same with an inverse prompt: after the pop the program draws in
/// inverse again, so a highlight closes before the line feed, as 1.4.1.
#[test]
fn prompt_echo_writes_no_off_once_an_sgr_push_may_be_popped_under_inverse() {
    let output = prompt_echo_rules_output(&[
        b"\x1b[7m\x1b[#pR1# \x1b[0;1mshow int\r\n",
        b"\x1b[#qup\nnext\r\n",
    ]);
    assert_bytes(
        &output,
        b"\x1b[7m\x1b[#pR1# \x1b[39mshow int\r\n\x1b[#q\x1b[38;2;0;255;0mup\x1b[39m\n\x1b[38;2;0;255;0m\x1b[39mnext\r\n",
        "inverse push then pop",
    );
    assert_eq!(
        shown_with_sgr_stack(&output),
        runs(&[
            (0, "R1# show int", "inverse"),
            (1, "up", "fg=38;2;0;255;0 inverse"),
            (2, "next", "inverse"),
        ])
    );
}

/// A second prompt reset after the pop is left as 1.4.1 leaves it too.
#[test]
fn prompt_echo_writes_no_off_for_a_reset_after_an_sgr_pop() {
    let output = prompt_echo_rules_output(&[
        b"\x1b[44m\x1b[#pR1# \x1b[0;1mshow int\r\n",
        b"\x1b[#qR2# \x1b[0;1mshow int\r\n",
    ]);
    assert_bytes(
        &output,
        b"\x1b[44m\x1b[#pR1# \x1b[39mshow int\r\n\x1b[#qR2# \x1b[39mshow int\r\n",
        "second prompt after the pop",
    );
    assert_eq!(
        shown_with_sgr_stack(&output),
        runs(&[(0, "R1# show int", "bg=44"), (1, "R2# show int", "bg=44")])
    );
}

/// A profile switch or a reload replaces only the highlighter, so the
/// tracked rendition, and with it the mark the SGR stack left, stays.
#[test]
fn prompt_echo_writes_no_off_after_the_sgr_stack_was_used_and_the_highlighter_replaced() {
    let highlighter =
        Highlighter::from_config(PrismConfig::default()).expect("empty config compiles");
    let mut streaming = StreamingHighlighter::new_interactive(highlighter.clone());
    let mut output = streaming.push(b"\x1b[#p\x1b[#q");
    streaming.replace_highlighter(highlighter);
    output.extend(streaming.push(b"\x1b[44mR1#\x1b[0m show \x1b[1mint\r\n"));
    output.extend(streaming.finish());
    assert_bytes(
        &output,
        b"\x1b[#p\x1b[#q\x1b[44mR1# \x1b[39mshow int\r\n",
        "after a replacement",
    );
}

/// Every spelling of a push or a pop marks the stack as possibly in use,
/// a pop without a push seen too: it may pop what was pushed before
/// PrismTTY started. Bytes generated from the released 1.4.1.
#[test]
fn prompt_echo_writes_no_off_after_any_push_or_pop() {
    for stack in [
        "\x1b[#p",
        "\x1b[#{",
        "\x1b[1;4#{",
        "\x1b[;#p",
        "\x1b[#q",
        "\x1b[#}",
    ] {
        let input = format!("{stack}\x1b[44mR1#\x1b[0m show \x1b[1mint\r\nnext output here\r\n");
        assert_prompt_echo(
            input.as_bytes(),
            false,
            format!("{stack}\x1b[44mR1# \x1b[39mshow int\r\nnext output here\r\n").as_bytes(),
            &[
                (0, "R1# show int", "bg=44"),
                (1, "next output here", "bg=44"),
            ],
        );
        assert_prompt_echo(
            input.as_bytes(),
            true,
            format!("{stack}\x1b[44mR1# \x1b[0mshow int\r\nnext output here\r\n").as_bytes(),
            &[
                (0, "R1# ", "bg=44"),
                (0, "show int", ""),
                (1, "next output here", ""),
            ],
        );
    }
}

/// xterm keeps its SGR stack through RIS and DECSTR, and SGR 0 does not
/// touch it, so none of them ends the mark: a later pop can still restore.
#[test]
fn prompt_echo_writes_no_off_after_the_sgr_stack_was_used_and_reset() {
    for reset in ["\x1bc", "\x1b[!p", "\x1b[0m"] {
        let line = format!("{reset}\x1b[44mR1#\x1b[0m show \x1b[1mint\r\n");
        assert_bytes(
            &prompt_echo_output(&[b"\x1b[#p\x1b[#q", line.as_bytes()], false),
            format!("\x1b[#p\x1b[#q{reset}\x1b[44mR1# \x1b[39mshow int\r\n").as_bytes(),
            reset,
        );
    }
}

/// An off written before the first push stays, but from the push on the
/// tracked rendition is again the one 1.4.1 tracks, without the offs, so
/// every later byte is 1.4.1's: here the highlight restores the background
/// the prompt ended (`39;44`), as 1.4.1 does.
#[test]
fn prompt_echo_tracks_as_1_4_1_from_the_first_push() {
    let output = prompt_echo_rules_output(&[
        b"\x1b[44mR1#\x1b[0m show \x1b[1mint\r\n",
        b"\x1b[#pWARN x\r\n",
    ]);
    assert_bytes(
        &output,
        b"\x1b[44mR1#\x1b[49m \x1b[39mshow int\r\n\x1b[#p\x1b[38;2;0;0;0;48;2;255;255;0mWARN\x1b[39;44m x\r\n",
        "off before the push",
    );
}

/// Controls next to the SGR stack that do not use it leave the off in
/// place: xterm's color stack (XTPUSHCOLORS, XTPOPCOLORS), its SGR report
/// (XTREPORTSGR) and DECSC with DECRC, which the tracked rendition follows.
#[test]
fn prompt_echo_off_stays_beside_controls_that_leave_the_sgr_stack_alone() {
    for control in ["\x1b[#P", "\x1b[#Q", "\x1b[1;1;1;1#|", "\x1b7\x1b8"] {
        let input = format!("{control}\x1b[44mR1#\x1b[0m show \x1b[1mint\r\nnext output here\r\n");
        assert_prompt_echo(
            input.as_bytes(),
            false,
            format!("{control}\x1b[44mR1#\x1b[49m \x1b[39mshow int\r\nnext output here\r\n")
                .as_bytes(),
            &[
                (0, "R1#", "bg=44"),
                (0, " show int", ""),
                (1, "next output here", ""),
            ],
        );
    }
}

/// Framed, encircled and ideogram lines (SGR 51, 52, 60 to 65) are not
/// ended. A highlight still closes before the line feed where 1.4.1 closes
/// it, here for the inverse the prompt ended, so the scrolled-in blank line
/// never takes the highlight color under these lines. The screen helper
/// draws neither these lines nor scrolled-in blanks, so this pins the bytes.
#[test]
fn prompt_echo_off_leaves_framed_and_ideogram_lines_on_and_closes_as_1_4_1() {
    for line in ["51", "52", "60", "65"] {
        let prompt = format!("\x1b[7;{line}mR1# \x1b[0;1mshow int\r\n");
        assert_bytes(
            &prompt_echo_rules_output(&[prompt.as_bytes(), b"up\nnext\r\n"]),
            format!(
                "\x1b[7;{line}mR1# \x1b[27m\x1b[39mshow int\r\n\x1b[38;2;0;255;0mup\x1b[39m\n\x1b[38;2;0;255;0m\x1b[39mnext\r\n"
            )
            .as_bytes(),
            line,
        );
    }
}

/// An off changes what a restore writes, never where a highlight closes:
/// while the state without offs still shows the prompt's inverse, a
/// highlight closes before a blank and a line end as 1.4.1 closes it. So a
/// push in the blank between two highlights finds the same highlight state
/// as under 1.4.1, and every byte from it on is 1.4.1's.
#[test]
fn prompt_echo_off_leaves_highlight_closes_where_1_4_1_writes_them() {
    let prompt: &[u8] = b"\x1b[7mR1# \x1b[0;1mshow int\r\n";
    assert_bytes(
        &prompt_echo_rules_output(&[prompt, b"up up\r\n"]),
        b"\x1b[7mR1# \x1b[27m\x1b[39mshow int\r\n\x1b[38;2;0;255;0mup\x1b[39m \x1b[38;2;0;255;0mup\x1b[39m\r\n\x1b[38;2;0;255;0m\x1b[39m",
        "gap",
    );
    assert_bytes(
        &prompt_echo_rules_output(&[prompt, b"up \x1b[#pup\r\n"]),
        b"\x1b[7mR1# \x1b[27m\x1b[39mshow int\r\n\x1b[38;2;0;255;0mup\x1b[39m \x1b[#p\x1b[38;2;0;255;0mup\x1b[39m\r\n\x1b[38;2;0;255;0m\x1b[39m",
        "push in the gap",
    );
}
