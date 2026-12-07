# Coloring lines that share a read with a prompt redraw

Some shells and devices redraw their prompt with a cursor move: zsh's right
prompt, and a device prompt redrawn with `CSI G`. Over ssh or a slow link,
the last lines of a command's output often arrive in the same read as that
redraw. PrismTTY writes a read that holds a cursor move as it came, because
added colors can be drawn in the wrong place once the cursor moves. When the
conditions below hold, it colors the leading complete lines of such a read,
up to the first line that does not qualify, and writes the rest of the read
as it came.

This applies to interactive output only. Piped and file output,
`profiles test` and the library's `Highlighter::highlight*` are unchanged.
The rule lives in `src/highlight.rs`: `plain_lines_before_prompt_redraw`
judges the read, and `LayoutModes` with `CONTROL_TABLE` judges the session.

## Conditions on the read

The lines are colored only when all of these hold:

- PrismTTY could read the terminal's size just before it processed the read.
- The read's last line holds text shaped like a prompt, and it is still
  there when the read ends. PrismTTY tests stretches of text separated by
  carriage returns, tabs, cursor moves and erases, and remembers a
  prompt-shaped stretch while later output leaves it visible. It tests the
  text's shape, not the shell's actual prompt, so other text of that shape
  counts too. Without
  its trailing spaces the text must end in `>`, `#`, `$` or `%`, or in a
  Unicode prompt mark such as `❯`, among the other conditions in
  `looks_like_prompt_tail`. A `%` does not count after a digit, or after a
  run of hex digits, colons and dots with two colons or more that ends in a
  hex digit or `::`, so `50% `, `r1% ` and `2001:db8::a%` do not count.
- PrismTTY follows the cursor's column on that line, on a terminal of the
  width it read, while the column is certain. A carriage return, or `CSI G`
  with a count it can read, makes it certain, and `CSI C` and `CSI D` keep
  it, stopping at the edges of the screen as the terminal stops them. Text
  that reaches the last column, a tab, a character that is not ASCII, a move
  whose count is too large to read, and a line feed from any column but the
  first make it uncertain. Text shaped like a prompt counts only when it
  starts at a certain column and its width, taken as one column for each
  ASCII character and two for each other one, fits on the row. A write or
  erase that may reach the prompt's columns, or that comes while the column
  is uncertain, forgets the prompt, and so does a line feed.
- Every escape sequence in the read is SGR or one of these, none of which
  moves the cursor off its row: `CSI G`, `CSI C` and `CSI D` with one decimal count or
  none, erase in line (`CSI K` with no parameter, 0, 1 or 2), erase below
  (`CSI J` with no parameter or 0), bracketed paste and cursor-key mode
  (`CSI ? 2004` and `CSI ? 1`, set or reset), keypad mode (`ESC =`, `ESC >`),
  and the window title or directory (OSC 0, 1, 2 or 7, under the string rule
  below).
  The text holds no control but CR, LF and HT.
- Only lines that end in a line feed before the first cursor move, and hold
  nothing but text and SGR, are colored; carriage returns directly before
  that line feed are allowed. A line with a tab, a carriage
  return followed by more of the line, or text that reads as a prompt
  followed by a typed command stays as it came, and so does every line after
  it.
- No control is cut off at the end of the read.
- A read with text past ASCII qualifies only when the terminal is known to
  read UTF-8. The command line takes a UTF-8 locale to mean that the terminal
  reads UTF-8. The library is never told so.
- The session guard below is clear, and no followed state is on.

## The session guard

These turn coloring of such reads off for the rest of the session. Nothing
turns it back on, RIS included:

- A control that is not on the table below, known or not. Among them are VT52
  mode (`CSI ? 2 l`), Tektronix mode (`CSI ? 38 h`), 80 or 132 columns
  (`CSI ? 3 h` and `l`), rows of double width or height (`ESC # 3`, `4` and
  `6`), window resizes, status lines, newline mode (`CSI 20 h`), a soft reset
  (DECSTR), any character set designation but ASCII as G0, shift out, every C1
  control in its UTF-8 form (`C2 80` to `C2 9F`), and in its 8-bit form (a
  raw byte from 80 to 9F) under a locale that is not UTF-8, every DCS, SOS,
  PM and APC string but vim's probe, a decoding switch other than `ESC % @`
  and `ESC % G`, and a restore of saved modes (XTRESTORE). Under a UTF-8
  locale a raw byte from 80 to 9F outside a character is no control but
  text that is not valid UTF-8, which turns coloring off by the rule for
  such text below.
- A C0 control in the text that is not on the table.
- Text past ASCII while the terminal is not known to read UTF-8: any byte
  from 80 to FF. To a terminal that reads 8-bit bytes, a byte from 80 to 9F
  is a C1 control even inside what UTF-8 reads as one character: `E2 80 9B`
  is U+201B in UTF-8 and a CSI to such a terminal. Under the C locale on
  macOS, vim writes a byte past ASCII (`BD`) when it starts, so opening vim
  there turns coloring off.
- Text that is not valid UTF-8 under a UTF-8 locale, such as a lone `FF`, a
  lead byte with no continuation, or a raw byte from 80 to 9F outside a
  character. A character cut off by the end of a read is judged whole when
  the rest of it arrives.
- A title, directory or other string on the table whose text holds a C0
  control (ESC among them), DEL or a byte from 80 to 9F; any byte past ASCII
  while the terminal is not known to read UTF-8; or, under a UTF-8 locale,
  text that is not valid UTF-8. A byte from 80 to 9F counts inside a UTF-8
  character too, so a window title holding `界` (`E7 95 8C`) or `❯`
  (`E2 9D AF`) turns coloring off. A title holding `é` (`C3 A9`) under a UTF-8
  locale does not.
- A save of the cursor while a followed state is on: `ESC 7`, `CSI s` with any
  parameters, or a switch to the alternate screen (`CSI ? 47 h`,
  `CSI ? 1047 h`, `CSI ? 1049 h`, also inside a longer list). Some terminals
  save autowrap with the cursor and restore it, where PrismTTY cannot see it.
  For this save rule, even a region spanning the screen counts as set.
  `CSI r` with a top of at most 1 and no bottom or a bottom of 0 clears the
  shared-region state; it clears a recorded main-screen region only when
  PrismTTY knows output is on the main screen. RIS clears both. apt's and dpkg's progress bar saves the
  cursor while a scroll region is set, so after it such reads are written as
  before.
- Local echo (`--local-echo`), which writes typed bytes to the terminal
  outside the highlighter.

## Followed states

A few controls on the table leave a state that PrismTTY follows. While one is
on, such reads stay as they came. A state counts as on after any form that
may set it, a mode number at any position in the list included, and is
cleared only by its exact reset within the first 16 parameters, or by RIS for
the states marked Yes.

| State | Set by | Cleared by | RIS clears it |
| --- | --- | --- | --- |
| A scroll region that is not the whole screen | `CSI top ; bottom r` that does not span the terminal's height when the read comes; any other `CSI r` form counts as unknown | `CSI r` with a top of at most 1 and a bottom of 0 or the terminal's height | Yes |
| A scroll region set on the main screen, for terminals that keep one region for each screen | The same, while the output is on the main screen | The same, on the main screen | Yes |
| Left and right margins | `CSI ? 69 h` | `CSI ? 69 l` | Yes |
| Reverse wraparound | `CSI ? 45 h`, `CSI ? 1045 h` | `CSI ? 45 l`, `CSI ? 1045 l` | Yes |
| Autowrap off | `CSI ? 7 l` | `CSI ? 7 h` | Yes |
| Insert mode | `CSI 4 h` | `CSI 4 l` | Yes |
| National character sets | `CSI ? 42 h` | `CSI ? 42 l` | No |
| A decoding other than UTF-8 | `ESC % @` | `ESC % G` | No |

The alternate screen (modes 47, 1047 and 1049) is followed to know which
screen a scroll region belongs to. RIS (`ESC c`) is on the table: it clears
the states marked Yes and nothing in the session guard.

## Controls on the table

`CONTROL_TABLE` lists each entry with the reason it is there; the references
are to xterm's source unless named. A CSI matches an entry only with plain
parameters (digits and `;`, and `:` as well for SGR) and at most one
intermediate byte. Ordinary CSI entries with neither a private marker nor an
intermediate limit how many parameters they may hold, except SGR. A window
operation (`CSI t`) is matched by its first parameter alone, without a
parameter-count limit. A mode set or reset (`CSI h`, `CSI l`) is on the table
only when every mode number in it is, however a terminal reads the list. An OSC is matched by its number, or
for iTerm2's by how its text starts, and its text must pass the string rule.
In short, the entries that change no followed state are:

- C0 and DEL in the text: NUL, BEL, BS, HT, LF, VT, FF, CR and SI, and DEL.
- SGR with any parameters.
- Cursor moves: CUU, CUD, CUF, CUB, CNL, CPL, CHA, CUP, HVP, VPA, VPR, HPR,
  HPA, IND, NEL and RI.
- Erases and edits: ED, EL, ECH, DCH, ICH, IL, DL, SU, SD with one parameter,
  and REP.
- Saved cursors: DECSC and DECRC (`ESC 7`, `ESC 8`), SCOSC and SCORC
  (`CSI s`, `CSI u`).
- Tab stops: HTS and TBC.
- Modes that change only what the keys or the mouse send: DECKPAM, DECKPNM,
  private modes 1, 1000, 1002 to 1007, 1015, 1034, 1036, 1039 and 2004, the
  XTMODKEYS forms, and the kitty keyboard protocol's push, pop, flags and
  query.
- Modes that change only how fast the screen scrolls or how the cursor or the
  screen looks: private modes 4, 5, 12 and 25, and DECSCUSR. Origin mode
  (private mode 6) is on the table because the scroll region and the margins
  it uses are followed.
- Queries the terminal answers: DA1, DA2, DA3, XTVERSION, DSR, DECDSR, DECRQM,
  XTQMODKEYS, and the window reports (`CSI 11 t`, 13 to 16, 18 to 21).
- XTSAVE, which saves modes and changes none, and the title stack
  (`CSI 22 t`, `CSI 23 t`).
- vim's terminal test: `ESC P z z ESC \` and `CSI 0 % m`.
- ASCII as G0 (`ESC ( B`), a single-width row (`ESC # 5`), the screen
  alignment test (`ESC # 8`), and ST alone.
- OSC 0, 1, 2, 4, 7, 8, 10, 11, 12, 52, 104, 110, 111, 112, 133 and 633, and
  iTerm2's OSC 1337 `CurrentDir=`, `RemoteHost=`, `SetMark`,
  `ShellIntegrationVersion=` and `SetUserVar=`.

## Known limits

- If a later read moves the cursor back into one of those lines and rewrites
  only part of it without erasing, the text left untouched keeps its color.
- PrismTTY sees only the output that passes through it. A state the terminal
  was in before PrismTTY started is not seen, for example one set by a program
  run before it or by an outer terminal multiplexer. Neither is output that
  another program writes to the terminal directly, nor the state of a
  different terminal attached to the same session later by a tool that does
  not keep the screen itself, such as dtach. Then a read can move back over
  those lines and leave color on part of them, or show the added colors as
  text.
- The command line takes a UTF-8 locale to mean that the terminal reads
  UTF-8. A terminal that reads 8-bit bytes under a UTF-8 locale can take a
  byte of a character for a control, for example the `9B` in `E2 80 9B`
  for a CSI.
- A terminal resized after PrismTTY read its size, and before it drew the
  read, can stop a move at another edge than PrismTTY expected and leave a
  prompt written over with those lines colored.
