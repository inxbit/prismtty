# Security Policy

## Supported Versions

Security fixes are handled on the latest release and the current `main` branch.
Older releases may receive fixes when the affected code is still relevant and a
safe backport is practical.

## Reporting a Vulnerability

Please do not open a public issue with exploit details, private terminal
captures, credentials, or sensitive environment information.

Use GitHub private vulnerability reporting for this repository when available.
If private reporting is not available, open a minimal public issue asking for a
security contact and omit technical details until a private channel is arranged.

Useful reports include:

- Affected PrismTTY version or commit.
- Operating system and terminal environment.
- The smallest synthetic input or config that reproduces the issue.
- Expected and observed behavior.
- Impact assessment, especially whether the input crosses a trust boundary such
  as remote terminal output, local config parsing, release packaging, or trace
  file creation.

## Sensitive Data

PrismTTY is often used around network devices and administrative shells. Do not
attach real device captures, private hostnames, customer names, IP inventories,
credentials, or trace files from sensitive sessions. Reduce reports to synthetic
examples that preserve only the token shape needed to reproduce the issue.

## Operational Cautions

- `--local-echo` echoes typed printable keys, including secrets typed at
  prompts that deliberately suppress echo (password prompts). Leave it off when
  entering credentials. The echo is written to standard output, so with
  output redirected to a file or a pipe the typed keys, secrets included,
  are saved there. The echo is an approximation and no record of what the
  device received: BS and DEL are always shown as erase and Enter (CR or
  LF) as a line break, other control keys are not shown, after `ESC [` the
  bytes from 20 to 3F and one final byte from 40 to 7E are not shown, and
  when a byte from 40 to 7E follows `ESC O`, neither the `O` nor that byte
  is shown.
- `--trace-io` records all PTY input and output to the trace file, including
  typed passwords, until the file reaches 64 MiB, or the caller's file size
  limit (`ulimit -f`) when that is smaller. The trace ends there and the
  session goes on: a write past the caller's limit would raise SIGXFSZ and
  end the session, so PrismTTY does not ask for one. One known case remains:
  the file grows between PrismTTY's count and its write, because a second
  session that traces to the same file could not lock it (for example
  because the other was stopped while it held the lock) or because another
  program appends to the file. The write then reaches past the limit. macOS
  lets it through: the file ends past the limit and the session goes on.
  Linux cuts the write at the limit and answers the rest of it with
  SIGXFSZ, which ends that session with status 153. If a write to the trace
  file fails, for example on a full disk, PrismTTY prints one warning and
  stops tracing; the session goes on, and the file can end in a cut line.
  The file is created with mode 0600. On macOS, a folder's
  access control list (ACL) can give a new file allow entries for other
  accounts. Each time PrismTTY opens the trace file it removes every allow
  entry before it writes to the file, and keeps deny entries; a file it
  cannot clean is refused. An account that opened the file before the
  entries were removed keeps what it opened, so do not write a trace into a
  folder that is shared through an ACL. Treat the file as sensitive and
  delete it after debugging.
- PrismTTY is not a descriptor isolation boundary. Since 1.3.15, descriptors
  above 2 that the caller leaves inheritable, whether passed on purpose
  (`ptty cmd 3<file`) or leaked by a terminal, IDE, multiplexer or launcher,
  reach the wrapped command as they would without the wrapper. Descriptors
  marked close-on-exec do not. On a system where the PTY's name cannot be
  found (a chroot without /proc), inheritable descriptors may still be closed
  for a command started from a terminal. A launcher that holds sensitive
  descriptors should close them or set close-on-exec before it starts
  PrismTTY.
- User-supplied rule regexes run against all the visible text of terminal
  output, with its escape sequences left out.
  PrismTTY reads output in 8 KiB chunks, but chunking alone is not a per-match
  execution budget. Every compiled rule also receives application-owned PCRE2
  limits: 100,000 for matching, 1,000 for depth and, for a match that runs
  without PCRE2's JIT compiler, 4,096 KiB of heap. A rule may lower these
  limits. A rule that sets a match, depth, recursion or heap limit above
  PrismTTY's own at the start of its pattern is refused when its rules are
  compiled: at start, and at a reload or a profile switch during a session,
  which is then ignored while the old rules stay. The heap limit is for one
  match of one rule. A rule that runs without the JIT compiler, by its own
  `(*NO_JIT)` or because the JIT compiler refuses it, frees the memory of its
  matches each time it has searched a piece of output, so a file of many such
  rules does not hold it many times over (470 such rules, inside the limits of
  512 rules and 256 KiB of patterns, peaked at about 25 MB; about 2 GB before
  that change). Limit and other runtime match errors are counted in rule
  telemetry, and each rule a match error switches off is named once between
  successful reloads.
  These limits are defense in depth, not proof that every accepted pattern is
  cheap. The match limit applies separately to PCRE2's internal matching work
  at each attempted start position in an unanchored search; it does not bound
  the CPU cost of searching a whole read. PrismTTY sets no CPU limit for one
  rule or one read. Expensive patterns (for example unanchored lookaheads such
  as `(?=.*foo)`) can still consume substantial CPU on long lines, and an
  accepted pattern can spend seconds on 8 KiB of output without a match error:
  one measured process used 3.3 seconds of user CPU while handling an
  8,181-byte read from redirected stdin, and 3.5 seconds in a wrapped run of
  the same source file, where the PTY can deliver shorter reads. PrismTTY warns
  at most once per configuration generation when a rule reaches five seconds of
  cumulative wall-clock matching time; the warning names the rule and does not
  switch it off. Use `--benchmark` to identify slow rules in a config.
- A config or profile file is the user's own input. Where a message repeats
  text from one (a rule description in the slow-rule warning, in the notice
  for a rule that a match error switched off and in the `--benchmark` report;
  a profile name in the notices about profiles), a value longer than 203
  characters is cut to its first and last 100 with `...` between, and each
  control character, line or paragraph separator and bidirectional control
  in it is written as an escape such as `\x1b` or `\u{202e}`. Spaces are kept
  as they are. So a description padded with spaces can wrap a report line on
  a terminal of a known width and make a screen row begin with text of its
  choice, such as a line that looks like an error from PrismTTY. No control
  byte is involved, and PrismTTY does not know where the terminal wraps a
  line, so it cannot tell such padding from an ordinary description. Read a
  config from someone else before you load it.
- Whether the terminal reads UTF-8 is inferred once, at startup, from the
  text of the locale variables: the first of `LC_ALL`, `LC_CTYPE` and `LANG`
  that is set and not empty must name the UTF-8 codeset (`en_US.UTF-8`,
  `C.utf8`, or `UTF-8` alone). Only the spellings `utf-8` and `utf8` count,
  in any case of the letters: another spelling, such as `en_US.UTF_8`, is
  read as 8-bit, also where glibc reads it as UTF-8 (glibc 2.39 does when the
  locale comes from its locale archive, and reads ASCII when the same locale
  is installed as a directory). Spell the codeset `UTF-8`. PrismTTY does not
  check that the locale exists or that the terminal really reads UTF-8:
  `bogus.UTF-8` counts, and a nonempty `LC_ALL=C` in front of a UTF-8 `LANG`
  does not.
- In a UTF-8 locale an isolated invalid raw byte in ordinary text, a byte
  from 80 to 9F that is not part of a UTF-8 character, is text in every mode,
  as it is on a terminal that reads UTF-8: it opens and ends no control. It
  is kept by default; `--sanitize` and `--strip-ansi` keep the ordinary text
  after it and write the byte itself as U+FFFD (see below). A
  byte from that range inside an ESC, CSI or string control that is already
  open belongs to that control and may be removed with it, and the usual
  buffering of a trailing token or of a character cut off at the end of a
  read still applies. In any other locale, or with none set, such a byte is
  the control an 8-bit terminal reads: a `90`, `98`, `9D`, `9E` or `9F` opens
  a string that runs to its terminator, and everything after an unterminated
  one is withheld.
- A terminal that reads 8-bit bytes behind a UTF-8 locale runs such a byte as
  a C1 control. There a raw `9D` opens an OSC string, an OSC 52 clipboard
  write included, and a raw `9B` opens a CSI; by default PrismTTY writes
  them as they came. `--sanitize` and `--strip-ansi` write them as U+FFFD,
  but a `9D` inside a character, such as the last byte of U+201D, still
  passes both (below). Keep the locale and the terminal in step.
- The answer does not change during a run. A program that takes the terminal
  out of UTF-8 with `ESC % @` or DEC private mode 42 and then sends raw C1
  bytes is still read as above: PrismTTY takes no color from a raw `9B`
  sequence and follows no screen switch in it, so on a terminal that honors
  the switch a color can be lost after a highlight, a switch to or from the
  alternate screen missed, and text the terminal holds in a raw string
  highlighted. `--sanitize` removes both switches, so the terminal stays in
  UTF-8. Without a UTF-8 locale a raw `9B` is read as the control an 8-bit
  terminal runs, and a color it sets is written back in the 7-bit form after
  a highlight. In a UTF-8 locale the color PrismTTY restores after a
  highlight is not taken from any sequence in the UTF-8 form `C2 9B`
  either, because terminals that read UTF-8 do not agree on running it.
  On one that runs it, a style such a sequence turns on is not restored
  after a highlight, and one it turns off, by a reset, a soft reset or a
  cursor restore, can come back there; its cursor save and restore
  (`C2 9B s`, `C2 9B u`) and its alternate-screen switches
  (`C2 9B ?1049h`, `C2 9B ?1049l`) are not followed either, so the color
  restored after them can be the wrong saved one. No rendition learned only
  from such a sequence is restored after a highlight, but a restore still
  writes live controls for the ordinary SGR state: for
  `ESC[34m C2 9B 39m failed plain` with `failed` highlighted, PrismTTY
  writes `ESC[34m` after the highlight where 1.5.3 wrote `ESC[39m`. The
  prompt-echo handling and the
  choice to close a highlight before a line end do read that form, so a
  style it may have set is ended after a prompt like any other. On a
  terminal that printed it, the off for a style that only such a sequence
  opened ends a style that is not there, which changes nothing; an off can
  also end a style an ordinary SGR set, as the removed reset would have.
- By default PrismTTY reads an ESC followed by a byte from 80 up as an ESC
  that ends before that byte. A terminal like xterm ignores an invalid byte
  there and still holds the ESC open, and output PrismTTY adds can then
  finish it. Two cases are known; 1.4.1 reaches both when the byte is FF, and
  in a UTF-8 locale a raw byte from 80 to 9F now reaches them too. A
  highlight in the text after `ESC`, such a byte and `]` ends the OSC string
  the terminal opened there, so `A ESC 9D ]52;c;QUJD error` without a
  terminator reaches it as an OSC 52 that ends at the highlight. An
  unfinished ESC at the end of the output is written as `^`, so
  `log ESC 9E ESC` ends as `log ESC 9E ^`, which such a terminal reads as the
  start of a PM string that can hide what is written after PrismTTY ends.
  `--sanitize` drops an ESC in front of a byte from 80 up, and so both.
- By default PrismTTY passes the escape sequences of the wrapped program
  through as they are, within limits. A string control (OSC, DCS, SOS, PM or
  APC) that is still open after 16 KiB is dropped from its introducer through
  its terminator, even when it does end later, so a large sixel or inline
  image does not reach the terminal. A run of cut-off controls, each one
  cancelled by the start of the next before it ends, such as `ESC [ 1 ;` over
  and over, is carried from one read to the next while it lasts; once that
  carry passes 16 KiB, in every mode, the run is dropped up to its last
  control, which is kept whole for the next read to end; a string control
  open there is dropped through its terminator instead, as above, so by
  default a short string right after such a run reaches the terminal or not
  depending on where a read ends. A terminal shows
  nothing for a cancelled control, but a C0 control inside one, such as a
  line feed after `ESC [`, is dropped with it, and so are the bytes of an
  unfinished character in the run. Text and complete controls in front of the
  run are not part of it and are not dropped with it, also when a character
  cut short stands between them and the run, as `C2` between `ESC O T` and
  `ESC ( E2 80` over and over, except outside a UTF-8 locale where they read
  as part of such a character (below); that character goes with the run or
  stays in front of it, depending on where reads end. A run that ends in a
  character a read cut off, so that no control is open at its end, is dropped
  whole, that character too, but not what stands in front of the run; in a
  UTF-8 locale a byte from 80 to BF that comes next then gets a `?` in front,
  as after a dropped string (below). Outside a UTF-8 locale a Latin-1 letter
  from C2 to F4 is read as the start of a character, as in UTF-8, which is a
  known limit: in such a run, at its end or right after a control in front of
  it, the letter is dropped with the run past the limit; a raw SS2 or SS3 in
  front of the run, with the byte from A0 to BF that it shifts, right after a
  letter from F1 to F4, can be dropped with it too, depending on what stands
  in front of the letter and where reads end. At the end of a read such a
  letter is held for the next read. When nothing else is held but a letter
  from `C3` to `F4` and a character in front of it that it shows to be whole,
  such as the first of two letters, with no control open and no string being
  dropped, they are written once the output has been quiet for 250 ms, or at
  once when they are the echo of keys just typed in an interactive session. A
  letter that ends a line the shell redraws, such as a recalled or completed
  command, is not matched to a key and waits for the 250 ms, a known limit.
  Input read from a regular file is never quiet, and there the letter waits
  for the next read. So does a lone `C2` everywhere: the filters read it with
  a byte from 80 to 9F after it as a C1 control in every locale, so the next
  read could make it part of a control that one read removes. The read after a
  letter written ahead is read with the letter in front, as if it had not been
  written, but a read can no longer take back a letter already on the screen:
  the letter stays, and the rest is written as one read writes it, where one
  read would drop the letter with a run past the limit. Only colors can differ
  otherwise: the letter is written without a highlight color and before any
  color change the next read makes in front of it, so a color that one read
  starts or ends in front of the letter, or keeps on over it, starts or ends
  after it, and after the bytes of the next read that make it a UTF-8
  character, so that no color comes inside a character on a terminal that
  reads UTF-8. A terminal that reads 8-bit bytes runs a byte from 80 to 9F in
  such a character as a C1 control, such as the `9D` of `E2 80 9D`, and there
  the color comes after that byte, inside the control, where one read writes
  it in front of the letter. When the output ends inside such a run,
  the default mode and `--sanitize` write every ESC still carried of it as
  `^`, not only that of the last control: written as they are, the controls
  in front of it would be finished by that `^`. A run that ends in an open
  string control is dropped whole there instead, and in the default mode so
  is a run that holds a string control the next control cancelled;
  `--sanitize` drops such a run through the last such string. The library's
  `StreamingHighlighter` drops a string control still open after 16 KiB,
  with what it still carries of such a run in front of it, and ends such a
  run as the default mode does, but it carries a run that holds no string
  control only up to 1 KiB: past that, it writes what it carries of the run
  as text, with `^` for each ESC and `^?` for each `C2 9B`. On a terminal
  PrismTTY also takes a program's colors out of a command echoed after a
  prompt, in every locale; in a UTF-8 locale a color that
  stands between a character cut short and a byte that could go on with it
  is kept, so taking colors out does not join the two into a character the
  program did not send. It keeps the colors of a line the program redraws in
  place, as a line editor such as zsh's does: a read that goes on with a line
  that so far looks like a prompt, or a prompt and a command, keeps its
  colors up to its first CR or LF when that part of it holds, before or after
  the colored text, a backspace or a CSI whose last byte is `D`, `P`, `X`,
  `@` or `A`, whatever that control does (these are the controls a line
  editor uses to move back, edit in place, or go up to the row a wrapped
  line goes on from); or when an earlier read held any of these since the
  last CR or LF or switch to or from the alternate screen. A line of a read
  that holds its own prompt keeps its colors in the same way when such a
  control follows the prompt on that line; one before the prompt, on that
  line or an earlier one, does not count. So does the first line of a read
  that ends a prompt an earlier read began, as `abc` then `% x`, or that is
  the first to show that what an earlier read wrote is a prompt, as `r1 %`
  then ` ab`, when such a control in that read follows the prompt; for that
  line a CSI in an earlier read does not count. A backspace, CR or LF
  inside an escape sequence is not counted as one for this, and a read that
  starts on the alternate screen or switches to it counts none of these
  controls for the reads after it. So one backspace byte keeps the
  program's colors until the next CR or LF or a switch to or from the
  alternate screen, wherever the cursor goes in between: a device that
  echoes a typed Backspace as BS SP BS keeps the colors it sends after that
  Backspace and before the next CR or LF, as without PrismTTY, also when
  its prompt, the echo and the Backspace come in one read (when that read
  also ends the line and holds no cursor move, that is no CSI whose last
  byte is one of `A` to `H` or `f`, the rules' own colors come on top, each
  ending on the program's color); a color it leaves on there stays on past
  the line end, and a color taken out before the Backspace stays out. A
  read cut inside a redraw, before the control that moves back, holds none
  of this. So when the color removal would act on the end of a read, after
  its last CR or LF, and more output already waits as the read ends,
  PrismTTY holds what it has not yet written, at most 4096 bytes and only
  when its controls change nothing when seen a second time, and judges it
  with that output as one read: a read cut inside a redraw may so keep its
  colors. Before any of this, PrismTTY carries a character or a control
  cut off at the end of a read into the next read, a control while it is
  at most 1 KiB long (a string control, 16 KiB), so a read cut inside a
  color control is judged without that control and can be held as a read
  cut just before it. Whether that output already
  waits depends on timing: when it does not, such a read is still taken as
  a command echoed after a prompt. In the same way a device's colored echo
  of a command may keep its color when the echo of a Backspace already
  waits after it, as when the two arrive in one read. What is held is
  written with a later read, or, as it is written when nothing waits after
  it, at the end of input or when the read loop draws held echo. So is a
  read that ends in what looks like a prompt and a typed command, which
  PrismTTY holds while more output waits, at most 512 bytes and on the same
  condition on its controls, to judge it with that output: drawn before
  that output, the color removal acts on it as on the same read with
  nothing waiting. A read that moves the cursor (a CSI whose last byte is
  one of `A` to `H` or `f`) and in which an earlier line already reads as
  a prompt and a command can keep the colors of the prompt lines after
  that line: `% ab`, CR LF, `r1# `, ESC[31m, `show` and ESC[1G in one read
  are written as they came.
  In a UTF-8 locale, when the byte right after a string
  dropped for its size, or after a run of cut-off controls dropped whole at
  the 16 KiB limit of the carry (above), is one from 80 to BF, which can
  only go on with a character, PrismTTY writes `?` in front of that byte:
  with the string or the run gone, that byte and a character cut short in
  front of the string or of the run would become
  one character the program did not send, `E2 80` and `AE` the
  right-to-left override U+202E, `C2` and `9D` the C1 control U+009D, which
  opens an OSC. The `?` is
  written whatever stands in front, since those bytes have often gone out
  with an earlier read, so after an image or a title over 16 KiB, 8-bit text
  such as Latin-1 starts with `?` when its first byte is one from 80 to BF.
  Under `--sanitize` and `--strip-ansi` that byte is then written as U+FFFD
  (below).
  Whether a string behind a run of cut-off
  controls is dropped with the run depends on where the reads fall, and so
  does this `?`. The library's `StreamingHighlighter` reads output as
  outside a UTF-8 locale and writes no such `?`, unless the program has
  called `prismtty::cli::run` in a UTF-8 locale, which sets the answer for
  the whole process. It replaces no bytes that are not UTF-8 in either
  case. When working against
  untrusted remote devices, `--sanitize` strips string-type
  escapes (window title, OSC 52 clipboard, DCS/SOS/PM/APC payloads) from
  program output while leaving colors and cursor control intact. That
  includes the title string of GNU screen and tmux, `ESC k title ESC \`,
  which only those two read as a string. If an ESC is followed by C0 controls
  and one of PrismTTY's reads ends after 1 KiB or more of them, before the
  byte that would introduce a string, `--sanitize` and `--strip-ansi` drop the
  ESC and show the introducer and the payload as text; with the ESC gone, the
  terminal runs no string control. A control that is not a string, such as a
  CSI, is not carried to the next read either once a read ends more than
  1 KiB (1024 bytes) after its first byte, not counting a character cut off
  by the end of the read, such as a last `C2`, which waits for the next read.
  In a UTF-8 locale `--sanitize` then writes what it has of the control as
  text, as the default mode does: `^` in place of each ESC and `^?` in place
  of each UTF-8 C1 control such as `C2 9B`, of that control and of the
  controls it cancelled. So the next read is text: `ESC [`, 1024 or more lone
  `C2` bytes at the end of a read and then `?42h` in the next do not switch
  mode 42; with 1023 the control is carried and removed whole. A lone `C2`
  counts toward the limit, though `--sanitize` drops it in a UTF-8 locale.
- `--sanitize` and `--strip-ansi` guard against string controls (OSC, DCS,
  SOS, PM, APC) for a terminal that reads UTF-8 in step with the locale. They
  do not remove every
  terminal control: `--sanitize` keeps CSI sequences such as colors and
  screen clears on purpose, as above, and both keep C0 controls such as BEL
  and line ends. In plain text, a UTF-8 character that is not itself a C1
  control passes both flags in any locale, even when one of its bytes is
  `90`, `98`, `9D`, `9E` or `9F`, and a terminal that reads 8-bit bytes
  instead reads that byte as a control: the last byte of U+201D (`E2 80 9D`)
  is `9D`, the start of an OSC string there. Outside a UTF-8 locale a
  character cut off at the end of the output (`F0 9D`) is passed as it is
  too; in one, both flags write it as U+FFFD. So on a terminal that reads
  8-bit bytes, whatever the locale, these flags do not keep every string
  control from reaching it. In a UTF-8 locale, when a filter processes the
  bytes it drops a `C2` that begins no character, so a removal cannot join a
  `C2` and a raw byte into a C1 control. With `--sanitize` that drop can put
  the bytes on both sides of the `C2` together: `ESC ( C2 0` is written as
  `ESC ( 0`, an escape that `--sanitize` also passes when it comes whole; in
  the inputs tried it formed no control that `--sanitize` removes. When it
  removes a control right
  after another character cut short and the byte after the control is one
  from 80 to BF, it writes `?` in front of that byte, also when the three
  come in different reads, so `E2 80`, a removed control and `AE` do not
  become the right-to-left override U+202E. In a UTF-8 locale both flags write
  the program's output as well-formed UTF-8: each byte that neither starts a
  character nor continues the one before it, and each cut-off start of a
  character (1 to 3 bytes), is written as one U+FFFD (`EF BF BD`), as the Rust
  standard library's lossy decoding does: `80 80 80` gives three. A rule that
  colors part of a cut-off start splits it: the bytes before the first split
  are written as one U+FFFD, and each byte after it as one more. That covers
  an overlong form such as `C0 9B`, a surrogate, a byte from 80 to BF that
  follows no lead byte, text in an 8-bit encoding such as Latin-1, and binary
  data; those bytes cannot be recovered from the output. No byte of
  well-formed UTF-8 is replaced, and the program's output holds no malformed
  sequence for a terminal whose decoder accepts them to read a control
  character out of. A character cut off at the end of one write is held, 3
  bytes at most: it is written whole once the next bytes complete it, and as
  U+FFFD once a byte that cannot complete it follows or the output ends. When
  reading the output fails, PrismTTY first writes what it holds, as at the
  end of the output, and then reports the error. When it stops before the end
  of the output because a signal ends it or because it cannot write, those
  held bytes can be lost. Outside a UTF-8 locale, for example
  with `LC_ALL=C`, both flags write bytes from A0 to FF in ordinary text as
  they came, so Latin-1 text keeps its characters; bytes from 80 to 9F are C1
  controls there, as described above, so neither flag keeps binary data whole
  in either locale. All of this holds for the program's output taken alone.
  `--local-echo` echoes typed input as it reads it, and these flags do not
  touch that echo. For a terminal that reads as the locale says, it echoes
  no C1 control. Outside a UTF-8 locale it skips each byte from 80 to 9F by
  itself and echoes the bytes after it as typed. In one it holds a `C2`
  until the next byte it echoes and skips the two when that byte is from 80
  to 9F, after a CSI (`C2 9B`) also the bytes from 20 to 3F that follow and
  one final byte from 40 to 7E, and after an SS3 (`C2 8F`) one final byte,
  as for `ESC [` and `ESC O`; a byte from 80 to 9F with no `C2` held is
  echoed as text. In both locales any other byte ends such a skip and is
  handled as typed, so Enter is always shown. It holds back no other cut
  character. UTF-8 text typed where the locale is not a UTF-8 one loses its
  bytes from 80 to 9F in the echo (U+00DC, `C3 9C`, is echoed as `C3`); the
  device still receives every byte. What is written apart
  from the program's output (that echo, the terminal's own echo of typed keys
  in stdin mode, warnings on stderr) can come at any place in the program's
  output; a U+FFFD that stands for a cut-off start at the end of one write
  appears with the program's next write. The library's `strip_ansi` and
  `strip_string_escapes` read the bytes as outside a UTF-8 locale, unless
  `prismtty::cli::run` was called in a UTF-8 locale, as above: they drop no
  lone `C2`, write no such `?` and replace no bytes. In a UTF-8 locale a `C2`
  cut off by the end of the output is written by the stream as U+FFFD, so no
  byte another program writes can complete it; `profiles test`, which filters
  its whole fixture at once, drops it.
- The filters work on the bytes of one PrismTTY process and promise nothing
  about what another process writes to the same terminal before or after it.
  Up to 1.6.9, on a terminal, an unfinished control at the end of input that
  followed prompt-like text reached the terminal as it came, with or without
  `--sanitize`, as the ESC after `user@host $ 9D X` in a UTF-8 locale, and
  whatever wrote to the terminal next, such as the shell's next prompt, could
  finish it, as an OSC 52 among others. Such a control is now dropped or
  written with `^`, as at the end of any other output.
- Live reload uses `prismtty-<uid>` in the system temporary directory, a name
  other local users can predict. When that directory is one others can write
  to, such as `/tmp` on Linux without `TMPDIR` or a shared directory named by
  `TMPDIR`, a user who creates the name first disables live reload for your
  sessions. The sessions' output is not affected, and each prints
  `prismtty: live reload disabled for this session` and the reason. Set
  `PRISMTTY_RUNTIME_DIR` or `TMPDIR` to a private directory to avoid it. The
  default temporary directory on macOS is per user, also with `TMPDIR` unset,
  and is not affected. A symbolic link is refused, and so is an existing
  directory named by `PRISMTTY_RUNTIME_DIR` that your group or other users
  can write to; on macOS that includes a
  directory whose access control list lets someone other than its owner add
  or delete entries in it, or change or delete the files created in it.
  PrismTTY sets its default directory, and one it creates, to mode 0700
  instead, and on macOS removes their allow entries.
  On macOS an existing directory whose list has an allow entry that reaches
  only its subdirectories is accepted, and a new `pids.d` in it carries that
  entry until PrismTTY removes it a few system calls later: in that moment an
  account the entry covers could create a name in `pids.d`. A file named
  after a running process makes `prismtty --reload` count one session too
  many. A directory named after a process id stays, and a session that gets
  that id runs without live reload, with the usual warning, until you remove
  the directory.
  Each session checks the
  runtime directory when it starts and keeps using the same directory while it
  exists, so renaming or replacing it, or `pids.d` in it, later cannot make
  PrismTTY delete or change files elsewhere. If the runtime directory is
  deleted, a running session detects that on a later output chunk, not at once.
  While the location cannot be used, it retries at most once per second and live
  reload is unavailable. Once the session can check and use a directory created
  in the same location, live reload can continue. A reload request that
  `--reload` wrote into the new directory before the session found it is normally
  taken when the session recovers. It can be missed because the session compares
  the request's time with a time it already recorded, either its own registration
  time or the time of the last request it acted on; a new directory on another
  file system, or a clock that was set back, can give the request an older time.
  Asking again after the session has recovered works as usual. A session notes
  the reload marker before it reads its config, and takes a request made after
  that. It misses a request made while it starts if the runtime directory did
  not exist yet, could not be used yet, or was replaced by another directory,
  and keeps the config it read until the next request. This is on purpose. Such
  a marker can be older than the session: one that a directory moved into
  place brings along, or, in a directory the session could not use yet, one
  that was already there when it started. Only the marker's time could tell,
  which a clock set back makes wrong. A marker in a directory
  that others could write to when the session looked is not trusted either:
  they could add, remove and rename the entries in it. On Linux,
  detection requires the removed open directory to report a link count of zero;
  a file system that keeps the count above zero is not covered. The check uses
  the directory named when the session starts:
  someone who can rename your directories in a parent of
  `PRISMTTY_RUNTIME_DIR` can still make a new session use another directory of
  yours, which then gets a `pids.d` and a `reload` file. If they put it there
  in the moment after PrismTTY created a directory that did not exist and
  before PrismTTY opened it, that directory is also set to mode 0700 and, on
  macOS, loses its allow entries.
