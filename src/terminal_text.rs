use std::borrow::Cow;
use std::path::Path;

/// How many characters a cut untrusted value keeps from each of its ends.
const UNTRUSTED_VALUE_END_CHARS: usize = 100;

/// How many characters a cut YAML parser message keeps from each of its
/// ends. The parser writes a value from the file into its message, between
/// its own words: the path before it, and after it the fields or variants
/// it expects, the line and the column. The longest of those, a list of 8
/// prompt kinds, takes about 210 characters, so 300 keep them whole and cut
/// only a long value.
const PARSER_MESSAGE_END_CHARS: usize = 300;

/// Cuts an untrusted value a message repeats, such as a style token or a
/// rule description read from a file, to its first and last
/// `UNTRUSTED_VALUE_END_CHARS` characters with an ASCII `...` between, so
/// that an error does not repeat all of a value as long as the file. A value
/// no longer than the cut one is kept whole. Cut before
/// [`escape_untrusted`], which writes each kept control character in at
/// most 8 characters.
pub(crate) fn cut_untrusted(input: &str) -> Cow<'_, str> {
    cut_to_ends(input, UNTRUSTED_VALUE_END_CHARS)
}

/// Cuts a YAML parser message, which can hold a whole value from the file,
/// as [`cut_untrusted`] cuts a value, to `PARSER_MESSAGE_END_CHARS`
/// characters from each end.
pub(crate) fn cut_parser_message(input: &str) -> Cow<'_, str> {
    cut_to_ends(input, PARSER_MESSAGE_END_CHARS)
}

fn cut_to_ends(input: &str, end_chars: usize) -> Cow<'_, str> {
    let length = input.chars().count();
    if length <= 2 * end_chars + 3 {
        return Cow::Borrowed(input);
    }
    let head = input.chars().take(end_chars);
    let tail = input.chars().skip(length - end_chars);
    Cow::Owned(head.chain("...".chars()).chain(tail).collect())
}

/// The most characters of a path a message shows whole: more than a path
/// any system opens (Linux allows 4096 bytes, macOS 1024).
const PATH_SHOWN_WHOLE_CHARS: usize = 4096;

/// A file path a message names, escaped: a file name can hold any byte but
/// `/` and NUL. It is shown whole, so that the user can open the file it
/// names, unless it is longer than any path a system opens; an argument or
/// an environment variable can make a path of any length, and such a path
/// is cut as [`cut_untrusted`] cuts a value.
pub(crate) fn escape_untrusted_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if path.chars().count() > PATH_SHOWN_WHOLE_CHARS {
        escape_untrusted(&cut_untrusted(&path))
    } else {
        escape_untrusted(&path)
    }
}

/// Converts untrusted metadata into printable terminal text.
pub(crate) fn escape_untrusted(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character
                if is_bidirectional_control(character) || is_unicode_line_separator(character) =>
            {
                escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
            }
            character if character.is_control() && (character as u32) <= 0xff => {
                escaped.push_str(&format!("\\x{:02x}", character as u32));
            }
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

fn is_unicode_line_separator(character: char) -> bool {
    matches!(character, '\u{2028}' | '\u{2029}')
}

fn is_bidirectional_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

#[cfg(test)]
mod tests {
    // A path is escaped always and cut only when no system could open it.
    #[test]
    fn a_path_is_shown_whole_up_to_4096_characters_and_escaped() {
        let whole = format!("/{}\u{1b}", "d".repeat(4094));
        assert_eq!(
            super::escape_untrusted_path(std::path::Path::new(&whole)),
            format!("/{}\\x1b", "d".repeat(4094))
        );
        let long = format!("/{}", "d".repeat(4096));
        assert_eq!(
            super::escape_untrusted_path(std::path::Path::new(&long)),
            format!("/{}...{}", "d".repeat(99), "d".repeat(100))
        );
    }

    #[test]
    fn escapes_terminal_and_bidirectional_controls_without_changing_unicode_text() {
        assert_eq!(
            super::escape_untrusted("router\u{1b}]0;spoof\u{7}\n\u{2028}\u{2029}\u{202e}é"),
            "router\\x1b]0;spoof\\x07\\n\\u{2028}\\u{2029}\\u{202e}é"
        );
    }

    // A value a message repeats keeps its first and last 100 characters,
    // whole ones, with `...` between. It is cut before it is escaped.
    #[test]
    fn cuts_a_long_untrusted_value_to_its_ends() {
        let short = "x".repeat(203);
        assert_eq!(super::cut_untrusted(&short), short);

        let long = format!(
            "{}{}{}",
            "a".repeat(100),
            "m".repeat(99_800),
            "z".repeat(100)
        );
        assert_eq!(
            super::cut_untrusted(&long),
            format!("{}...{}", "a".repeat(100), "z".repeat(100))
        );
        assert_eq!(
            super::cut_untrusted(&"\u{e9}".repeat(204)),
            format!("{}...{}", "\u{e9}".repeat(100), "\u{e9}".repeat(100))
        );
        assert_eq!(
            super::escape_untrusted(&super::cut_untrusted(&"\u{202e}\u{1b}".repeat(150))),
            format!(
                "{}...{}",
                "\\u{202e}\\x1b".repeat(50),
                "\\u{202e}\\x1b".repeat(50)
            )
        );

        // A parser message keeps 300 characters of each end.
        let message = format!("unknown field `{}`, expected `rules`", "k".repeat(569));
        assert_eq!(message.len(), 603);
        assert_eq!(super::cut_parser_message(&message), message);
        let message = format!("unknown field `{}`, expected `rules`", "k".repeat(570));
        assert_eq!(
            super::cut_parser_message(&message),
            format!(
                "unknown field `{}...{}`, expected `rules`",
                "k".repeat(285),
                "k".repeat(281)
            )
        );
    }
}
