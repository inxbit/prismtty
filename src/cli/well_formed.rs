//! The program's output under `--sanitize` and `--strip-ansi` in a UTF-8
//! locale, as well-formed UTF-8.

use std::borrow::Cow;
use std::io::{self, Write};

const REPLACEMENT: &[u8] = "\u{fffd}".as_bytes();

/// Writes what it is given to `inner`. When it is on, under `--sanitize` or
/// `--strip-ansi` in a UTF-8 locale, it writes it as well-formed UTF-8, as
/// `String::from_utf8_lossy` does: each byte that neither starts a character
/// nor continues the one before it, and each cut-off start of a character
/// (1 to 3 bytes), becomes one U+FFFD, so `80 80 80` gives three. A
/// character cut off at the end of a write is held, 3 bytes at most, and
/// goes out with the next write, in the same call to `inner`: whole when that
/// write completes it, as U+FFFD when it does not. `flush` does not release
/// it; `end_of_input` writes it as U+FFFD.
///
/// A write takes all of its bytes or returns an error, and the held bytes
/// change only once `inner` took everything. `inner` gets each byte through
/// `write_all`, which retries an interrupted call, so no error comes back
/// after part of a write went out except one from `inner` that `write_all`
/// does not retry. Unlike what `Write` asks, such a failed write may have
/// sent part of its output, which is not its input; a caller that writes the
/// same bytes again would write that part twice. Nothing in prismtty does, as
/// a write error ends the stream and `profiles test`. For the same reason the
/// stream's pass sits outside `WaitWhenWouldBlock`, which waits out
/// `WouldBlock` in `inner` and so never returns it.
pub(super) struct WellFormedUtf8<W> {
    inner: W,
    on: bool,
    held: Vec<u8>,
}

impl<W: Write> WellFormedUtf8<W> {
    /// On when `filtered` (`--sanitize` or `--strip-ansi`) and the locale
    /// says UTF-8.
    pub(super) fn new(inner: W, filtered: bool) -> Self {
        Self {
            inner,
            on: filtered && crate::highlight::terminal_reads_utf8(),
            held: Vec::new(),
        }
    }

    /// Writes a character still held at the end of input as U+FFFD.
    pub(super) fn end_of_input(&mut self) -> io::Result<()> {
        if !self.held.is_empty() {
            self.inner.write_all(REPLACEMENT)?;
            self.held.clear();
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> &[u8] {
        &self.held
    }
}

impl<W: Write> Write for WellFormedUtf8<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.on {
            return self.inner.write(bytes);
        }
        let joined;
        let input = if self.held.is_empty() {
            bytes
        } else {
            joined = [self.held.as_slice(), bytes].concat();
            joined.as_slice()
        };
        let (well_formed, cut_off) = decode(input);
        self.inner.write_all(&well_formed)?;
        self.held = cut_off.to_vec();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// `bytes` as `String::from_utf8_lossy` writes them, up to a character cut
/// off at the end that more bytes could complete, and that character.
/// Borrowed when nothing is replaced.
fn decode(bytes: &[u8]) -> (Cow<'_, [u8]>, &[u8]) {
    let mut replaced = Vec::new();
    let mut rest = bytes;
    let (valid, cut_off) = loop {
        let error = match std::str::from_utf8(rest) {
            Ok(_) => break (rest, &[][..]),
            Err(error) => error,
        };
        let (valid, after) = rest.split_at(error.valid_up_to());
        match error.error_len() {
            None => break (valid, after),
            Some(len) => {
                replaced.extend_from_slice(valid);
                replaced.extend_from_slice(REPLACEMENT);
                rest = &after[len..];
            }
        }
    };
    if replaced.is_empty() {
        (Cow::Borrowed(valid), cut_off)
    } else {
        replaced.extend_from_slice(valid);
        (Cow::Owned(replaced), cut_off)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::WellFormedUtf8;

    const FFFD: &[u8] = b"\xef\xbf\xbd";

    /// The pass as the command line turns it on: under a filter, with the
    /// locale saying UTF-8 (for this test thread, while it is made).
    fn on<W: Write>(inner: W) -> WellFormedUtf8<W> {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let pass = WellFormedUtf8::new(inner, true);
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        pass
    }

    #[test]
    fn without_a_filter_or_outside_a_utf8_locale_every_byte_passes_as_it_is() {
        let input = b"a\xc0\x9b\xe9 \xf0\x9d";
        for (filtered, reads_utf8) in [(false, true), (true, false), (false, false)] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            let mut pass = WellFormedUtf8::new(Vec::new(), filtered);
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
            pass.write_all(input).expect("write");
            pass.end_of_input().expect("end");
            assert_eq!(pass.inner, input, "filtered {filtered}, UTF-8 {reads_utf8}");
        }
    }

    /// The first and last character of each length, and the two around the
    /// surrogates.
    const CHARACTERS: &[char] = &[
        '\u{80}',
        '\u{7ff}',
        '\u{800}',
        '\u{d7ff}',
        '\u{e000}',
        '\u{ffff}',
        '\u{10000}',
        '\u{10ffff}',
    ];

    #[test]
    fn a_character_cut_over_two_or_three_writes_is_written_once_and_whole() {
        for character in CHARACTERS {
            let mut buffer = [0; 4];
            let bytes = character.encode_utf8(&mut buffer).as_bytes();
            let len = bytes.len();
            let mut cuts: Vec<Vec<usize>> = (1..len).map(|at| vec![at]).collect();
            for first in 1..len {
                for second in first + 1..len {
                    cuts.push(vec![first, second]);
                }
            }
            for cut in cuts {
                let pieces: Vec<&[u8]> = [0]
                    .iter()
                    .chain(&cut)
                    .zip(cut.iter().chain([&len]))
                    .map(|(&from, &to)| &bytes[from..to])
                    .collect();
                let mut pass = on(Vec::new());
                pass.write_all(b"a").expect("write");
                for (index, piece) in pieces.iter().enumerate() {
                    assert_eq!(pass.write(piece).expect("write"), piece.len());
                    if index + 1 < pieces.len() {
                        assert_eq!(pass.inner, b"a", "{bytes:02x?} cut at {cut:?}");
                    }
                }
                pass.write_all(b"b").expect("write");
                pass.end_of_input().expect("end");
                assert_eq!(
                    pass.inner,
                    [b"a", bytes, b"b"].concat(),
                    "{bytes:02x?} cut at {cut:?}"
                );
            }
        }
    }

    #[test]
    fn an_ending_that_no_byte_can_complete_is_replaced_at_once() {
        // Each ending and what the pass writes for `a` and it. A start that
        // its second byte does not continue is one U+FFFD, and that byte,
        // which starts nothing, another.
        let mut endings: Vec<(Vec<u8>, &[u8])> = vec![
            (vec![0xc0], b"a\xef\xbf\xbd"),
            (vec![0xc1], b"a\xef\xbf\xbd"),
            (vec![0xf5], b"a\xef\xbf\xbd"),
            (vec![0xff], b"a\xef\xbf\xbd"),
            (vec![0xe0, 0x80], b"a\xef\xbf\xbd\xef\xbf\xbd"),
            (vec![0xed, 0xa0], b"a\xef\xbf\xbd\xef\xbf\xbd"),
            (vec![0xf0, 0x80], b"a\xef\xbf\xbd\xef\xbf\xbd"),
            (vec![0xf4, 0x90], b"a\xef\xbf\xbd\xef\xbf\xbd"),
        ];
        endings.extend((0x80..=0xbf).map(|byte| (vec![byte], b"a\xef\xbf\xbd".as_slice())));
        for (ending, expected) in endings {
            let mut pass = on(Vec::new());
            pass.write_all(&[b"a".as_slice(), &ending].concat())
                .expect("write");
            assert_eq!(pass.inner, expected, "{ending:02x?}");
            assert!(pass.held.is_empty(), "{ending:02x?}");
            pass.end_of_input().expect("end");
            assert_eq!(pass.inner, expected, "{ending:02x?}");
        }
    }

    #[test]
    fn an_ending_that_more_bytes_could_complete_is_held() {
        for ending in [
            &b"\xc2"[..],
            b"\xe0\xa0",
            b"\xed\x9f",
            b"\xf0\x90\x80",
            b"\xf4\x8f\xbf",
        ] {
            // Held until the end of input, then one U+FFFD.
            let mut pass = on(Vec::new());
            pass.write_all(&[b"a", ending].concat()).expect("write");
            assert_eq!(pass.inner, b"a", "{ending:02x?}");
            assert_eq!(pass.held, ending, "{ending:02x?}");
            pass.end_of_input().expect("end");
            assert_eq!(pass.inner, [b"a", FFFD].concat(), "{ending:02x?}");

            // Held until a write that does not complete it, then one U+FFFD
            // in front of that write.
            let mut pass = on(Vec::new());
            pass.write_all(&[b"a", ending].concat()).expect("write");
            pass.write_all(b"b").expect("write");
            assert_eq!(pass.inner, [b"a", FFFD, b"b"].concat(), "{ending:02x?}");
            assert!(pass.held.is_empty(), "{ending:02x?}");
        }
    }

    /// An inner writer that takes at most `per_call` bytes a call and fails
    /// the calls `fails` names (counted from 1), taking nothing on them.
    struct Inner {
        taken: Vec<u8>,
        calls: usize,
        flushes: usize,
        per_call: usize,
        fails: fn(usize) -> Option<io::ErrorKind>,
    }

    fn inner(per_call: usize, fails: fn(usize) -> Option<io::ErrorKind>) -> Inner {
        Inner {
            taken: Vec::new(),
            calls: 0,
            flushes: 0,
            per_call,
            fails,
        }
    }

    impl Write for Inner {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if let Some(kind) = (self.fails)(self.calls) {
                return Err(kind.into());
            }
            let taken = bytes.len().min(self.per_call);
            self.taken.extend_from_slice(&bytes[..taken]);
            Ok(taken)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn an_empty_write_or_a_flush_releases_nothing_and_the_end_replaces_once() {
        let mut pass = on(inner(usize::MAX, |_| None));
        pass.write_all(b"a\xe2\x80").expect("write");
        assert_eq!(pass.write(b"").expect("empty write"), 0);
        pass.flush().expect("flush");
        assert_eq!(pass.inner.flushes, 1);
        assert_eq!(pass.inner.taken, b"a");
        assert_eq!(pass.held, b"\xe2\x80");
        pass.end_of_input().expect("end");
        assert_eq!(pass.inner.taken, [b"a", FFFD].concat());
        pass.end_of_input().expect("second end");
        assert_eq!(pass.inner.taken, [b"a", FFFD].concat());
    }

    /// Writes whose bytes join across writes, with what the pass makes of
    /// them: `ab` with nothing held, U+00E9 cut in two, `E2 80` that `C0`
    /// breaks, `C0`, `z`, and U+1F600 cut after three bytes.
    const PIECES: &[&[u8]] = &[
        b"ab",
        b"c\xc3",
        b"\xa9\xe2\x80",
        b"\xc0z\xf0\x9f\x98",
        b"\x80",
    ];
    const PIECES_OUT: &[u8] = b"abc\xc3\xa9\xef\xbf\xbd\xef\xbf\xbdz\xf0\x9f\x98\x80";

    #[test]
    fn a_write_takes_every_byte_it_is_given_held_ones_included() {
        let mut pass = on(inner(usize::MAX, |_| None));
        for piece in PIECES {
            assert_eq!(pass.write(piece).expect("write"), piece.len());
        }
        pass.end_of_input().expect("end");
        assert_eq!(pass.inner.taken, PIECES_OUT);
    }

    #[test]
    fn an_inner_writer_that_takes_one_byte_a_call_gets_every_byte_once() {
        let mut pass = on(inner(1, |_| None));
        for piece in PIECES {
            assert_eq!(pass.write(piece).expect("write"), piece.len());
        }
        pass.end_of_input().expect("end");
        assert_eq!(pass.inner.taken, PIECES_OUT);
    }

    #[test]
    fn an_interrupted_inner_call_is_retried_and_never_returned() {
        // The second call is interrupted after the first took two bytes.
        let mut pass = on(inner(2, |call| {
            (call == 2).then_some(io::ErrorKind::Interrupted)
        }));
        for piece in PIECES {
            assert_eq!(pass.write(piece).expect("write"), piece.len());
        }
        pass.end_of_input().expect("end");
        assert!(pass.inner.calls > 2);
        assert_eq!(pass.inner.taken, PIECES_OUT);
    }

    #[test]
    fn a_would_block_that_took_nothing_keeps_the_held_bytes_for_a_retry() {
        let mut pass = on(inner(usize::MAX, |call| {
            (call == 1).then_some(io::ErrorKind::WouldBlock)
        }));
        pass.write_all(b"\xc3").expect("held");
        let error = pass.write(b"\xa9b").expect_err("would block");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(pass.inner.calls, 1, "returned without a retry");
        assert!(pass.inner.taken.is_empty());
        assert_eq!(pass.held, b"\xc3");
        assert_eq!(pass.write(b"\xa9b").expect("write"), 2);
        assert_eq!(pass.inner.taken, b"\xc3\xa9b");
    }

    #[test]
    fn a_would_block_after_part_of_a_write_ends_write_all_without_a_byte_twice() {
        // `C3 A9` taken, then the inner writer would block. `write_all`
        // returns the error and sends nothing again. The held `C3` stays, so
        // the same bytes written again would send `C3 A9` twice: the pass
        // is meant for a writer that waits out `WouldBlock` itself.
        let mut pass = on(inner(2, |call| {
            (call == 2).then_some(io::ErrorKind::WouldBlock)
        }));
        pass.write_all(b"\xc3").expect("held");
        let error = pass.write_all(b"\xa9ab\xc0").expect_err("would block");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(pass.inner.calls, 2);
        assert_eq!(pass.inner.taken, b"\xc3\xa9");
        assert_eq!(pass.held, b"\xc3");
    }

    /// The write end of a pipe that takes at most 2 bytes a call and would
    /// block once, on its second call.
    struct BlocksOnce {
        pipe: std::fs::File,
        calls: usize,
    }

    impl Write for BlocksOnce {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls == 2 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.pipe.write(&bytes[..bytes.len().min(2)])
        }

        fn flush(&mut self) -> io::Result<()> {
            self.pipe.flush()
        }
    }

    #[test]
    fn over_wait_when_would_block_a_would_block_is_waited_out_and_nothing_doubles() {
        use std::io::Read;
        use std::os::fd::FromRawFd;

        // As prismtty writes its output: the pass over `WaitWhenWouldBlock`
        // over a pipe. `C3 A9` goes into the pipe, then a `WouldBlock`: it
        // waits for the pipe and goes on with the rest.
        let (read_fd, write_fd) = super::super::pty::pipe_fds().expect("pipe");
        // SAFETY: both descriptors were just created by pipe and are owned only here.
        let (mut reader, writer) = unsafe {
            (
                std::fs::File::from_raw_fd(read_fd),
                std::fs::File::from_raw_fd(write_fd),
            )
        };
        let mut pass = on(super::super::pty::WaitWhenWouldBlock {
            inner: BlocksOnce {
                pipe: writer,
                calls: 0,
            },
            fd: write_fd,
        });
        pass.write_all(b"\xc3").expect("held");
        pass.write_all(b"\xa9ab\xc0").expect("write");
        pass.end_of_input().expect("end");
        assert!(pass.inner.inner.calls > 2);
        assert!(pass.held.is_empty());
        // Read at most what should be there, then check that nothing else
        // is: a copy of the write end in another test's child would keep the
        // pipe from reaching its end, so the read stops at the expected
        // length or after a second without data, not at the end.
        let expected = b"\xc3\xa9ab\xef\xbf\xbd";
        let mut written = Vec::new();
        let mut chunk = [0; 16];
        while written.len() < expected.len() && readable(read_fd, 1000) {
            let read = reader
                .read(&mut chunk[..expected.len() - written.len()])
                .expect("read the pipe");
            if read == 0 {
                break;
            }
            written.extend_from_slice(&chunk[..read]);
        }
        assert_eq!(written, expected);
        assert!(!readable(read_fd, 0), "more in the pipe");
    }

    fn readable(fd: std::os::fd::RawFd, timeout_ms: libc::c_int) -> bool {
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
        unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) > 0 }
    }

    #[test]
    fn an_inner_writer_that_fails_for_good_gets_each_byte_at_most_once() {
        let mut pass = on(inner(3, |call| {
            (call >= 3).then_some(io::ErrorKind::BrokenPipe)
        }));
        pass.write_all(b"abc\xe9").expect("write");
        assert_eq!(pass.inner.taken, b"abc");
        let error = pass.write_all(b"def").expect_err("broken pipe");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(pass.inner.taken, b"abc\xef\xbf\xbd");
        assert_eq!(pass.held, b"\xe9");
        let error = pass.end_of_input().expect_err("broken pipe");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(pass.inner.taken, b"abc\xef\xbf\xbd");
        assert_eq!(pass.held, b"\xe9");
    }

    // The stream may write rule messages after `end_of_input`: such a write
    // goes through the pass like any other.
    #[test]
    fn a_write_after_the_end_of_input_is_written_like_any_other() {
        let mut pass = on(Vec::new());
        pass.write_all(b"a\xe2").expect("write");
        pass.end_of_input().expect("end");
        pass.write_all(b"A").expect("write after the end");
        assert_eq!(pass.inner, b"a\xef\xbf\xbdA");
        pass.write_all(b"\xc3").expect("write after the end");
        pass.end_of_input().expect("second end");
        assert_eq!(pass.inner, b"a\xef\xbf\xbdA\xef\xbf\xbd");
    }

    /// An inner writer that keeps each call apart.
    #[derive(Default)]
    struct Calls(Vec<Vec<u8>>);

    impl Write for Calls {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn assert_each_call_is_well_formed(calls: &Calls, case: &dyn std::fmt::Debug) {
        for call in &calls.0 {
            assert!(
                std::str::from_utf8(call).is_ok(),
                "{case:02x?}: call {call:02x?}"
            );
        }
    }

    /// The writes, what the pass wrote after them, and what it holds.
    type NearMiss<'a> = (&'a [&'a [u8]], &'a [u8], &'a [u8]);

    // After a hold, the next write gives what the standard library gives for
    // the two together: a start that the next byte does not continue is one
    // U+FFFD, a start that it completes is written whole, and a start that
    // ends that write is held again.
    #[test]
    fn a_held_start_the_next_write_does_not_continue_is_replaced_as_the_standard_library_does() {
        let cases: &[NearMiss] = &[
            (&[b"\xe0", b"\x80"], b"\xef\xbf\xbd\xef\xbf\xbd", b""),
            (&[b"\xed", b"\xa0"], b"\xef\xbf\xbd\xef\xbf\xbd", b""),
            (&[b"\xf0", b"\x80"], b"\xef\xbf\xbd\xef\xbf\xbd", b""),
            (&[b"\xf4", b"\x90"], b"\xef\xbf\xbd\xef\xbf\xbd", b""),
            (&[b"\xe2", b"AB"], b"\xef\xbf\xbdAB", b""),
            (&[b"\xf0\x9f", b"A"], b"\xef\xbf\xbdA", b""),
            (&[b"\xc2", b"\xc2\xa9"], b"\xef\xbf\xbd\xc2\xa9", b""),
            (
                &[b"\xe2", b"\x82\xac\xf0\x9f"],
                b"\xe2\x82\xac",
                b"\xf0\x9f",
            ),
            (&[b"\xf0\x90", b"\x80"], b"", b"\xf0\x90\x80"),
        ];
        for (writes, written, held) in cases {
            let mut pass = on(Calls::default());
            for write in *writes {
                assert_eq!(pass.write(write).expect("write"), write.len());
            }
            assert_eq!(pass.inner.0.concat(), *written, "{writes:02x?}");
            assert_eq!(pass.held, *held, "{writes:02x?}");
            pass.end_of_input().expect("end");
            assert_each_call_is_well_formed(&pass.inner, writes);
            assert_eq!(
                pass.inner.0.concat(),
                String::from_utf8_lossy(&writes.concat()).as_bytes(),
                "{writes:02x?}"
            );
        }
    }

    /// Bytes for random strings: ASCII, an escape, bytes that continue a
    /// character, and starts of every length, with those that take only some
    /// continuations (`E0`, `ED`, `F0`, `F4`) and bytes that start nothing.
    const ALPHABET: &[u8] = &[
        b'a', b'A', b' ', 0x1b, b'[', b'm', 0x80, 0x82, 0x8f, 0x90, 0x9b, 0x9d, 0x9f, 0xa0, 0xa9,
        0xac, 0xbf, 0xc0, 0xc1, 0xc2, 0xc3, 0xdf, 0xe0, 0xe2, 0xed, 0xef, 0xf0, 0xf4, 0xf5, 0xff,
    ];

    /// A xorshift generator, so that every run sees the same strings.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }
    }

    // The pass alone, over 200,000 random strings of 1 to 12 bytes, each cut
    // into 1 to 5 writes, empty ones included: what reaches `inner` is the
    // string's lossy decoding, each call to `inner` is well-formed UTF-8 by
    // itself, so held bytes go out with the bytes that complete them, and the
    // pass never holds more than 3 bytes.
    #[test]
    fn any_string_cut_into_any_writes_is_its_lossy_decoding_in_well_formed_calls() {
        let mut rng = Rng(0x5eed_0089_0206);
        let (mut joins, mut completed) = (0, 0);
        for _ in 0..200_000 {
            let input: Vec<u8> = (0..1 + rng.below(12))
                .map(|_| ALPHABET[rng.below(ALPHABET.len())])
                .collect();
            let mut cuts: Vec<usize> = (0..rng.below(5))
                .map(|_| rng.below(input.len() + 1))
                .collect();
            cuts.sort_unstable();
            let mut pass = on(Calls::default());
            let mut from = 0;
            for at in cuts.into_iter().chain([input.len()]) {
                let write = &input[from..at];
                from = at;
                if !pass.held.is_empty() && !write.is_empty() {
                    joins += 1;
                    let joined = [pass.held.as_slice(), write].concat();
                    if std::str::from_utf8(&joined)
                        .map_or_else(|error| error.valid_up_to() > 0, |_| true)
                    {
                        completed += 1;
                    }
                }
                assert_eq!(pass.write(write).expect("write"), write.len());
                assert!(
                    pass.held.len() <= 3,
                    "{input:02x?} holds {:02x?}",
                    pass.held
                );
            }
            pass.end_of_input().expect("end");
            assert_each_call_is_well_formed(&pass.inner, &input);
            let output = pass.inner.0.concat();
            assert!(
                output == String::from_utf8_lossy(&input).as_bytes(),
                "{input:02x?}: {output:02x?}"
            );
        }
        eprintln!(
            "{joins} writes followed held bytes; {completed} of them completed the character"
        );
        assert!(joins > 0 && completed > 0, "{joins} {completed}");
    }
}
