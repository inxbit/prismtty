# Coloring lines that share a read with a prompt redraw

Some shells and devices redraw their prompt with a cursor move: zsh's right
prompt, and a device prompt redrawn with `CSI G`. Over ssh or a slow link,
the last lines of a command's output often arrive in the same read as that
redraw. PrismTTY writes a read that holds a cursor move as it came, because
added colors can be drawn in the wrong place once the cursor moves. When the
conditions below hold, it colors the complete lines before the line with the
first cursor move and writes the rest of the read as it came.

This applies to interactive output only. Piped and file output,
`profiles test` and the library's `Highlighter::highlight*` are unchanged.
The rule lives in `src/highlight.rs`: `plain_lines_before_prompt_redraw`
judges the read, and `LayoutModes` with `CONTROL_TABLE` judges the session.

## Conditions on the read

The lines are colored only when all of these hold:

- PrismTTY could read the terminal's size just before it processed the read.
- The read's last line still shows its prompt when the read ends. A
  percentage such as `50% ` does not count. PrismTTY follows the cursor on
  that line with the terminal's width, and the read stays as it came when a
  later write or erase may reach the prompt or the cursor may have left its
  row: after a move that stops at the edge of the screen and comes back over
  the prompt, after text that reaches the last column, or after a line feed
  from past the first column. A prompt holding characters that are not
  ASCII, whose widths PrismTTY does not know, is taken to cover two columns
  for each of them and counts only if that fits on the row. A write or erase
  after it that PrismTTY cannot place clear of those columns, such as a right
  prompt or an erase in line, forgets it.
- Every other control in the read keeps the cursor on its row or below: moves
  along the row, erase in line and below, SGR, bracketed paste, cursor-key and
  keypad modes, and the window title or directory. A line that is rewritten in
  place, holds a tab or shows a prompt with a typed command stays as it came,
  and so does every line after it.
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
  (DECSTR), a character set other than ASCII as G0, shift out, every C1
  control in its 8-bit or UTF-8 form, every DCS, SOS, PM and APC string but
  vim's probe, a decoding switch other than `ESC % @` and `ESC % G`, and a
  restore of saved modes (XTRESTORE).
- A C0 control in the text that is not on the table.
- Text past ASCII while the terminal is not known to read UTF-8. To a terminal
  that reads 8-bit bytes, a byte from 80 to 9F is a C1 control even inside
  what UTF-8 reads as one character: `E2 80 9B` is U+201B in UTF-8 and a CSI
  to such a terminal. Under the C locale on macOS, vim writes one such byte
  (`BD`) when it starts, so opening vim there turns coloring off.
- Text that is not valid UTF-8 under a UTF-8 locale, such as a lone `FF` or a
  lead byte with no continuation. A character cut off by the end of a read is
  judged whole when the rest of it arrives.
- A title, directory or other string on the table whose text holds a C0
  control, ESC, DEL or a byte from 80 to 9F, or, past ASCII, anything but valid
  UTF-8 under a UTF-8 locale. A byte from 80 to 9F counts inside a UTF-8
  character too, so a window title holding `界` (`E7 95 8C`) or `❯`
  (`E2 9D AF`) turns coloring off. A title holding `é` (`C3 A9`) under a UTF-8
  locale does not.
- A save of the cursor while a followed state is on: `ESC 7`, `CSI s` with any
  parameters, or a switch to the alternate screen (`CSI ? 47 h`,
  `CSI ? 1047 h`, `CSI ? 1049 h`, also inside a longer list). Some terminals
  save autowrap with the cursor and restore it, where PrismTTY cannot see it.
  apt's and dpkg's progress bar saves the cursor while a scroll region is set,
  so after it such reads are written as before.
- Local echo (`--local-echo`), which writes typed bytes to the terminal
  outside the highlighter.

## Followed states

A few controls on the table leave a state that PrismTTY follows. While one is
on, such reads stay as they came. A state counts as on after any form that
may set it, a mode number at any position in the list included, and is
cleared only by its exact reset within the first 16 parameters.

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
are to xterm's source unless named. A CSI entry takes plain parameters up to
the count the table gives. In short, the entries that change no followed state
are:

- C0 in the text: NUL, BEL, BS, HT, LF, VT, FF, CR, SI and DEL.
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
  `ShellIntegrationVersion=` and `SetUserVar=`, each under the string rule
  above.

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
