# Changelog

All notable changes to PrismTTY are documented here.

## Unreleased

### Release and QA

- A comment in the Juniper profile said that a number before `/` never used
  up the match limit of the interface rule as it was before 1.7.5. That holds
  for the first two numbers of `ge-0/0/0`. A last number or a unit with a `/`
  behind it (`ae1/`, `ge-0/0/1/`, `ae1.1/`) is refused by the rule, and it
  was given back one digit at a time like any other. The comment now says
  so. No product behavior changed.

## 1.7.7 - 2026-12-23

### Fixed

- The default prompt of a root bash is no longer taken for the prompt of a
  Cisco device. That prompt is the shell's name and version (`\s-\v\$ `), so
  a root shell shows `sh-3.2# ` or `bash-5.2# `, which has the shape of a Cisco
  prompt: a name and `#`. Since 0.2.1 a wrapped root bash was drawn in Cisco's
  colors: in most starts from its second prompt on, and since 1.7.6 from its
  first prompt in every start where no key comes before it. Now a prompt whose
  name is `sh-` or `bash-` and a version of two numbers (`sh-3.2#`,
  `bash-5.2#`, also with `>`) is the local shell's. It selects no vendor at the
  start of a session or later, and the session stays in the profile it has, as
  with the `bash-5.2$ ` of a user who is not root. A device reached from such a
  shell is found as from any other shell, and the shell's own lines are plain
  again when the connection closes; on 1.7.6 that whole session was in Cisco's
  colors. Piped input with no profile named changes the same way: a line such
  as `sh-3.2# show version` at its start no longer selects Cisco. The Aruba CX
  profile uses the same prompt rule and changes with it. Still taken for a
  device, as before: every other prompt of a name and `#` or `>`, such as
  `myhost# `, and a name of another form, such as `bash-5#`, `bash-5.2.21#` or
  `sh-3.2(config)#`. `-p generic` or `--no-auto-detect` avoids that.

## 1.7.6 - 2026-12-23

### Fixed

- Since 0.2.1, a wrapped interactive session could start in different colors
  from one run to the next although the program wrote the same bytes. PrismTTY
  looked for a device at first sight only in the first piece of output it read.
  A shell whose first write holds no text (bash writes a terminal mode before
  its prompt) could have its prompt in the first piece or in the second. In the
  first piece a prompt such as `router# ` was colored and its profile stayed
  for the session. In the second it was judged by the rule for a running
  session, which wants such a prompt twice: the first prompt stayed plain and
  the session began as `generic`. For bash that was so in most starts. Now the
  start of a wrapped session goes on after the first piece of output, until the
  first key you type or the first profile found, whichever comes first, over
  64 KiB of output at most. In that later output a prompt, of a device or of a
  shell, and a banner that names a system (`Cisco Nexus Operating System`)
  select at first sight as in the first piece, and the profile found is the one
  the session starts from and returns to. The hint words of a vendor's profile
  or of a user profile (their `detection` lists) do not select there: they
  count in the first piece of output only, as before, so that a word such as
  `ios` in the directory name of a local prompt gives the session no vendor. A
  local shell whose prompt holds such a word is now recognized as a local shell
  also when its prompt comes after the first piece of output. A word that names
  a system on its own is more than a hint: `junos`, `nx-os`, `pan-os` and the
  like select their vendor wherever they stand, also in a directory or host
  name of a local prompt, as before. To start in a profile whatever the output
  says, name it: `-p NAME`. What the terminal answers a program (a cursor
  position, its attributes, a color) and its focus changes do not count as
  keys. What this costs: a wrapped local shell whose own prompt looks like a
  device prompt and stands alone on its line, as bash writes it, starts in that
  vendor's colors at its first prompt, and the session returns to that vendor.
  The `sh-3.2# ` of a root shell is taken for Cisco in every start; before,
  most starts took it for Cisco from its second prompt on. zsh writes a mark
  before its prompt on the same line: there such a prompt is judged as before
  (`router# ` is plain at first and Cisco from the second prompt on).
  `-p generic` or `--no-auto-detect` avoids that. Also still so: the first
  profile found decides, so a login line that selects the local shell, read
  before a device prompt, leaves that prompt plain; and where a word of a
  `detection` list stands in the first piece of output in one start and not in
  the next, the two starts still differ. Unchanged: `--no-dynamic-profile`,
  `--profile`, `--no-auto-detect`, piped input (there the hint words count as
  before), and a session where a key comes before the first prompt (a password,
  typing ahead): that prompt is still judged by the rule for a running session.
  Both READMEs describe the start of a wrapped session.
- In a wrapped session, the line after a command line could be drawn
  without the colors of the rules when the command line ended in a control
  sequence that was cut short in front of its line feed, such as `ESC [ 3`
  and then the line feed, as binary data or a cut log line can leave it.
  The line feed is then inside the control. PrismTTY read line ends from
  text only, so when the prompt had been read on its own, with no output
  waiting after it, it took the next line for more of the typed command
  and passed it through as typed. A terminal runs a line feed inside a CSI
  or an escape sequence, so the command line now ends there and the next
  line is output: it gets the colors of the rules also when the prompt
  was read on its own or the command was typed, as it already did when
  the prompt, the command and the output came in one read. What you may
  notice: that line now has the colors of the rules and keeps the
  program's own, and when a read ends inside a word of it, the word is
  drawn once its rest has come, or 250 ms after the last read, and about
  half a second after it was read at the latest while more output keeps
  coming, as on every line of output. Before, such a part of a word was
  drawn at once, without colors. Four things remain: with a cursor move
  on the command line, the colors of the next line still depend on how
  the reads fall, as they do when the line ends in the text; a read that
  holds nothing in front of such a control but a cursor move ends no
  line, and neither does a read that starts with such a control when the
  control is a cursor move itself (the first letter of the next line ends
  it, and with one of `A` to `H` or with `f` it is one); a command line
  that was not typed, as in a replayed session, does not always end
  there: behind another such command line in the same read it ends only
  at a color or style sequence (SGR) that holds the line feed, where it
  ended before too; and a word of the next line that stops for longer
  than that wait is drawn in two parts and without colors, as on every
  line of output. Two things can be plain now that had the colors of the
  rules before. What follows such a command line is output now, and a
  read of output that holds a cursor move is written as it came, all of
  it. Before, such a read was still taken for the typed line and cut at
  its first line end, so the lines behind that could get their colors.
  They are plain now, as they are after a command line that ends in the
  text. The same holds for one more line: in a read after such a command
  line, a command line that was not typed, that stands behind another
  such control in its read and that ends in an SGR holding the line feed
  ended there before and does not now, so the line after it is plain
  when a read cuts it.
  A line feed in the text of a window title or of another string control
  ends no line, as before, and neither does a carriage return, a vertical
  tab or a form feed inside a control. This was seen under `--sanitize`,
  which drops a lone `C2` in front of such a prompt, and it happened
  without the flag too. Only colors and that wait change: no byte that
  `--sanitize` or `--strip-ansi` removes is kept.

### Documentation

- The README now names two limits. When stdin is not a terminal, a prompt
  that takes no notice of the end of input and reads on, such as the
  password prompt of `zip -e` or `unzip`, waits until the session is ended.
  And a file size limit of the caller (`ulimit -f`) that the output itself
  reaches, as in `ptty cmd > file`, ends the session, with or without
  `--trace-io`; until now only the 1.7.5 changelog said so. SECURITY.md now
  says of the trace file limit that one known case remains, not that one
  case remains.

### Release and QA

- Three tests of the Linux release script failed on a Mac under heavy load:
  each gave its shell script 20 seconds of real time for a run that takes
  about 2. A script that does not end is now found in two ways. One that
  goes on trying past the end of its window fails the test after 100 tries,
  which are counted and not timed. One that waits fails it after 300
  seconds. The test of a rule whose match starts in front of its search
  failed under such load as well: it gave PrismTTY 5 seconds for a run that
  takes less than one, and now gives it 20. New tests hold what the
  reviews of 1.7.5 left without one. On macOS, the end of input is not
  written to a session whose terminal takes no byte, and a failed write to
  the trace file prints its one warning while the session goes on. A `%TAG`
  at the start of a continued line of a value counts toward the limit of 64
  such lines, and a file over that limit is refused at a reload like any
  other bad file. A runtime directory that another program makes between
  PrismTTY's look and its own mkdir keeps its mode, and a session whose
  runtime directory was deleted and replaced by a link does not register
  behind the link. The local echo ends the skip of a CSI sequence at every
  byte that is not part of one. Five more lines hold that the Cisco, Juniper
  and Arista interface rules color a name only with the numbers that 1.7.4
  required. The comments of the Cisco, Juniper, PAN-OS and Versa rules now
  give the digit count of each case they name, with and without PCRE2's JIT
  compiler, and three comments in the code are corrected. No product
  behavior changed.
- CI now runs the test of a rule whose match starts in front of its search a
  second time on Linux, with the PCRE2 that the build carries (10.46).
  Without its fix that test fails only with a PCRE2 that reports such a
  match, and which one the system library of a runner is depends on its
  image. The step of the CI and release workflows that runs the node tests
  now ends after 20 minutes: the release script tests give each of their 16
  runs up to 300 seconds, so a script that hangs held that step for up to 80
  minutes.
- A job-control test could report that the wrapper did not stop when it
  had. On a developer Mac a security tool can continue a program moments
  after it stops, and a test that looked for the stop every few
  milliseconds then missed it: one failure in a full local test run. The
  eight tests that watch for such a stop now tell a stop that something
  else ended from no stop, unless the continue came within a fraction of a
  millisecond of the stop. Such a try is not judged and is made again, at
  most three times in all; the test of a stop that cannot be caught sends
  its stop again each time instead, within its five seconds. A test that
  expects a stop still passes only on a stop it saw, of the wrapper and of
  the wrapped shell itself. The four tests that expect no stop no longer
  pass when a stop of the wrapper or of its command was hidden that way:
  the command now reports a continue that reached it, and that fails the
  test whoever sent it. No product behavior changed.
- Three smaller test changes, from remarks of an earlier review. The
  terminal-hangup tests open their terminal the way the other tests do, so
  they no longer start again when another test held the terminal open. A new
  unit test fails every time when a wrapper in the background puts its saved
  terminal mode back on the terminal; the test of a termination in the
  background reaches that code only in some runs, when the termination is
  handled before the continue. The watch for a job that macOS started in
  the wrong process group knows the wrapper by the name of the binary under
  test, not by a fixed name. No product behavior changed.
- The tests of the local colors no longer fail when macOS leaves a program
  that bash 3.2 just started in the shell's process group: a session in
  which bash reports that failed start and which then fails is not judged
  and is run again, at most three times in all; a third such failure in a
  row is the verdict. No product behavior changed.

## 1.7.5 - 2026-12-22

### Security

- A config or profile file that defines a YAML anchor name twice is now
  refused, and so is one in which more than 64 lines start with `%TAG`.
  The limits that 1.3.0 set for YAML aliases did not hold once a name was
  defined twice and an anchor with a new name came after it: an alias of
  the first name then loaded the value of the new anchor, where PrismTTY
  had counted the value of the first. A file of 82 KB used 274 MB of memory,
  and more with more aliases in it, at each start, in `profiles validate`
  and in every running session at `--reload`. A rule could also load
  another value than the one its file shows. The error names the anchor,
  the line and the column: give the second anchor a name of its own. A
  file whose anchors each have their own name loads as before, and
  ChromaTerm refuses a name defined twice as well (seen with ChromaTerm
  0.10.7 and PyYAML 6.0.2), so a config that it reads is not affected.
  Each `%TAG` directive was compared with all those before it, and each
  tag was looked up through all of them, so a file under the 1 MiB read
  limit with 30,000 directives and 60,000 tags took 15 seconds of CPU for
  each load, and a running session stood still for that time at
  `--reload`. A 1 MiB file with 64 directives and as many tags as fit
  loads in 0.3 seconds. A config or profile needs no `%TAG` directive. The
  text `%TAG` inside a line, such as in a regex or a description, is not
  counted; a line of a value that starts with `%TAG` is.
- Since 0.2.3, a `PRISMTTY_RUNTIME_DIR` that ends in a slash or in `/.`,
  such as `/tmp/prismtty-me/`, followed a symbolic link at that name,
  although a link there is refused. Another local user who can create names
  in the parent directory, such as `/tmp` on macOS, could put a link there
  before your first session. In 1.7.4 a directory of yours that the link
  named then got a `pids.d` and a `reload` file. Regular files in a `pids.d`
  it already had were removed, unless their name was the number of a running
  process, and `prismtty --reload` replaced a `reload` file it already had.
  On macOS a link to a directory that did not exist, given with a final
  slash, made PrismTTY create that directory. 0.2.3 wrote `pids` and
  `reload` into the directory behind the link and set that directory to
  mode 0700. The value is now used without final slashes and `/.`, so such
  a link is refused like one without them: live reload is off for that
  session with the usual warning, `prismtty --reload` fails, and nothing
  behind the link is created or changed. A directory that is not a link
  works as before, with or without the slash, and a session and `prismtty
  --reload` reach each other with either spelling. You may notice that
  messages name the directory without the final slash. The default
  directory was not affected. Seen on macOS, and on Linux with a link the
  same user made. Another user's link was not tried on Linux. Its
  `fs.protected_symlinks` setting, which was on where this was tried,
  limits the following of another user's link in a sticky directory that
  everyone can write to, such as `/tmp`. Do not count on it here: other
  shared directories are not covered, and it was not checked for a value
  that ends in `/.`.
- 1.3.0 began to leave the mode of an existing `PRISMTTY_RUNTIME_DIR`
  alone and to refuse one that your group or other users can write to. Two
  cases were not treated that way: since 1.3.0 a value that goes through a
  name that does not exist and then `..`, such as
  `/home/me/missing/../shared`, and in 1.7.4 a directory that was put at
  the name in the moment after PrismTTY looked for it and before PrismTTY
  created it.
  PrismTTY took such a directory for one it had just made. It set it to
  mode 0700, on macOS removed its allow entries, and used it, even one that
  others could write to. Now a directory named by the variable is set to
  mode 0700 only when PrismTTY itself created it. One that is already at
  the name keeps its mode and its entries and is checked like any existing
  directory, so one that others can write to is refused. Still open: a
  directory that takes the place of the new one in the moment after
  PrismTTY created it and before PrismTTY opened it is set to mode 0700 as
  before. SECURITY.md says who can do that.
- Since 0.2.1, one rule in a config or profile file could make PrismTTY stop
  writing output and use a whole processor, and with most such rules take
  more and more memory (several hundred MB a second), until it was killed.
  This happened with a PCRE2 that reports such a match: 10.42 (the version
  of Ubuntu 24.04, and of the library macOS ships) and 10.46 were tried and
  do; 10.50 refuses the match itself, and the versions between were not
  tried. The Linux release archive loads the system's PCRE2, so it was
  affected on Ubuntu 24.04. It also happened with a build that carries its
  own copy of PCRE2 (10.46), which `cargo install` makes where the PCRE2
  library is not installed. The rule reaches `\K` inside a lookbehind
  through a group call, for example `(?<=(?1))|(?!)(\Ka)`. Such a PCRE2
  then reports a match that starts in front of where its search started, and
  PrismTTY searched again from the end of that match, which is the same
  place, without end. `profiles validate` accepts such a rule, so a profile
  or config file from someone else could do this. PrismTTY now stops the
  rule at the first such match and names it once, as for any match error:
  `rule '...' stopped after a bounded regex match error: \K in a lookaround
  put the start of a match in front of its search`. The text is still
  written, and the other rules still color it. PCRE2 10.50 refuses such a
  match itself, and PrismTTY already stopped the rule there with the same
  kind of notice. With a PCRE2 that reports such matches, a rule whose match
  in front of its search also takes text, for example
  `(?<=(?1)).|(?!)(\K.)`, never looped and colored its matches. It is now
  stopped at the first such match with the notice, as PCRE2 10.50 does by
  itself. The fix in 1.3.0 for a match "with its start after its end"
  covered that case only.

### Fixed

- Since 0.2.1, `--trace-io` could end the session it recorded. When the
  trace file grew to the file size limit of the caller (`ulimit -f`), the
  system refused the write and sent SIGXFSZ. A wrapped session then ended
  with status 153 and no message, and the wrapped command with it, at a
  moment that the device or program whose output was traced could choose.
  The same limit without `--trace-io` did not end the session. The trace
  now ends at the smaller of 64 MiB and that limit, with the line
  `---- trace truncated at N bytes ----` last where it fits, and the session
  goes on. A limit that the output itself reaches, as in `ptty cmd > file`,
  ends the session as before. One case remains and SECURITY.md states it:
  the trace file grows from another writer in the moment between PrismTTY's
  count and its write, for example a second session that could not lock the
  file.
  Also, a write to the trace file that failed, for example on a full disk,
  was ignored and the next line was written all the same, so a trace could
  hold a cut line with a later line joined to it. PrismTTY now prints one
  warning, `prismtty: tracing stopped; cannot write to trace file FILE: ...`,
  and writes nothing more to the trace; the session goes on. The
  `--trace-io` help names the limit; both READMEs and SECURITY.md also name
  the warning.
- Since 1.2.0, a stop signal could freeze a wrapped session for good.
  PrismTTY takes SIGTSTP, SIGTTIN and SIGTTOU by stopping its command and
  itself. When nothing in its session could continue it, it stayed stopped
  until someone sent SIGCONT from another terminal. That is the case when a
  terminal window, tmux, ssh or a container starts PrismTTY directly, or a
  script that leads the session runs it. It took `kill -TSTP`, or Ctrl-Z
  when PrismTTY's stdin is not a terminal (`ptty make < /dev/null`), because
  the terminal then stays in its normal mode. A program run there without
  PrismTTY is not stopped. PrismTTY now discards these signals when it is in
  the process group of its session's leader and not in the background of its
  controlling terminal: it leaves the terminal alone, the command keeps
  running and the session goes on. You may notice that Ctrl-Z or
  `kill -TSTP` does nothing there. For a job of a shell with job control
  nothing changes: a stop, `fg` and `bg` work as before. In the background
  of its controlling terminal PrismTTY also stops as before, even in the
  leader's process group; the bash of macOS runs a process substitution
  inside a pipeline there (`cat <(ptty cmd) | cat`). It stops as before on
  Linux, too, in a PID namespace that the session's leader is outside of.
  Two limits remain. If the shell that started PrismTTY as a job dies and
  PrismTTY lives on, a stop signal still stops PrismTTY and its command
  until something sends SIGCONT. And on macOS the handler that stays after a
  session (see 1.6.6) makes no exception: a stop signal that arrives as the
  session ends can still stop PrismTTY until something sends SIGCONT.
- Output that arrives in many small pieces with a line end in each could
  keep a processor core busy while PrismTTY was still looking for the device
  type. Until a profile other than `generic` is selected, PrismTTY keeps up
  to 64 KiB of the output and searches all of it again for a banner or a
  prompt. Since 1.3.0 it did so at every read that held a line end or ended
  in `#`, `>`, `$` or `%`, and every 4 KiB; before 1.3.0, at every read. So
  the work grew with the square of the output: 64 KiB sent as one line end
  per write, 3 ms apart, cost 122 to 163 s of processor time in two
  measurements, where the same input with `--profile generic` cost 2 to
  3 s. A device, or any program whose output PrismTTY reads, chooses how
  its output is cut up. This applied to piped input (`cmd | prismtty`), to
  a wrapped command with `--no-dynamic-profile`, and to a wrapped command
  whose input is not a terminal. The default interactive session was not
  affected, and memory did not grow. These searches now have a budget of
  32 MiB of searched output in one run. Until it is used up nothing
  changes, and ordinary output does not use it up: 64 KiB in 80-byte lines,
  one line per read, needs 27 MB. After that PrismTTY searches only after
  each 4 KiB of new output, at output that ends like a prompt (in `#`, `>`,
  `$` or `%`) when 512 bytes or more came since the last search, when the
  64 KiB are full, and at the end of the input. A line end no longer starts
  a search then. The same input now costs 6 s. What a user may notice: in
  output of short lines that arrive one at a time (lines of 20 bytes use
  the budget up after about 36 KiB), a device that shows itself only after
  that is recognized at its prompt as before, except when the prompt comes
  less than 512 bytes after a search. Then a device whose prompt line still
  shows it after a command is typed (a Cisco, Junos or FortiOS prompt does)
  is recognized within 4 KiB of output. A Unix host that is known by its
  shell prompt alone is recognized at the next prompt that comes 512 bytes
  or more after a search; when no such prompt comes before the 64 KiB are
  full, it keeps the `generic` profile for that run. A banner that no
  prompt follows is recognized up to 4 KiB of output later than before.
- Since 0.2.1, `--local-echo` showed nothing of what was typed or pasted
  after `ESC [` until the next byte from 40 to 7E, a letter for example.
  Enter, digits, punctuation and spaces in between went to the device and
  were not shown. Since 1.7.4 the same held after `C2 9B` in a UTF-8
  locale. A paste of `date`, Enter, `ESC [`, three Enters,
  `12345 67890 !!`, Enter, `mdate`, Enter showed `date` twice and nothing
  else, while the device read every line. The echo now stops skipping at
  the first byte that cannot be part of such a key sequence: a control
  such as Enter, DEL, or a byte from 80 up. That byte is echoed as it is
  outside a sequence, so Enter is always shown, and so is the text after
  it. The echo of a key sequence that holds only bytes from 20 to 7E after
  its ESC (or after `C2 9B` in a UTF-8 locale) is unchanged; arrow and
  function keys are such sequences. What you may notice: after a stray
  `ESC [`, Enter and the text after it now appear. Less than on 1.7.4 can
  appear where the old skip swallowed the start of another sequence: it is
  now a sequence of its own and is skipped in turn, so
  `ESC [ ; ESC [ ; > 8` showed `;>8` and now shows nothing. In a UTF-8
  locale the same holds for a `C2` and a byte from 80 to 9F, which now make
  a C1 control. Digits, punctuation and spaces right after `ESC [` (bytes
  from 20 to 3F) and the one byte from 40 to 7E that ends the sequence are
  still not shown.
- A wrapped command could wait forever at a prompt when stdin was not a
  terminal, as in a cron job, a CI job or `ptty cmd </dev/null`. No keys
  are forwarded then. Since 1.3.0 the command got the end of input on its
  terminal once, before it started; before 1.3.0 it got none. A prompt that
  flushes the terminal's input before it reads, as password prompts do,
  threw that one away and then waited for a key that could not come. So did
  the second prompt of a command that asks twice. On Linux and macOS the
  command now gets the end of input each time it reads its terminal, also
  after a flush, so the prompt ends and the command can go on or fail. What
  you may notice, where the command used to hang: a prompt that accepts an
  empty answer goes on with it, so a default is taken, and a new passphrase
  or password is set empty. A prompt that asks again on an empty answer
  gets an empty answer each time; one that never gives up asks without end
  and fills the output, until the session is ended. A program that reads
  single keys in raw mode cannot be given the end of input. One that stays
  in raw mode, such as a pager, still waits until the session is ended. One
  that switches to raw mode for each key, such as `read -n 1` in bash, can
  read a stray control character (Ctrl-D on macOS) at each such read
  instead of waiting. On macOS, leaving raw mode can put a `^D` into the
  output: when the program reads its terminal soon after, as before, and
  rarely when it does not. A session with a terminal on stdin is unchanged.
- Ten built-in rules no longer stop on one line with a very long number or a
  very long IPv6 zone: the IPv6 address rule of the generic profile, the
  interface rules of the cisco, juniper, fortinet, arista, palo-alto,
  arubacx and versa profiles, the palo-alto profile's PAN-OS terms rule and
  the versa profile's Versa object rule. Since 1.2.0, an interface name with
  a very long number, or an IPv6 address with a very long zone, used up the
  rule's match limit when the whole line reached the rule at once: `Gi`,
  50,000 digits and a dot, for example, or a zone of 25,000 letters with a
  colon after it. It took a line of 16,650 bytes or more for the IPv6
  address rule and of 20,003 to 50,007 bytes or more for the others,
  depending on the rule and on whether PCRE2 runs with its JIT compiler. A
  session was not affected: the most it hands a rule of one number or zone
  at once is 16,380 bytes, and the shortest zone that stopped a rule has
  16,635 letters. `prismtty profiles test` hands over up to 64 KiB, and a
  program that uses the library can hand over more than a session does.
  There the rule was switched off, its later matches lost their color, and
  `profiles test` printed `rule 'Cisco interface' stopped after a bounded
  regex match error` and failed. These rules now take a number, or a part of
  a zone, in one step. A number before a `/` is written the same way, though
  no line stopped a rule through one: PCRE2 took it in one step by itself
  (measured with PCRE2 10.42 and 10.50). What the rules match is unchanged:
  the 1.7.4 rules and the new ones gave the same output, byte for byte, for
  every file in the repository, for 3,000,000 random lines made of the
  rules' own words, and for 14,927 lines of 8,697 to 65,536 bytes wherever
  1.7.4 did not stop a rule, with PCRE2 10.50 with and without its JIT
  compiler and with PCRE2 10.42 without it. The fortinet interface rule can
  still be stopped in `profiles test`, as in 1.7.4, when PCRE2 runs with its
  JIT compiler: by one line of 50,006 bytes or more in which the name after
  `ssl.` has 50,001 or more characters and ends in 50,000 or more dots or
  hyphens; that name is left as it was, because the rule finds its end by
  giving dots and hyphens back. The 14,927 lines try every run without an
  upper limit in every built-in rule, and none of them stops another rule.
  The pattern text grows by 2 bytes for the generic profile and so for every
  profile, and in all by 5 bytes for cisco, 7 for fortinet, 8 for juniper
  and for arista, 9 for arubacx, 10 for palo-alto and 11 for versa, which
  counts toward the 262,144-byte limit shared with your own rules.
- The last word of what a program had written so far stayed hidden for as
  long as more output kept coming less than 250 ms apart. PrismTTY holds
  back a word that ends a read, so that it is colored as one with its rest,
  and draws it after 250 ms of quiet output; output that keeps coming is
  never quiet. `Copying` followed by one dot every 200 ms showed nothing
  until the dots ended (8.5 seconds for 40 of them; the 512-byte limit comes
  after 104 seconds), through a pipe, on a terminal and for a wrapped
  command; with a dot every 20 ms, nothing for 12.5 to 13.7 seconds, until
  512 bytes had come. A word in front of a control that had not ended, such
  as `Username` and then a window title that keeps coming, stayed hidden
  with no limit: for all 30 seconds of the run that measured it. A held word
  is now also drawn by the first read that comes 250 ms or more after it was
  held, so it stays hidden for about half a second at most: over several
  runs of each, 0.42 to 0.47 seconds in the first case, 0.28 to 0.49 in the
  second and 0.26 to 0.30 in the third. This holds for output that
  arrives live (through a pipe, on a terminal or from a wrapped command); a
  file is read to its end without it, and is colored as before. What you may
  notice: a word that takes longer than 250 ms to arrive, one letter or one
  dot at a time, can be drawn in pieces, and each piece is colored by
  itself, so it can lose its color or get a wrong one, as a word that the
  output pauses in already could. A word cut by two reads less than 250 ms
  apart is still colored whole. No byte of text or of a control is added,
  dropped or reordered; only color sequences differ. Every version up to
  1.7.4 has the bug (1.7.4 measured, 0.2.1 read from its code).
- When reading the output failed, PrismTTY ended without writing what it had
  already read and was holding back: the last word of the output, or a
  character or a control that the last read had cut. With input from a
  terminal that PrismTTY was no longer allowed to read, `held tail 10.0.`
  came out as `held tail `. It now writes what it holds first, as it does at
  the end of the output, with no color left on, and then reports the same
  error with exit status 1 as before, once that write has gone through: a
  background writer on a terminal with `tostop` set is stopped by the write,
  as any program is. The `--benchmark` report is still not printed for such
  a run. A signal that ends PrismTTY can still lose held bytes. Every version
  up to 1.7.4 has the bug (1.7.4 measured, 0.2.1 read from its code).

### Documentation

- README.md now carries the warning that README.crates.md and the `--help`
  text already had: do not use `--local-echo` at hidden prompts, because it
  echoes the secrets typed there.
- SECURITY.md now names a limit of the runtime directory on macOS. When an
  existing `PRISMTTY_RUNTIME_DIR` has an access control list entry that
  reaches only its subdirectories, a new `pids.d` carries that entry until
  PrismTTY removes it a few system calls later. In that moment an account
  the entry covers could create a name in `pids.d`. A file named after a
  running process makes `prismtty --reload` count one session too many. A
  directory named after a process id stays, and a session that gets that
  id runs without live reload, with the usual warning, until you remove
  the directory.
- SECURITY.md, README.md and README.crates.md now say two more things about
  `--local-echo`. Its echo is written to standard output, so with output
  redirected to a file or a pipe the typed keys, secrets included, are
  saved there. And the echo is an approximation and no record of what the
  device received: BS and DEL are always shown as erase and Enter (CR or
  LF) as a line break, other control keys are not shown, after `ESC [` the
  bytes from 20 to 3F and one final byte from 40 to 7E are not shown, and
  when a byte from 40 to 7E follows `ESC O`, neither the `O` nor that byte
  is shown.
- README.md and README.crates.md said that highlighting pauses on the
  alternate screen "when PrismTTY reads a file or a pipe". The pause depends
  on where the output goes: in stdin mode it applies when the output goes to
  a file or a pipe, and with the output on a terminal highlighting goes on.
  Both now say so. No behavior changed.

### Release and QA

- Five job-control tests failed now and then on a loaded Mac, in 1 to 6 of
  100 runs of the test binary: macOS can strand the start of a job, so that
  the wrapper runs in the shell's own process group and ends with an I/O
  error. Such a test now starts again on a new terminal, at most three
  times, and only when the race left its own sign: the shell's line "Cannot
  set tty process group", or the wrapper seen in the shell's process group.
  It says so each time, and after three it fails. The terminal-hangup tests
  now check that the hangup can arrive before they wait for it. No product
  behavior changed.
- Two tests that 1.7.4 already holds and its section does not list: one
  pins that a session blocked on output removes its pid file before it ends
  from SIGTERM or SIGHUP, the other pins the address color in a stream test.
  No product behavior changed.
- New tests hold the stop-signal rule: three for a session leader on its
  terminal, one without a terminal, one for the background of the terminal.
  Two job-control tests and two test probes now start PrismTTY in a process
  group of its own, as a shell starts a job; as a session leader its stop is
  discarded now.

## 1.7.4 - 2026-12-18

### Fixed

- Since 0.2.1, `--local-echo` echoed a C1 control in typed or pasted text to
  the terminal: in a UTF-8 locale `C2 80` to `C2 9F`, such as the CSI
  `C2 9B`, and outside one, for example with `LC_ALL=C`, a byte from 80 to
  9F. On a terminal that acts on C1 controls, a pasted `C2 9B 31 6D` could
  turn its text red, and a `C2 9D` could leave an OSC string open. The echo
  now skips them. In a UTF-8 locale what follows is handled as for the 7-bit
  forms: a CSI through its final byte, an SS3 with one final byte, any
  other only the control itself; and a `C2` waits for the next byte that is
  echoed, also when it comes in a later read, and is echoed in front of it
  unless the two make a C1 control. Outside a UTF-8 locale each byte from
  80 to 9F is skipped by itself, and the bytes after it are echoed as
  typed. Text, Latin-1 letters outside a UTF-8 locale, Backspace, Enter and
  the 7-bit keys are echoed as before. One thing is lost: outside a UTF-8
  locale, UTF-8 text typed on a terminal that reads UTF-8 is echoed without
  its bytes from 80 to 9F (U+00DC, `C3 9C`, is echoed as `C3`). The device
  still receives every byte, and a UTF-8 locale keeps the echo whole.

### Documentation

- SECURITY.md now says how a message repeats text from a config or profile
  file (a value longer than 203 characters is cut to its first and last 100,
  and control characters are written as escapes) and names a limit: spaces
  are kept, so a rule description padded with spaces can wrap a line of the
  `--benchmark` report and make a screen row begin with text of its choice.
  No control byte is involved.

## 1.7.3 - 2026-12-16

### Fixed

- Since 1.6.9, on Linux, a Rust stack overflow in a session that puts the
  terminal in raw mode could end PrismTTY by SIGSEGV instead of SIGABRT,
  after the terminal was restored and Rust had printed its report. PrismTTY
  also handles SIGABRT there, so the SIGABRT that Rust's report ends with
  needed a second signal frame on the thread's alternate signal stack,
  below the stack fault's; where it did not fit, the kernel ended the
  process by SIGSEGV. Every processor tried without this fix has a range of
  alternate stack sizes where this happens; the standard library's own size
  of 8192 bytes on x86-64 lies inside it on processors with AT_MINSIGSTKSZ
  3632 (seen on two GitHub runner types, with glibc 2.39), and there the
  unit test `rust_stack_overflow_reports_and_restores_the_terminal` failed.
  PrismTTY now gives SIGABRT back its default action on that path before
  it calls Rust's handler, so the process ends by SIGABRT. That gives up a
  second try at the terminal restore that PrismTTY's SIGABRT handler made.
  Sessions that do not use raw mode do not handle SIGABRT and are
  unchanged, and so is macOS. A new Linux unit test checks the end over a
  range of alternate stack sizes.
- Outside a UTF-8 locale, for example with `LC_ALL=C`, a byte from `C2` to
  `F4` that ended a read was held as the start of a UTF-8 character until
  more output came. There such a byte is a letter, such as the Latin-1 `E9`
  at the end of a prompt, so a program's last letter showed late and the
  echo of a typed accented letter showed one key late. When nothing else
  is held, a byte from `C3` to `F4` is now written once the output has been
  quiet for 250 ms, or at once when it is the echo of a key just typed;
  `ab E9 E9` shows both letters. The bytes after it are read as before, so
  the output is that of one read of the same bytes, with two differences:
  the letter stays where one read drops it with a run of cut-off controls
  past the 16 KiB carry limit, and a color that one read starts or ends in
  front of the letter can start or end after it. A lone `C2` still waits
  for the next read, because the next read can make it part of a control;
  a letter that ends a recalled or completed command line is not matched
  to a key and waits for the 250 ms; input read from a regular file is
  never quiet, and there the letter waits for the next read. A UTF-8
  locale is unchanged. By measurement on macOS, the echo of a typed letter
  was late since 1.0.12 and a program's last letter on a terminal since
  1.0.10; on a pipe it was late in every version run, 1.0.7 the oldest.
  The fix was run on macOS and on Linux.

## 1.7.2 - 2026-12-15

### Security

- Since 1.3.11, `--sanitize`, `--strip-ansi` and the default mode, in a
  UTF-8 locale, could write a character the program never sent. A run of
  cut-off controls, each one cancelled by the start of the next, such as
  `ESC ( E2 80` over and over, that ends in a character a read cut off is
  dropped whole once it passes the 16 KiB limit of the carry, that
  character with it. The drop was not remembered, so the first byte of the
  next read followed what was written before the run. With a character cut
  short in front of the run, a byte from 80 to BF there made one character
  with it: `x E2 80`, 4096 such controls and `C2`, then `AE y` in a later
  read, gave the right-to-left override U+202E in every mode; `x C2`, 4096
  such controls and `E2 80`, then `9D 0;T BEL`, gave U+009D, which opens an
  OSC, without a flag. Under `--sanitize` and `--strip-ansi` no such input
  that was tried gave a control (200 inputs). In 1.3.0 and 1.3.10 the text
  in front of such a run was dropped with it, so nothing was left to join.
  Only a device or program that sends such output on purpose reaches this.
  Now PrismTTY writes `?` in front of such a byte, as it has since 1.6.11
  after a string control dropped for its size, also when that byte comes
  with a later read: the first input gives `x`, U+FFFD, `?`, U+FFFD and `y`
  with `--sanitize` or `--strip-ansi`, and `x E2 80 ? AE y` without a flag.
  A character that a read cut at the end of such a run now shows as `?` and
  the rest of it as lone bytes (each U+FFFD with `--sanitize` or
  `--strip-ansi`). Outside a UTF-8 locale, and when the carry stays
  under 16 KiB, the output is unchanged. Versions 1.3.11, 1.3.12, 1.3.17,
  1.4.0, 1.5.0, 1.6.0, 1.6.9, 1.7.0 and 1.7.1 have the bug; 1.3.0 and
  1.3.10 do not, nor does 1.0.7, which drops nothing there (measured); the
  others were not run. The effect on a real terminal was not run.

### Fixed

- Since 1.3.0 at least, a complete control right in front of a run of
  cut-off controls was dropped with the run, in every mode and locale, when
  a character cut short stood between them and the run's carry passed
  16 KiB: `a ESC O T C2`, then `ESC ( E2 80` 5000 times, then `z LF` in a
  later read lost `ESC O T` (the `T` with `--strip-ansi`). A color (SGR),
  an erase (ED), a window title (OSC, ended by BEL or ST), `ESC N T` and
  `C2 8F T` in that place were lost the same way, also when the run ended
  in a character a read cut off and was dropped whole. Now the cut-off
  character goes with the run and the control is written: that input gives
  `a ESC O T ESC ( E2 80 z LF` without a flag, `a ESC O T ESC (`, U+FFFD,
  `z LF` with `--sanitize` in a UTF-8 locale, and `aT`, U+FFFD, `z LF` with
  `--strip-ansi` (`aT E2 z LF` in the C locale). With no highlighting rule
  in play, text in front of such a run, a control that the run cancels or
  that the cut-off character ends, and runs whose carry stays under 16 KiB
  give the same output as before; with a rule, the same bytes of the
  program are written, and a color code can stand at a different place
  next to such a control, since the read is now split behind it. Only a
  device or program that sends such output on purpose reaches this. Outside
  a UTF-8 locale two limits remain, which `SECURITY.md` now states: a
  Latin-1 letter from C2 to F4 right after such a control is read as a
  cut-off character and goes with the run, and a raw SS2 or SS3 (`8E`,
  `8F`) with the byte from A0 to BF that it shifts, right after a letter
  from F1 to F4, can be dropped with the run, depending on what stands in
  front of the letter and where reads end. Without a flag in a UTF-8
  locale, 1.3.0 and 1.3.10 wrote only `z LF` for that input, the `a` lost
  too; 1.3.11, 1.3.17, 1.4.0, 1.5.0, 1.6.0 and 1.6.9 wrote `a z LF`; 1.7.0
  and 1.7.1 wrote `a ESC ( E2 80 z LF`; 1.0.7 wrote all of it (measured).
  The others were not run.

### Release and QA

- The two Dependabot workflows pause while a release pull request is open,
  and the rebase workflow leaves a pull request alone that has a newer
  `@dependabot rebase` comment. Anyone could open a pull request with a
  release title, or write that comment, and so pause them. They now count
  only a release pull request that the repository's owner opened, among up
  to 1,000 open pull requests, and only such a comment from someone with
  push access. A first change tested whether the pull request came from a
  fork, which was not enough: anyone who can read the repository can open a
  pull request between two of its branches. No product behavior changed.

## 1.7.1 - 2026-12-15

### Security

- Since 1.6.0, `--sanitize` in a UTF-8 locale could write a switch of DEC
  private mode 42 (DECNRCM), which it promises to remove. Output with
  `ESC [` or `C2 9B`, then 1 KiB or more of lone `C2` bytes at the end of a
  read, and then `?42h`, `?42l` or `?42r` in a later read reached the
  terminal as that switch, in the form it was sent (`ESC [ ? 4 2 h`,
  `C2 9B ? 4 2 l` and so on): a control other than a string that a read
  leaves open more than 1 KiB (1024 bytes) after its first byte is not
  carried to the next read, apart from a character cut off at the end,
  such as a last `C2`;
  `--sanitize` dropped the `C2` bytes and wrote the introducer alone, and
  the next read finished it. Other bytes could stand among the `C2` bytes,
  and the read could end inside the parameters (`ESC [ ? 4`, the `C2`
  bytes, then `2h`). The rest comes in a later read when the output pauses
  there or when it is longer than one 8 KiB read. On xterm, which leaves
  UTF-8 on that switch, a byte of a later character such as U+201D could
  then open an OSC. Only a device or program that sends such output on
  purpose reaches this. Now `--sanitize` writes such a control as text,
  with `^` for each ESC and `^?` for each UTF-8 C1 control such as
  `C2 9B`, of it and of the controls it cancelled, as it already did when
  other bytes took a control past that limit, and the next read is text:
  `ESC [`, 1100 lone `C2` bytes and then `?42h` give `^[?42h`. A color
  after such a control is shown as text too (`^[31m`), where it was run
  before. Outside a UTF-8 locale, with `--strip-ansi` and without a flag
  the output is unchanged. The effect on a real terminal was not run.

### Release and QA

- When files failed to download in the Linux archive step, apt could print
  "Tried to start delayed item ..., but failed" hundreds of thousands of
  times: 701,281 lines of the 1.6.14 release run's 137 MB log. apt 2.4, in
  the build image, can do that when a file that was retried before comes
  back to the front of its queue while ten other files are handed to its
  https method; in that run, a file whose retries ran out and that was tried
  once more at the same URL, which the other pocket also lists. apt no
  longer stops at ten files handed to its https method, so the method may
  send 11 requests at once where it sent at most 10. apt's retries, their
  delays and the time limits are unchanged. No product behavior changed.
- Four tests now cover the U+FFFD that 1.7.0 writes at the end of the
  output: the stream returns the error of that write, `profiles test`
  writes it before its flush, the stream writes it before the rule
  messages, and the stream's last flush is made and its error returned.
  Before, a build with any of these wrong passed every test. No product
  behavior changed.
- Three unit tests of the stream from 1.6.14 failed now and then on a
  loaded Mac (3 of 12 runs of the unit tests at a load average of 50 to
  100). A command that another test started at the same moment held a copy
  of the write end of the tests' pipe until its exec, so the pipe the test
  had closed did not read as closed, and the stream rightly drew the held
  line one write early. The tests' helper now polls the pipe after the
  last read and makes the run again on a new pipe when another process
  still holds the write end. Under child stress the tests failed 346 times
  in 2,000 runs before and 0 times after. No product behavior changed.
- More tests were corrected; no product behavior changed.
  `a_line_held_for_a_closed_source_is_drawn_at_the_end_of_input` passed on
  a build that drew a line held for the end of input as program output, as
  before 1.6.14, because its line held nothing such a build draws
  differently; the line now holds a command with an address and is
  compared with the bytes written when nothing waits (the hold happens on
  macOS). The Linux unit test
  `child_exit_reader_ends_at_a_hangup_alone_without_reading` waited with
  no limit when a command that another test started held a copy of its
  terminal's slave; it now asks the master for the hangup first and opens
  a new terminal pair when another process holds the slave. The three
  terminal-hangup tests and the two tests that run with few descriptors to
  spare, in `tests/pty_signals.rs`, could fail on a loaded machine when
  such a command kept a copy of a terminal master or of a pipe end made
  without the close-on-exec flag; those copies are now close-on-exec, and
  for the hangup tests a gap of about 1 ms in the PTY library's own open
  remains. Four tests failed under a umask of 002, the default for a user
  on Ubuntu: they made the runtime directory with a mode taken from the
  umask, and PrismTTY refuses a runtime directory that the group can write
  to; they now make it private.

## 1.7.0 - 2026-12-11

### Changed

- In a UTF-8 locale, `--sanitize` and `--strip-ansi` now write a program's
  output, and the fixture of `profiles test`, only as well-formed UTF-8
  (what `--local-echo` echoes of typed input is not changed). Each byte that
  neither starts a character nor continues the one before it, and each
  cut-off start of a character (1 to 3 bytes), is written as one U+FFFD
  (`EF BF BD`), as the Rust standard library's lossy decoding does:
  `80 80 80` gives three. A rule that colors part of a cut-off start splits
  it: the bytes before the first split are written as one U+FFFD, and each
  byte after it as one more. This covers overlong forms such as `C0 9B`,
  surrogates, a byte from 80 to BF that follows no lead byte (a raw `9B` or
  `9D` included, which 1.6.0 to 1.6.14 kept as text), and bytes that are not
  UTF-8 at all, such as Latin-1 text and binary data. Before, both flags
  passed these bytes as they came: `x C0 9B ]52;c;QUJD BEL y` was written
  unchanged and is now `x`, two U+FFFD, `]52;c;QUJD BEL y`. The replaced
  bytes cannot be recovered from the output. To keep Latin-1 text, whose
  characters are bytes from A0 to FF, run with a locale that is not UTF-8,
  for example `LC_ALL=C`; bytes from 80 to 9F are C1 controls there, as in
  1.6.14, so neither flag keeps binary data whole in either locale. A
  character cut off at the end of the output, such as `F0 9D`, is now
  written as one U+FFFD. A character cut off at the end of one write is
  held, three bytes at most: it is written whole once the next bytes
  complete it, and as U+FFFD once a byte that cannot complete it follows.
  The lone `C2` that the filters drop and the `?` they write after a removal
  are unchanged; a byte from 80 to BF after such a `?` is now U+FFFD.
  Neither flag replaces a byte of well-formed UTF-8. Without either flag, or
  outside a UTF-8 locale, nothing changes. The library's `strip_ansi` and
  `strip_string_escapes` replace no bytes. SECURITY.md said that such
  sequences pass both flags as they are, and both READMEs that the flags let
  raw C1 controls through; they now state the new property.

### Fixed

- On a terminal, in a UTF-8 locale, a read whose command echoed after a
  prompt holds many device colors that each stand between a character cut
  short and a byte that could go on with it cost up to their number times
  the number of colors to take out of the read. Since 1.6.11 such a color
  stays where it is; each one that stayed was taken out of the list of
  colors to remove by a step that moved the rest of the list. The list is
  now gone over once. The output is unchanged, byte for byte. Measured on
  macOS with no rules and a UTF-8 locale, 3 MiB of lines of 8,192 bytes,
  each `% xxxx`, then 1,364 times the bytes C2, `ESC[4m` and 9D, then CR
  LF, piped into PrismTTY with its output on a terminal (reads of 8,192
  bytes): median of 9 runs 0.485 s with 1.6.14 and 0.429 s with the change
  (runs from 0.470 to 0.491 s and from 0.414 to 0.445 s, load average 6 to
  7). The same lines with `a`, `ESC[4m` and `b` for each C2, `ESC[4m` and
  9D, whose colors are all taken out, took 0.352 s and 0.350 s. Such lines
  run by `cat` on a terminal inside PrismTTY, which macOS reads 1,024
  bytes at a time, show a difference within the spread of the runs. Linux
  was not run.

### Release and QA

- When the Linux archive step's download window has ended before a
  download could start, the step now says so: "giving up after 0 tries:
  the window of 65 minutes ended before this download could start", where
  it said "giving up after 0 tries in a window of 65 minutes". The other
  give-up lines are unchanged. No product behavior changed.

## 1.6.14 - 2026-12-10

### Fixed

- On macOS, a last line of output that looks like a prompt and a typed
  command in the program's color, such as `router# ` ESC[31m `show`, kept
  that color on the terminal when nothing came after it: output piped into
  PrismTTY that had ended, or a program that wrote the line at the end of a
  long write and exited. On Linux the same line was already written with the
  color taken out, ESC[39m. PrismTTY holds such a read, up to 512 bytes,
  while more output waits after it, and on macOS a closed pipe or terminal
  reads as if more output waited; the held read was then written at the end
  of input as program output. It is now written as the same read with
  nothing waiting after it. A held read whose rest comes is written as
  before. The rules' colors no longer go on that command either: with a rule
  for `error`, `router# error` was drawn in the rule's color and now is not,
  as on Linux. For a program that wrote only that line and exited it
  depended on timing: the published 1.6.13 held it in at most 4 of 20 runs
  (the release gate). Both READMEs said that such a last line is colored by
  the rules too; they now say it is drawn as such a line is when no more
  output is waiting. On macOS the published 1.6.13 kept the color in 20 of
  20 runs of each of the two cases above (the release gate); on Linux it
  already took it out (10 of 10 with the line piped in; held in 0 of 5 runs
  of each case). Older versions were not run.
- 1.6.13 made some reads of many lines slower to color: a read of many
  lines that look like a prompt and a colored command, judged as one read,
  as a read that holds a cursor move is. Its check for a line editor's
  redraw went over the read from its start again for each of its lines,
  so such a read cost its lines times its bytes. The check now walks only
  the line it is asked about. The colors after each line's prompt were
  looked for the same way, over all of the read's controls for each
  prompt line, a cost older than 1.6.13; they are now looked for from the
  prompt to the line end. Planning which colors to take out of such a read
  now costs its bytes plus a binary search in it for each line (bytes +
  lines x log bytes); the rest of the work on a read, such as the rules,
  is outside that bound. The output is unchanged, byte for byte. Measured
  on macOS on a loaded machine, 3.4 MB of lines of `ESC[D`, `% `,
  `ESC[31m`, `x` and CR LF piped into PrismTTY with its output on a
  terminal (reads of 8,192 bytes), with no rules, median of 5 runs at a
  load average of 7 to 8: 0.412 s with 1.6.13, 0.324 s with the check
  walking one line, 0.279 s with both changes. Around a wrapped command,
  which macOS reads 1,024 bytes at a time, the difference is within the
  spread of the runs (0.362 s with 1.6.13, 0.341 s with both, runs from
  0.314 s to 0.567 s). Linux was not run.

### Release and QA

- The Linux archive step, which pull request CI and the release workflow both
  run, keeps trying the dated Ubuntu snapshot for longer. On 2026-12-09 that
  server was slow and answered 500, 502 and 503 in bursts that outlasted
  apt's own retries; the script's three tries, five seconds apart, ran out,
  and the step failed after about 21 minutes, in CI and in a release run.
  The downloads in the build container are now tried again, three minutes
  apart, until their window has passed, where each had three tries: the
  package lists and the packages share a window of 65 minutes from the
  start of the container's script, and the crates, which come from
  crates.io, have a window of 14 minutes of their own from their first try,
  so a crates try that runs into its time limit still gets a second one.
  A try starts only inside its window, and it is still stopped after ten
  minutes and killed 30 seconds later if it is still running. A wait that
  would end after the window is not made: the step then fails and says how
  many tries ran in how long a window. A try still fetches only what the
  tries before it did not; the packages are now downloaded by a step of
  their own, before the install, so the time limit of a try no longer falls
  during an install. The step's time limit is 120 minutes in both
  workflows, where it was 45. The snapshot is still the only package source,
  and the step still fails when the server stays down past the window. No
  product behavior changed.

## 1.6.13 - 2026-12-09

### Fixed

- The parser of the command line repeats an argument it cannot use as it
  was typed: an unknown flag, in the error and in the tip under it
  (`to pass '--bo' as a value, use '-- --bo'`), and a value given to a flag
  that takes none, as in `--benchmark=x`. A line feed in it started a second
  `prismtty:` line, and the parser took an escape sequence and some other
  control characters out of it, so that `--bo` ESC `]0;T` BEL `gus` was
  reported as `unexpected argument '--bogus' found`, an argument nobody
  typed. The argument is now escaped in these messages, a control character
  written as `\x1b` or `\n`; the message keeps its lines, and for an
  argument with no control character it is as before, byte for byte, also
  when the argument is long. Versions 1.6.11 and 1.6.12 have this bug (run on
  macOS).
- When the command is interactive and its terminal has no name, as seen
  with musl in a chroot without /proc, PrismTTY starts the command through
  portable-pty, whose error about a command it cannot start wrote each path
  as it is, so a line feed in it started a second `prismtty:` line. A
  command that cannot be found or used is now reported there as on every
  other start: a name looked up in `PATH` as
  `Unable to spawn NAME because:` with each reason on a line of its own, as
  before, and an absolute path that does not exist or is not executable
  without the system's error after it, as
  `Unable to spawn PATH because it does not exist` where it was
  `... doesn't exist on the filesystem (ENOENT: ...)`; each path is
  escaped, a line feed written as `\n`. Any other failure of portable-pty
  there is escaped as a whole and printed on one line. Exit codes are
  unchanged. The branch cannot be reached on macOS or on the Linux test
  machine; its message was produced on macOS by a direct call of
  portable-pty.
- A line editor's redraw that reached PrismTTY in the same read as its
  prompt, or in a read after one that went up a row with a `CSI A` and
  held no CR or LF after it and none of the other controls named below
  (zsh going up to the first row of a command line that wraps at the
  terminal width, alone or with a `CSI C`), lost
  the colors of the cells it redrew, such as zsh's gray suggestion after
  Ctrl+W: PrismTTY took them out as if they were left on for a command
  echoed after a prompt. A line of a read that holds its own prompt now
  keeps its colors when a backspace or a CSI whose last byte is `D`, `P`,
  `X`, `@` or `A` follows the prompt on that line, and a `CSI A` now counts
  for the later reads of its line as those other controls do. One case
  changes with it: a device's prompt, its colored echo of a command, the
  echo of a typed Backspace as BS SP BS and a color after it, all in one
  read, now keep that color, as they already did when the echo came in a
  read after the prompt. A read in which a line keeps its colors this way
  and also ends is then drawn as the same read sent without that color
  already was. With no cursor move in the read (a CSI whose last byte is
  one of `A` to `H` or `f`), the rules color that line, each highlight
  ending on the color the program had on, where 1.6.12 wrote the line
  without rule colors. With one, such a read can be written as it came,
  the lines after that line included, and so lose rule colors 1.6.12 gave
  those lines: `% error` ESC[D ESC[90m `r` CR LF `link error` CR LF, in
  one read, is now written as it came, where 1.6.12 colored the second
  `error`. A CSI ending in `D`, `P`, `X`, `@` or `A` before the prompt on
  its line does not count: it keeps no color left on for the command
  echoed after that prompt. `SECURITY.md` says which reads keep their
  colors. 1.6.12 has the bug (run on macOS, with a program writing these
  bytes); older versions were not run.
- A redraw that a read cut before it moved back over its line lost its
  colors in that read: alone, that read looks like a command echoed after
  a prompt. zsh drawing a recalled command of 1205 characters writes 1337
  bytes, and macOS reads a terminal 1024 bytes at a time, so the gray of
  the first 1024 bytes was taken out. Such a redraw now keeps its colors
  when the rest of it already waits as the read ends: when the color
  removal would act on the end of a read and more output already waits,
  PrismTTY holds what it has not yet written, up to 4096 bytes and only
  when no control in it would change something when seen a second time,
  and judges it with the reads after it as one read. Whether the rest
  already waits depends on timing, so a cut redraw can still lose its
  colors, as when the rest has not arrived yet. In the same way a device's
  colored echo of a command, followed at once by its echo of a typed
  Backspace, keeps its color far more often. Long colored lines that look
  like a prompt and a command, written in bulk, may now be drawn as one
  read of each is, with the rules' colors; such output takes longer, and
  under load which colors it gets may differ from run to run. Output the
  color removal would not act on is not held for this and is written as
  before, except a read right after a held one, which is judged with it.
  `SECURITY.md` says which reads keep their colors. 1.6.12 has the bug
  (run on macOS, with a program writing these bytes), and 1.6.11 had it in
  a zsh session; older versions were not run.

### Documentation

- The README now says when a rule's `bold` is written: on a terminal only
  with `--no-minimal-reset`, to a pipe or a file always. Without a full
  reset, ending bold takes SGR 22, which also ends a faint the program set,
  so a rule whose `color` is only `bold` shows nothing on a terminal by
  default. No behavior changed; the README's own example uses `bold` and
  did not say so.

## 1.6.12 - 2026-12-09

### Fixed

- A relative `PRISMTTY_RUNTIME_DIR`, such as `rt`, was looked up from the
  current directory of each process. A session started in one directory
  registered in its `rt`, and `prismtty --reload` typed in another directory
  created a second `rt` there, found no session, and printed
  `Processes reloaded: 0` with exit code 0. With `PRISMTTY_RUNTIME_DIR` unset,
  a `TMPDIR` that is empty or relative did the same with `prismtty-<uid>`.
  Such a path is now refused like an empty `PRISMTTY_RUNTIME_DIR`, and nothing
  is created under the current directory: a session prints
  `prismtty: live reload disabled for this session:` with the reason,
  `PRISMTTY_RUNTIME_DIR is not an absolute path (unset it or set it to an absolute path)`
  or
  `TMPDIR is not an absolute path (set TMPDIR or PRISMTTY_RUNTIME_DIR to an absolute path)`,
  and highlights its output as before; `--reload` prints the same reason and
  exits with 1. A relative
  path that worked because every command ran in the same directory now turns
  live reload off as well: set an absolute path. Both READMEs now say the
  path must be absolute. 1.6.11 has the bug (run on macOS); older versions
  were not run.
- One `prismtty --reload` could make a session reload twice. `--reload`
  creates the `reload` marker empty and then writes its text; a session that
  looked in between took the empty file and then the full one as two
  requests, read and compiled the config twice, and with a config that fails
  printed `prismtty: reload ignored; keeping last known good configuration`
  twice. A session now takes an empty marker as no marker, so one request is
  no longer served twice. On macOS, with a session whose program writes a
  line every 0.2 ms, 100 requests sent one after another gave 130 to 174
  notices on 1.6.10 and 1.6.11; now they give 100. Two requests sent at the
  same moment can still be served as one, as before. 1.6.10 and 1.6.11 have
  the bug (run on macOS); older versions were not run.
- An error in the content of a configuration or profile file did not say
  which file it was in: a bad style, color, palette or capture key, a missing
  `profile.name`, or a rule that does not compile, in a file in `profiles.d`,
  in the file given with `-c`, in one of the default configuration files that
  are merged, or in the file `profiles validate` checks. One bad file in
  `profiles.d` fails every run, `profiles validate` of another file included,
  so there was no telling which file to open. The error now names the file,
  in one form for an error found when the file is read and for a rule found
  not to compile: `in FILE: rule 'word' has invalid style: ...`, `in FILE:
  rule 'word' failed to compile: ...`, also when a reload is refused and when
  a profile that the output selects mid-session is refused. Rules refused
  only together, over the limit on all rules, name no file: that message is
  as before. Exit codes are unchanged.
- A trace file given with `--trace-io` that could not be opened, and a
  `profiles.d` directory that could not be read, gave only the system's
  error, such as `I/O error: Permission denied (os error 13)`. The error now
  says which input it was and names it: `cannot open trace file FILE: ...`,
  `cannot read profiles.d directory DIR: ...`. The `--trace-io` help said
  that it records all keystrokes; it now says that recording stops when the
  file reaches 64 MiB, as it has since 1.0.9.
- When two files in `profiles.d` define a profile of the same name, the later
  one replaces the earlier one, but the notice, printed at every start and
  every reload, said that it overrides the built-in profile of the same name,
  which need not exist, named neither file, and repeated the whole name
  however long. The notice now names the file, and says that it overrides
  the profile of the same name from the earlier file, which it names, or the
  built-in profile, whichever it replaces; a long name is cut to its first
  and last 100 characters like other values.
- A line feed in the name of a file, for example a missing file or a
  directory given with `-c`, a directory given to `profiles validate` or a
  FIFO given with `--trace-io`, started a second `prismtty:` line, because
  the message wrote the path as it is; and a
  profile name that does not exist was repeated whole however long by
  `profiles show`, `profiles test`, `-p` and an `inherits` entry, as was the
  extra argument of `profiles list`, an unknown `profiles` subcommand and the
  rule description in the library's `RuleMatchError`. The path in these
  messages, and in every error about a configuration, profile or trace file,
  is now escaped, a control character written as `\x1b` or `\n`, and shown
  whole unless it is longer than 4096 characters, more than any system
  opens, when it is cut to its first and last 100 characters. In the
  library, the `Display` of `ConfigError::Read` and `ConfigError::YamlFile`
  now escapes control characters in the path and cuts one longer than 4096
  characters in the same way. The profile name, also the one
  the library's `ConfigError::UnknownProfile` holds, the argument, the
  subcommand and the rule description are cut to their first and last 100
  characters and escaped.
  Version 1.6.11 has these bugs (measured); older versions were not checked.
- The errors about starting the command and about the runtime directory
  still wrote the path as it is, so a line feed in it started a second
  `prismtty:` line: for example in the name of the current directory, which
  the path of a relative command such as `./missing` starts with, in the
  name of the command itself, or in `PRISMTTY_RUNTIME_DIR` with `prismtty
  --reload`. The path of the command and of the directory in these errors is
  now escaped and shown the same way. The notice of a session that cannot
  use its runtime directory escaped the path already; it now also cuts one
  longer than 4096 characters.
- A line feed in the name of a `profiles.d` profile in an inheritance cycle
  started a second `prismtty:` line in `cyclic profile inheritance: a -> NAME
  -> a`. Each name in that message, also in the library's
  `ConfigError::CyclicProfileInheritance`, is now cut to its first and last
  100 characters and escaped, as an unknown profile name is. Version 1.6.11
  has this bug and the one above (measured).
- On macOS, a line that looks like a prompt and a typed command could still
  lose its colors from where a read ended to its end while the program was in
  the middle of a burst. A read from a terminal returns at most 1 KiB there,
  and right after such a full read the rest of the burst is often not queued
  yet, so the check for more output found nothing. After a full read from a
  terminal, PrismTTY now waits up to 2 ms for more output before it takes the
  line for the end of what the program wrote; after any other read it asks
  without waiting, as before, so a typed key is drawn as fast as before. In a
  generated table of 2,000 such lines that a program wrote in one write, four
  sessions at once, 72 sessions each time, 703 lines were plain after the cut
  before and 1 is now at a load average of 17 to 24, and 760 before and 33
  now at 72 to 106. The cost: each time a program's output pauses exactly on
  a 1 KiB boundary, PrismTTY waits those 2 ms before it draws that output
  (from the program's write to the screen, median 2.92 ms against 0.52 ms and
  maximum 4.82 ms against 1.32 ms over 30 runs each, at a load average of 14
  to 18). macOS only: Linux, pipes and files are not changed. 1.6.11 has the
  bug (run on macOS).
- The YAML parser repeats some text of the file as it is written there, for
  example a key it does not know, and a line feed in such a key started a
  second `prismtty:` line in `failed to parse YAML in FILE: ...` for a file
  given with `-c`, a file in `profiles.d` and the file `profiles validate`
  checks. The parser's message, also in the library's `ConfigError::Yaml` and
  `ConfigError::YamlFile`, is now escaped, a control character written as
  `\x1b` or `\n`; the notice of a refused reload escaped it already. Version
  1.6.11 has this bug (run on macOS).
- With zsh drawing a history suggestion after the cursor in gray and the
  command word in color, as zsh-autosuggestions does when it fetches the
  suggestion in the same redraw (`ZSH_AUTOSUGGEST_USE_ASYNC` unset), on a
  host reached with `ssh` from `prismtty /bin/zsh` or under `prismtty` itself,
  Up and then Ctrl+W left the deleted words on the line after the cursor in
  the normal color, where zsh draws them gray as the new suggestion.
  Backspace, Alt+Backspace, and Ctrl+W on a line that wraps at the terminal
  width did the same. When zsh redraws cells already on its line it can
  leave the gray on for the cells after them, and PrismTTY took that gray
  out as if it were a color left on for a command echoed after a prompt. A
  line that the program redraws in place now keeps its colors: a read that
  goes on with a prompt line keeps them up to its first CR or LF when that
  part of it holds a backspace or a CSI whose last byte is `D`, `P`, `X`,
  `@` or `A`, whatever that control does (the controls a line editor uses to
  move back, edit in place, or go up a row), and so does a later read when
  an earlier one held any of these but a CSI ending in `A` since the last CR
  or LF or switch to or from the alternate screen. A backspace, CR or LF
  inside an escape sequence is not counted as one for this, and a read that
  starts on the alternate screen or switches to it counts none of these
  controls for the reads after it. So one backspace keeps a program's colors
  until the next CR or LF or such a switch, wherever the cursor goes in
  between: a device that echoes a typed Backspace as BS SP BS keeps the
  colors it sends after that Backspace and before the next CR or LF, as
  without PrismTTY; a color it leaves on there stays on past the line end,
  and a color taken out before the Backspace stays out. A color left on for
  a command echoed after a prompt is still taken out (`% ab` and then
  `ESC[90mxy` still loses its gray), and so is one in a redraw that arrives
  in the same read as its prompt, or in a part of a redraw, cut off by a
  read, that holds none of these controls when no earlier read held one,
  such as a suggestion cut off by a read while you type. `SECURITY.md` says
  which reads keep their colors. 1.5.2, 1.6.10 and 1.6.11 have the bug (run
  on macOS); older versions were not run.

### Documentation

- The README now says what `prismtty profiles test` does and does not do: it
  colors the file from the named profile, always in true color, does not read
  your config file, and ignores session options such as `--benchmark`.
- `SECURITY.md` now says what the code does in the places where it did not.
  Each place was checked by a run of 1.6.11; no product behavior changed.
  When the output ends inside a run of cut-off escape sequences, a run that
  ends in an open string control is dropped whole, and in the default mode
  so is one that holds a string control the next sequence cancelled, which
  `--sanitize` drops through the last such string; the file said every ESC
  of such a run is written as `^`. The library's `StreamingHighlighter` was
  said to drop nothing: it ends such a run as the default mode does, drops a
  string still open after 16 KiB with what it still carries in front of it,
  and carries a run with no string control only up to 1 KiB before it writes
  the run as text. Unless the program has called `prismtty::cli::run` in a
  UTF-8 locale, the library reads output as outside one: its `strip_ansi`
  and `strip_string_escapes` keep a lone `C2` and write no `?`. After a
  string dropped for its size, 8-bit text starts with `?` only when its first
  byte is one from 80 to BF. Colors are taken out of a command echoed after a
  prompt in every locale; only keeping a color between the two parts of a cut
  character needs a UTF-8 locale. `--trace-io` stops recording once the file
  reaches 64 MiB, which both READMEs now say too. Rules match the
  visible text, not escape sequences. An existing runtime directory that
  others can write to is refused only when `PRISMTTY_RUNTIME_DIR` names it:
  PrismTTY sets its default directory to mode 0700 instead and, on macOS,
  removes its allow entries.
- `SECURITY.md` now says that in a UTF-8 locale `--sanitize` and
  `--strip-ansi` pass byte sequences that are not well-formed UTF-8, such as
  an overlong form, as they are, and that they do not guard a terminal whose
  decoder accepts such sequences. Both READMEs now say that a command typed
  ahead or pasted can get the colors of output when the device echoes it in
  the same burst as its output, and that the last line of a program that has
  already exited when the line is read is colored by the rules even when it
  looks like a prompt and a typed command; the notes of 1.6.11 said that only
  for piped input. No behavior changed (run with 1.6.11 on macOS).
- `SECURITY.md` now says that only the codeset spellings `utf-8` and `utf8`,
  in any case of the letters, make a locale a UTF-8 one for PrismTTY.
  `LC_ALL=en_US.UTF_8` is read as 8-bit, although glibc 2.39 reads it as
  UTF-8 when the locale comes from its locale archive (it reads ASCII when
  the same locale is installed as a directory, so the text of the variable
  does not tell). With such a spelling on a terminal that reads UTF-8,
  `--sanitize` can join the two parts of a cut character around a control it
  removes, and a stray raw `9F` in the text withholds the output after it:
  spell the codeset `UTF-8`. No behavior changed; a test now pins the
  reading.

## 1.6.11 - 2026-12-08

### Fixed

- A long run of cut-off escape sequences, each one cancelled by the start of
  the next before it ends, such as `ESC [ 1 ;` over and over, left the rest of
  one sequence on the screen as text. PrismTTY carries such a run from one
  read to the next and drops it once that carry passes 16 KiB; the next read
  then started in the middle of the sequence the last read had cut, and wrote
  its rest as text. `A`, 8,000 `ESC [ 1 ;`, `ESC [ 0 m` and ` RED` came out as
  `A; RED` instead of `A RED`, with `--strip-ansi`, with `--sanitize` and
  without either, from a file, a pipe or a wrapped command. Where the cut fell
  in a closing SGR such as `ESC [ 0 m`, the program's color change was lost
  and its tail, such as `0m`, was shown; where it fell right after the ESC
  that opens a string control, such as a window title, the rest of the string
  was written as text, also with `--sanitize`. PrismTTY now drops such a run
  only up to its last sequence, which it keeps whole for the next read: no
  part of a sequence is shown, and a closing SGR is applied. A string control
  still open there is dropped through its terminator instead, as before, so by
  default a short string right after such a run reaches the terminal or not
  depending on where a read ends; it is never written in part. Only crafted
  output builds such a run. A C0 control inside a dropped sequence, such as a
  line feed after `ESC [`, is still dropped with it; `SECURITY.md` now states
  this limit, and that when the output ends inside such a run, every ESC still
  carried of it is written as `^`, as before. Versions 1.2.5 to 1.6.10 have
  the bug (1.2.5, 1.3.0, 1.3.10, 1.5.2, 1.6.9 and 1.6.10 run, the others read
  from their code); versions back to 1.0.12 drop the carry the same way and
  were not run.
- On a terminal, in a UTF-8 locale and without `--strip-ansi`, PrismTTY takes
  a device's color out of the command it echoes after a prompt. When that
  color stood between a character cut short and a byte that could go on with
  it, taking it out made one character of the bytes on its two sides, a
  character the device never sent. Without `--sanitize`, which drops a lone
  `C2`, a `C2` and a raw `9D` became U+009D, which opens an OSC string, so
  device text such as `52;c;QUJD` followed by BEL reached the terminal as an
  OSC 52 clipboard write, and `C2` and `9B` became a CSI; with or without it,
  `E2 80` and `AE` became U+202E, a right-to-left override, and `C3` and `A9`
  became U+00E9. Such a color now stays where it is, also when the bytes come
  in different reads, so from there the device's style stays on until the
  device ends it, as on a line without a prompt; the foreground is still reset
  before the command. Output to a pipe and the C locale are unchanged.
  Versions 1.6.9 and 1.6.10 have the bug (both measured); earlier versions
  take the color out the same way and likely have it too (not measured).
- An error about a value read from a configuration or profile file repeated
  all of it: for a file of 1 MiB up to about 2 MB on one line, since each
  control character in the value is written as four characters, 5.5 MB over
  500,000 lines for a value made of line breaks, and about four times the file
  for a capture key written as a list. It did so for a YAML type error or
  unknown field, a style token, a color or palette name, a capture key, a
  pattern's `(*LIMIT_...)` setting, and a rule description in an error, in the
  message about a rule a match error switched off, in the slow-rule warning
  and in the `--benchmark` report; the `profiles selected:` notice repeated
  the whole name of a profile that detection chose. Such a value is now cut to
  its first and last 100 characters with `...` between, and a YAML parser
  message, which holds the value, to its first and last 300, which keep the
  fields or variants it expects; the file, the rule, the line and the column
  are still named. Every value was already escaped, so no control other than a
  line break reached the terminal. `profiles list`, `profiles show` and
  `profiles validate` still print names and descriptions whole. Version 1.6.10
  has the bug (measured); the messages that repeat a value go back to 1.0.0
  (read in its source, not measured).
- On Linux, with the runtime directory on ext4, a session could miss a
  `--reload` that came right after one it had just taken. ext4 often gives a
  new reload marker the inode number of the one it replaces, and the same time
  when both fall in one step of its file clock: one kernel tick (1 ms at a
  1000 Hz tick, 10 ms at 100 Hz), or one second on a file system made with
  128-byte inodes. The session saw no change and kept the rules of the first
  edit, with no message, until the next request. It also needed output in the
  session between the two requests, and the second edit saved after the
  session read its config; a session idle at a prompt takes both edits with
  one reload. It was not seen with real sessions: on a 1000 Hz host none of
  600 requests to a 1.6.9 session was missed, and the shortest gap between two
  requests was 5.2 ms. A unit test and a staged run on ext4 show it: with the
  second marker given the inode and time of the first, the session missed 5 of
  5 requests, and 0 of 5 with this change. Each reload marker is now longer
  than the one it replaces, by one byte or more, up to 1 KiB, after which it
  starts again short, and a session compares the size too; no clock is
  involved. Requests made one after another are now told apart, unless in the
  same step of the file clock two requests overlapped or one was cut short.
  When `--reload` runs overlap, one that looks at the marker before another
  has finished replacing it can write a length the session has already seen,
  and a request made in that step, also one made after the overlapping ones
  ended, can be missed. This needs at least three markers in one step, two of
  them from overlapping requests (from the code and from scripts that try
  every order of the steps of two and three requests). A check that falls
  while a marker is being written can now give a second reload for one request
  there, and a request being written just as a session starts can give that
  session one reload at its start, as both already could on macOS, whose file
  clock gives the creating of a marker and its writing different times
  (measured). The fix needs a session and a `--reload` of this release; with
  an older one on either side, nothing changes. macOS on APFS was not affected
  (measured), nor tmpfs (read from the kernel code). Releases 1.6.4 to 1.6.10
  have the bug (read from their code); earlier releases compared only the
  marker's time.
- On a terminal, a line lost its colors from where a read ended to its end
  when what had arrived of it looked like a prompt and a typed command: text
  before a `#`, `>` or `$` inside a line (`eth0 is up # comment`, `a > b`,
  `cost $ 5`), a line that starts with `% ` (`% Invalid input detected at '^'
  marker.`), or a `%` after a name (`cpu%idle`, `/caf%c3%a9`, `/caf%C3%A9`)
  where a read ended right after it or inside the word after it. A wrapped
  command's output is read at most 1 KiB at a time on macOS: in a generated
  table of 2,000 lines of each of these shapes printed by `cat`, 4 to 119
  lines of each shape were plain after the cut; now 0 to 3 are, over five runs
  of a release build (the count depends on timing: a debug build on a busy
  machine showed up to 16). PrismTTY now checks after each read whether more
  output is already waiting to be read. When it is, the read did not end where
  the program stopped writing, so the text is not taken for a prompt, and a
  line that looks like a prompt and a command is held, up to 512 bytes, and
  drawn with the next read, which follows at once. A prompt is the last thing
  a program writes before it waits for input, so prompts and typed keys are
  still drawn at once. A command typed ahead or pasted, which the device
  echoes in the same burst as its output, can now get output colors, as it
  already did when one read held the prompt, the command and its line end. A
  line whose rest has not arrived yet when a read ends, as over a slow link or
  from a program that pauses inside a line, can still lose its colors, and so
  can such a line when it also holds a control that changes a terminal mode or
  setting (such as insert mode), saves the cursor, or is not one PrismTTY
  knows: it is not held. When piped input ends in the middle of such a line,
  macOS reports the closed pipe as waiting, so that last line is now colored
  by the rules at the end of input. Input read from a file is not checked and
  gives the same output as before. Versions 1.2.5, 1.3.0, 1.3.10 and 1.6.10
  have the bug (measured); the others were not run.
- An address cut right after its first colon (`2001:db8::1` cut after `2001:`,
  or a MAC address cut after `00:`) was drawn plain or in part, and so was a
  port after a bracketed address cut anywhere from the `[` to the end of the
  port (`[2001:db8::1]:4` then `43`): the port is matched only together with
  the brackets and the address. While more output is already waiting to be
  read, PrismTTY now holds such an address from its start, and a bracketed
  address with its port from the `[`, up to 512 bytes, and draws them with the
  next read, after 250 ms of quiet output, or at the end of the input. Printed
  the same way, 5 of 2,000 such addresses in that table and about 30 of 2,000
  bracketed ports in a table of their own were plain or in part; now none is,
  over five runs of a release build. A prompt such as `Password:`, `Select 1:`
  or `[2001:db8::1]:` is still drawn at once when nothing waits after it, and
  an address or a port whose rest has not arrived yet when a read ends is
  still drawn plain or in part. A bracket glued to a word, as in
  `unknown[192.0.2.9]:51000`, is not held: one read leaves that port plain
  too. Input read from a file gives the same output as before. Versions 1.2.5,
  1.3.0, 1.3.10 and 1.6.10 have both (measured); the others were not run.
- PrismTTY drops a string control (OSC, DCS, SOS, PM or APC) that is still
  open after 16 KiB, from its introducer through its terminator, and so it
  does with a string still open behind a run of cut-off controls that it
  drops. On a terminal that reads UTF-8 the introducer ends a character cut
  short in front of it, and a byte from 80 to BF after the terminator stands
  alone; with the string gone, the two became one character the program
  never sent. A `C2` in front of the string or the run and a `9D` after the
  string became U+009D, which opens an OSC, so text such as `52;c;QUJD`
  followed by BEL reached the terminal as an OSC 52 clipboard write, also to
  a pipe or a file that is shown later; with `--sanitize` and
  `--strip-ansi`, which drop a lone `C2`, `E2 80` and `AE` still became the
  right-to-left override U+202E. In a UTF-8 locale PrismTTY now writes `?` in
  front of a byte from 80 to BF that follows such a string. For a string
  over 16 KiB that holds wherever the reads fall; a string behind a run is
  dropped with the run or not depending on where the reads fall, as before,
  and the `?` is written where it is dropped. So after an image or a title
  over 16 KiB, 8-bit text such as Latin-1 starts with `?`, where the
  terminal already showed an invalid byte. The C locale and output with no
  such byte after a dropped string are unchanged. The library's
  `StreamingHighlighter` has no locale and drops such a string as before.
  Versions 1.5.3, 1.6.9 and 1.6.10 have the bug (measured); earlier versions
  drop such strings the same way and likely have it too (not measured).
- With `--sanitize` or `--strip-ansi` in a UTF-8 locale, a control that the
  filter removed right after a character cut short let the bytes on its two
  sides become one character the program never sent: `E2 80`, an OSC title
  string and `AE` became the right-to-left override U+202E, which turns the
  rest of the line right to left. So did an SGR that `--strip-ansi` removes,
  the ESC both flags drop in front of a byte from 80 up, a string reached
  through cut-off controls that are dropped with it, and a lone `C2` that
  they drop between such a character and a removed control. The filters now
  write `?` in front of a byte from 80 to BF that a removed control puts
  right after such a character, also when the character, the control and
  the byte come in different reads. A lone `C2` is still dropped; the C
  locale and output with no such byte after a removed control are
  unchanged. The library's `strip_ansi` and `strip_string_escapes` are
  unchanged. Versions 1.6.9 and 1.6.10 have the bug, and 1.5.3 with
  `--sanitize` (measured); earlier versions likely have it too (not
  measured).

### Documentation

- SECURITY.md and the README now say which `--reload` made while a session
  starts is still missed, and why: when the runtime directory did not exist
  yet, could not be used yet, or was replaced by another directory, a marker
  found there can be older than the session, and only the marker's time could
  tell, which a clock set back makes wrong. The 1.6.10 entry named these cases
  without the reason; the README and SECURITY.md did not mention them. No
  product behavior changed.

## 1.6.10 - 2026-12-07

### Fixed

- An IPv6 or MAC address, or an IPv4 address and its port, that a read cut in
  two was drawn plain or only in part: a colon ended the word PrismTTY holds
  back for the next read, so the two parts were matched apart. A wrapped
  command's output is read at most 1 KiB at a time on macOS, and about 2 in 100
  addresses in dense IPv6 output were affected; now about 1 in 1,000 is.
  PrismTTY now holds back the whole address, up to 512 bytes, when a read ends
  in a word of hex digits, dots and colons with a colon before its last byte,
  with an optional `%zone` and `/prefix`. Like a held word, it is drawn with
  the next read, after 250 ms of quiet output, or at the end of the input; a
  prompt that ends in such a run, such as `Choice 1:2:`, waits the same way.
  A last word whose only colon is its last character, such as `Password:` or
  `Select 1:`, is still drawn at once, so an address cut right after its first
  colon is still drawn plain or in part.
- After a `logout` ended a nested ssh or telnet connection, a profile switch
  that PrismTTY could not apply because that profile's rules failed to build
  (`automatic profile switch ignored`) made it forget the close line the
  client still owed, when the switch came in a later read than the `logout`
  and before that line. If the close line also matched the outer connection
  (the same host typed for both, an alias that resolves to the outer host,
  telnet inside telnet, or an outer connection whose host PrismTTY does not
  know because its command line was recalled from history or edited with the
  arrow keys), it ended the outer connection too, and the outer device's
  output was drawn in the colors of the connection it was opened from until
  PrismTTY recognized that device again, often at its prompt after the next
  command, or at another banner. The close line now stays paired with the
  `logout`, as it does when the switch applies. This needs a profile whose
  rules cannot be built and the `logout`, the switch and the close line in
  three separate reads, so it is rare; only colors were affected. Versions
  1.6.7 to 1.6.9 have the bug (1.6.9 measured, 1.6.7 and 1.6.8 read from
  their code).
- A `logout` line or a close line such as `Connection to NAME closed.` was not
  seen unless it lay in the last 256 bytes of the complete lines of its read,
  so a long logout message or the output of a local prompt hook in the same
  read hid it, and so did more than about 256 bytes of output in the read that
  completed a close line begun earlier. After `ssh -q`, which prints no close
  line, or an ssh alias whose close line names its real host, the colors of
  the device you left then stayed at the prompt you returned to. PrismTTY now
  checks every complete line of a read; a line still counts only when it is at
  most 256 bytes long with its line end. Versions 1.0.0 to 1.6.9 have the bug
  (1.6.9 measured, earlier versions read from their code). Known limit: a line
  of device output that is exactly such a line, such as `logout` in a saved log
  that you print, now ends the connection you are on wherever it is in the
  output, not only near the end of a read; the README says when the colors
  come back.
- Inside a connection, a line cut by a read just before its last word, such as
  `  717  logout` in a shell history shown on a device, could be taken for a
  `logout` line when the output before the cut looked like another system's,
  and the connection's colors ended while you were still on it. Up to 1.6.9
  this happened when a short read followed the cut (measured on the current
  code, 1.6.9 read from its code); the line is now read whole. A close line
  written onto the end of such a cut line, such as a pager prompt, is read
  with it and does not count.
- On a terminal, output that ends inside an escape sequence after prompt-like
  text is now made inert like other output: an unfinished OSC, DCS, SOS, PM or
  APC string is dropped, and any other unfinished control is written with `^`
  for its ESC. Before, `a>b ESC]0;title` with no terminator reached the
  terminal open, and the shell's next prompt became part of the title; with
  `--sanitize` an ESC left open, as after `user@host $ 9D X` in a UTF-8
  locale, could become an OSC 52 with whatever came next. Output in the middle
  of a session was not affected. Every version up to 1.6.9 has it; before
  1.2.0 it happened after any text when neither `--sanitize` nor
  `--strip-ansi` was given (read from the code).
- Library: a `StreamingHighlighter::new_interactive` stream no longer breaks a
  control or a UTF-8 character that a pushed chunk cuts off after prompt-like
  text, on the alternate screen or after a cursor move. `a>b ESC[` then
  `0m ESC[35m x` gave `a>b ESC[ ESC[39m 0m x`, shown as `a>b0mx`, and now
  gives `a>b ESC[39m x`; on the alternate screen the rest of a cut character
  was lost (versions up to 1.6.9, read from the code; only 1.6.9 was run).
  The cut-off end now waits for the next push, as on other lines, so a lone
  byte from C2 to F4 at the end of a push waits too, and a control built over
  several pushes meets the limits other lines have: a string over 16 KiB is
  dropped, and a CSI over 1 KiB is written as text. `prismtty` and `ptty` were
  not affected by the loss, but they now hold such a byte on a line with
  prompt-like text too, as they already did on other lines: when
  `--strip-ansi` or `--sanitize` removes the control after it, or a read cuts
  that control, it is written when more output arrives.
- On a terminal, a line with a `%` followed by more text lost its colors
  after the `%` wherever a read ended in it, program colors included:
  PrismTTY took the text before the `%` for a prompt and the rest for a
  typed command. Syslog tags such as `%LINK-3-UPDOWN`, a link-local
  address with a zone such as `%en0`, and `0% packet loss` were hit: of
  5,000 tags in a generated 20,000-line table, 421 were plain on a
  terminal and 70 in a file; now 66 to 70 are. A `%` now ends a prompt
  only when the text right before it is not a number or a run of hex
  digits, colons and dots with two colons or more that ends in a hex digit
  or `::` (such as an IPv6 or MAC address), and then only when a blank
  follows it, or when it follows a name (a word with no `%` that ends in a
  letter, a digit, `~` or `]`) and a lowercase letter or nothing yet
  follows it; and a read that starts inside a line is judged with the
  start of that line. At a prompt such as `2024% ` or `host:/%`, a
  recalled command can appear 250 ms late, and a recalled or pasted
  command can get output colors. Text before a `#`, `>` or `$` inside a
  line, a line that starts with `% `, and a `%` after a name (`cpu%idle`,
  `/caf%c3%a9`, or `/caf%C3%A9` where a read ends right after the `%` or
  inside the word after it) can still lose their colors where a read
  ends. Every release has the bug.
- When PrismTTY's output went to a file or a pipe, and, for a wrapped
  command, its own input did not come from a terminal, a last word that it
  held back for the next read waited for more output with no time limit. A
  prompt that ends in a word, such as `Username`, `login as` or
  `---- More ----`, came only with the next output. A program that runs
  PrismTTY with pipes for its input and output, and answers a prompt only
  once it sees it, waited until its own timeout, or forever, since the device
  waited for the answer. Output read through a pipe or followed in a file,
  as in `ssh host | prismtty | tee log` or
  `prismtty ssh host < commands > log`, showed such a prompt late. A held word
  or address, including a prompt held as an address such as `Choice 1:2:` (the
  address fix above), is now drawn after 250 ms of quiet output there too, as
  on a terminal. Input read from a file (`prismtty < log`) has no pauses and
  is colored as before. A word or an address that the output pauses in for
  longer than 250 ms is now colored in two parts there too: it can lose its
  color or get a wrong one, and it keeps the colors in force when it is drawn,
  even when the next read selects another profile. Every version up to 1.6.9
  has the bug (1.6.9 measured, 0.2.1 read from its code).
- A `--reload` made while a session was starting, after it had read its
  config and before it finished registering, was not taken by that session,
  which kept the rules it had read until the next request.
  `Processes reloaded` still counted it when the session's pid file existed.
  The gap runs from the config read to the end of registration: building the
  rules, starting a wrapped command, and registering, which reads every entry
  in `pids.d`. It grows with that number. The loss was reproduced only with
  start-up slowed on purpose, with 200,000 entries in `pids.d`. A session now
  notes the reload marker before it reads its config. It takes a request made
  after that at its next output chunk. The first output chunk is still drawn
  with the rules read at start. A request made while the runtime directory
  did not exist yet, could not be used yet, or was replaced, is still missed.
  Releases 1.3.0 to 1.6.9 have the bug (read from their code; 1.2.5 read the
  config after it registered).

### Security

- `Cargo.lock` listed `serde_json` 1.0.149, which two advisories published on
  2026-12-06 name (RUSTSEC-2026-0649 and RUSTSEC-2026-0650). It now lists
  1.0.157. PrismTTY does not use `serde_json` and no build of it for macOS or
  Linux compiles it: the lock file lists it only through a test-only
  dependency, for a WebAssembly target. A tool that reads the lock file of
  1.6.9 or older reports the two advisories; the programs are not affected.

### Documentation

- README: when a `logout` line or a close line ends a connection, the rest of
  the output in the same read, including the start of a line that ends in a
  later read, is not used to recognize a device, as the README already says for
  the read that brings the parent's prompt after a typed exit. A banner there
  keeps the colors you returned to; the same banner in a later read switches
  them. The close line that follows a `logout` in a later read, with no key
  typed in between, ends nothing more, and output after it is used. PrismTTY has
  done this for lines that arrive whole in that read since dynamic profiles
  began (read from the code of 0.2.1). No product behavior changed.
- The crates.io README now has the sentences of the main README that say a
  locked profile is not changed by ordinary command output and how nested
  sessions push and pop profiles. They were missing there.

## 1.6.9 - 2026-12-04

### Fixed

- macOS: when a wrapped command revoked its PTY, reopened the same terminal and
  kept writing, PrismTTY treated the master's transient zero-byte read as the
  end and did not draw the later output. That read is now provisional until the
  existing child-exit waiter reports the real end. PrismTTY keeps the same
  highlighting stream and waits up to 20 milliseconds between such reads,
  avoiding a busy loop when the command does not reopen the terminal. A held
  partial line is still drawn after the usual 250-millisecond quiet-output
  holdback.
- SIGABRT, SIGTRAP, SIGILL, SIGFPE, SIGSYS, SIGBUS, SIGSEGV and, on macOS,
  SIGEMT could end PrismTTY while its terminal was still in raw mode. PrismTTY
  now makes a best-effort attempt to restore the complete saved terminal mode
  and normally sends the signal again to the handling thread, falling back to
  a process-directed send if that fails. The normal path keeps fatal-signal
  status; if the default action cannot be installed or neither send succeeds,
  PrismTTY exits with 128 plus the signal number instead. Rust
  stack overflows still print their runtime report and end in SIGABRT, as Rust
  does after handling SIGBUS or SIGSEGV. A plain stream read interrupted by a
  returning signal handler is now retried instead of becoming an I/O error.
- When PrismTTY was sent SIGTERM, SIGINT or SIGQUIT while it wrapped a shell
  waiting at its prompt, a background job in its own process group could keep
  running after PrismTTY ended. At the two-second escalation point PrismTTY
  now sends SIGHUP to the command's process group and waits up to 300
  milliseconds before SIGKILL, so the shell can hang up its other jobs. A
  directly wrapped command that is still running then also receives SIGHUP
  where it previously received SIGKILL. PrismTTY's own exit status is as
  before, 128 plus the signal it received (or its end by SIGINT when the
  command died from SIGINT), also when the shell exits by itself after that
  hangup, and the end keeps the same four-second limit.

### Documentation

- SECURITY.md: clarified that PCRE2's match limit applies separately at each
  attempted start position and does not bound the CPU cost of searching a whole
  read. PrismTTY sets no per-rule or per-read CPU budget; one measured process
  used 3.3 seconds of user CPU to handle an 8,181-byte stdin read. The named
  five-second cumulative wall-clock matching warning does not disable the rule
  and can recur after a successful reload. A proposed rule-disabling cap was
  not adopted because one plausible lookahead rule used 62 ms of user CPU above
  the empty configuration on an 8 KiB line at background priority, against a
  116 ms per-read budget.

## 1.6.8 - 2026-12-03

### Fixed

- In 1.6.7, output that arrived in the same read as the end of a connection,
  after it, could count as device evidence when it began a line shaped like
  a close line (`C`, `Connection to `, `l`, or blanks). Joined with the rest
  of the line from the next read, it could switch the colors, at the local
  shell too. A line `Cisco IOS Software` cut after its `C` opened a Cisco
  connection. So did a close line for another host whose name holds a
  vendor's name, such as `Connection to Cisco IOS Software closed.`, after a
  close line, after a `logout`, and after a typed exit. PrismTTY now uses
  such a start of a line only to recognize a close line once the line is
  complete, under the usual host rules. Device detection reads the output
  of later reads in the order it arrives; the next entry names the one line
  it leaves out. As before, a profile switch
  clears an unfinished line that follows it in the same pass, and when
  signals of two devices arrive together, profile priority and the number
  of prompt sightings decide which colors appear.
- After the `logout` of a connection, the client's close line could bring
  device colors back at the shell you returned to, when it arrived in a
  later read and the host's name holds a vendor's name: after leaving
  `ssh junos-sw1`, the line `Connection to junos-sw1 closed.` put the Junos
  colors on the prompt of the laptop or the jump host, and they stayed until
  other device output or the end of another connection replaced them. Names
  such as `ios-xe-1`, `nx-os-1`, `aos-cx-1`, `pa-vm-1` and `versa-hub1` did
  the same. 1.6.6 and 1.6.7 do this. When the completed close line pays for
  that `logout`, PrismTTY now takes its text out of device detection, also
  a start of it that arrived in an earlier read and was still waiting. A
  prompt seen before the line ended does not count together with a prompt
  that follows it; before, that depended on how the reads were cut. Other
  output in those reads counts as before. The old result remains where
  detection ran on the start of the line before the line was complete, for
  example when other output arrives in the same read as that start: a line
  `notice` and `Connection to junos-sw1` in one read, with ` closed.` in
  the next, still chooses the Junos colors. It also remains when you type a
  key between the `logout` and the start of the close line: the key ends
  the wait for that line, which is then read as ordinary output.
- When the parent's prompt confirms a typed exit, device detection for the
  connection you return to now starts with the next read. 1.6.6 and 1.6.7
  kept the confirming read as evidence, so a vendor's name in the last
  output of the ending connection (its close line, a banner) could open a
  device connection at the local shell. The cost: a banner that the parent
  prints in that same read is not used; it counts when it arrives again.
  When the echo of a command typed at the parent confirms the return, output
  after the echo counts at once, as before.
- When the system refused to start one of PrismTTY's helper threads (out of
  threads or memory), PrismTTY ended with a panic message and exit status
  101. If the command was already running, its process group was not signaled
  first. Where its output reader had gone away (`| head`), a command that
  ignores the hangup signal was left running, and the quiet exit status 141
  was lost. A refused start is now handled like any other failed start. For
  the helpers that start with the session (signals, typed keys, window
  resizes), PrismTTY signals the command's process group if the command
  already runs, waits for it for up to four seconds, and reports the
  thread-start I/O error with status 1 (in injected EAGAIN runs:
  `I/O error: Resource temporarily unavailable`). For the helper that empties
  the command's output after a stream error, the session ends with the result
  it already had: in the `| head` case quietly with status 141. Without that
  helper, a command blocked writing to a full PTY can keep PrismTTY in
  bounded cleanup for four seconds. PrismTTY sends SIGKILL to its process
  group and may return without reaping it; in two macOS injections the
  command was gone at the first post-exit check. A watcher whose thread
  cannot start first gives back the signal handlers it installed; on macOS
  the handler for window resizes stays in place, switched off, where the
  earlier action was the default or to ignore. 1.6.7 has the panic, and the
  call behind it is in every release since 0.2.1.
- A `logout` that is only the end of a longer line begun in the read of an
  exit (`Connection to ` followed by `logout`) ends nothing, as when the
  whole line arrives in one read. 1.6.6 and 1.6.7 ended a connection there.
- macOS: an access control list (ACL) could undo two things PrismTTY keeps
  private. A `--trace-io` file created in a folder whose ACL new files
  inherit, such as a folder shared with other accounts, showed mode 0600 but
  could be read by the accounts the entry names, with every typed key in
  it. And a runtime directory was accepted, or created, with an ACL entry
  that lets other accounts add or delete files in it, although a directory
  that others can write to is refused. PrismTTY now removes every allow
  entry from a trace file each time it opens the file, also an existing
  one, before it writes to it, and keeps deny entries; if the entries cannot
  be removed, the trace is refused. An account that opened the file before
  the entries were removed keeps what it opened, so do not write a trace
  into a folder that is shared through an ACL. An existing
  `PRISMTTY_RUNTIME_DIR` is refused like one with mode 0770 (live reload is
  off for that session, with the usual warning) when an ACL entry lets
  someone other than its owner add or delete entries in it or change its
  owner or its permissions, or gives them, on the files created in it, the
  right to write, delete, or change the times, the extended attributes, the
  owner or the permissions. The mode and the ACL of an existing directory
  are left as they are; one whose ACL only denies, only lets others read,
  names only its owner, or reaches only its subdirectories is accepted as
  before. From its own default directory, a directory it creates, and
  `pids.d`, PrismTTY removes every allow entry before it creates files in
  them. Such an entry is added by a folder's
  owner, by an administrator, or by an account they gave that right; the
  temporary folders of a stock macOS carry none. Linux is unchanged.

## 1.6.7 - 2026-12-03

### Fixed

- Fixed nested ssh and telnet sessions sometimes returning to local colors too
  early when `logout` and the client's close line arrived in separate reads.
  For ssh this happened when the close line named the outer connection's host:
  the same host was typed for both connections, or the child's alias resolved
  to it. Telnet's close line names no host. The next close marker is paired
  with that exit until input, a reload, another exit, or a new connection
  intervenes. Two `logout` lines in one read that successive top connections
  accept now end two connections; before, the second was ignored unless a
  close line naming the next connection followed. A close line already begun
  before intervening input remains part of the earlier exit when its rest
  arrives. When a prompt followed a close owed by `logout` in the same read, a
  later close line on that prompt's physical line was also taken as a close
  line; one read of the same bytes did not take it as one. If the client never
  prints its close line, or a device or program on it printed the `logout`, the
  next close line is taken as the missing one; when that was the outer
  connection's own close, its colors stay. Versions 0.2.1 to 1.6.6 have the bug
  (1.6.2 measured, the earlier ones read from their code); up to 1.1.1 any
  close line did it, for two nested devices with different colors.

### Release and QA

- The `watcher_failure_after_registration_restores_cleans_joins_and_returns_cause`
  test now waits until its child ignores the hangup before it fails the
  watcher. It waits for the killed process group to be gone and for the
  watcher's stored error before it reads them. On Linux runners the group was
  still signalable immediately after cleanup and gone at the next check. No
  product behavior changed.

## 1.6.6 - 2026-12-03

### Fixed

- Since 1.3.0 on macOS, a SIGCONT delivered while PrismTTY's session handler
  was in flight or being removed could end the wrapper by signal 19 or leave
  it stopped while it appeared to be running. Since 1.2.0, a SIGTSTP,
  SIGTTIN or SIGTTOU delivered near the end of a session could also take the
  default action during handler give-back, losing the requested stop or
  ending the wrapper. PrismTTY now leaves the inherited SIGCONT action
  unchanged and observes delivered continues with kqueue. An inherited
  ignored action remains ignored through the wrapped command's exec, and an
  inherited caught handler can still run. Direct continues recheck raw mode
  and terminal size but are not forwarded to the wrapped command; several
  deliveries can coalesce into one recheck. Each macOS PTY session uses one
  additional close-on-exec descriptor for the kqueue.

  On its ordinary path, a watcher-source failure prevents or cleans up the
  child, retries cooked restoration, joins the watcher and returns the first
  source error; an End published separately can decide the result instead. Its
  last resort exits 1 after eight seconds. It cannot run while a process-wide
  SIGSTOP holds the process, and fires on resume if the deadline passed. If it
  fires first, PrismTTY can leave a registered child. If it fires while spawn
  has forked but has not returned a pid, that unregistered child cannot be
  targeted and can remain until its own terminal or parent-loss behavior ends
  it. If every terminal restore fails or one never returns, terminal mode
  remains unknown and can be raw. The ordinary four-second ending-signal
  deadline is unchanged.

  Normally, one SIGCONT sent after both PrismTTY and its command have been
  observed stopped resumes the supervised stop. macOS can report a stop a
  moment before the process is suspended; a continue sent in that moment can
  be lost by the system, and another continue then resumes it. A continue
  delivered before or across the stop can also require another continue.
  Continue observation and raw-mode restoration remain asynchronous, so input
  can still echo or a canonical read can occur during the cooked interval. A
  caller's caught handler and signal mask can delay delivery, and PrismTTY
  does not make that handler safe.

  For a formerly default SIGTSTP, SIGTTIN or SIGTTOU, macOS now keeps a small
  caught stop handler after the session. It raises SIGSTOP, so it also stops
  orphaned process groups, a waiter sees SIGSTOP rather than the original
  signal, repeated deliveries can stop more than once, and SA_RESTART can
  change an interrupted call's result. The caught action remains after an
  in-process `cli::run` returns and is inherited by a later fork until exec.
  Checked on macOS 15 on Apple silicon and on x86-64, and on macOS 26 on
  Apple silicon. Other macOS versions, and macOS 26 on x86-64, have not been
  verified for this change.

### Release and QA

- The `a_job_left_behind_keeps_the_colors_until_it_is_gone` test now waits for
  a second foreground read before requiring local colors to return. A sampled
  read that also drains its command line can credit an older pending line, and
  the product does not promise credit to the new command in that read. No
  product behavior changed.

## 1.6.5 - 2026-12-03

### Fixed

- Since 1.2.0, when more than one rule hit a bounded regex match error in a
  `profiles test` fixture, the command named only the first and stopped before
  writing the rendered bytes from the operation that found it or anything
  later. It now writes the whole rendered fixture, then fails once and names
  each rule once in rule order with the same message a session uses. A match
  error still switches that rule off for the rest of the fixture, and a line
  longer than 64 KiB is still split across fixture chunks.
- Since 1.0.6, the generic profile colored the zone of a scoped IPv6 address
  as a syslog severity when the interface name looked like a severity tag.
  Since 1.0.8, which colors IPv6 addresses, that split such an address into
  two colors. Such zones now keep the address color. Real syslog tags keep
  their severity colors at line start and after whitespace, log-prefix colons
  and timestamps, including IOS XR four-part tags. An IPv6 zone still holds at
  most 16 punctuation-led parts after its first.
- In 1.6.3 and 1.6.4, a custom rule that started with a PCRE2 assertion could
  be refused when quoted text inside it looked like a resource limit setting.
  Quoted `(*NO_JIT)` text there could also make the rule use the interpreter
  when the JIT compiler was available. The leading-item scan now stops at
  syntax that cannot be a PCRE2 start item. An actual leading match, depth,
  recursion or heap setting above PrismTTY's own limit is still refused.

### Release and QA

- The privacy scan no longer ends in a traceback when a tracked path in its
  binary-file pass has become a directory or is a checked-out submodule.
  Versions 1.3.13 to 1.6.4 have the bug. A non-regular entry is now closed and
  skipped, and the other files still decide the result. The scan also finds
  an address outside the documentation ranges in the name of any tracked or
  untracked nonignored file, and in the stored target of a tracked symbolic
  link. IPv4 addresses in tracked names and link targets passed from 0.2.6 to
  1.6.4, and IPv6 addresses passed from 1.2.0 to 1.6.4. Documentation-range
  addresses remain allowed. A symbolic link is still never followed, a link
  in place of a parent directory still makes the path unreadable, and ignored
  untracked paths are still outside the scan.

## 1.6.4 - 2026-12-02

### Security

- Since 1.0.0, a process that could rename entries in the runtime directory,
  or in a parent directory it could write to, could make a starting session or
  `prismtty --reload` delete the files of another directory, or empty a file
  through a hard link named after a starting session. Since 0.2.1,
  `prismtty --reload` could also overwrite a file through a hard link named
  `reload` or a replaced runtime directory, and replacing the runtime directory
  could send a running session someone else's reload request. Each session now
  checks the runtime directory and `pids.d` and keeps using those exact
  directories while they exist, and PrismTTY writes PID files and the `reload`
  marker only after creating them. Renaming or replacing an existing runtime
  directory no longer redirects a running session. If that directory is
  deleted, the session detects that on a later output chunk, not at once. While
  the location cannot be used, it retries at most once per second and live
  reload is unavailable. Once the session can check and use a directory created
  in the same location, live reload can continue. On Linux, detection requires
  the removed open directory to report a link count of zero; a file system that
  keeps the count above zero is not covered.

### Fixed

- One rule message no longer hides the others. Once PrismTTY had named a rule
  that a match error switched off, it named no other such rule in that
  session, and it never gave the warning that a rule has spent five seconds
  matching. Once it had given that warning, it named no rule that a match
  error switched off. So the output decided which message you saw: up to 1.6.2
  a long IPv6 zone hid the warning about a slow rule of your own. Versions
  1.2.0 to 1.6.3 have the bug. Each rule that a match error switches off is
  now named once, when the read, the drawing of held-back typing or the end of
  stream that found the error is done. The output of that read now reaches the
  terminal in front of the message; before, the message could come first. The
  slow-rule warning is still given once, and one read can give both. A
  successful reload starts the messages over. A message can still be lost when
  PrismTTY itself is ended by a signal or when stderr cannot be written.

## 1.6.3 - 2026-12-02

### Security

- Since 1.2.0, a rule file could raise PrismTTY's PCRE2 match or depth limit.
  A rule's own `(*LIMIT_MATCH=...)` or `(*LIMIT_DEPTH=...)` at the start of
  its pattern came after PrismTTY's, and PCRE2 used the later one. A rule that
  sets `LIMIT_MATCH`, `LIMIT_DEPTH`, `LIMIT_RECURSION` or `LIMIT_HEAP` above
  PrismTTY's own limit is now refused when its rules are compiled: at start,
  and at a reload or a profile switch during a session, which is then ignored
  while the old rules stay. A lower setting still works. A match that PCRE2
  runs without its JIT compiler now also has a heap limit of 4,096 KiB: one
  rule could take PrismTTY to about 186 MB before the depth limit stopped it,
  and the same rule now stops at about 14 MB. The heap limit is for one match
  of one rule. A rule that colors its whole match and runs without the JIT
  compiler also kept the memory of its largest match for as long as its rules
  stayed loaded, so a rule file made of many such rules held it many times
  over: about 2 GB was measured with 470 rules, inside the limits of 512 rules
  and 256 KiB of patterns. Such a rule, and one the JIT compiler refuses, now
  frees that memory each time it has searched a piece of output, and the same
  file peaked at about 25 MB. Rules that run with the JIT compiler are
  searched as before.

### Fixed

- After you left a device over a shared ssh connection (OpenSSH's
  ControlMaster, such as `ControlMaster auto` in `~/.ssh/config`), the
  device's colors stayed at the laptop's prompt and on the lines after it.
  Through a shared connection ssh prints `Shared connection to NAME closed.`
  instead of `Connection to NAME closed.`, and with a device that prints no
  `logout` before it PrismTTY saw no end of the connection. That line now ends
  the connections the plain one does. As with the plain line, a device that
  prints it while you are still connected switches the colors early, and so
  can a program you run inside a connection that shows ssh's own close line on
  a line of its own, such as a tool that runs ssh for you on a jump host, when
  no `ssh` was typed inside that connection: until now only the plain line did
  that. Versions 1.0.7 to 1.6.2 have the bug (1.6.1 and 1.6.2 measured with a
  real shared connection, the earlier ones read from their code).
- Under a umask that takes the owner's bits away, such as 0377 or 0777,
  `--trace-io` refused the trace file PrismTTY had just created: the file was
  made 0400 or 000, the check that a trace file is 0600 failed, the wrapped
  command did not run, and the file was left behind, so the next run was
  refused too. Versions 0.2.6 to 1.6.2 have the bug. When nothing is at the
  path, PrismTTY now creates the file there and sets it to 0600 through the
  file it opened, whatever the umask. A file or symbolic link already at the
  path is checked as before and never changed, so a 0400 or 000 file left by
  an earlier version is still refused: delete it.
- The generic profile's IPv6 address rule is no longer switched off for the
  session by one line that holds an IPv6 address with a zone of many parts,
  such as a request path in a web server's log that holds `fe80::1` and then
  the zone `%a.a.a.a` and so on. Measured with PCRE2 10.46 on an Apple silicon
  Mac and one-letter parts: with JIT, 817 or more parts after the zone's first
  (a line of 1,643 bytes) made the rule run out of its JIT stack. Where PCRE2
  runs without JIT (a library built without it, or a system that refuses it),
  331 parts (671 bytes) made it run out of its depth limit. PrismTTY then
  printed `rule 'IPv6 address' stopped after a bounded regex match error` and
  colored no IPv6 address after that read until a reload. Versions 1.3.1 to
  1.6.2 have the bug. A zone now holds at most 16 parts after its first, each
  led by `-`, `.` or `_`. Zones with 16 or fewer such parts are colored as
  before. In a longer one, the address and at most the zone's first 16 parts
  are colored when the parts are led by `-` or `_`, and only the address when
  they are led by `.`. The rule's pattern is 5 bytes longer, so a
  configuration of your own that fit beside the generic profile with fewer
  than 5 bytes to spare no longer fits.

### Release and QA

- The privacy scan no longer passes a private address in most text that git
  reads as binary. Its address checks use `git grep -I`, which skips such
  files: text with a NUL byte in its first 8000 bytes, as a telnet capture has
  after a bare carriage return, text in UTF-16, and text that `.gitattributes`
  marks `binary` or `-diff`. The IPv4 check skipped them from 0.2.6 on, the
  IPv6 check from 1.2.0 on. Now a file git reads as binary fails the scan,
  which names it, unless its first bytes mark it as a PNG, whose text chunks
  are read as before, a WebP image, an MP4 or QuickTime file with an ftyp box,
  a TrueType, OpenType or WOFF font, or a zip, gzip, xz, zstd or bzip2
  archive. A text file that begins with those bytes is still not read. An
  empty file still passes.
- The privacy scan finds a host name under `.corp`, `.internal`, `.lab`,
  `.lan`, `.local` or `.localdomain` in any case. From 0.2.6 on, a name in
  capitals passed, and Kerberos realms and directory domains are often written
  that way. A home directory path in capitals is found too.

## 1.6.2 - 2026-12-02

### Fixed

- After a command you run at the local shell switches the colors, such as
  `cat` of a saved device log, the laptop's colors may now come back after the
  shell's next prompt, if these checks pass. PrismTTY used to keep the
  device's colors for the rest of the session. The check runs once the
  terminal has been quiet for 250 ms after the prompt, or with the next key
  you type, and it can decline. The colors come back only when all of these
  hold:

  - the terminal's foreground process group, sampled at the check, is the
    shell's;
  - the foreground group sampled after the read that brought the prompt was
    the shell's, and the output's last line ends with the prompt the command
    was typed at;
  - a foreground group other than the shell's, a job of its own, was sampled
    while the command ran;
  - every such job sampled since the laptop's colors were last active has no
    process left;
  - the foreground group sampled after each read that switched the colors
    was such a job's;
  - the shell's process runs the same executable, with the same arguments,
    as at its first output (an `exec` of the same program with the same
    arguments is not seen);
  - the shell has no living child process in its session and no other
    process is in its own process group: no job in the background or
    stopped, also none disowned or under `nohup`, no process of a pipeline
    still running, no program run with job control off. A process in
    another process group whose parent has ended (powerlevel10k's
    gitstatusd), a child that has ended, and a child on a terminal of its
    own (zsh-async's worker) do not count.

  Anything PrismTTY cannot find out counts as no. It asks the terminal only
  while a command you typed at the local shell is watched.

  So the colors stay as before for a command that runs no job of its own (a
  builtin, a function that runs no other program, job control off); a command
  whose whole output and the next prompt arrive in one read; a line that
  starts with `exec`, and everything after the shell's process runs another
  program or the same one with other arguments; while the shell has any job
  in the background or stopped; output of a background job; a prompt that
  changes between the command and the next prompt (a clock, an exit status);
  more than 8 such jobs; and, on Linux, a `/proc` entry that cannot be read
  or a `/proc` mounted with `hidepid`. Sessions you open by typing `ssh`,
  `mosh`, `telnet`,
  `screen`, `cu`, `minicom` or `picocom` are left to the close messages and
  the rules for leaving a device, not to this check. Other systems than macOS
  and Linux never restore.

  Known limits:

  - After a job declined the check, the colors do not come back by themselves
    when it ends while nothing more is drawn. The same prompt drawn again
    checks again (zsh draws it when a job ends, by default), and so does the
    end of a later command typed at the prompt. The next key you type at
    that prompt checks again only if the check was declined because the
    listing of the shell's processes did not prove the shell alone (a job
    started in the background, for example), not if it was declined because
    a job that a watched command ran in the foreground was still alive (one
    stopped with Ctrl-Z, for example). If the colors have not come back when
    you enter another line, one more command must be seen running as a job
    of its own and end; `kill %1` is not one.
  - A line whose first key comes when other output has followed the prompt
    (a background job's output, or zsh's notice that a job ended) is not
    checked: the colors stay, also through builtins typed after it, and can
    come back when the next command that runs a job of its own, typed at a
    prompt the shell has drawn, ends, if the checks pass.
  - A program started at the moment the colors come back, its line entered
    while the check runs or pasted with its Enter, can start in the laptop's
    colors, as a program started just after them does; it is colored once it
    identifies itself, for example with its banner. The same holds for a
    connection started in the background after the colors came back, also
    after `fg`.
  - PrismTTY cannot tell which program wrote a line. A program that is no
    longer the shell's job, because it left the shell's session or because
    the process that started it has ended (`(ssh host &)`), and goes on
    writing device output is drawn in the laptop's colors once the prompt is
    back, even while it is still connected. `ssh`, `telnet`, `screen` and the
    serial clients stay in the job you start unless told to leave it, as
    with `ssh -f` or `screen -dm`.

  No promise is made that a connected device always keeps its colors. Only
  colors change, except that with `--show-profile` and an unread stderr,
  terminal output waits until stderr drains.
- On macOS, a window resize delivered on another of PrismTTY's threads at the
  moment a session ended could end PrismTTY by SIGWINCH, or crash it when
  SIGWINCH was inherited ignored, with the terminal left in raw mode. In the
  shipped program it needs resizes that overlap, so it is rare. PrismTTY now
  leaves its own handler on SIGWINCH there, which does nothing after the
  session. Versions 1.0.0 to 1.6.1 have the bug.
  Known limit: at the end of a session on macOS, a SIGTSTP, SIGTTIN, SIGTTOU
  or SIGCONT delivered on another thread at the moment its default action is
  put back can end PrismTTY by that signal instead of stopping or continuing
  it; at a normal end PrismTTY has already tried to restore the terminal
  then.
- PrismTTY's SIGWINCH handler now leaves errno as it found it; a failed write
  to its pipe could change errno under the code the resize interrupted.

## 1.6.1 - 2026-12-01

### Fixed

- When PrismTTY records a signal that ends it, such as SIGTERM, SIGUSR1 and
  SIGUSR2 sent after the record are no longer passed on, and each of
  PrismTTY's threads that takes one of them after that now blocks both for
  itself (on macOS, and on Linux on x86-64 and ARM64), so that a flood of them
  no longer keeps a thread busy; elsewhere they are not passed on after the
  record, but each one is still taken. Before, PrismTTY ran its handler for
  every one, and a flood faster than that handler (seen on Linux at about a
  million signals a second) kept PrismTTY's main thread in it: a command that
  cleaned up and exited by itself then gave 128 plus the signal after about
  four seconds instead of its own exit code. Versions 1.5.0 to 1.6.0 have the
  bug. Known limit: when the command ends without such a signal, SIGUSR1 and
  SIGUSR2 stay caught only until PrismTTY gives its signals back, when the
  caller's previous actions resume, and a flood of them can delay the end
  until then.
- A signal that ends PrismTTY, arriving while PrismTTY gave its signals back
  at the end of a session, could put SIGUSR1 or SIGUSR2 back to its earlier
  action after that signal was recorded; one sent before PrismTTY caught them
  again then ended PrismTTY by that signal instead of with the command's
  status. SIGUSR1 and SIGUSR2 are now given back last and never once such a
  signal is recorded, and when such a signal comes just after they were given
  back, PrismTTY first catches again those of them it had caught, unless that
  sigaction fails. Versions 1.5.0 to 1.6.0 have the bug. Known limit: a
  SIGUSR1 or SIGUSR2 that is being delivered while PrismTTY gives them back,
  or catches them again, can still take its previous action, as in 1.6.0.

## 1.6.0 - 2026-11-30

### Changed

- In a UTF-8 locale an isolated invalid raw byte in ordinary text, a byte
  from 80 to 9F that is not part of a UTF-8 character (from a cut character
  or a legacy code page), is ordinary text, as on a terminal that reads
  UTF-8. The ordinary text after it is no longer held back to the line end,
  lost at the end of the output or past 16 KiB, left unhighlighted, or
  removed by `--sanitize` and `--strip-ansi`, and profile detection reads it.
  A byte from that range inside an ESC, CSI or string that is already open
  still belongs to that control and may be removed with it; a raw `9C` no
  longer ends a 7-bit string. The locale is inferred from the text of
  `LC_ALL`, `LC_CTYPE` and `LANG` (the first that is not empty must name
  UTF-8), not checked. On a terminal that reads 8-bit bytes behind a UTF-8
  locale this lets C1 controls, an OSC 52 opened by a raw `9D` included,
  through both flags; see SECURITY.md. Other locales are unchanged.
- In a UTF-8 locale a highlight no longer widens over an invalid byte, one
  from A0 to BF included: for `up A0 next` with `up` highlighted the
  highlight now ends before `A0`, where 1.5.3 ended it after. When a filter
  processes the bytes there, it drops a `C2` that begins no character.
  `profiles test` with `--sanitize` or `--strip-ansi`, which filters its
  whole fixture at once, therefore drops a `C2` that ends the fixture, where
  1.5.3 kept it; the stream still writes it.
- In a UTF-8 locale the color restored after a highlight is not taken from
  the UTF-8 form `C2 9B`, so on a terminal that runs that form a style it
  set is not restored after a highlight and one it ended can come back
  there: for `ESC[7m failed C2 9B 3 LF 1m next` with `failed` highlighted,
  PrismTTY ends the highlight with `ESC[39m` where 1.5.3 wrote `ESC[31m`.
  Its cursor save and restore and its alternate-screen switches are not
  followed either, so on such a terminal the color restored after them can
  be the wrong saved one: for `ESC[34m C2 9B ?1049h ESC[31m C2 9B ?1049l`
  and then a highlighted word, PrismTTY restores red where 1.5.3 restored
  blue. The prompt-echo handling and the choice to close a highlight
  before a line end still read that form, as 1.5.3 does.
- With `--sanitize` in a UTF-8 locale, after `90 text 9C` earlier in the
  session the bytes are now kept as text that is not valid UTF-8, and later
  reads that redraw a prompt are written as they came for the rest of the
  session, where 1.5.3 removed the string and colored their lines. After
  `x C2 A y` the lone `C2` is now dropped and such reads are colored, where
  1.5.3 kept the `C2` and wrote them as they came for the rest of the
  session.

### Known limits

- In default mode, after an ESC and a byte from 80 up, which a terminal like
  xterm ignores while it holds the ESC open, a highlight can end an OSC
  string the terminal opened there, and the `^` written for an unfinished
  ESC at the end of the output can start a PM string. 1.4.1 does both after
  `ESC FF`; in a UTF-8 locale a raw byte from 80 to 9F now does too.
  `--sanitize` drops the ESC in both cases.
- On a terminal `--sanitize` does not neutralize every incomplete control at
  the end of input: an unfinished ESC can reach the terminal, and the next
  program to write there can finish it.

## 1.5.3 - 2026-11-30

### Fixed

- In interactive output, complete lines that arrive in the same read as a
  prompt redrawn with a cursor move can now be colored, as they are when they
  arrive alone. zsh's right prompt and a device prompt redrawn with `CSI G`
  are such redraws, and ssh or a slow link often delivers a command's last
  lines in the same read. Before, any read that held a cursor move was written
  as it came. PrismTTY colors those lines only when the read ends in text
  shaped like a prompt, such as `host% ` or `R1# `, on a row whose cursor it
  can follow, and nothing in the session so far is excluded by the rule in
  [PROMPT-REDRAW-COLORING.md](https://github.com/inxbit/prismtty/blob/main/PROMPT-REDRAW-COLORING.md),
  which also lists the controls it follows. It tests the shape of that text,
  not the shell's actual prompt. Every other such read is written as before.
  Piped and file output, `profiles test` and the library's
  `Highlighter::highlight*` are unchanged.

  These keep such reads as they came for the rest of the session:
  - a control that is not on the list, such as VT52 mode, a soft reset
    (DECSTR) or a character set designation other than ASCII as G0;
  - local echo (`--local-echo`);
  - a program that saves the cursor while a scroll region remains set (even
    across the full screen) or another state in the document's Followed
    states table is on, as apt's and dpkg's progress bar does;
  - a window title or directory holding a character whose UTF-8 form has a
    byte from 80 to 9F, such as `界` or `❯`;
  - under a locale that is not UTF-8, any text past ASCII, in the output or
    in a title; under a UTF-8 locale, text that is not valid UTF-8.

  Known limits:
  - If a later read moves the cursor back into one of those lines and
    rewrites only part of it without erasing, the text left untouched keeps
    its color.
  - PrismTTY sees only the output that passes through it. A state the
    terminal was in before PrismTTY started, output another program writes
    to the terminal directly, and a different terminal attached to the same
    session later by a tool that does not keep the screen, such as dtach, are
    not seen. Then a read can move back over those lines and leave color on
    part of them, or show the added colors as text.
  - PrismTTY takes a UTF-8 locale to mean that the terminal reads UTF-8. A
    terminal that reads 8-bit bytes under a UTF-8 locale can take a byte of
    a character for a control.
  - A terminal resized after PrismTTY read its size, and before it drew the
    read, can stop a move at another edge than PrismTTY expected and leave a
    prompt written over with those lines colored.

## 1.5.2 - 2026-11-30

### Fixed

- Leaving a device that you reached from another device can now return to the
  first device's colors, where PrismTTY used to keep the colors of the device
  you left. In short: after `exit`, `quit`, `logout` or Ctrl-D on the inner
  device, the colors return when the outer device's prompt is back and the
  first command you type there is shown as you typed it. If that first command
  is edited or recalled (Backspace, Tab, an arrow key, a history recall), the
  colors stay as before. The exact conditions follow. It watches for two
  exchanges:

  - After you type or paste `exit`, `quit` or `logout`, or press Ctrl-D on an
    empty line, on a device you opened by typing `ssh`, `mosh` or `telnet` on
    another device, the output shows `[Connection to NAME closed by foreign
    host]`, where NAME is the host you typed in that command, and the first
    prompt after it is exactly the prompt you were at when you opened that
    connection. The exit line may be edited with Backspace or Ctrl-U; a line
    edited with the arrow keys, Tab, Ctrl-W or another control key, or
    recalled from history, does not count. The prompt must end within the
    first 512 bytes after the echo of your exit line (for Ctrl-D, after the
    `exit` or `logout` line the device shows for it, if any), counting bytes
    as the terminal receives them, escape sequences not counted. The close
    line and the prompt must come within 3 seconds of PrismTTY handling the
    Enter or the Ctrl-D.

    A prompt shown as a complete line confirms at once, unless it follows an
    Enter alone (see below). A prompt waiting for input confirms only when the
    next line you type there, with at least one character before its Enter, is
    followed by exactly those bytes: from your first key to your Enter, every
    byte the terminal shows (escape sequences not counted) is the next byte you
    typed, and the Enter is matched by a carriage return or a line feed. The
    colors change at that line end. The prompt line and the part of that first
    command shown before its line end are drawn in the colors of the device you
    left; an echo that arrives in the same read as its line end, as in a paste,
    is drawn in the parent's colors. Everything after that line end, in the
    same read or later, is read in the parent's colors like any other output,
    so a banner there switches to the next device; if that device's rules
    cannot be built, the return still stands and the parent's colors are drawn.
    Pasted text counts as typed; arrow keys, focus reports and paste markers
    are not keys and are ignored. Once the prompt waits, the line may be typed
    later than 3 seconds if no other output comes first. A line of 512 bytes or
    more before its Enter keeps the colors.

    An Enter alone at the waiting prompt does not confirm. The parent prompt
    shown again for it, as a complete line or as the next waiting prompt, does
    not confirm either; the next line you type at that waiting prompt confirms
    it as above. After an empty line, the output is bounded by the 512 bytes,
    still counted from the end of the echo of your exit line (the bracket and
    everything shown since count), not by the 3 seconds. PrismTTY treats a line
    that is not followed by its echo as typed at the device you are still on: a
    connection that line opens is not judged against that prompt later. So is
    the next line typed at that prompt after Ctrl-C or Ctrl-D ended the line,
    unless the device showed a new line first; this ends when a connection
    opens or closes.

  - After Ctrl-] and `quit` (or `q`, `qu`, `qui`) in telnet, the output shows
    telnet's own `telnet> quit` line (or `telnet> q`, `telnet> qu`, `telnet>
    qui`), ending after your Enter and within 4,096 bytes of the Ctrl-], and
    the first non-blank line after it is `Connection closed.` or `Connection
    closed`, starting within 256 bytes of the end of that line. This rule has
    these byte bounds and no time limit. Every telnet you went through must
    have announced its escape character (`Escape character is '^]'.`). The
    first telnet that announced `^]` is closed, with every device you opened
    from it, and a close message printed before telnet's line cancels the
    exchange.

  Missed, so the colors stay as before: a close shown after 3 seconds or past
  512 bytes; a close after you typed ahead of the parent prompt; at a waiting
  parent prompt, Backspace, Ctrl-U, Tab, a first Ctrl-C (which prints `^C`) or
  another control key, output that is not the echo of what you typed (a log
  message, a redraw, a completion, a history recall, or an arrow key or paste
  marker shown as `^[[A` or `^[[200~`), and a parent that does not echo what
  you type (`--local-echo` does not count: its echo is not the device's
  output); a parent prompt that changed (configuration mode, a clock or status
  in the prompt); a telnet that printed no escape announcement, a custom
  escape (`-e`, `-E`, `-r`, or another announced character), telnet's `close`,
  `!` and `z`; and a telnet whose connection drops with a bare `Connection
  closed.` line, which a still-connected telnet session can also print. The
  clock is checked when PrismTTY reads output, so a stopped or very slow
  session can also miss a close.

  Outside these two exchanges, the close messages PrismTTY already recognized,
  such as `Connection to NAME closed.`, `Connection closed by foreign host.`
  or a `logout` line, still end a connection as before.

  PrismTTY trusts these lines. A device, or a logout script on it, that prints
  the same lines while you are still connected, for example a saved session
  log or a configuration that holds the parent prompt as a line, switches the
  colors early; so does a device that, still connected, shows the bracket and
  the exact parent prompt and then exactly the bytes you type and a line end,
  whether it echoes them or prints the same bytes by chance. The echo cannot
  show which program printed it. Only colors change, with one exception: with
  `--show-profile` and a stderr that nobody reads, the read that confirms the
  switch waits until stderr drains, and terminal output waits with it.

## 1.5.1 - 2026-11-27

### Fixed

- In interactive output, a prompt with a colored background, or drawn in
  inverse or underlined, no longer bleeds into the typed command, the output
  after it, and a next prompt that sets no style of its own, when the
  prompt's own reset comes after the prompt on the same line. On a line it
  takes for a prompt and a typed command, PrismTTY removes the program's SGR
  sequences after the prompt and writes `ESC[39m`, or `ESC[0m` with
  `--no-minimal-reset`, before the command; that removed the prompt's reset
  too. In place of each SGR it removes, it now writes the end of each of
  these styles that the removed SGR ended and the terminal still shows:
  italic, underline, blink, inverse, hidden text, strike-through, overline
  and the background (SGR 23, 24, 25, 27, 28, 29, 55 and 49). PrismTTY
  writes at the same moments as before, and piped output is unchanged.

  Later highlights follow the ended style. The restore after a highlight
  sets the program's styles without it: for example, after a prompt with a
  blue background, the restore that 1.4.1 wrote as `39;44` after a
  highlight with a background is now `39;49`. Where a highlight closes
  stays as in 1.4.1, also before a blank or a line end for an inverse,
  underline, strike-through or overline that was ended.

  What this does not cover:

  - With the default minimal resets, a bold or faint prompt still bleeds
    into the command and the output after it: SGR 22 ends bold and faint
    together, and writing it where only one of them ended would need to know
    the terminal's state. With `--no-minimal-reset`, the `ESC[0m` written
    before the command ends them there.
  - The foreground is not ended where the prompt's reset stood; the reset
    written before the command ends it.
  - Fonts and the rarer styles (proportional spacing, framed, encircled,
    ideogram lines, superscript and subscript, and the underline color) are
    not ended, so framed, encircled and ideogram lines (SGR 51, 52 and 60
    to 65) stay on, as in 1.4.1.
  - A reset written with an extended color (`38`, `48` or `58`), a colon
    form such as `4:0`, more than 16 parameters, a parameter above 65535, or
    a C1 introducer (a raw `9B` or `C2 9B`) is left as before, because
    terminals read these differently.
  - Once the program pushes or pops xterm's SGR stack (XTPUSHSGR `CSI # {`
    or `CSI # p`, XTPOPSGR `CSI # }` or `CSI # q`), also a pop without a
    push, PrismTTY writes no style end for the rest of the session, and from
    that push or pop on it writes what 1.4.1 writes. PrismTTY does not
    follow the stack, and a pop can bring back a style an end was written
    for. A style ended before the first push can come back at a later
    highlight, as in 1.4.1. RIS, DECSTR and SGR 0 do not lift this, because
    xterm keeps the stack through them.
  - A removed reset's other effects are not reproduced: on a terminal where
    SGR 0 also closes an OSC 8 hyperlink, such as WezTerm, the link still goes
    on over the typed command.

## 1.5.0 - 2026-11-27

### Changed

- SIGUSR1 and SIGUSR2 sent to PrismTTY no longer end it with 128 plus the
  signal. PrismTTY passes them to the command it started, alone, while that
  command runs, as `kill -USR1` of the command would without PrismTTY, and
  the session goes on with the terminal in raw mode. Signals of one kind can
  coalesce, and one that arrives after PrismTTY began to end the session is
  not passed on. A signal that PrismTTY inherited as ignored or blocked, as
  `nohup` leaves SIGHUP and a script's background job leaves SIGINT and
  SIGQUIT, is still not passed on and does not end PrismTTY, for SIGUSR1 and
  SIGUSR2 as for the signals that end it.

  A worker that handles SIGUSR1 while the command PrismTTY started ignores it
  gets nothing, and a shell that leaves SIGUSR1 at its default action dies
  from it and ends the session with 128 plus the signal. To reach a server
  started through a shell, start it with `exec`
  (`prismtty -- sh -c 'exec server'`) or send the signal to the server's own
  pid.

- When PrismTTY is sent SIGTERM, SIGHUP, SIGINT, SIGQUIT or another signal
  that ends it, and the command exits by itself, PrismTTY now draws the output
  that reached it and exits with the command's exit code instead of 128 plus
  the signal. A SIGTERM handler that exits 0 gives 0 and one that exits 7
  gives 7, and a shell that reports its worker's death by SIGKILL as 137 gives
  137. A supervisor that reads 143 as stopped now sees the command's code.

  The teardown is the one of 1.4.0: while the command runs, the signal goes to
  its process group, and what is left of the group is killed as soon as the
  command exits, or after two seconds. The command has exited by itself when
  its wait status is an ordinary exit, even one that came near or after the
  two seconds. The code describes the command PrismTTY started, not its
  process group: 0 does not mean that every process in the group finished
  cleanly.

  The end stays as abrupt as in 1.4.0, with 128 plus the signal, when the
  command was killed by a signal or could not be collected, or when the normal
  end cannot complete within about four seconds of the signal, as when nothing
  reads PrismTTY's output; output not yet drawn can then be lost. The four
  seconds count while PrismTTY is not stopped; on macOS a PrismTTY that leads
  its terminal's session also waits, as it exits, while output it wrote to that
  terminal is still unread. When PrismTTY was sent SIGINT and the command died
  from it, PrismTTY still ends by SIGINT, and a command that dies from SIGINT
  after PrismTTY was sent SIGTERM still gives 143. PrismTTY acts on the first
  ending signal recorded before the final pending-signal check in its shutdown
  handoff, including one recorded while the session is ending; a later recorded
  ending signal does not replace it. If none is recorded by that check,
  PrismTTY gives the signals back to their previous actions. Give-back and any
  reinstallation of PrismTTY's handlers each use one `sigaction` per signal, so
  a signal during either transition can take its previous action or reach
  PrismTTY's handler. A handler that entered earlier but records an ending
  signal only after the final check has no taker; that signal does not change
  the session's otherwise determined result. After give-back completes without
  reinstallation, later signals take their previous actions.

  This changes two statements of the 1.4.0 entry below: a signal other than
  SIGINT sent to PrismTTY no longer always ends it with 128 plus that signal,
  and a command that handles a SIGINT PrismTTY passed on keeps its exit code
  instead of 130.

## 1.4.1 - 2026-11-27

### Fixed

- In interactive output, an open highlight no longer colors the blank line a
  line feed scrolls in, or the cells a carriage return goes back over, where
  it would show: when its style paints blank cells, or when the program's own
  inverse, strike-through, overline or underline without a color of its own
  draws blank cells in the foreground color. The highlight now closes right
  before the CR or LF:
  - For a CR or LF in the text under such a program rendition, it opens again
    right after the line end. A highlight whose own style paints blank cells
    closes there as before and opens again at the next text it matches.
  - For a CR or LF the terminal runs inside an escape or control sequence,
    such as `ESC [ 3 LF 1 m`, it closes before the whole sequence, which is
    kept whole, and opens again right after it.

  Text is drawn in the same colors as before. Piped and file output,
  `profiles test` and the library's `Highlighter::highlight*` are unchanged.

  What this covers, and what it does not:

  - The rule is for CR and LF only. VT and FF keep their bytes, because some
    terminals draw them as characters.
  - In a UTF-8 locale a sequence opened by a raw `9B` is text to the
    terminal, so only the line ends inside it leave the highlight. When the
    highlight already closes before such a sequence, because it saves the
    rendition or fills blank cells, its bytes are kept. A terminal that reads
    8-bit bytes behind a UTF-8 locale, the mismatch `SECURITY.md` describes,
    runs that sequence as a control, and the bytes now written inside it end
    it early, so it is drawn differently than before.
  - Only a whole control sequence that is ASCII after its introducer counts.
    The introducer is `ESC`, or a raw `9B` where the locale is not UTF-8.
    `C2 9B`, a sequence with a byte from 80 to FF after its introducer or cut
    short by one before its final byte, and the payload of an OSC, DCS, SOS,
    PM or APC string keep their bytes, even when a line end sits in the
    sequence.
  - `CSI K` right after a line feed still erases in the color of a
    foreground-only highlight that meets such a program rendition, as before;
    that is a separate issue. A highlight whose style paints blank cells
    already closes before it.
  - A line that wraps at the right margin has no byte to act on and is drawn
    as before.

## 1.4.0 - 2026-11-27

### Changed

- When the wrapped command is killed by SIGINT, PrismTTY now ends by SIGINT
  too instead of exiting with status 130, unless it had already been sent
  another signal or was started with SIGINT ignored or blocked (both below).
  A shell stops a loop typed at its prompt after one Ctrl-C only when the
  command it waited for was killed by SIGINT, so
  `for i in 1 2 3; do prismtty -- sleep 10; done` went on to the next round
  after Ctrl-C; at a zsh or bash prompt, and in a PrismTTY session around an
  interactive shell, it now stops as it does without PrismTTY.

  How PrismTTY ends depends on where the SIGINT went. When it reached the
  command without passing through PrismTTY (Ctrl-C typed while PrismTTY
  passes the keyboard on, or `kill -INT` sent to the command), PrismTTY first
  draws the command's last output, restores the terminal and removes its pid
  file. When PrismTTY itself was sent the SIGINT (Ctrl-C with stdin
  redirected, or `kill -INT` sent to PrismTTY) and the command died from the
  SIGINT that PrismTTY passed on, the end is as abrupt as the exit with 130 it
  replaces: PrismTTY restores the terminal, collects the command and removes
  its pid file, and output not yet drawn can be lost, such as a last line
  without a line end, the reset of an open highlight colour, or its record in
  the trace. When PrismTTY had been sent a different signal, such as SIGTERM,
  and the command then died from SIGINT, PrismTTY still exits with 128 plus
  the signal it was sent.

  What a caller sees. In a shell, `$?` is still 130. Where PrismTTY now ends
  by SIGINT, a program that reads the wait status itself sees a death by
  SIGINT: Python's `subprocess` reports -2 instead of 130, and `make` prints
  `Interrupt` instead of `Error 130`.

  What stays as before. A command killed by SIGQUIT, SIGTERM, SIGHUP or a
  crash is still reported as 128 plus the signal, and any signal other than
  SIGINT that PrismTTY is sent still ends it with 128 plus that signal. A
  command that handles SIGINT and exits keeps its exit code when the SIGINT
  reached it directly; when PrismTTY was sent the SIGINT and passed it on,
  PrismTTY exits with 130, as before. When SIGINT was ignored or blocked as
  PrismTTY started (`cmd &` in a script ignores it), PrismTTY still exits with
  130. A script that runs with the terminal on its stdin (`bash loop.sh`), and
  a zsh or dash pipeline where PrismTTY is not the last command, still go on
  after one Ctrl-C: those shells stop only when they receive the Ctrl-C
  themselves, and while PrismTTY holds the terminal in raw mode it is
  PrismTTY that receives it.

### Fixed

- The generic profile's good operational state rule (the green `up`,
  `connected`, `enabled` and so on) is no longer switched off for the
  session by a line that holds `not` and a long run of blanks. Where PCRE2
  runs without its JIT compiler (a library built without it, or a system
  that refuses it), `not` followed by 7,142 or more spaces, tabs or hyphens
  (measured with PCRE2 10.42 and 10.49) and no good-state word made the rule
  hit its match limit, and PrismTTY printed `rule 'good operational state'
  stopped after a bounded regex match error` and stopped coloring those
  words. With JIT the same took about 50,000 blanks in one buffer, more than
  one read holds. The rule now takes the
  blanks after `not` in one step. It matches exactly what it matched before,
  and its pattern is one byte shorter, so every configuration of your own
  that fit beside the generic profile still fits.

### Documentation

- Both READMEs and SECURITY.md now state limits that are left as they are:
  rules match bytes, and `(*UTF)` at the start of a rule matches characters;
  `--show-profile` reports no selection that stays `generic`; `--sanitize` and
  `--strip-ansi` guard a terminal that reads UTF-8 and do not remove every
  control; PrismTTY owns `pids.d` and `reload` in its runtime directory, and
  in a temporary directory other users can write to, a user who creates
  `prismtty-<uid>` first disables live reload for your sessions; highlighting
  of a file or pipe pauses while the alternate screen is active; with stdin
  redirected and the output on a terminal, a recording of that terminal holds
  CR CR LF, on purpose.

## 1.3.17 - 2026-11-27

### Fixed

- On Linux, a wrapped command killed by a real-time signal (32 to 64) is
  reported with exit status 128 plus the signal number, like any other signal
  death. PrismTTY printed `terminal mode error: EINVAL: Invalid argument` and
  exited 1: on Linux 6.8, `prismtty -- sh -c 'kill -50 $$'` gave 1 with that
  message and now gives 178 with no message. macOS has no real-time signals
  and is not affected.

  A failure to collect the command's exit status is now reported as an I/O
  error instead of a terminal mode error.

## 1.3.16 - 2026-11-26

### Fixed

- On Linux, a wrapped session ends when the wrapped command exits, as it
  already does on macOS. A background job that the command left behind with
  the terminal still open kept the session going: `sleep 600 &`, `disown` or
  `setsid` before `exit` in a wrapped shell, or anything that ignores SIGHUP.
  The terminal stayed in raw mode, Ctrl-C only printed `^C`, and the exit
  status came only when the job let the terminal go. On Linux 6.8,
  `prismtty -- sh -c 'trap "" HUP; sleep 6 & exit 3'` returned after 6 s; it
  now returns at once with status 3, and everything the command itself
  printed is drawn first. PrismTTY sends no signal to what the command leaves
  behind.

  This needs Linux 4.12 or newer. On an older kernel, and on WSL1, nothing
  changes and such a job still keeps the session open, because there the
  command's last output could be missed. The same holds when PrismTTY has no
  file descriptors to spare for it.

  What it costs. Output that a surviving background job writes after the
  command has exited may not be shown, as on macOS. Launchers that start a
  program in the background and exit (`ssh -f host cmd`, `setsid -f`,
  `sudo -b`, a script that ends in `cmd &`) end the session when the launcher
  exits, as they already do on macOS. A command that switches its terminal to
  a line discipline other than the ordinary one (N_TTY) and holds output back
  there can lose bytes it wrote. With file descriptors nearly exhausted, a
  later configuration reload can find none left.

### Documentation

- Both READMEs show how to page a wrapped command's output,
  `ptty cmd </dev/null | less -R`, and say what happens without the redirect:
  PrismTTY and the pager both read the keyboard and set the terminal's modes,
  and quitting the pager while the command still runs can leave the terminal
  in the pager's mode until `stty sane`.
- Both READMEs describe when a Linux session ends.

## 1.3.15 - 2026-11-26

Version 1.3.14 was tagged but never published. One of its new tests compared
two lists of descriptors in the order `ls` printed them, and failed in the
release workflow's macOS jobs, where the runner leaves more descriptors open
and `ls` needs a second row. The test now sorts both lists; nothing else
differs from what 1.3.14 would have been.

### Fixed

- Descriptors above 2 that the caller passes reach the wrapped command, as
  they do without the wrapper: `ptty cmd 3<file`, `--passphrase-fd 3`, and
  process substitution (`ptty diff <(a) <(b)` read "/dev/fd/63: Bad file
  descriptor"). Both ways of starting the command removed them: the PTY
  library closes everything above 2, and since 1.3.0 the start with a
  redirected stdin matched it on purpose. This release reverses that choice.
  A descriptor the caller marked
  close-on-exec still does not reach the command, and nothing PrismTTY opens
  itself does (the PTY, the `--trace-io` file, its signal pipe).
- A command that cannot be executed after it was found no longer aborts when
  started from a terminal. A program built for another CPU type on macOS, or
  a script whose interpreter is itself a script with a missing interpreter on
  Linux, ended with "fatal runtime error", exit 134 and, on macOS, a crash
  report. PrismTTY now prints its usual "Unable to spawn" message and exits
  with the shell's code, 126 or 127. A program for another CPU type gets 126
  with stdin redirected as well, where it got 1.
- When the current directory cannot be entered and `HOME` is not UTF-8, a
  command started with stdin redirected runs in the account's home directory,
  as it already did from a terminal, instead of failing. From a terminal, an
  account whose home directory entry is empty or too long now starts in `/`
  instead of failing.

### Changed

- Spawn failure messages from a terminal use the wording the redirected path
  already had; the exit codes of these failures are unchanged. A missing
  absolute path reads "because it does not exist" instead of "because it
  doesn't exist on the filesystem (ENOENT: No such file or directory)", a
  path that is not executable loses its "(EACCES: Permission denied)", an
  empty command name no longer lists each `PATH` entry as a directory, and a
  failure to enter the directory or to take the terminal names the program.

### Security

- PrismTTY is not a descriptor isolation boundary, and SECURITY.md now says
  so. Because of the first fix above, every descriptor the caller leaves
  inheritable reaches the wrapped command, including ones a terminal, IDE,
  multiplexer or launcher leaked to the shell that starts PrismTTY, exactly
  as they reach a command started without it. Up to 1.3.13 they were closed.
  A launcher that holds sensitive descriptors should close them or mark them
  close-on-exec before it starts PrismTTY.

### Documentation

- Both READMEs say that descriptors the caller passes reach the command.

### Known limits

- On a system where the PTY's name cannot be found (seen with musl in a
  chroot without `/proc`), a command started from a terminal is still
  started the old way: where `/dev/fd` can be listed the caller's
  descriptors are closed and a failed execution still aborts.

## 1.3.13 - 2026-11-25

### Fixed

- Wrapped output saved to a file has the line ends the command wrote.
  `ptty make > build.log` saved CR LF line ends, because the command writes
  to a PTY and a new PTY puts a CR in front of every LF. A CR LF the command
  wrote itself was saved as CR CR LF, on macOS a CR was doubled now and then
  (2 of 20,000 lines in one run), and with the keyboard on a terminal that
  expands tabs the file held spaces in place of tabs. The command's PTY now
  starts with output processing off when PrismTTY's output goes to a regular
  file, or to a pipe while stdin is not a terminal either (a CI job, a
  script, `ptty cmd </dev/null | grep 'x$'`). A command that turns the
  processing back on itself still gets it. Colors are added as before.

  Not changed: output on a terminal, and output in a pipe while the keyboard
  is on a terminal (`ptty ssh host | tee log`, `ptty cmd | grep x` typed at
  a prompt). There the pipe usually leads back to the terminal PrismTTY is
  holding raw, and only the command's PTY knows whether a LF means a new
  line or, for a full-screen program, one row down; the CR LF line ends
  stay. Add `</dev/null` to get the saved form in a pipe typed at a prompt.

  What this costs. A read from the PTY now holds more of the command's text,
  so the place where a read ends moves, and with it what depends on that
  place: a phrase such as `not reachable` can be colored in two parts where
  it was colored whole, and the 64 KiB start sample for profile detection
  reaches further into the output. A program that copies the saved bytes to
  a terminal that is raw at that moment shows lines that do not return to
  the left edge: `tail -f` of the file on the same terminal while PrismTTY
  runs, or a pipe reader on a terminal something else made raw. A terminal
  recorder run under PrismTTY with `> file` (`script -r`) records the same
  LF-only stream; use `| tee file >/dev/null` to keep the terminal stream.

### Documentation

- Both READMEs say when a wrapped command's PTY starts with output
  processing off, and that a pipe typed at a terminal keeps the PTY's usual
  output settings.

### Release and QA

- The publishing job of the release workflow runs in the protected
  environment `release`, which needs an approval and accepts only `v*` tags,
  and the crates.io trusted publisher is tied to that environment. Before,
  a `v*` tag on any commit could publish with that commit's own copy of the
  workflow. Creating a `v*` tag is limited to repository admins.
- The privacy scan reads the text chunks (tEXt, zTXt, iTXt) of PNG files,
  which CONTRIBUTING.md requires generated images to carry, and runs under
  `LC_ALL=C`, so a text line with one byte that is not UTF-8 no longer hides
  a private path or address on that line. The reader follows no symbolic
  link and fails the scan, naming the file, on a malformed or oversized PNG.

## 1.3.12 - 2026-11-25

### Security

- A relative home directory is ignored when PrismTTY looks for its
  configuration and profiles, as a relative `XDG_CONFIG_HOME` already was.
  With `HOME=somedir`, `~/.chromaterm.yml` and `~/.config/prismtty/profiles.d`
  were read from the current directory. Now every home-derived location is
  skipped, silently; an absolute `XDG_CONFIG_HOME`, `/etc/chromaterm` and
  `-c` still apply. This also covers a relative home returned by the account
  database when `HOME` is unset or empty.
- After a single shift (`ESC N`, `ESC O` or their C1 forms), each C0 control
  made the escape scanner walk back over the bytes it had buffered. A crafted
  50 MiB input took 147 s and now takes 0.86 s; the output is the same in
  default mode, with `--sanitize` and with `--strip-ansi`.

### Fixed

- A `not` that is drawn before its next word is drawn in the bad-state
  color. `status not connected` cut between `not ` and `connected`, by the
  end of a read or because `connected` was held back as the last word of a
  read, was drawn as a plain `not` and a green `connected`; the phrase is
  red when it arrives whole. The built-in bad-state rule now also matches a
  `not` followed by blanks or hyphens at the end of the text being matched.
  The green `connected` after it stays, and nothing changes about when text
  is drawn. The rule cannot see why the text ended, so a `not` is red
  wherever it ends a matched piece, whatever follows: a read that ends right
  after it or inside the next word (`file not ` then `found`), a last line
  without a line end, and on a terminal a line that ends in `not ` or
  `not-`. At a shell prompt that includes a pasted multi-line command with a
  line ending there, and a long command that wraps right after the letters
  `not`, also inside a word such as `notable`. On 2.7 MB of manual pages
  with 2,432 such phrases, 2 are red from a file and 14 in a terminal burst.
  The generic profile keeps its nine rules; its pattern text grows by 15
  bytes, which counts toward the 262,144-byte limit shared with your own
  rules.
- One invalid byte in the output no longer switches a `(*UTF)` rule off for
  the rest of the session. PCRE2 refuses a subject that is not UTF-8, and a
  rule that fails is switched off; a stray byte from line noise or a binary
  file did that to every UTF-mode rule. The rule now stays on, and in the
  read that holds the byte the search goes on behind the last invalid byte.
  A rule whose match depends on where the search starts (its text contains
  `\G`, `NOTEMPTY_ATSTART` or `(*COMMIT`) is not searched behind the byte,
  so it cannot color what it does not match. For such input there is no
  "stopped after a match error" warning, `--benchmark` counts no match
  error, and the library's fallible calls return `Ok`. A match-limit error
  still switches a rule off. This does not make UTF-mode rules work on
  output that is mostly not UTF-8; byte-mode rules, the default, are the
  choice there.
- The alternate-screen and save modes (47, 1047, 1048, 1049) are read as
  numbers, so `CSI ? 01049 h` is the switch. The parameter list follows
  xterm's 30 slots: past the 30th, digits run on into it across semicolons.
- A configuration refused for a reason that is not a regex (too many rules
  or pattern bytes; a color naming a capture group its pattern lacks) is
  reported in its own words. It was printed as a rule that failed to
  compile, with the message as the rule's name and an invented PCRE2 error.
  Real compile errors are unchanged. `HighlightError` keeps its one variant
  and two fields.
- `PRISMTTY_RUNTIME_DIR` set to an empty value is named as the reason live
  reload is off for the session, instead of "No such file or directory".

### Documentation

- Both READMEs name the system temporary directory as the default place of
  the runtime directory (`$TMPDIR` when set, `/tmp` on Linux without it),
  and say that only sessions watching the same runtime directory see a
  reload request.

### Release and QA

- `scripts/package-release.sh` refuses a binary that does not load the
  system's PCRE2. The README says the release binaries load PCRE2 at run
  time; when `pkg-config` does not find `libpcre2-8`, `pcre2-sys` builds its
  bundled copy in without a word, and such a build passed every check.
- The release workflow checks draft releases for the tag before it
  publishes. The existing check asks for the published release by tag and
  cannot see a draft; the publish action reuses an existing draft and
  publishes what it holds. A second step in the publish job lists every
  release for the tag and holds each to the same rule: every asset named in
  the manifest, with the manifest's digest.

## 1.3.11 - 2026-11-23

### Security

- In a UTF-8 locale, a control sequence opened by a raw byte `9B` is no
  longer taken for the program's own. A UTF-8 terminal does not run it: the
  byte is an invalid one and the rest is text. PrismTTY learned a rendition
  from it all the same, and the bytes it writes to end a highlight then
  restored that rendition as a live `ESC [ ... m` the program never sent:
  `x <9B>8m link up` got `ESC[8m` (conceal) after each highlight. Such a
  sequence now sets no color, is not treated as a color when a prompt echo
  is neutralized, and switches no screen (an inert raw `9B ?1049h` used to
  turn highlighting off for everything after it). The 7-bit form, the
  two-byte form `C2 9B` and every non-UTF-8 locale are unchanged. Whether
  the terminal reads UTF-8 stays decided once, at startup; `SECURITY.md`
  says what that costs when a program switches the terminal out of UTF-8.
- Output that ends a read in a long run of cut-off escape sequences is no
  longer dropped. The scan that finds where to cut a read gives up after
  eight passes; a read that ended in more than eight cut-off controls in a
  row was carried whole, text included, and thrown away once the carry
  passed 16 KiB. A crafted 24,586-byte input holding 1,063 lines came out as
  one line, in default mode, with `--sanitize` and with `--strip-ansi`. The
  read is now cut in front of the run, so the text before it is written.
- When that carry passes 16 KiB while a string control (OSC, DCS, SOS, PM or
  APC) is still open, the rest of the string is discarded up to its
  terminator. Before, the introducer went with the carry and the payload and
  its BEL were written as text, also with `--sanitize` and `--strip-ansi`.
  Not covered: in default mode a string under its own 16 KiB limit that
  directly follows such a run is dropped in some read splits and passed when
  it arrives in one read.

### Fixed

- A C0 control inside a color sequence that PrismTTY removes from a prompt's
  command echo is kept. A terminal runs such a control where it stands; the
  whole sequence was removed as one unit, so for `host# show ESC[3 LF 1m run`
  the line feed was lost and the terminal showed one line where the source
  drew two.
- The built-in Unix prompt rule (`linux-unix`) and PAN-OS prompt rule
  (`palo-alto`) stop at a carriage return, as they already did at a line
  feed. A `user@host:` followed by a carriage return was colored through to
  a `#`, `$` or `>` later in the same read. For the Unix rule this was also
  slow: 16 MiB of repeated `a@a:` lines ending in a carriage return took
  4.7 s and now take 0.8 s.

## 1.3.10 - 2026-11-21

### Fixed

- The Homebrew formula installs when another package already owns `ct` in
  the prefix (the `chart-testing` and `coreos-ct` formulae install one).
  Homebrew's link step failed on that file and then left the whole formula
  unlinked, so there was no `prismtty` and no `ptty` either. The formula now
  looks at the prefix when it is installed: with another `ct` there, its own
  goes under `libexec`, the completions it installs no longer claim the name,
  and the install ends with a note on how to reach it; with none, everything
  is installed and linked as before. An install that already stopped at the
  link step stays unlinked across the upgrade, as Homebrew keeps that state:
  run `brew link prismtty` once. Not covered: the other package installed
  after PrismTTY (its link step then stops at PrismTTY's `ct`; the README
  gives the two commands that sort it out), and a `ct` that appears or goes
  away later, which takes a `brew reinstall`.

## 1.3.9 - 2026-11-21

### Release and QA

- The Linux release archive is built on Ubuntu 22.04 (image pinned by
  digest, packages from a dated archive snapshot) instead of the release
  runner. Its binaries require glibc 2.34, where the binaries up to 1.3.8
  required 2.39, and any x86-64 CPU. One script builds the archive, measures both
  requirements and runs the three binaries on a stock Ubuntu 22.04; pull
  request CI and the release workflow both call it, so a tag never builds the
  archive in a way a pull request has not already run.

## 1.3.8 - 2026-11-21

### Fixed

- `prismtty profiles test` with both `--sanitize` and `--strip-ansi` drops a
  GNU screen or tmux title string whole, as the stream does. It printed the
  title's text; no escape survived, so no title could be set.
- A C0 control or DEL inside a CSI no longer hides the sequence. The switch
  to and from the alternate screen is read with such a byte inside it:
  before, a full-screen program's frame was colored, or highlighting stayed
  off after the program left. `CSI s` with one no longer saves the highlight
  color. A private-mode sequence that holds a second `?` or an intermediate
  byte, which a terminal ignores, is no longer taken as a screen switch or
  as a rendition save.
- A highlight ends before xterm's XTPUSHSGR (`CSI # {`, `CSI # p`) saves the
  rendition and starts again after it, so the pop no longer brings the
  highlight color back onto text that did not match. The xterm stack itself
  is not tracked.
- With `--trace-io` in several sessions on one file, the first session that
  cannot fit a line fills the file to its limit, with a line of dashes and
  then the truncation marker (dashes only when the marker does not fit), and
  a session that finds the file at its limit adds nothing. Each session
  checks the size and writes under a lock on the file; while the sessions
  get that lock, nothing follows the marker and the limit is not passed. A
  session that cannot take the lock within 50 ms writes without it from then
  on, and one of its lines can still land below another session's marker.
- Shell completion stops at the wrapped command. Bash no longer offers
  PrismTTY's options or `profiles` after `--` or the first command word, and
  zsh offers the `profiles` subcommands right after `profiles` and hands a
  wrapped command's words to that command's own completion. At the first
  word zsh offers commands found on PATH next to files and `profiles`. Known
  limits: completion offers nothing of PrismTTY, and the command still runs
  as typed, after a quoted option such as `'-b'` in both shells, and in Bash
  after a redirection between an option and its value, after an empty
  attached value such as `-p=`, and after a config file named `=` or, on
  Bash 4 and later, one whose name ends in `:`.
- `sftp` and `mysql` started by name from the local shell no longer switch
  the session to the Cisco profile: while such a client runs, its own prompt
  (`sftp> `, `mysql> `) is not read as a device prompt. Limits: a device
  whose own prompt is `sftp> ` or `mysql> ` is not detected by its prompt
  after such a command, and the memory of the client is not cleared at a
  local prompt PrismTTY does not recognize.
- `connect` is no longer green in `connect to host`, the wording of a failed
  ssh or telnet connection. The verb elsewhere and `connected` keep their
  color.

### Documentation

- `SECURITY.md` states the 16 KiB limit on string controls in the default
  mode, where it said escapes pass through unchanged, and what the filtered
  modes show after an ESC followed by 1 KiB of C0 controls and a read
  boundary. The README notes that a trailing byte that could begin a UTF-8
  character is shown with the next output or at the end of output.
- The README says that after a connection failure PrismTTY does not
  recognize, a later close line naming an outer host can leave the remote
  profile active.

### Release and QA

- Release packaging refuses a binary that is not an executable for the
  target it is asked to package. The object format and the CPU must match,
  and a Linux binary must be 64-bit, little-endian and marked for the System
  V or GNU/Linux ABI, so a macOS, FreeBSD or x32 binary cannot ship in the
  Linux archive and one Mac CPU's binary cannot ship under the other's name.
  A universal Mach-O is refused under both macOS names.

## 1.3.7 - 2026-11-19

### Security

- Remove the window title string of GNU screen and tmux,
  `ESC k title ESC \`, under `--sanitize`. Only those two read it as a
  string, so it passed as a two-byte escape followed by text, and a remote
  device could set the title of the pane PrismTTY ran in. It is now found,
  carried across reads and dropped like an APC string, and
  `strip_string_escapes` in the library removes it too. Without `--sanitize`
  nothing changes.

## 1.3.6 - 2026-11-19

### Fixed

- Color a phrase that spans the 64 KiB boundary in a `profiles test` fixture.
  The fixture is highlighted 64 KiB at a time, and a rule that matches across
  words, such as `not connected`, saw the two halves apart. Each piece now
  ends at a line end. A rule that matches across a line end can still lose a
  match where one piece ends and the next begins.
- Install the bash completions for `ptty` and `ct` from the Homebrew
  formula. bash-completion loads a file on demand by the name of the command
  being completed, and only one named `prismtty` was installed.
- Package release archives from the cargo target directory in use.
  `scripts/package-release.sh` copied from `./target/release` even when
  `CARGO_TARGET_DIR` sent the build elsewhere.

## 1.3.5 - 2026-11-19

### Fixed

- Unwind both connections when two nested ones close in one read. The first
  teardown line ended its connection and the second was dropped, so local
  output kept the outer device's profile. Only a line that names its
  connection goes on to the next one, and the close line that follows a
  `logout` counts with it as one exit.
- Keep a vendor's detection in live sessions when a `profiles.d` profile
  takes a built-in profile's name. A profile file cannot set the runtime
  metadata that detection uses, so such a profile, written to change a
  built-in's colors, was never selected inside a wrapped shell again.

## 1.3.4 - 2026-11-19

### Fixed

- Keep a highlight's color off the spacing between two highlighted columns
  where the program draws blank cells in the foreground color. In an
  interactive stream a foreground-only highlight stays open across spaces and
  tabs; under the program's own inverse, underline, strike-through or
  overline that showed as colored blocks or lines between the columns.
- Color an IPv6 address that ends in a dotted IPv4 address as one address:
  IPv4-mapped (`::ffff:` and an IPv4 address), NAT64, and the form written
  out in full. Only the IPv4 tail was colored.
- Hold two sessions that trace to the same `--trace-io` file to one 64 MiB
  limit. Each counted only its own lines, so together they could write twice
  the limit.

## 1.3.3 - 2026-11-19

### Fixed

- Highlight again after a full reset (`ESC c`) inside the alternate screen.
  The reset puts the terminal back on the normal screen, but PrismTTY kept
  reading later output as alternate-screen drawing and left it unhighlighted
  for the rest of the session.
- End diagnostics in CR LF on a terminal in raw mode. A wrapped session puts
  the terminal in raw mode, where a bare LF does not return the cursor to the
  left edge, so the `--show-profile` report, a rule warning or the
  `--benchmark` report left the lines after it starting mid-screen. No CR
  is added where the terminal adds it itself or would turn it into a
  second LF.
- Keep a rule in UTF mode (`(*UTF)`) that can match nothing working on
  multi-byte text. The search resumed one byte after an empty match, inside
  a character, which PCRE2 refuses: the rule was reported as stopped and the
  rest of the word went unmatched. The search now moves on to the next byte.
- Report where a rule fails to compile as an offset in the rule as written.
  The offset counted the 40 characters of match limits PrismTTY compiles in
  front of each rule.
- Name the fixture when `profiles test` cannot read it.
- Remove a pid file named above any process id. `4294967295` was read as -1,
  which stands for every process, so it counted as a live session for
  `--reload` and was never pruned.
- Say in the `inherits` field docs that a profile's own rules come first and
  its parents' rules after.
- Correct the 1.3.2 entry below: past 16 KiB after a stray byte, the rest of
  that line is dropped in default mode too.

## 1.3.2 - 2026-11-18

### Fixed

- Stop one stray byte from hiding the rest of a session on a UTF-8 terminal.
  A raw byte `90`, `98`, `9D`, `9E` or `9F` that is not part of a UTF-8
  character opens a string control on a terminal that is not in UTF-8 mode,
  so PrismTTY treated it as one in every mode: with no terminator after it,
  all later output was withheld, discarded past 16 KiB and dropped at the end
  of input. A legacy code page (`9E` is a letter in CP1250), a UTF-8 character cut
  in half and serial line noise all produce such a byte, and a plain-text
  device never sends the terminator. When the locale says UTF-8 (the first of
  `LC_ALL`, `LC_CTYPE` and `LANG` that is set names a UTF-8 codeset), such a
  string now ends at the end of its line. One stray byte then costs at most
  the rest of that line: in default mode the line passes through unchanged
  and unhighlighted when no more than 16 KiB follow the byte on it, and what
  follows the byte is dropped past that; `--sanitize` removes the byte and
  the rest of the line. The lines after it are shown and highlighted as
  usual.
  - Without a UTF-8 locale, an unset one included, nothing changes: the byte
    is the control an 8-bit terminal reads and the string runs to its
    terminator. The library also behaves as before.
  - What is left on that one line: its text after the byte is held until the
    line ends, so a prompt with a stray byte in it shows its tail when the
    next line break arrives, and a last line with no line break loses the
    text after the byte.
  - A control written as the UTF-8 character (`C2 9D`) is a control on a
    UTF-8 terminal too, and is handled as before.

## 1.3.1 - 2026-11-17

### Security

- Apply `--sanitize` and `--strip-ansi` to `profiles test`. It printed its
  fixture without the filtering the two flags ask for, so an OSC 52 clipboard
  write in a captured fixture still reached the terminal under `--sanitize`.
- Refuse a `--trace-io` file that has a second hard link. The trace was
  appended to whatever else the path was linked to.
- Open the reload marker and pid files without blocking. A FIFO in place of
  the marker made `prismtty --reload` hang forever.

### Fixed

- Treat only real SGR controls as the program's colors. Any CSI ending in `m`
  counted, so xterm's key modifier option (`CSI > 4 ; 1 m`, XTMODKEYS) was
  tracked as bold and the text after each highlight was redrawn bold or
  faint. The same control was deleted from the stream when a prompt's colors
  were neutralized, so the terminal never changed how it reports keys. A
  control with an intermediate byte (`CSI + 31 m`) is no longer read as a
  color, and a C0 control inside an SGR no longer loses the color.
- Reject surplus arguments to `profiles list`, `show`, `validate` and `test`.
  `profiles validate good.yml broken.yml` reported success having read only
  the first file.
- Write the `--benchmark` report, and the `--show-profile` report for a
  forced profile, when the input is empty.
- Wait for input when the filter inherits a non-blocking stdin, instead of
  exiting with "Resource temporarily unavailable".
- Let an exclusive rule style all of its own capture groups. With colors on
  groups 0 and 1, group 1 was skipped because group 0 had already protected
  the span.
- Match a profile's strong signals only where they begin a word. `rhel`
  inside `ServerHello` selected linux-unix, `ios xe` inside `BIOS XE` and
  `asa version` inside `NASA version` selected cisco, and `pan-os` inside
  `japan-osaka` selected palo-alto. A model or version glued on after the
  signal (`Nexus9000`, `rhel9`) still matches.
- Skip SS3 keys whole in `--local-echo`. An arrow or function key sent in
  application mode (`ESC O A`) was echoed as `OA`.
- Reject a numeric capture key that does not fit the platform's `usize`. On
  a 32-bit build 4294967296 wrapped to group 0.

### Profiles

- generic: a good-state word after `not` is no longer green (`not reachable`,
  `not  connected` in aligned columns, `not valid`), and `not reachable` is a
  bad state like `not connected`.
- generic: bare `den` (a site code, a word) is no longer painted as a denial;
  `deny`, `denies` and `denied` still are.
- generic: an IPv6 zone that holds `-`, `.` or `_` (`%eth-0`, `%bond0.100`)
  is colored with its address instead of splitting it.
- arubacx and fortinet: configuration-context prompts (`switch(config)#`,
  `FGT (global) #`) are colored like the plain prompt.
- palo-alto: aggregate interfaces (`ae1`, `ae1.107`) are colored.

### Library API

- `strip_ansi` keeps the format effectors (backspace through carriage return)
  found inside a CSI or a plain escape sequence, as a terminal runs them.
  It used to drop them with the control, which joined the lines around an
  escape cut short at a line end. Controls inside a string control are still
  removed with it.

### Release and QA

- CI builds the crate package (`cargo package --locked`), so a file missing
  from the `include` list fails a pull request instead of a release tag.
- The privacy scan checks file content and paths separately for IPv6
  addresses. It scanned `git grep` records whole, so a line number joined an
  address that began the line. It also checks zero-padded IPv4 octets.
- A prompt matcher test used a real local account name; it is synthetic now.
- The READMEs no longer say a release archive contains its checksum, and
  name the PCRE2 runtime requirement.

## 1.3.0 - 2026-10-22

### Security

- Strip an OSC, DCS, SOS, PM or APC string under `--sanitize` when its
  introducer follows ESC plus C0 controls or DEL (for example
  `ESC NUL ] 2;title BEL`). A terminal executes those controls and still opens
  the string, so the sequence used to pass through.
- End an OSC, DCS, SOS, PM or APC string at any ESC that does not begin ST, as a
  terminal's parser does. A stray `ESC ]` no longer holds back and then
  discards all later output, an OSC ended by a CSI is no longer dropped at end
  of input, and an oversized discarded string ends where the terminal ends it.
- Stop holding bytes that can never form a character (such as `F0 8E` or
  `E0 9D`) as a partial character at the end of a read. Their C1-valued bytes
  are treated as the controls a terminal sees, so `--sanitize` and the end of
  input neutralize the CSI, OSC or DCS they start.
- Drop an ESC under `--sanitize` when a non-ASCII byte follows it, looking
  past the C0 controls and DEL that a terminal runs without leaving the
  escape. xterm reads U+00A0 to U+00FF after ESC as the ASCII byte each one
  mirrors, so `ESC U+00DD 0;title BEL` set the window title, and in UTF-8
  mode xterm and Alacritty skip a C1 control there, so
  `ESC C2 80 ] 0;title BEL` did too. The character or C1 control after the
  ESC is kept. A control that the ESC cancelled, such as `ESC [ ? 4`, is
  dropped with it, so the bytes after it cannot complete it.
- Drop every DOCS sequence (`ESC %`) under `--sanitize`, with the controls
  inside it. `ESC % @` can switch xterm out of UTF-8, after which the 9D byte
  in ordinary text such as U+201D opens an OSC.
- Drop a CSI under `--sanitize` when it holds a non-ASCII byte (80 to FF) or
  a C1 control cancels it, and drop any CSI that sets, resets or restores DEC
  private mode 42 (DECNRCM). In UTF-8 mode xterm skips a C1 control inside a
  CSI and reads U+00A0 to U+00FF there as ASCII, so `ESC [ ? 4 U+00B2 h` was
  `CSI ? 42 h`, which switches xterm out of UTF-8 even when its utf8 resource
  is "always". The CSIs programs normally send, such as colors, cursor
  movement, `?25h`, `?1049h` and `?2004h`, pass as before.
- Cap an incomplete run of cancelled controls (repeated `ESC` or `ESC [`) in the
  library's `StreamingHighlighter` from the run's first control, instead of
  keeping it pending without bound and rescanning it on every push.
- Reject config and profile files whose YAML collections nest more than 128
  levels deep before libyaml scans them. A file of nested `[` or `{` within the
  1 MiB read limit could keep startup, `--reload` or `profiles validate` busy
  for minutes, with a wrapped session's terminal in raw mode the whole time. It
  now fails at once with the same `recursion limit exceeded` error as before.
- Bound how far YAML aliases and `%TAG` directives can expand a config or
  profile file. A file under the 1 MiB read limit could otherwise ask for
  gigabytes and abort, leaving the terminal in raw mode. A document is rejected
  once its aliases would add more than 4 MiB, when an alias sits inside the
  collection it names, or when its resolved tags pass 4 MiB. Ordinary anchors,
  such as a shared color, still work.
- Leave the mode of an existing `PRISMTTY_RUNTIME_DIR` alone instead of
  chmodding it to 0700. A runtime directory that other users can write to is
  refused untouched, which only disables live reload.
- Ignore a relative `XDG_CONFIG_HOME`, as the XDG spec requires, so
  `config.yml` and `profiles.d` are never loaded from the current directory.
- Reject a `--trace-io` path that is a FIFO instead of blocking on it with the
  terminal in raw mode.
- Keep prismtty's signal pipe out of the wrapped command and its descendants,
  even where `/proc` and `/dev/fd` are unavailable.
- Document `cargo install --locked prismtty`, so crates.io installs build with
  the dependency versions in the audited `Cargo.lock`.

### Changed

- When stdin is not a terminal, the wrapped command now reads prismtty's stdin
  directly, as with `cmd < file`, while its output still goes through the PTY.
  Piped data reaches the command, every read after the data ends sees end of
  input, and a command that switches its input to raw mode no longer reads a
  stray NUL. Before, piped data was dropped and a command that read stdin
  twice, such as a script with two `read`s, hung.

### Fixed

- Keep the output of a wrapped command that exits right away on macOS, such
  as `ptty printf ok`. When the command finished before prismtty closed its
  side of the terminal, that close waited 0.6 s and discarded everything the
  command had printed, so the session showed nothing and exited 0.
- Run the wrapped command in the caller's working directory instead of
  `$HOME`, and resolve a relative program path such as `bin/tool` against it,
  so `prismtty make` or `prismtty rm -rf build` no longer act on the home
  directory. A deleted working directory is kept as well. Only when the
  directory cannot be entered at all does the command start in `$HOME`, after
  a warning, and when `$HOME` cannot be entered either, prismtty names it and
  exits 1. A relative program such as `bin/tool` now sees `./bin/tool` as
  `argv[0]`.
- Exit with 127 when the wrapped command is not found and 126 when it is a
  directory or not executable, instead of 1. A script whose `#!` interpreter
  is missing or not executable, including a `/bin/sh\r` line from a CRLF file,
  exits 127 or 126 instead of aborting with exit 134. The `#!` line is read
  the way the kernel reads it (on macOS `#` also ends it, and on Linux a name
  that ends past the first 128 bytes is left to the kernel), so a script the
  system would run is never refused.
- Report bad `-p`, `-c`, `profiles.d` and `--trace-io` values before the
  wrapped command starts, so a typo or a broken config never runs part of the
  command.
- Exit quietly with status 141 when the reader of the output goes away
  (`| head`, quitting `less`) instead of printing `Broken pipe`, and stop
  `--help`, `--version`, `profiles` and `--reload` from panicking in that case.
  A closed or hung-up stderr no longer panics session cleanup or stops
  highlighting.
- Wait for the terminal instead of ending the session with "Resource
  temporarily unavailable" when another program left the terminal in
  non-blocking mode, both for typed input and for a burst of output, and in
  stdin mode (`cmd | prismtty`) when the output is that terminal.
- Keep highlighting when the runtime directory cannot be created or used; live
  reload is disabled for that session with a warning.
- Remove a wrapped session's pid file when the session ends on a signal
  (closing the terminal window, `SIGTERM`, `SIGHUP`), and prune pid files left
  by sessions killed outright when the next session registers, so `--reload`
  stops counting them.
- Stop injecting a newline and end-of-file into the wrapped session when stdin
  forwarding ends, which could submit a half-typed remote command.
- Leave signals the caller ignored ignored, so `nohup prismtty -- job` survives
  logout and Ctrl-C no longer ends a `prismtty -- cmd &` started from a script.
- Report the wrapped command's exit status when prismtty inherits an ignored
  `SIGCHLD`, instead of exiting 1 with "No child processes".
- Start the wrapped command when prismtty runs as a session leader without a
  controlling terminal (for example under `setsid`).
- Let a backgrounded prismtty resume with `fg`, leave the shell's terminal
  settings alone while prismtty is a background job (also when it is
  terminated there), re-enter raw mode after an uncatchable `SIGSTOP`, and
  pass resizes made while stopped or starting to the wrapped PTY.
- Draw program output that ends mid-word, such as Cisco `ping` dots or
  `Building configuration...`, after 250 ms of quiet instead of holding it
  until the program writes again. This also applies to `tail -f log | ct` and
  to a wrapped command whose stdin is redirected, when the output is a
  terminal.
- Close the highlight color before waiting for input in pipe mode with a
  terminal as output, so Ctrl-C, Ctrl-Z or typing no longer leave the terminal
  colored.
- Restore the program's own color after a highlight in pipe mode when that
  color was set in an earlier read, instead of resetting to the default for
  the rest of the line.
- Track how the terminal resets, saves and restores the program's color (RIS,
  DECSTR, DECSC and DECRC, parameterless `CSI s` and `CSI u`, and modes 1048
  and 1049, with separate copies for the normal and alternate screens, also
  when C0 controls follow the ESC), so a color the terminal already dropped no
  longer comes back after a highlight. A highlight is ended before such a
  save, so the matching restore cannot paint it onto unrelated text.
- End what one highlight style set before switching straight to another on a
  terminal, so a background, underline or bold (under `--no-minimal-reset`)
  no longer carries onto the next token, the following lines or the terminal
  after exit. Switches between foreground-only styles, which the built-in
  profiles use, are unchanged.
- End background, underline, inverse and strike-through highlights before the
  line ending, before erase or scroll sequences, and before index, next line
  and reverse index, so they no longer bleed across trailing spaces, the next
  line's indentation, erased cells or scrolled-in lines.
- Highlight finished LF-ended lines that contain `%`, `#`, `>` or `$` after
  other text (syslog lines, `df` output, route tables) when reading stdin with
  a terminal as output; they were held back as if they were a typed command.
- Keep a carriage return inside an OSC or other string control from splitting
  a prompt echo, so highlight colors are no longer inserted into a window
  title or hyperlink.
- Keep a device's color code on an echoed prompt line when its escape is what
  closes an unterminated string control, instead of removing it and hiding the
  output that followed.
- Step past a rule match that PCRE2 reports with its start after its end
  (`\K` inside a lookaround on PCRE2 older than 10.38) instead of looping until
  memory runs out.
- Keep an ESC followed by a multibyte UTF-8 character from splitting that
  character; the library calls `Highlighter::highlight_str` and
  `StreamingHighlighter::push_str` no longer panic on it.
- Discarding an oversized string control after a cancelled control no longer
  panics when another oversized string follows its terminator.
- Keep the line ending after a single shift (`ESC N`, `ESC O`, SS2 or SS3) in
  interactive sessions, and stop turning it into `^N` at end of input.
- Make output independent of where a read boundary falls inside a UTF-8
  character after a control, or after a C1 byte inside a terminated OSC
  payload; under `--sanitize` the latter could hide the text after the OSC.
- Return to the local profile when an `ssh` session closes whose host was
  completed with TAB, or whose ssh_config alias names a different `HostName`.
- Keep a typed `ssh` or `telnet` hint through a password, a user name or the
  Enter that redraws a prompt, so nested prompt-only devices are detected and
  closing a nested session no longer unwinds its parent. Nested `ssh` typed on
  a device CLI with trailing keywords (`vrf management`,
  `routing-instance ...`) is still tracked.
- Stop `ssh host command`, `ssh -T`, `ssh -V`, `ssh -O ...`, `ssh -fN ...` and
  `screen -ls` typed at the local shell from leaving a profile frame behind
  that kept later sessions from returning to the local profile.
- Stop local output such as rustc `-->` arrows, a `C# ...` line or a printed
  `done # comment` from switching the local shell to the Cisco or Fortinet
  profile.
- Keep a device identified by its login banner on its profile when another
  vendor's name appears in LLDP or CDP neighbor output or an interface
  description.
- Keep the previous rules, with a warning, when a `profiles.d` profile that
  startup detection picks from the first output fails to compile, instead of
  ending the session.
- Highlight NX-OS `Ethernet1/1`, the IOS XE and IOS XR names `HundredGigE`,
  `FortyGigE`, `TenGigE`, `TwentyFiveGigE`, mGig ports, `Bundle-Ether` and
  four-level IOS XR names such as `GigabitEthernet0/0/0/0` in the Cisco
  profile, and three-level Arista names such as `Ethernet3/1/1` in full.
- Color IOS XR four-part syslog tags such as `%PKT_INFRA-LINK-3-UPDOWN` by
  severity, `permitted` as a good state and `failures` as a bad state.
- Highlight IPv4 and IPv6 addresses followed by a sentence period or ellipsis
  (`Trying 192.0.2.1...`), and the Junos configuration-mode prompt
  `user@host#`.
- Stop coloring part of container image tags and package versions as a port in
  the linux-unix profile (`ubuntu:22.04`, `python:3.12-slim`, `1:2.35`).
- Install the fish completions for `ptty` and `ct` from the Homebrew formula,
  and document how to name completion files for manual installs.

### Performance

- Stop rescanning up to 64 KiB of already-examined output on every read during
  dynamic profile detection, and match banner signals against the lowercased
  window with a substring search. `cat` of a 4 MiB router log in a wrapped
  shell drops from 7-8 s to about 1 s, and a slow trickle of lines no longer
  keeps a core busy.
- Rerun startup profile auto-detection only at a line end, a prompt or every
  4 KiB instead of on every read, which removes per-keystroke work under
  `--no-dynamic-profile` and stops byte-paced pipes from saturating a core.
- Make prompt-echo detection linear on lines packed with Unicode prompt
  markers and on output with many carriage returns: a 512 KB marker flood
  drops from 1.7 s to 0.05 s, and CR-heavy PTY output uses about 35x less CPU.
- Reuse each read's tokenized form, render each style's escape sequence once,
  and skip Unicode and escape-map work for plain text, cutting instruction
  counts by 11-17% on large router dumps.
- Keep splitting a read that ends in a word linear after many string controls
  that share one terminator: 1 MiB of such output took about 5 s and now takes
  0.06 s.
- Split a read that ends in a run of controls, each ending in a character the
  next one cuts off (such as repeated `ESC F0 9F 9C` or `ESC C2`), in about one
  scan instead of up to eight. Such output arriving in small reads is carried
  whole, so every read rescanned the growing carry up to eight times. In a
  release build, 64 KiB of it in 4-byte reads took about 20 s and now takes
  about 4 s. What is emitted and what is carried is unchanged.

### Release and QA

- Check in the interactive echo end-to-end tests that the echo trigger, not
  the 250 ms program-output holdback, drew the tail, so an echo-latency
  regression no longer passes unnoticed.
- Gate the cross-read highlight tests on a FIFO instead of sleeps, and count a
  shell held in `vfork` as stopped in the job-control test, so slow or loaded
  CI runners no longer fail them.
- Add chunking differential tests that feed the same bytes in one read, in
  random reads and a byte at a time, and check that the output matches and
  that `--sanitize` never leaves a string control open.

## 1.2.5 - 2026-08-20

### Fixed

- Recognise a command line rewritten with cursor-movement controls, not just
  with backspaces, so a history recall still draws its whole line under a line
  editor that redraws that way (zsh's `zle` once the edit is more than a few
  columns back). Column-one repaints stay excluded: a bare carriage return,
  `ESC [ G` or a lone `ESC [ K` is what a progress bar emits on every update.
- Track the rewritten line as a flag rather than by searching the retained line
  tail. A rewrite is no longer lost when its controls arrive inside a prompt
  repaint the line tracker skips, or when the line runs past the 512-byte tail
  the highlighter retains; and a line ending inside such a repaint now clears
  the signal instead of letting it arm one spurious early flush on the next
  line.

## 1.2.4 - 2026-08-20

### Fixed

- Draw the whole line when a shell recalls a command from history. Pressing the
  up or down arrow makes the remote line editor backspace over the input line
  and rewrite it; when the recalled command ended mid-token (no delimiter after
  a trailing `=`, for example) everything after that point stayed invisible
  until the next keypress. A tail stranded on a line whose accumulated output
  carries a backspace is now surfaced once the session goes idle, like a prompt
  redraw already was, including when the redraw arrives across several reads.

## 1.2.3 - 2026-08-19

### Security and Reliability

- Keep highlighting the rest of a chunk when one rule exhausts its PCRE2 match
  budget on a pathological span. The scan now resumes after the token that
  failed, for at most four failures per rule per chunk, and the matches found
  around it are applied before the rule is set aside for the rest of the
  session. Previously a single such failure dropped every match that rule had
  found on that chunk.
- Accept a bare carriage return as a line terminator when inspecting remote
  close markers, so devices that end lines with `\r` only still return to
  the local profile when their session closes.
- Resolve styled capture references to group indices when a rule compiles,
  and resolve a duplicate `(?J)` group name to the last group carrying it, as
  PCRE2 does (1.2.2 picked the first).

### Release and QA

- Add a policy test requiring every GitHub Actions `uses:` in the workflows to
  be pinned to a full commit SHA, so a future mutable-tag reference cannot
  slip in unnoticed.
- Write the release version literally into the generated Homebrew formula's
  URLs and drop the explicit `version` line, so Homebrew derives the version
  from the URL and `brew audit --strict` passes without the redundancy note;
  CI and release validation check the URL form instead. Formula generation
  now refuses a version Homebrew cannot derive from the URL: for a hyphenated
  pre-release such as `2.0.0-rc1`, Homebrew reads the `x86_64` in the file
  name and reports version `86.64`, which would outrank every later release.
- Make the Ubuntu build dependency install survive a broken package mirror:
  force IPv4, bound each fetch, retry, and fall back to the canonical Ubuntu
  archive when the runner's regional mirror stops answering.

## 1.2.2 - 2026-08-18

### Library API

- Mark the `cli` module `#[doc(hidden)]`. It is public only so the crate's own
  binaries can call it; it is not part of the supported library API or its
  semver contract.

### Performance

- Reuse PCRE2 match data while applying rules. Each rule ran every line
  through `captures_iter`, which allocates a match-data block and a JIT stack
  per match attempt; whole-match rules now use the regex's pooled match data
  and capture-styled rules reuse one capture block per line. Piped highlighting
  of a synthetic 20k-line router dump with four profiles drops from 0.57s to
  0.14s, and a capture-styled rule that can match empty drops from 4.3s to
  0.16s. Output is unchanged.
- Check for a Unicode prompt marker before decoding when scanning a visible
  line for prompt echo. The scan runs once per candidate prompt end, so long
  lines without a prompt paid a full UTF-8 decode per byte; interactive
  throughput on 8 KiB lines without newlines improves from 1.1 MiB/s to
  4.4 MiB/s.

### Security and Reliability

- Keep the wrapped command's exit code when input reaches PrismTTY after the
  command has already exited (a paste ending in `exit`, or fast typing). The
  PTY master write then fails with EIO because the slave side is gone; that is
  the session ending, not an input failure, so PrismTTY no longer replaces the
  child's status with exit code 1 and `prismtty: I/O error`. Regression from
  1.2.0's input-worker failure reporting.
- Only terminated output lines count as remote close markers. A read boundary
  that split a benign line such as `Connection to router1 closed by
  administrator.` right after `closed` could pop the remote profile mid-session;
  the marker is now evaluated once its line is complete, and a genuine close
  marker split across reads still pops when its line ends.
- Treat the UTF-8 encoding of the C1 CSI introducer (`C2 9B`) like the raw
  `9B` and `ESC [` forms everywhere, not only in the tokenizer: alternate
  screen enter/leave, cursor and layout sequences, bracketed-paste disable,
  program SGR tracking, and prompt-echo SGR neutralization now all recognize
  it, so a program using that form no longer stays highlighted inside a
  full-screen view or loses its foreground after a highlighted token.
- Make the `--trace-io` size-limit marker terminal. Once
  `---- trace truncated at N bytes ----` is written the trace is closed at the
  limit; shorter lines no longer keep appending below the marker and the
  marker no longer repeats.
- Parse combined short options when learning the remote host from a typed
  command (`ssh -4p 2222 router1`, `ssh -vp 2222 router1`), so the close
  marker for that host still returns to the local profile instead of the
  port number being taken as the target.
- Close the signal self-pipes only after any in-flight signal handler has
  finished writing to them. Previously a handler that had loaded the pipe
  descriptor just as the session was tearing down could write its byte into a
  descriptor number that had already been reused.

### Profiles

- The generic IPv6 rule no longer paints `::` scope-resolution operators in
  compiler and stack-trace output (`MyClass::Add`, `Foo::dead`, `Ok::<u8, _>`);
  a `::`-led address must start its token, so `::1`, `[2001:db8::1]:443`, and
  `fe80::1` still highlight.

### Packaging

- Build release binaries with fat LTO and a single codegen unit: `prismtty`
  shrinks from 2.28 MB to 1.76 MB with no change in highlighting speed.

### Release and QA

- Install the pinned `cargo-audit` 0.22.1 as a prebuilt binary through a
  SHA-pinned `taiki-e/install-action` in CI and release validation instead of
  compiling it on every run (the supply-chain job was the longest CI job),
  cache Cargo dependencies in the test jobs, and run push CI only on `main`
  so a pull request from a branch in this repository is checked once, not
  twice.
- Require a `SAFETY:` comment on every `unsafe` block
  (`clippy::undocumented_unsafe_blocks`, enforced by the CI clippy gate) and
  document the existing libc PTY, termios, signal, and wait calls.
- Bound the PCRE2 install step in CI and release packaging to 10 minutes and
  give apt fetch timeouts and retries, so a stalled Ubuntu mirror fails the
  job in minutes instead of holding it for hours.

## 1.2.1 - 2026-07-11

### Release and QA

- Publish the completed 1.2.0 changes under a fresh immutable patch tag after
  the protected v1.2.0 tag stopped in validation before any release assets or
  crate were published.
- Pin `cargo-audit` to the latest Rust 1.85-compatible release in CI and
  release validation so upstream tool updates cannot break publication.

## 1.2.0 - 2026-07-11

### Library API

- Add `RuleMatchError` and fallible `try_highlight_str`,
  `try_highlight_bytes`, and `try_style_spans` APIs for callers that need to
  surface bounded PCRE2 runtime failures. The existing infallible methods keep
  their compatibility behavior by returning the original unstyled input, or
  no styled spans, when a rule cannot be evaluated.

### Security and Reliability

- Preserve the SSH destination used for dynamic-profile cleanup when option
  values contain quoted or backslash-escaped spaces or use OpenSSH's `-P` tag
  option, so the real connection close marker returns to the local profile.
- Keep bounded close-marker inspection aligned to complete output lines so a
  truncated prose line cannot be mistaken for a remote teardown marker.
- Kill signal-immune PTY descendants before reaping an exited process-group
  leader, supervise Linux-only terminating signals during raw-mode cleanup,
  and restore cooked terminal state before job-control suspension.
- Recover visible output when raw ST follows malformed UTF-8 inside an
  oversized terminal string, and cap incomplete non-string controls at 1 KiB
  so byte-fragmented CSI input cannot trigger a 16 KiB quadratic rescan.
- Run release validation and crate build verification without trusted-
  publishing OIDC authority. The minimal publishing stage uses the previously
  validated source with Cargo verification disabled, and existing GitHub
  release assets are checked before irreversible crate publication.

### Release and QA

- Test the declared Rust 1.85 minimum supported version in CI before release
  tags run the pinned release toolchain.
- Include untracked, non-ignored files in the privacy gate so new source and
  fixture files cannot bypass local pre-commit checks, and reject raw or
  conventionally compressed packet captures and trace artifacts that
  text-oriented scanning would skip.
- Move the ARM macOS release artifact to the supported macOS 15 runner image.

## 1.1.1 - 2026-07-07

### Security and Reliability

- Terminate and reap the wrapped child on failure paths with a bounded
  SIGHUP-then-SIGKILL escalation to its process group, draining the PTY master
  so a child blocked writing to the full PTY cannot wedge the exit. Previously
  a stream error while wrapping a SIGHUP-immune child hung prismtty forever,
  and an early setup error could orphan the child.
- Serve the website's fonts from the site itself instead of Google Fonts and
  ship a strict Content-Security-Policy on every page, so visitors no longer
  contact third-party hosts.

### Packaging

- Limit the crates.io package to sources, builtin profiles, license, and
  readmes (98 to 33 files).
- Extend cargo-deny unmaintained-dependency coverage to transitive
  dependencies.

### Tests

- Add a regression test that breaks the output stream mid-session against a
  SIGHUP-immune child and asserts prismtty exits and the child is reaped.
- Assert the site pages ship a CSP, reference no third-party font hosts, and
  keep the 404 page's inline-block hashes in sync.

## 1.1.0 - 2026-07-02

### Security and Reliability

- Add `--sanitize` to strip OSC, DCS, SOS, PM, APC, OSC 52 clipboard, and
  window-title string escapes from program output while preserving normal
  CSI/SGR styling.
- Handle raw 8-bit C1 string-control forms and split sanitize reads without
  leaking control payloads, while preserving UTF-8 glyphs split across chunks.
- Make `--local-echo` and `--trace-io` warnings explicit about hidden prompt
  secrets and recorded keystrokes.
- Warn once when cumulative matching time for a single rule crosses the slow
  regex threshold, pointing users at `--benchmark` instead of silently
  appearing hung.

### Profiles

- Discover symlinked `profiles.d` YAML files so dotfile-managed profile
  directories work normally while preserving existing file validation.
- Surface mutually inheriting selected profiles as cyclic inheritance errors
  instead of silently producing an empty configuration.
- Evict the oldest dynamic profile stack entry on overflow, preserving the most
  recent remote profile context.

### Tests

- Add sanitize coverage for OSC 52, DCS/SOS/PM/APC, raw C1 string controls,
  split string escapes, and split UTF-8 input under sanitize mode.
- Add regressions for symlinked profile discovery, profile stack overflow, and
  mutually inheriting selected profiles.

## 1.0.12 - 2026-06-28

### Interactive Rendering

- Surface prompt-redraw completion tails after Tab or `?` completion when the
  wrapped program redraws `prompt# command` and then goes idle, so completed
  command text no longer stays hidden until the next keystroke.
- Keep the new idle flush scoped to prompt-echo provenance, prompt-line shape,
  and a strict clean-idle PTY poll so ordinary program output and password
  prompts do not flush early.

### Reliability

- Preserve incomplete UTF-8 and ANSI escape tails while flushing buffered
  interactive echo, avoiding partial codepoint or escape emission.
- Document the prompt-echo idle-flush decision and add replay coverage for
  Cisco-style completion redraws.

## 1.0.11 - 2026-06-06

### Interactive Rendering

- Surface delimiter-less raw-mode input echo without waiting for another
  keystroke, covering ssh-style sessions where the local terminal ECHO flag is
  off but the child still returns visible echo bytes.
- Keep the echo flush scoped to idle, byte-for-byte suffix matches, so ordinary
  split program output remains buffered for cross-read highlighting unless it
  exactly matches recent type-ahead.

### Security and Reliability

- Scope recent input tracking to the current line and clear it on submit,
  interrupt, EOF, line kill, suspend, or quit controls so abandoned non-echoed
  input does not linger.
- Preserve the display boundary that only child output bytes are emitted; recent
  user input remains a bounded matching key and is never written directly.

### Tests

- Add raw-mode paste and typed-character integration coverage for ECHO-off
  child sessions, plus unit coverage for current-line recent input clearing.

## 1.0.10 - 2026-06-05

### Interactive Rendering

- Surface pasted interactive input echo once the wrapped child PTY goes idle,
  so a delimiter-less trailing token does not stay hidden until the next
  keystroke.
- Preserve cross-read highlighting for program output while type-ahead is
  present, including no-echo terminal modes such as password prompts.

### Security and Reliability

- Fail closed when an interactive PTY descriptor cannot report terminal ECHO
  state, and make the PTY descriptor duplication used for echo checks explicit
  and fallible.
- Clear recently matched echoed input after it has served the echo-tail match,
  reducing how long typed or pasted command text remains in memory.

### Tests

- Add integration coverage for pasted input visibility, split program-output
  highlighting, and concurrent no-echo input edge cases.

## 1.0.9 - 2026-05-30

### Security and Reliability

- Bound config and profile file reads to regular files under the configured
  size limit before parsing YAML.
- Count existing bytes in `--trace-io` append targets before writing new trace
  data, keeping long-running diagnostics inside the trace size cap.
- Surface panics from PTY worker threads and restore cooked terminal mode when
  the stdin forwarder fails unexpectedly.
- Make the crate Unix-only at compile time, matching its PTY, termios, and
  signal-handling runtime requirements.

### Profiles and CLI

- Warn when a `profiles.d` profile overrides a built-in profile name.
- Treat falsy reset-mode environment values such as `0`, `false`, `no`, and
  `off` as disabled.
- Narrow Fortinet and example custom-router rules so common English words such
  as `ha` and `primary` do not highlight without device-specific context.
- Anchor completion generation to the crate root so generated shell completion
  files land in the repository output directory regardless of the caller's
  current working directory.

## 1.0.8 - 2026-05-30

### Security and Reliability

- Treat oversized unterminated ANSI escape sequences as complete for
  carry-detection purposes so hostile terminal output is flushed or neutralized
  instead of being retained in streaming and interactive buffers.

### Profiles

- Highlight IPv6 addresses in the generic profile, including compressed forms
  and prefixes.
- Add Fortinet interface highlighting for common interface names such as
  `port1`, `wan2`, `mgmt`, aggregate, NPU, FortiLink, and SSL VPN interfaces.
- Narrow Versa object highlighting to distinctive object tokens so ordinary
  prose such as `tenant`, `branch`, and `controller` is not highlighted as a
  Versa object.

### Tests

- Add focused regression coverage for oversized incomplete escapes, IPv6
  highlighting, Fortinet interfaces, Versa object false positives, and unstyled
  replay tokens.

## 1.0.7 - 2026-05-30

### Security and Reliability

- Bound `--strip-ansi` carry buffering for unterminated ANSI escape sequences
  so hostile remote output cannot grow memory without limit.
- Preserve split ANSI escape stripping across reads without leaking parameter
  bytes into visible output.
- Keep streaming output valid when multibyte UTF-8 codepoints split across read
  boundaries.
- Reject empty and whitespace-only native profile names before profile
  registration.
- Narrow dynamic profile close-marker detection to teardown-shaped lines so
  benign log prose does not pop an active remote profile.

### Performance

- Cache compiled highlighters across dynamic profile switches with a bounded
  cache, avoiding repeated regex compilation during profile flapping.

## 1.0.6 - 2026-05-30

### Security and Reliability

- Keep highlighted UTF-8 output valid when byte-mode PCRE2 matches land inside
  multibyte characters.
- Reject unknown top-level, profile, and rule fields in user YAML so misspelled
  configuration fails closed instead of being silently ignored.
- Forward external termination signals to the wrapped child process group and
  preserve signal-derived child exit statuses.
- Clamp child exit codes above 255 instead of truncating them to a misleading
  success code.

### Profiles

- Restore generic syslog severity highlighting for realistic `%FACILITY-N-MSG`
  tags.
- Narrow Cisco, Juniper, ArubaCX, Linux/Unix, and Versa profile rules so common
  prose and unhealthy states are not highlighted as healthy interface or status
  output.

### Release

- Add a clippy `-D warnings` gate to CI.
- Add regression coverage for PTY signal forwarding, exit-status mapping,
  UTF-8-safe highlighting, strict YAML parsing, and profile false-positive
  fixes.

## 1.0.5 - 2026-05-27

### Interactive Rendering

- Reset active interactive highlighting when a stream finishes so subsequent
  terminal output is not left in PrismTTY's foreground color.
- Honor full-reset mode while neutralizing source SGR sequences in Fortinet
  prompt echo, instead of always using minimal foreground resets.

### CLI

- Preserve `--` command delimiters when wrapping commands named `profiles`, so
  `ptty -- profiles ...` runs the command instead of invoking PrismTTY's
  internal profile subcommand.

### Release

- Map macOS `arm64` hosts to the published `darwin-aarch64` release target when
  building local release archives without an explicit target argument.

## 1.0.4 - 2026-05-27

### Interactive Rendering

- Flush buffered typed-character echo after keystroke-sized interactive reads
  so colon and menu prompts surface input immediately without weakening
  token buffering for replay or noninteractive streams.
- Preserve incomplete trailing escape sequences during the interactive echo
  flush so partial CSI controls are not emitted as raw terminal bytes.

### Release Security

- Require tag-triggered releases to prove the tag commit is on `main`, verify
  downloaded artifact checksums before attestation/publish, and include
  `Cargo.lock` in privacy scans for sensitive local markers.

### Tests

- Add regression coverage for colon-prompt typed echo, noninteractive token
  buffering, partial escape preservation, and nested-session iTerm guard
  environment assertions.

## 1.0.3 - 2026-05-25

### Configuration

- Include the offending file path when file-loaded ChromaTerm config or
  PrismTTY profile YAML cannot be parsed.
- Reject invalid named capture style keys during config parsing, while keeping
  numeric capture indexes supported.

### Reliability

- Cover PTY size fallback to standard `24x80` dimensions when terminal size
  detection does not return usable rows and columns.

### Performance

- Reuse prompt-echo line buffers while scanning interactive chunks instead of
  allocating a temporary vector for each visible line.

## 1.0.2 - 2026-05-24

### Maintenance

- Stabilize release and parser-path tests by isolating `PRISMTTY_NO_MINIMAL_RESET`
  and `PRISMTTY_NO_39_49_RESETS` environment state during argument parsing
  checks.
- Add deterministic environment restore helpers with explicit lock ordering for
  test execution safety.

## 1.0.1 - 2026-05-23

### Interactive Rendering

- Add `--no-minimal-reset` plus `PRISMTTY_NO_MINIMAL_RESET` and
  `PRISMTTY_NO_39_49_RESETS` for terminal emulators that ignore minimal
  foreground/background reset codes in interactive streams.
- Reset active PrismTTY styling before Cisco-style help redraws so completed
  words do not leak highlight color into the prompt or command tail.
- Preserve Cisco command tails across split help, cursor-positioning, and prompt
  redraw chunks.
- Preserve interactive prompt state when dynamic profile rebuilds replace the
  active highlighter.

### Tests

- Add Cisco redraw regression coverage for command-tail preservation and
  configurable full-reset behavior.
- Add Fortinet replay coverage for merged fixture output.

## 1.0.0 - 2026-05-20

### Security and Reliability

- Harden release publishing by rerunning the privacy scan in the publish job
  and rejecting unsupported package targets before release paths are built.
- Bound dynamic profile state and detection buffers so repeated remote output
  cannot grow profile switching state without limit.
- Move raw-mode signal cleanup out of signal-handler context and keep PTY
  resize handling tied to terminal resize notifications.
- Harden malformed ANSI and local RGB style parsing so invalid input is
  neutralized or rejected without leaking styling state or panicking.
- Make runtime PID registration, reload bookkeeping, and legacy runtime layout
  compatibility more robust.

### Performance

- Reuse loaded profile stores, indexed benchmark lookups, prepared stream
  chunks, and static xterm-256 gray steps to reduce repeated allocation and
  parsing work.

### Profiles and Highlighting

- Keep child profile rules ahead of inherited parent rules, skip profile
  directories named with YAML extensions, and preserve interactive
  non-foreground attributes such as underline and background colors.
- Improve prompt and close-marker detection across split terminal chunks,
  macOS/zsh prompts, and local echo escape sequences.

## 0.2.7 - 2026-05-19

### Internal Reliability

- Make the dynamic-profile input queue regression test exercise the actual
  full-queue path while keeping the receiver alive, so the bounded observation
  behavior stays covered without changing stdin forwarding.
- Avoid per-byte temporary `String` allocations when formatting `--trace-io`
  hex diagnostics.

## 0.2.6 - 2026-05-16

### Security and Reliability

- Add a `cargo-deny` policy and enforce advisory, license, bans, and source
  checks alongside `cargo audit` in CI and the release workflow.
- Harden `--trace-io` on Unix by rejecting symlink targets, non-regular files,
  non-current-user files, and existing trace files without owner-only
  permissions.
- Bound dynamic-profile stdin observation with a fixed-size queue and
  drop-on-full behavior so silent remote sessions cannot accumulate unbounded
  profile-observation input.
- Make the PCRE2 JIT stack limit explicit at the upstream default until the
  Rust `pcre2` wrapper exposes match/depth limit setters.
- Expand the privacy scan to catch Linux home-directory captures, private-ish
  hostnames, and non-documentation IPv4 addresses while preserving synthetic
  fixture ranges.

### Release

- Reorder the release workflow so artifacts are downloaded, validated,
  Homebrew formula generation succeeds, and release artifacts are attested
  before publishing to crates.io.
- Write release checksums with the published asset filename so validation,
  GitHub release assets, and Homebrew formula generation use the same names.
- Keep downloaded release artifacts outside the Git checkout so crates.io
  publishing runs from a clean working tree.
- Add release artifact provenance through GitHub artifact attestations.
- Replace misleading pinned-toolchain workflow comments with stable-toolchain
  wording.

### Documentation

- Refresh the GitHub, crates.io, and website copy around stdin usage, installed
  commands, built-in profiles, runtime reload, and social sharing metadata.

## 0.2.5 - 2026-05-15

### Documentation

- Add Rustdoc examples for `Highlighter::from_config`,
  `Highlighter::highlight_str`, `StreamingHighlighter::push_str`, and
  `config::parse_profile_yaml` so docs.rs shows concrete public API usage.
- Add a docs.rs badge to the GitHub and crates.io README badge rows.
- Rework the "What This Is / What This Is Not" README section into skimmable
  lists for community-review traffic.

## 0.2.4 - 2026-05-14

### Documentation

- Add an animated terminal demo to the GitHub README and website.
- Clarify what PrismTTY is and is not across the README, crates.io README, and
  website.
- Add feedback-wanted guidance for built-in vendor profiles and custom profile
  files.
- Add public rustdoc coverage for the crate API so docs.rs presents documented
  modules, types, fields, variants, and functions.

### Website

- Update the homepage preview, scope, and feedback sections for promotion.

## 0.2.3 - 2026-05-14

### Security and Reliability

- Keep runtime registration and reload marker files under a private
  user-owned runtime directory, tighten runtime file permissions on Unix, and
  reject non-file runtime entries or symlink targets before reading or writing
  them.
- Write `--trace-io` diagnostics with owner-only permissions on Unix so trace
  files created in shared locations are not left world-readable.
- Bound streaming output buffering for unterminated ANSI, OSC, and DCS escape
  sequences by neutralizing oversized incomplete controls before they can hold
  later output indefinitely.

### Tests

- Add regression coverage for private runtime paths, trace file permissions,
  runtime symlink rejection, oversized unterminated escape buffering, and split
  terminated OSC preservation.

## 0.2.2 - 2026-05-13

### Interactive Rendering

- Recognise zsh's promptless line-edit redraws (cursor positioning combined
  with a non-prompt line tail) and re-arm prompt-echo passthrough so
  single-byte typed echoes after a completion menu are not held in the
  streaming splitter's pending buffer until a space arrives.
- Retire prompt-echo passthrough explicitly on bracketed-paste-disable
  (`CSI ?2004l`) emitted by zsh before each command runs, instead of relying
  on the `\r`/`\n` reset path.
- Add regression coverage for typed echoes after completion redraws, promptless
  redraws, cursor-only repaints, and recovery of ordinary highlighting after
  cursor-positioning progress output without a recognised prompt marker.

### Diagnostics

- `--trace-io` now prefixes every line with the monotonic elapsed time
  (`SECS.USECS`) since the trace was opened, so IN→OUT and OUT→RENDER gaps can
  be measured directly. Parsers that consumed the previous
  `DIRECTION HEX...` format need to skip the leading timestamp column.

## 0.2.1 - 2026-05-12

### Security and Reliability

- Reject cyclic profile inheritance with a structured config error instead of
  recursing until stack overflow.
- Add CLI regression coverage for self-inheriting and mutually inheriting
  profiles.
- Replace deprecated `serde_yaml` runtime parsing with `serde_norway`.
- Pin GitHub Actions in CI and release workflows to full-length commit SHAs.
- Scope the release workflow token so only the publishing job has
  `contents: write`.

### Packaging

- Generate the Homebrew formula from release checksum files instead of keeping a
  stale formula with placeholder SHA-256 values.
- Stop advertising unsupported Linux ARM Homebrew artifacts until the release
  workflow builds them.
- Avoid requiring `ripgrep` on GitHub-hosted runners for CI formula and privacy
  checks.
