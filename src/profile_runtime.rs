use crate::profiles::{ProfileStore, is_generic_profile_set};

const OUTPUT_WINDOW_LIMIT: usize = 64 * 1024;
const INPUT_LINE_LIMIT: usize = 4096;
const CLOSE_MARKER_WINDOW_LIMIT: usize = 256;
const DETECTION_BYTE_INTERVAL: usize = 4096;
const PROFILE_STACK_LIMIT: usize = 8;
/// Lines typed after a remote command before its attempt expires: a user
/// name, a password, a one-time code, and the Enter that redraws a prompt.
const REMOTE_ATTEMPT_LINE_GRACE: u8 = 4;
/// Bytes of visible output after a typed `exit` within which the parent's
/// prompt must end, counted after the echo of the exit line, as the terminal
/// receives them (escape sequences are not counted).
const EXIT_CONFIRM_WINDOW: usize = 512;
/// Room for the echo of the exit line itself before the window starts.
const EXIT_ECHO_LIMIT: usize = 16;
/// Time after a typed `exit` in which the connection's end must be shown. A
/// device's own client prints its close line one round trip after the
/// session ends; three seconds leaves room for a slow link.
const EXIT_CONFIRM_TIME: std::time::Duration = std::time::Duration::from_secs(3);
/// The longest line typed at a waiting parent prompt that is matched
/// against its echo; a longer one keeps the child.
const LINE_ECHO_LIMIT: usize = 512;
/// Output allowed between telnet's command echo and its close line.
const TELNET_EXCHANGE_WINDOW: usize = 256;
/// Output allowed between the Ctrl-] and the end of telnet's command echo:
/// device output already in flight when the escape was typed comes first.
const TELNET_ESCAPE_ECHO_WINDOW: usize = 4096;
/// The longest unterminated line kept to finish a telnet client's
/// `Escape character is 'X'.` announcement in the next read.
const TELNET_ANNOUNCEMENT_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClosePolicy {
    SshLike,
    Telnet,
    /// Telnet started with `-e`, `-E` or `-r`: Ctrl-] does not open its
    /// command prompt.
    TelnetOtherEscape,
    Screen,
    Serial,
    Generic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseMarkerKind {
    SshLike,
    Telnet,
    Screen,
    Serial,
    Logout,
    /// `[Connection to X closed by foreign host]` from a device's own client;
    /// handled only through `confirm_exit_close`.
    ForeignHostBracket,
}

impl ClosePolicy {
    fn accepts(self, marker: CloseMarkerKind) -> bool {
        if marker == CloseMarkerKind::ForeignHostBracket {
            return false;
        }
        self == ClosePolicy::Generic
            || marker == CloseMarkerKind::Logout
            || matches!(
                (self, marker),
                (ClosePolicy::SshLike, CloseMarkerKind::SshLike)
                    | (ClosePolicy::Telnet, CloseMarkerKind::Telnet)
                    | (ClosePolicy::TelnetOtherEscape, CloseMarkerKind::Telnet)
                    | (ClosePolicy::Screen, CloseMarkerKind::Screen)
                    | (ClosePolicy::Serial, CloseMarkerKind::Serial)
            )
    }
}

/// A program started by name from the local shell whose own prompt has the
/// shape of a device prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalClient {
    Sftp,
    Mysql,
}

impl LocalClient {
    fn from_command(command: &str) -> Option<Self> {
        match command {
            "sftp" => Some(Self::Sftp),
            "mysql" => Some(Self::Mysql),
            _ => None,
        }
    }

    /// The first word of every line the client asks for input on.
    fn prompt(self) -> &'static str {
        match self {
            Self::Sftp => "sftp>",
            Self::Mysql => "mysql>",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteAttempt {
    policy: ClosePolicy,
    target: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObservedCloseMarker {
    kind: CloseMarkerKind,
    target: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum UnfinishedOutputLine {
    #[default]
    Start,
    // Only the marker scan may recover the exit-read prefix of this line.
    // last_output_line already follows the physical bytes across reads.
    MarkerOnly,
    Blanks(String, TrackedLineEvidence),
    Candidate(String, TrackedLineEvidence),
    Ordinary(TrackedLineEvidence),
    Overlong(TrackedLineEvidence),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackedLineEvidence {
    // This fragment began after the exit and contributed no evidence.
    // The first later fragment continues the marker but starts detection.
    BeganInExitRead,
    // The line began in a later read. Earlier fragments remain necessary for
    // a banner or other profile evidence split across reads.
    KeepOnCompletion,
    // The physical tail looked like a prompt in the exit read. Its
    // completion cannot supply a sighting of that same prompt.
    PromptAfterExit,
}

#[derive(Clone, Copy, Debug)]
struct ReleasedOutputContext<'a> {
    // The physical prefix of a completed marker, never profile evidence.
    marker_prefix: Option<&'a str>,
    first_line_is_ordinary: bool,
    force_profile_detection: bool,
    // One ordinary read completing a marker-only line still owns its tail.
    retain_later_tail: bool,
    skip_first_line_prompt_detection: bool,
    // This entire unterminated fragment followed an exit in this read.
    after_exit: bool,
}

impl ReleasedOutputContext<'_> {
    const PLAIN: Self = Self {
        marker_prefix: None,
        first_line_is_ordinary: false,
        force_profile_detection: false,
        retain_later_tail: false,
        skip_first_line_prompt_detection: false,
        after_exit: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnfinishedLineShape {
    Blanks,
    Candidate,
    Ordinary,
    Overlong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogoutCloseWait {
    LaterLine(u64),
    BegunLine(u64),
}

impl LogoutCloseWait {
    fn generation(self) -> u64 {
        match self {
            Self::LaterLine(generation) | Self::BegunLine(generation) => generation,
        }
    }
}

#[derive(Clone, Debug)]
struct ProfileFrame {
    profiles: Vec<String>,
    close_policy: ClosePolicy,
    target: Option<String>,
    unresolved_detection: bool,
    /// A remote command was typed inside this connection, so a close message
    /// that names no known target may belong to that nested attempt.
    nested_attempt_seen: bool,
    /// The prompt that waited where the command opening this connection was
    /// typed: what the parent shows again once the connection has ended.
    parent_prompt: Option<String>,
    /// A default-escape telnet whose `telnet> !` subshell or `z` suspend
    /// handed the keyboard to a local shell: Ctrl-] may not reach it now.
    telnet_keyboard_lost: bool,
    /// A prompt has waited while this connection was the innermost one.
    prompt_seen: bool,
    /// A line was typed into this connection before any prompt of it was
    /// seen: what it typed into is unknown, so its exit is not trusted.
    typed_before_prompt: bool,
    /// The escape character the telnet client announced, for telnet frames.
    telnet_escape: TelnetEscape,
}

/// What a telnet client said its escape character is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TelnetEscape {
    /// No `Escape character is` line was seen.
    #[default]
    Unknown,
    /// `Escape character is '^]'.`
    Default,
    /// Another character, or none, announced or set on the command line.
    Other,
}

/// A reliably typed `exit`, `quit` or `logout` on a connection whose parent
/// prompt is known, waiting for proof that the connection ended.
#[derive(Clone, Debug)]
struct ExitIntent {
    /// Stack depth when the exit was typed: the connection it may end.
    depth: usize,
    /// When the exit was typed.
    armed_at: std::time::Instant,
    /// The typed word, lowercase: its echo is not counted. Empty for a
    /// Ctrl-D.
    word: String,
    /// Armed by Ctrl-D on an empty line: the shell may show `exit` or
    /// `logout` for it, and that line is not counted either.
    ctrl_d: bool,
    /// Visible output bytes since the Enter, at most one past the window
    /// and the echo: enough to see whether a line ends within the window.
    seen: Vec<u8>,
    /// Where the window starts in `seen`: after the echo of the exit line,
    /// once that line has ended. Typed slowly, the echo came before the
    /// Enter; typed fast or pasted, it comes after.
    origin: Option<usize>,
    /// How much of `seen` has been read as complete lines, in output order.
    scanned: usize,
    /// The bracketed close naming this connection's target has been seen.
    bracket_seen: bool,
    /// The parent's prompt is the waiting line: the unterminated end of the
    /// output, after the bracket.
    parent_waiting: bool,
    /// The line typed at the waiting parent prompt, matched against the
    /// output that follows it.
    line_echo: Option<LineEcho>,
    /// Only Enter was typed at the waiting parent prompt. The line end
    /// that follows proves nothing, so a complete line showing the parent
    /// prompt no longer confirms; the parent's next waiting prompt is the
    /// candidate.
    after_empty_line: bool,
}

/// What `confirm_exit_close` decided for one read.
struct ExitDecision {
    transition: Option<Vec<String>>,
    /// Only a command echo identifies parent output within this read.
    boundary: ExitBoundary,
}

enum ExitBoundary {
    ParentPrompt,
    CommandEcho(usize),
}

/// The keys typed at a waiting parent prompt, from the first one to the
/// Enter, and how much of them the output has echoed. Every visible byte
/// after the first key must be the next one of them; the echo of the Enter
/// confirms the prompt.
#[derive(Clone, Debug, Default)]
struct LineEcho {
    /// Typed bytes in order, Enter kept as `\r`; nothing after the Enter.
    typed: Vec<u8>,
    /// How many of `typed` the output has echoed.
    matched: usize,
    /// The line opened a connection before the echo confirmed the return:
    /// that attempt was made from the parent.
    remote_armed: bool,
}

/// A typed byte whose echo is the byte itself: printable ASCII and the
/// bytes of a UTF-8 character, and Enter (as `\r`). Backspace, Ctrl-U, Tab
/// and other control keys are echoed or acted on in ways that cannot be
/// matched exactly.
fn line_echo_key(byte: u8) -> Option<u8> {
    match byte {
        b'\r' | b'\n' => Some(b'\r'),
        0x20..=0x7e | 0x80..=0xff => Some(byte),
        _ => None,
    }
}

/// From a Ctrl-] that reaches a tracked default-escape telnet: the command
/// typed at telnet's prompt and the output since that byte.
#[derive(Clone, Debug)]
struct TelnetExchange {
    /// The command typed so far, at most 8 bytes.
    command: String,
    /// Set when Enter submitted `quit` or a prefix of it: the length of
    /// `seen` then, since telnet's echo of the command ends after it.
    enter_at: Option<usize>,
    /// Visible output bytes since the Ctrl-], at most what the two windows
    /// and a close line need.
    seen: Vec<u8>,
    /// The stack as it was at the Ctrl-]: any frame pushed or popped since
    /// cancels the exchange.
    stack_generation: u64,
}

/// How firmly output identified the active profile's device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ActiveEvidence {
    /// Prompt-only detection, which cannot tell apart vendors that share a
    /// prompt shape, or a profile restored by a close.
    #[default]
    Weak,
    /// A strong banner selected the profile; its prompt has not appeared.
    Banner,
    /// The device's prompt followed its banner, so later strong signals of
    /// other vendors are command output such as neighbor descriptions.
    BannerAndPrompt,
}

#[derive(Clone, Debug)]
struct ProfileTransitionState {
    active_profiles: Vec<String>,
    active_evidence: ActiveEvidence,
    baseline_profiles: Vec<String>,
    stack: Vec<ProfileFrame>,
    pending_remote: Option<RemoteAttempt>,
    baseline_locked: bool,
    pending_prompt_profiles: Option<Vec<String>>,
    pending_prompt_hits: usize,
    /// Not restored: it tells whether a frame was pushed or popped since.
    stack_generation: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InputEscapeState {
    #[default]
    None,
    Esc,
    Csi {
        parameter: u16,
        numeric: bool,
    },
    Ss3,
}

/// The terminal's foreground job, as the read loop sampled it after a read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Foreground {
    /// The wrapped command's own process group: its shell reads the keys.
    Shell,
    /// Another process group: a job the shell started.
    Group(i32),
    /// Not sampled, or the terminal could not tell.
    #[default]
    Unknown,
}

/// Whether a process group still has a member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupState {
    Gone,
    Live,
    Unknown,
}

/// What the read loop can ask about the terminal and its jobs.
pub(crate) trait TerminalProbe {
    fn foreground(&self) -> Foreground;
    fn group_state(&self, group: i32) -> GroupState;
    /// The wrapped command still runs the program it ran at its first
    /// output, with the same arguments: an `exec` has not made it something
    /// else. Unknown is false.
    fn program_unchanged(&self) -> bool;
    /// The wrapped command has no living child process and nothing else is
    /// in its own process group: no job it could bring forward (in the
    /// background, stopped, disowned, under nohup, each process of a
    /// pipeline), and no program run with job control off. A zombie does
    /// not count. Unknown is false.
    fn shell_alone(&self) -> bool;
    /// Called with each read while dynamic profiling is on.
    fn note_output(&self) {}
}

/// Distinct foreground groups a watch keeps; past that it never restores.
const WATCHED_GROUP_LIMIT: usize = 8;

/// The first key of an input line: the line waiting then, and who owned the
/// terminal at the read before.
#[derive(Clone, Debug)]
struct CommandStart {
    prompt: Option<String>,
    owner: Foreground,
}

/// A line typed at the shell, not into a job, waiting for its first output.
#[derive(Clone, Debug)]
struct PendingCommand {
    /// The line it was typed at.
    prompt: Option<String>,
    groups: Vec<i32>,
    /// More than `WATCHED_GROUP_LIMIT` groups were seen.
    overflow: bool,
}

/// Commands typed at the local shell since the local baseline, while a
/// profile their output switched to may still be active.
#[derive(Clone, Debug)]
struct CommandWatch {
    /// The line the current command was typed at: its prompt, if the shell
    /// prints the same line when it is done.
    prompt: Option<String>,
    /// Every foreground group other than the shell's seen since the local
    /// baseline. A restore clears every frame, and any of them may belong to
    /// any of these groups, so each must be gone.
    groups: Vec<i32>,
    /// More than `WATCHED_GROUP_LIMIT` groups were seen.
    overflow: bool,
    /// A group of its own was seen while the current command ran.
    current_seen: bool,
}

impl CommandWatch {
    fn add_group(&mut self, group: i32) {
        self.current_seen = true;
        add_watched_group(&mut self.groups, &mut self.overflow, group);
    }
}

fn add_watched_group(groups: &mut Vec<i32>, overflow: &mut bool, group: i32) {
    if groups.contains(&group) {
        return;
    }
    if groups.len() < WATCHED_GROUP_LIMIT {
        groups.push(group);
    } else {
        *overflow = true;
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProfileRuntime {
    active_profiles: Vec<String>,
    active_evidence: ActiveEvidence,
    baseline_profiles: Vec<String>,
    stack: Vec<ProfileFrame>,
    output_window: String,
    output_window_lower: String,
    // A detection pass dropped the start of the line now being written.
    line_start_dropped: bool,
    output_bytes_since_detection: usize,
    input_line: String,
    input_line_reliable: bool,
    unreliable_remote_attempt: Option<RemoteAttempt>,
    /// The client last started by name at the local shell. Its prompt is not
    /// a device's until the local prompt, a connection or an attempt follows.
    local_client: Option<LocalClient>,
    input_escape_state: InputEscapeState,
    pending_remote: Option<RemoteAttempt>,
    pending_remote_lines: u8,
    baseline_locked: bool,
    pending_prompt_profiles: Option<Vec<String>>,
    pending_prompt_hits: usize,
    transition_rollback: Option<ProfileTransitionState>,
    /// Visible output since the last line terminator (bounded).
    last_output_line: String,
    /// The prompt that waited where the pending attempt was typed.
    pending_parent_prompt: Option<(RemoteAttempt, String)>,
    /// The waiting prompt when the first key of the current input line
    /// arrived (`None` until then): edits and history keys cannot hide it.
    line_start_prompt: Option<Option<String>>,
    exit_intent: Option<ExitIntent>,
    telnet_exchange: Option<TelnetExchange>,
    /// The unterminated last line of a read that may begin a telnet
    /// client's escape announcement (bounded).
    telnet_announcement_partial: String,
    /// Counts every frame push and pop.
    stack_generation: u64,
    /// A `logout` ended the top connection, leaving this stack generation,
    /// and the close line its client prints after it has not come yet: the
    /// first close marker since, if it is not a `logout`, is that line. Any
    /// input ends the wait for a later line; a push or pop ends all tracking.
    logout_close_due: Option<LogoutCloseWait>,
    /// The shape of the unfinished physical output line. Blank and possible
    /// close-line prefixes are kept here for the outstanding logout wait.
    /// Later reads feed detection independently of this physical record.
    unfinished_output_line: UnfinishedOutputLine,
    /// What the client of a pending telnet attempt announced.
    pending_telnet_escape: Option<TelnetEscape>,
    /// The time the exit rule reads; `None` is the system clock. Tests set
    /// it so the 3 second bound is checked exactly.
    clock: Option<std::time::Instant>,
    /// A parent prompt candidate whose typed line failed its echo, with the
    /// stack generation it was shown in: the line was typed in the child,
    /// so it is not that line's parent prompt. The distrust ends with that
    /// line (at its Enter, or once Ctrl-C or Ctrl-D ended it and the output
    /// goes on to a new line) and with any change of the stack.
    untrusted_prompt: Option<(u64, String)>,
    /// The read loop's sample for the last read, and the one for the read
    /// before it: keys drained with a read were typed after that one.
    foreground: Foreground,
    foreground_at_last_output: Foreground,
    command_start: Option<CommandStart>,
    /// A command just typed at the local prompt, watched from its next
    /// output if the local baseline is still active.
    pending_command: Option<PendingCommand>,
    /// A line whose Enter came in the read whose first key asked for the
    /// check: it becomes the pending command once that check is made.
    deferred_command: Option<PendingCommand>,
    /// The foreground group sampled for the read being handed over, not
    /// yet credited to a command.
    sampled_group: Option<i32>,
    command_watch: Option<CommandWatch>,
    /// The watched command's prompt is the waiting line and the shell owns
    /// the terminal: the read loop checks after its holdback.
    prompt_candidate: bool,
    /// A key was typed at that prompt: the read loop checks after this read.
    completion_due: bool,
    /// The wrapped command was seen running another program: nothing is
    /// watched again in this session.
    program_replaced: bool,
}

impl ProfileRuntime {
    pub(crate) fn new(initial_profiles: Vec<String>) -> Self {
        let baseline_locked = !is_generic_profile_set(&initial_profiles);
        Self {
            active_profiles: initial_profiles.clone(),
            active_evidence: ActiveEvidence::Weak,
            baseline_profiles: initial_profiles,
            stack: Vec::new(),
            output_window: String::new(),
            output_window_lower: String::new(),
            line_start_dropped: false,
            output_bytes_since_detection: 0,
            input_line: String::new(),
            input_line_reliable: true,
            unreliable_remote_attempt: None,
            local_client: None,
            input_escape_state: InputEscapeState::None,
            pending_remote: None,
            pending_remote_lines: 0,
            baseline_locked,
            pending_prompt_profiles: None,
            pending_prompt_hits: 0,
            transition_rollback: None,
            last_output_line: String::new(),
            pending_parent_prompt: None,
            line_start_prompt: None,
            exit_intent: None,
            telnet_exchange: None,
            telnet_announcement_partial: String::new(),
            stack_generation: 0,
            logout_close_due: None,
            unfinished_output_line: UnfinishedOutputLine::Start,
            pending_telnet_escape: None,
            clock: None,
            untrusted_prompt: None,
            foreground: Foreground::Unknown,
            foreground_at_last_output: Foreground::Unknown,
            command_start: None,
            pending_command: None,
            deferred_command: None,
            sampled_group: None,
            command_watch: None,
            prompt_candidate: false,
            completion_due: false,
            program_replaced: false,
        }
    }

    fn now(&self) -> std::time::Instant {
        self.clock.unwrap_or_else(std::time::Instant::now)
    }

    #[cfg(test)]
    fn set_clock(&mut self, now: std::time::Instant) {
        self.clock = Some(now);
    }

    pub(crate) fn active_profiles(&self) -> Vec<String> {
        self.active_profiles.clone()
    }

    /// Makes `profiles` the baseline and the active profiles and forgets a
    /// prompt noted once: startup detection found them in a later read,
    /// before the first typed key. The output read so far is kept. The
    /// stack and what goes with it (the evidence of the active profiles, a
    /// prompt of a parent, a switch to take back) are not touched: where
    /// this is called no profile was selected and no key was typed, so they
    /// are as [`Self::new`] makes them.
    pub(crate) fn start_from(&mut self, profiles: Vec<String>) {
        self.baseline_locked = !is_generic_profile_set(&profiles);
        self.baseline_profiles = profiles.clone();
        self.active_profiles = profiles;
        self.clear_pending_prompt();
    }

    #[cfg(test)]
    pub(crate) fn stack_len(&self) -> usize {
        self.stack.len()
    }

    pub(crate) fn observe_input(&mut self, input: &[u8]) {
        let owed_line_already_begun = matches!(
            self.unfinished_output_line,
            UnfinishedOutputLine::Blanks(_, _) | UnfinishedOutputLine::Candidate(_, _)
        );
        if !input.is_empty() {
            self.logout_close_due = match self.logout_close_due {
                Some(wait)
                    if wait.generation() == self.stack_generation && owed_line_already_begun =>
                {
                    Some(LogoutCloseWait::BegunLine(self.stack_generation))
                }
                _ => None,
            };
        }
        for byte in input {
            // Leaving a connection needs work per key only while one is open
            // or being opened: one check otherwise.
            if self.leaving_watched() {
                // A key, not part of an escape sequence such as a paste
                // marker or a focus report.
                if self.exit_intent.is_some()
                    && self.input_escape_state == InputEscapeState::None
                    && *byte != 0x1b
                {
                    self.exit_key_typed(*byte);
                }
                self.observe_telnet_command_byte(*byte);
            }
            if self.prompt_candidate
                && self.input_escape_state == InputEscapeState::None
                && *byte != 0x1b
            {
                // A key typed at the watched command's waiting prompt.
                self.prompt_candidate = false;
                self.completion_due = true;
            }
            if self.command_start.is_none() && !matches!(byte, b'\r' | b'\n') {
                self.command_start = Some(CommandStart {
                    prompt: self.waiting_line(),
                    owner: self.foreground_at_last_output,
                });
            }
            match self.input_escape_state {
                InputEscapeState::Esc => {
                    self.input_escape_state = match *byte {
                        b'[' => InputEscapeState::Csi {
                            parameter: 0,
                            numeric: true,
                        },
                        b'O' => InputEscapeState::Ss3,
                        _ => {
                            self.invalidate_input_line();
                            InputEscapeState::None
                        }
                    };
                    continue;
                }
                InputEscapeState::Csi { parameter, numeric } => {
                    if (0x40..=0x7e).contains(byte) {
                        self.input_escape_state = InputEscapeState::None;
                        if !(numeric && *byte == b'~' && matches!(parameter, 200 | 201)) {
                            self.invalidate_input_line();
                        }
                    } else if numeric && byte.is_ascii_digit() {
                        self.input_escape_state = InputEscapeState::Csi {
                            parameter: parameter
                                .saturating_mul(10)
                                .saturating_add(u16::from(*byte - b'0')),
                            numeric: true,
                        };
                    } else {
                        self.input_escape_state = InputEscapeState::Csi {
                            parameter,
                            numeric: false,
                        };
                    }
                    continue;
                }
                InputEscapeState::Ss3 => {
                    self.input_escape_state = InputEscapeState::None;
                    self.invalidate_input_line();
                    continue;
                }
                InputEscapeState::None => {}
            }

            // The ESC of an input sequence (an arrow, a focus report, a paste
            // marker) is not a key: the line starts at the first key.
            if self.line_start_prompt.is_none() && !matches!(byte, b'\r' | b'\n' | 0x1b) {
                let prompt = self.waiting_prompt_now();
                // A connection waiting at its parent's exact prompt text cannot
                // be told apart from that parent, so C-2b stops trusting it;
                // unless that prompt is the parent's own, after the bracket.
                let confirming = self
                    .exit_intent
                    .as_ref()
                    .is_some_and(|intent| intent.line_echo.is_some());
                if let (Some(prompt), Some(frame), false) =
                    (prompt.as_ref(), self.stack.last_mut(), confirming)
                {
                    if frame.parent_prompt.as_ref() == Some(prompt) {
                        frame.parent_prompt = None;
                    }
                }
                self.line_start_prompt = Some(prompt);
            }
            match byte {
                0x1b => self.input_escape_state = InputEscapeState::Esc,
                0x03 => {
                    self.input_line.clear();
                    self.input_line_reliable = true;
                    self.unreliable_remote_attempt = None;
                    self.pending_remote = None;
                    self.exit_intent = None;
                    self.line_start_prompt = None;
                    self.command_start = None;
                    self.pending_command = None;
                    self.deferred_command = None;
                }
                0x15 => {
                    self.input_line.clear();
                    self.input_line_reliable = true;
                    self.unreliable_remote_attempt = None;
                }
                0x17 => self.invalidate_input_line(),
                // Ctrl-D on an empty line ends most shells and devices like
                // `exit`. It ends the line too: the next key starts a new one.
                0x04 if self.input_line_reliable && self.input_line.is_empty() => {
                    self.arm_exit_intent(String::new(), true);
                    self.line_start_prompt = None;
                    self.command_start = None;
                }
                b'\r' | b'\n' => {
                    self.note_command_line();
                    if self.input_line_reliable {
                        self.submit_input_line();
                    } else if let Some(attempt) = self.unreliable_remote_attempt.take() {
                        let parent_prompt = self
                            .line_start_prompt
                            .clone()
                            .flatten()
                            .filter(|prompt| !self.prompt_untrusted(prompt));
                        self.arm_remote_attempt(attempt.clone());
                        self.pending_parent_prompt = parent_prompt.map(|prompt| (attempt, prompt));
                    } else {
                        self.age_pending_remote();
                    }
                    self.untrusted_prompt = None;
                    self.line_start_prompt = None;
                    self.input_line.clear();
                    self.input_line_reliable = true;
                    self.unreliable_remote_attempt = None;
                }
                0x08 | 0x7f => {
                    if self.input_line_reliable {
                        self.input_line.pop();
                    }
                }
                byte if (byte.is_ascii_graphic() || *byte == b' ')
                    && self.input_line_reliable
                    && self.input_line.len() < INPUT_LINE_LIMIT =>
                {
                    self.input_line.push(*byte as char);
                }
                byte if byte.is_ascii_graphic() || *byte == b' ' => {
                    self.invalidate_input_line();
                }
                // TAB asks the shell to complete the word, so like the other
                // editing keys it leaves the typed text unreliable.
                _ => self.invalidate_input_line(),
            }
        }
    }

    /// A connection is open or being opened, or a leave exchange is armed:
    /// everything `exit_key_typed` and `observe_telnet_command_byte` read.
    fn leaving_watched(&self) -> bool {
        !self.stack.is_empty()
            || self.pending_remote.is_some()
            || self.exit_intent.is_some()
            || self.telnet_exchange.is_some()
    }

    /// Follows telnet's command mode: Ctrl-] then one command line.
    fn observe_telnet_command_byte(&mut self, byte: u8) {
        if byte == 0x1d {
            let stack_generation = self.stack_generation;
            self.telnet_exchange = self
                .default_escape_telnet_reachable()
                .then(|| TelnetExchange {
                    command: String::new(),
                    enter_at: None,
                    seen: Vec::new(),
                    stack_generation,
                });
            return;
        }
        let Some(exchange) = self.telnet_exchange.as_mut() else {
            return;
        };
        if exchange.enter_at.is_some() {
            // The command was submitted; a later Enter ends the exchange.
            if matches!(byte, b'\r' | b'\n') {
                self.telnet_exchange = None;
            }
            return;
        }
        match byte {
            b'\r' | b'\n' => {
                let command = exchange.command.trim().to_ascii_lowercase();
                if command.starts_with('!') || command == "z" {
                    // A local shell owns the keyboard now (`!` subshell, `z`
                    // suspend); this rule cannot tell when telnet has it again.
                    if let Some(outermost) = self.outermost_default_escape_telnet() {
                        self.stack[outermost].telnet_keyboard_lost = true;
                    }
                    self.telnet_exchange = None;
                } else if !command.is_empty() && "quit".starts_with(&command) {
                    // Not `close`: it leaves telnet's own `telnet>` prompt
                    // waiting, so the keyboard does not return to the parent.
                    exchange.command = command;
                    exchange.enter_at = Some(exchange.seen.len());
                } else {
                    self.telnet_exchange = None;
                }
            }
            0x08 | 0x7f => {
                exchange.command.pop();
            }
            byte if (byte.is_ascii_graphic() || byte == b' ') && exchange.command.len() < 8 => {
                exchange.command.push(byte as char);
            }
            _ => self.telnet_exchange = None,
        }
    }

    fn outermost_default_escape_telnet(&self) -> Option<usize> {
        self.stack.iter().position(|frame| {
            frame.close_policy == ClosePolicy::Telnet
                && frame.telnet_escape == TelnetEscape::Default
        })
    }

    /// Ctrl-] is known to open a tracked telnet's command prompt: every
    /// telnet in the stack said which escape it uses, one of them uses
    /// Ctrl-], and no local shell took the keyboard from it.
    fn default_escape_telnet_reachable(&self) -> bool {
        let telnets = || {
            self.stack.iter().filter(|frame| {
                matches!(
                    frame.close_policy,
                    ClosePolicy::Telnet | ClosePolicy::TelnetOtherEscape
                )
            })
        };
        if telnets()
            .any(|frame| frame.telnet_keyboard_lost || frame.telnet_escape == TelnetEscape::Unknown)
        {
            return false;
        }
        self.outermost_default_escape_telnet().is_some()
            || (self
                .pending_remote
                .as_ref()
                .is_some_and(|pending| pending.policy == ClosePolicy::Telnet)
                && self.pending_telnet_escape == Some(TelnetEscape::Default))
    }

    /// Reads a telnet client's `Escape character is 'X'.` line into the
    /// pending attempt or the innermost telnet frame that has none yet. The
    /// line may arrive across reads: a bounded unterminated tail is kept.
    fn note_telnet_escape(&mut self, text: &str) {
        let pending_telnet = self
            .pending_remote
            .as_ref()
            .is_some_and(|pending| pending.policy == ClosePolicy::Telnet);
        let unknown_frame = self.stack.last().is_some_and(|frame| {
            frame.close_policy == ClosePolicy::Telnet
                && frame.telnet_escape == TelnetEscape::Unknown
        });
        if !pending_telnet && !unknown_frame {
            self.telnet_announcement_partial.clear();
            return;
        }
        let mut combined = std::mem::take(&mut self.telnet_announcement_partial);
        combined.push_str(text);
        let complete_end = combined.rfind(is_line_terminator).map_or(0, |end| end + 1);
        for line in combined[..complete_end].split(is_line_terminator) {
            let line = line.trim().to_ascii_lowercase();
            let Some(value) = line
                .strip_prefix("escape character is '")
                .and_then(|rest| rest.strip_suffix("'."))
            else {
                continue;
            };
            let escape = if value == "^]" {
                TelnetEscape::Default
            } else {
                TelnetEscape::Other
            };
            if pending_telnet {
                self.pending_telnet_escape = Some(escape);
            } else if let Some(frame) = self.stack.last_mut().filter(|frame| {
                frame.close_policy == ClosePolicy::Telnet
                    && frame.telnet_escape == TelnetEscape::Unknown
            }) {
                frame.telnet_escape = escape;
            }
        }
        let tail = &combined[complete_end..];
        if tail.len() <= TELNET_ANNOUNCEMENT_LIMIT {
            self.telnet_announcement_partial = tail.to_string();
        }
    }

    /// A prompt waiting after this read, while a connection is the innermost
    /// one, is that connection's. A child that shows its parent's exact
    /// prompt cannot be told apart from it, so C-2b stops trusting it.
    fn note_child_prompt(&mut self) {
        if self
            .exit_intent
            .as_ref()
            .is_some_and(|intent| intent.parent_waiting)
        {
            return;
        }
        let Some(prompt) = self.waiting_prompt_now() else {
            return;
        };
        if let Some(frame) = self.stack.last_mut() {
            frame.prompt_seen = true;
            if frame.parent_prompt.as_ref() == Some(&prompt) {
                frame.parent_prompt = None;
            }
        }
    }

    /// The last output line, when it is a waiting prompt.
    fn waiting_prompt_now(&self) -> Option<String> {
        let prompt = self.last_output_line.trim_end();
        (!prompt.is_empty() && looks_like_prompt_detection_boundary(prompt)).then(|| {
            prompt
                .trim_start_matches(|ch: char| ch.is_ascii_control())
                .to_string()
        })
    }

    /// The prompt left on the line once the echo of `typed` is taken off it.
    fn waiting_prompt_before(&self, typed: &str) -> Option<String> {
        let line = self.last_output_line.as_str();
        let echoed = (0..=typed.len())
            .rev()
            .find(|len| typed.is_char_boundary(*len) && line.ends_with(&typed[..*len]))
            .unwrap_or(0);
        let prompt = line[..line.len() - echoed].trim_end();
        (!prompt.is_empty() && looks_like_prompt_detection_boundary(prompt)).then(|| {
            prompt
                .trim_start_matches(|ch: char| ch.is_ascii_control())
                .to_string()
        })
    }

    /// Enter: a line typed at the shell becomes the current command at its
    /// first output. A line typed into a job is that job's.
    fn note_command_line(&mut self) {
        let start = self.command_start.take();
        let owner = start
            .as_ref()
            .map_or(self.foreground_at_last_output, |start| start.owner);
        if matches!(owner, Foreground::Group(_)) {
            return;
        }
        if self.input_line_reliable {
            let first_word = self.input_line.split_whitespace().next();
            if first_word.is_none() {
                // An empty line runs nothing: the current command stays.
                return;
            }
            if first_word == Some("exec") {
                // The shell becomes what it runs: nothing is watched across.
                self.command_watch = None;
                self.pending_command = None;
                self.deferred_command = None;
                return;
            }
        }
        // An edited line could be anything; it is watched all the same, and
        // only its foreground group can end its colors.
        let pending = PendingCommand {
            prompt: start.and_then(|start| start.prompt),
            groups: Vec::new(),
            overflow: false,
        };
        if self.completion_due {
            // Typed with the key that asked for the check: the command
            // before it is checked first.
            self.deferred_command = Some(pending);
        } else {
            self.pending_command = Some(pending);
        }
    }

    /// The first output after a command line: it is the current command now.
    fn start_current_command(&mut self, pending: PendingCommand, store: &ProfileStore) {
        if self.program_replaced {
            return;
        }
        let at_baseline = self.at_local_baseline(store);
        if at_baseline
            && pending
                .prompt
                .as_deref()
                .is_some_and(|prompt| store.matches_device_prompt(prompt))
        {
            // A device prompt typed at before its device was detected is not
            // the local prompt.
            self.command_watch = None;
            return;
        }
        let watch = match self.command_watch.as_mut() {
            Some(watch) => watch,
            None if at_baseline => self.command_watch.insert(CommandWatch {
                prompt: None,
                groups: Vec::new(),
                overflow: false,
                current_seen: false,
            }),
            // Away from the baseline with nothing watched since it: nothing
            // can show what owns the frames.
            None => return,
        };
        if at_baseline {
            // No frame is left from the groups seen so far.
            watch.groups.clear();
            watch.overflow = false;
        }
        watch.prompt = pending.prompt;
        watch.current_seen = false;
        for group in pending.groups {
            watch.add_group(group);
        }
        watch.overflow |= pending.overflow;
    }

    /// The read loop samples the foreground job only while a command is
    /// watched.
    pub(crate) fn wants_foreground_sample(&self) -> bool {
        self.command_watch.is_some() || self.pending_command.is_some()
    }

    /// The read loop's sample for the read it is about to hand over.
    pub(crate) fn note_foreground(&mut self, sample: Foreground) {
        self.foreground = sample;
        self.sampled_group = None;
        if sample == Foreground::Shell {
            self.shell_owns_terminal();
        }
        if let Foreground::Group(group) = sample {
            // Credited once this read's keys are in: a command line they
            // end at the shell is the one that group runs.
            self.sampled_group = Some(group);
        }
    }

    /// The group sampled for this read, credited to the command it runs.
    fn credit_sampled_group(&mut self) {
        let Some(group) = self.sampled_group.take() else {
            return;
        };
        if let Some(pending) = self
            .pending_command
            .as_mut()
            .or(self.deferred_command.as_mut())
        {
            add_watched_group(&mut pending.groups, &mut pending.overflow, group);
        } else if let Some(watch) = self.command_watch.as_mut() {
            watch.add_group(group);
        }
    }

    /// Keys a job took without an Enter, like a pager's `q`, were the job's;
    /// the shell owns the next ones.
    fn shell_owns_terminal(&mut self) {
        if self
            .command_start
            .as_ref()
            .is_some_and(|start| matches!(start.owner, Foreground::Group(_)))
        {
            self.command_start = None;
        }
    }

    /// The watched command's prompt waits with the shell owning the
    /// terminal; the read loop calls `confirm_completion` after its holdback.
    pub(crate) fn waiting_prompt_pending(&self) -> bool {
        self.prompt_candidate
    }

    /// A key was typed at that prompt; the read loop calls
    /// `confirm_completion` after the read it came with.
    pub(crate) fn completion_due(&self) -> bool {
        self.completion_due
    }

    /// The current command ended: the shell owns the terminal now, a group
    /// of its own was seen while it ran, and every group seen since the local
    /// baseline is gone, not stopped or in the background. Only then do the
    /// profiles its output, or an earlier command's, switched to end.
    /// Anything unknown declines and keeps the colors.
    pub(crate) fn confirm_completion(&mut self, probe: &dyn TerminalProbe) -> Option<Vec<String>> {
        let restored = self.check_completion(probe);
        // A line typed with the key that asked for this check is pending now.
        if let Some(next) = self.deferred_command.take() {
            self.pending_command.get_or_insert(next);
        }
        restored
    }

    fn check_completion(&mut self, probe: &dyn TerminalProbe) -> Option<Vec<String>> {
        let due =
            std::mem::take(&mut self.prompt_candidate) | std::mem::take(&mut self.completion_due);
        if !due || probe.foreground() != Foreground::Shell {
            return None;
        }
        if !probe.program_unchanged() {
            // The shell's pid runs something else now: its "prompt" is that
            // program's, and nothing can show when it ends.
            self.program_replaced = true;
            self.end_command_watch();
            return None;
        }
        self.shell_owns_terminal();
        if self.active_profiles == self.baseline_profiles && self.stack.is_empty() {
            // Nothing to restore; the next command starts a new watch.
            self.command_watch = None;
            return None;
        }
        let watch = self.command_watch.as_mut()?;
        // A group proven gone stays gone; any other answer keeps it as a veto.
        watch
            .groups
            .retain(|group| probe.group_state(*group) != GroupState::Gone);
        if !watch.current_seen || watch.overflow || !watch.groups.is_empty() {
            return None;
        }
        // Asked last: the listing reads every process.
        if !probe.shell_alone() {
            // A job the shell can bring forward still runs (in the
            // background, stopped, disowned, a pipeline's last process), or a
            // program runs in its own group. The watch stays; while this
            // prompt still waits, the first key typed at it checks again,
            // as it would have without the quiet check.
            self.prompt_candidate = self.prompt_waits();
            return None;
        }
        self.command_watch = None;
        self.transition_rollback = Some(self.transition_state());
        self.clear_logout_close_tracking();
        self.stack.clear();
        // Frames the clear removed may hold an exit intent or a telnet
        // exchange; neither may outlive them.
        self.stack_generation += 1;
        self.exit_intent = None;
        self.telnet_exchange = None;
        self.active_profiles = self.baseline_profiles.clone();
        self.active_evidence = ActiveEvidence::Weak;
        self.local_client = None;
        self.clear_output_window();
        self.clear_pending_prompt();
        Some(self.active_profiles.clone())
    }

    /// The shell owns the terminal and the waiting line ends with the
    /// watched command's prompt.
    fn prompt_waits(&self) -> bool {
        self.foreground == Foreground::Shell
            && self
                .command_watch
                .as_ref()
                .and_then(|watch| watch.prompt.as_deref())
                .is_some_and(|prompt| {
                    self.waiting_line()
                        .is_some_and(|line| line.ends_with(prompt))
                })
    }

    fn end_command_watch(&mut self) {
        self.command_watch = None;
        self.pending_command = None;
        self.deferred_command = None;
        self.prompt_candidate = false;
        self.completion_due = false;
    }

    /// The unterminated last line of the output, whatever its shape.
    fn waiting_line(&self) -> Option<String> {
        let line = self
            .last_output_line
            .trim_end()
            .trim_start_matches(|ch: char| ch.is_ascii_control());
        (!line.is_empty()).then(|| line.to_string())
    }

    fn invalidate_input_line(&mut self) {
        if self.input_line_reliable {
            self.unreliable_remote_attempt =
                self.typed_remote_attempt(&self.input_line)
                    .map(|mut attempt| {
                        attempt.target = None;
                        attempt
                    });
        }
        self.input_line.clear();
        self.input_line_reliable = false;
    }

    pub(crate) fn observe_output(
        &mut self,
        visible_output: &[u8],
        store: &ProfileStore,
    ) -> Option<Vec<String>> {
        self.credit_sampled_group();
        // A caller that did not explicitly reject the previous proposal has
        // accepted it by continuing to feed output. Snapshot only the small
        // profile-state graph (not the 64 KiB detection window) so a failed
        // highlighter build can roll back the proposed transition cheaply.
        self.transition_rollback = None;
        let rollback = self.transition_state();
        let transition = self.observe_output_read(visible_output, store);
        self.note_child_prompt();
        if transition.is_some() && !matches!(self.foreground, Foreground::Group(_)) {
            // A switch made while no job of its own owned the terminal: the
            // shell's pid or group wrote it (`exec`, job control off), or
            // nothing could tell. Nothing can show its owner gone.
            self.end_command_watch();
        }
        self.prompt_candidate = self.prompt_waits();
        self.foreground_at_last_output = self.foreground;
        if transition.is_some() {
            self.transition_rollback.get_or_insert(rollback);
        }
        transition
    }

    fn observe_output_read(
        &mut self,
        visible_output: &[u8],
        store: &ProfileStore,
    ) -> Option<Vec<String>> {
        let line_state = std::mem::take(&mut self.unfinished_output_line);
        if visible_output.is_empty() {
            self.unfinished_output_line = line_state;
            return None;
        }

        let unfinished_from = visible_output
            .iter()
            .rposition(|byte| matches!(byte, b'\r' | b'\n'))
            .map_or(0, |end| end + 1);
        let (complete, unfinished) = visible_output.split_at(unfinished_from);
        let wait_was_inactive = self.logout_close_due.is_none();
        let marker_only = matches!(line_state, UnfinishedOutputLine::MarkerOnly);
        let held = matches!(
            line_state,
            UnfinishedOutputLine::Blanks(_, _) | UnfinishedOutputLine::Candidate(_, _)
        );
        let marker_prefix = if !complete.is_empty() && (marker_only || (held && !wait_was_inactive))
        {
            self.completed_marker_prefix(complete)
        } else {
            None
        };
        let first_line_is_ordinary =
            (marker_only || held) && !complete.is_empty() && marker_prefix.is_none();
        let window_tail = recent_chars(
            unterminated_tail(&self.output_window_lower),
            CLOSE_MARKER_WINDOW_LIMIT,
        );
        let marker_bytes = if first_line_is_ordinary {
            &complete[physical_line_end(complete).unwrap_or(complete.len())..]
        } else {
            complete
        };
        let complete_text = String::from_utf8_lossy(marker_bytes);
        let mut complete_marker_text =
            String::with_capacity(window_tail.len() + complete_text.len());
        if !first_line_is_ordinary {
            complete_marker_text.push_str(window_tail);
        }
        complete_marker_text.push_str(&complete_text.to_ascii_lowercase());
        let complete_has_close_marker = !close_markers_in_lines(&complete_marker_text).0.is_empty();
        let unfinished_shape = (!unfinished.is_empty())
            .then(|| unfinished_line_shape(&String::from_utf8_lossy(unfinished)));
        let unfinished_is_ordinary = unfinished_shape == Some(UnfinishedLineShape::Ordinary);
        let complete_has_text = complete.iter().any(|byte| !matches!(byte, b'\r' | b'\n'));
        let mut exit_depth = self.stack.len();
        let start_for_detection = matches!(
            &line_state,
            UnfinishedOutputLine::Start
                | UnfinishedOutputLine::MarkerOnly
                | UnfinishedOutputLine::Blanks(_, TrackedLineEvidence::BeganInExitRead)
                | UnfinishedOutputLine::Candidate(_, TrackedLineEvidence::BeganInExitRead)
        );
        // The physical marker can change the stack. Only later evidence
        // determines whether detection would run once across this read.
        if start_for_detection
            && !complete_has_close_marker
            && (wait_was_inactive
                || (complete_has_text && (unfinished.is_empty() || unfinished_is_ordinary)))
            && (!held || (!complete.is_empty() && marker_prefix.is_some()))
        {
            if complete.is_empty() {
                self.unfinished_output_line = line_state;
            }
            let transition = self.observe_output_bytes(
                visible_output,
                ReleasedOutputContext {
                    marker_prefix: marker_prefix.as_deref(),
                    first_line_is_ordinary,
                    retain_later_tail: first_line_is_ordinary,
                    ..ReleasedOutputContext::PLAIN
                },
                store,
                &mut exit_depth,
            );
            if !complete.is_empty() && self.stack.len() < exit_depth {
                (self.unfinished_output_line, _) = advance_unfinished_output_line(
                    UnfinishedOutputLine::Start,
                    unfinished,
                    self.logout_close_due.is_some(),
                    true,
                    TrackedLineEvidence::BeganInExitRead,
                );
                if looks_like_prompt_detection_boundary(&self.last_output_line) {
                    mark_tracked_prompt_after_exit(&mut self.unfinished_output_line);
                }
            }
            return transition;
        }
        let tracked_ordinary_line = tracks_ordinary_line(&line_state);
        let begun_line_wait = matches!(
            self.logout_close_due,
            Some(LogoutCloseWait::BegunLine(generation)) if generation == self.stack_generation
        );
        if !complete.is_empty() && begun_line_wait && marker_prefix.is_none() {
            self.logout_close_due = None;
        }
        let owed_close_still_due = self
            .logout_close_due
            .is_some_and(|wait| wait.generation() == self.stack_generation);
        let stack_len_before_complete = self.stack.len();
        let mut transition = None;
        let line_state = if complete.is_empty() {
            line_state
        } else {
            let tracked_prompt = matches!(
                &line_state,
                UnfinishedOutputLine::Ordinary(TrackedLineEvidence::PromptAfterExit)
                    | UnfinishedOutputLine::Overlong(TrackedLineEvidence::PromptAfterExit)
            );
            transition = self.observe_released_output(
                complete,
                ReleasedOutputContext {
                    marker_prefix: marker_prefix.as_deref(),
                    first_line_is_ordinary: first_line_is_ordinary
                        || (tracked_ordinary_line && marker_prefix.is_none()),
                    skip_first_line_prompt_detection: tracked_prompt,
                    ..ReleasedOutputContext::PLAIN
                },
                store,
                None,
                &mut exit_depth,
            );
            UnfinishedOutputLine::Start
        };

        let complete_popped_profile = self.stack.len() < exit_depth;
        let unfinished_evidence = if complete_popped_profile {
            TrackedLineEvidence::BeganInExitRead
        } else {
            TrackedLineEvidence::KeepOnCompletion
        };

        let owed_close_now_due = self
            .logout_close_due
            .is_some_and(|wait| wait.generation() == self.stack_generation);
        let track_unfinished_line = if complete.is_empty() {
            tracked_ordinary_line || owed_close_now_due
        } else {
            complete_popped_profile
                || owed_close_now_due
                || (owed_close_still_due && self.stack.len() == stack_len_before_complete)
        };
        let (mut line_state, first_line_is_ordinary) = advance_unfinished_output_line(
            line_state,
            unfinished,
            owed_close_now_due,
            track_unfinished_line,
            unfinished_evidence,
        );
        if begun_line_wait
            && !matches!(
                &line_state,
                UnfinishedOutputLine::Blanks(_, _) | UnfinishedOutputLine::Candidate(_, _)
            )
        {
            self.logout_close_due = None;
        }
        transition = self.observe_released_output(
            unfinished,
            ReleasedOutputContext {
                marker_prefix: None,
                first_line_is_ordinary,
                retain_later_tail: false,
                // The complete part and this tail came from one read. If the
                // complete part did not pop a profile, its line end must also
                // trigger detection for the tail as one read would.
                force_profile_detection: !complete.is_empty()
                    && unfinished_evidence == TrackedLineEvidence::KeepOnCompletion,
                skip_first_line_prompt_detection: false,
                after_exit: complete_popped_profile,
            },
            store,
            transition,
            &mut exit_depth,
        );
        if complete_popped_profile && looks_like_prompt_detection_boundary(&self.last_output_line) {
            mark_tracked_prompt_after_exit(&mut line_state);
        }
        // A prompt in the exit read's tail is no sighting for a later read.
        if complete_popped_profile {
            self.clear_pending_prompt();
        }
        self.unfinished_output_line = line_state;
        transition
    }

    // Preserve the physical start across window clears and through this
    // read's marker walk. Detection sees only its own later-read fragments.
    fn completed_marker_prefix(&self, complete: &[u8]) -> Option<String> {
        let end = physical_line_end(complete)?;
        if self.last_output_line.len() + end > CLOSE_MARKER_WINDOW_LIMIT {
            return None;
        }
        let prefix = self.last_output_line.to_ascii_lowercase();
        let ending = String::from_utf8_lossy(&complete[..end]).to_ascii_lowercase();
        (!close_markers_after(&prefix, &ending).0.is_empty()).then_some(prefix)
    }

    fn observe_released_output(
        &mut self,
        visible_output: &[u8],
        context: ReleasedOutputContext,
        store: &ProfileStore,
        earlier_transition: Option<Vec<String>>,
        exit_depth: &mut usize,
    ) -> Option<Vec<String>> {
        if visible_output.is_empty() {
            return earlier_transition;
        }
        let before = self.transition_state();
        let transition = self.observe_output_bytes(visible_output, context, store, exit_depth);
        if transition.is_some() && earlier_transition.is_some() {
            self.transition_rollback = Some(before);
        }
        transition.or(earlier_transition)
    }

    fn observe_output_bytes(
        &mut self,
        visible_output: &[u8],
        mut context: ReleasedOutputContext,
        store: &ProfileStore,
        exit_depth: &mut usize,
    ) -> Option<Vec<String>> {
        let text = String::from_utf8_lossy(visible_output);
        if text.is_empty() {
            return None;
        }

        let starts_at_line_start = self.last_output_line.is_empty();
        if self.line_start_dropped && text.contains(is_line_terminator) {
            // Its first line is only the end of a physical line.
            self.line_start_dropped = false;
            context.first_line_is_ordinary |= context.marker_prefix.is_none();
        }
        match text.rfind(is_line_terminator) {
            Some(end) => {
                if self.line_start_prompt.is_none() {
                    // No line is typed now: the one a failed candidate was
                    // distrusted for has ended, and the output went on.
                    self.untrusted_prompt = None;
                }
                self.last_output_line.clear();
                self.last_output_line.push_str(&text[end + 1..]);
            }
            None => self.last_output_line.push_str(&text),
        }
        trim_to_recent_chars(&mut self.last_output_line, 512);
        if let Some(pending) = self.pending_command.take() {
            self.start_current_command(pending, store);
        }
        self.note_telnet_escape(&text);
        if context.after_exit {
            return None;
        }
        if let Some(decision) = self.confirm_exit_close(visible_output) {
            match decision.boundary {
                // A parent-prompt return starts detection on the next read.
                ExitBoundary::ParentPrompt => {}
                ExitBoundary::CommandEcho(end) => {
                    *exit_depth = self.stack.len();
                    let rest = &visible_output[end..];
                    if !rest.is_empty() {
                        let returned = self.transition_state();
                        let next = self.observe_output_after_exits(
                            rest,
                            &String::from_utf8_lossy(rest),
                            ReleasedOutputContext {
                                force_profile_detection: context.force_profile_detection,
                                ..ReleasedOutputContext::PLAIN
                            },
                            true,
                            store,
                        );
                        if next.is_some() {
                            self.transition_rollback = Some(returned);
                        }
                        return next.or(decision.transition);
                    }
                }
            }
            return decision.transition;
        }
        self.observe_output_after_exits(visible_output, &text, context, starts_at_line_start, store)
    }

    /// Telnet's quit, the close markers and profile detection, for output
    /// that the exit rule did not take.
    fn observe_output_after_exits(
        &mut self,
        visible_output: &[u8],
        text: &str,
        context: ReleasedOutputContext,
        starts_at_line_start: bool,
        store: &ProfileStore,
    ) -> Option<Vec<String>> {
        if self.telnet_quit_confirmed(visible_output) {
            self.clear_output_window();
            self.clear_pending_prompt();
            if let Some(outermost) = self.outermost_default_escape_telnet() {
                self.pending_remote = None;
                let before = self.active_profiles.clone();
                while self.stack.len() > outermost {
                    self.pop_profile();
                }
                return (self.active_profiles != before).then(|| self.active_profiles.clone());
            }
            if self
                .pending_remote
                .as_ref()
                .is_some_and(|pending| pending.policy == ClosePolicy::Telnet)
            {
                self.pending_remote = None;
            }
            return None;
        }

        let mut text_lower = text.to_ascii_lowercase();
        let (mut close_markers, first_from_end) = if context.first_line_is_ordinary {
            text_lower
                .find(is_line_terminator)
                .map(|end| close_markers_after("", &text_lower[end + 1..]))
                .unwrap_or_default()
        } else {
            close_markers_after(
                context.marker_prefix.unwrap_or(&self.output_window_lower),
                &text_lower,
            )
        };
        let mut paid_line = None;
        if !close_markers.is_empty() {
            // An owed close removes just its own pending text. Earlier
            // detector decisions stand, including an intervening switch.
            let close_line_due = self
                .logout_close_due
                .take()
                .is_some_and(|wait| wait.generation() == self.stack_generation);
            if close_line_due && close_markers[0].kind != CloseMarkerKind::Logout {
                paid_line = first_from_end.and_then(|distance| {
                    let end = text.rfind(is_line_terminator)? + 1;
                    let (start, continued) = match end.checked_sub(distance) {
                        // A window clear can expose a close-shaped suffix
                        // of an ordinary physical line.
                        Some(0) if !starts_at_line_start => return None,
                        Some(start) => (start, false),
                        None if context.marker_prefix.is_some() => (0, true),
                        None => return None,
                    };
                    let len = physical_line_end(&text.as_bytes()[start..])?;
                    Some((start..start + len, continued))
                });
                close_markers.remove(0);
            }
            let pending_match = self.pending_remote.as_ref().and_then(|pending| {
                close_markers
                    .iter()
                    .find(|marker| close_marker_matches(marker, pending.policy, &pending.target))
            });
            let top_match = self.stack.last().and_then(|frame| {
                close_markers.iter().position(|marker| {
                    close_marker_matches(marker, frame.close_policy, &frame.target)
                })
            });
            let top_specific_match = self.stack.last().and_then(|frame| {
                close_markers.iter().position(|marker| {
                    marker.target.is_some()
                        && close_marker_matches(marker, frame.close_policy, &frame.target)
                        && !self.pending_remote.as_ref().is_some_and(|pending| {
                            pending.target.is_some()
                                && close_marker_matches(marker, pending.policy, &pending.target)
                        })
                })
            });

            // A `logout` the top connection accepts starts the walk, so a
            // later line naming that connection does not hide it. Not while a
            // typed attempt could own the lines: that case is decided below.
            let top_logout_match = top_match.filter(|marker| {
                pending_match.is_none() && close_markers[*marker].kind == CloseMarkerKind::Logout
            });
            if let Some(marker) = top_logout_match
                .or(top_specific_match)
                .or(top_match.filter(|_| pending_match.is_none()))
            {
                self.pending_remote = None;
                self.clear_output_window();
                self.clear_pending_prompt();
                return self.pop_profiles_closed_from(&close_markers[marker..]);
            }
            if pending_match.is_some() {
                self.pending_remote = None;
                self.clear_output_window();
                self.clear_pending_prompt();
                return None;
            }
            if let Some(marker) = top_match {
                self.pending_remote = None;
                self.clear_output_window();
                self.clear_pending_prompt();
                return self.pop_profiles_closed_from(&close_markers[marker..]);
            }
            // OpenSSH names the HostName an ssh_config alias resolves to, not
            // the typed alias. With no remote command typed inside this
            // connection, a targeted ssh close naming no other connection
            // can only be its own.
            let untracked_close = self
                .stack
                .last()
                .filter(|frame| self.pending_remote.is_none() && !frame.nested_attempt_seen)
                .and_then(|frame| {
                    close_markers.iter().position(|marker| {
                        frame.close_policy.accepts(marker.kind)
                            && is_untracked_ssh_close(marker, &self.stack)
                    })
                });
            if let Some(marker) = untracked_close {
                self.clear_output_window();
                self.clear_pending_prompt();
                return self.pop_profiles_closed_from(&close_markers[marker..]);
            }
            // Likewise an alias attempt that no output resolved ends on the
            // close naming its HostName; left pending, the next prompt would
            // record a connection that never closes.
            if self.pending_remote.as_ref().is_some_and(|pending| {
                close_markers.iter().any(|marker| {
                    pending.policy.accepts(marker.kind)
                        && is_untracked_ssh_close(marker, &self.stack)
                })
            }) {
                self.pending_remote = None;
                self.clear_output_window();
                self.clear_pending_prompt();
                return None;
            }
        }

        let paid_line_ended = paid_line.is_some();
        let filtered;
        let text = if let Some((span, continued)) = paid_line {
            // The paid line ends what came before it: a prompt sighting from
            // its own start, or from a line before it, does not count with a
            // prompt that follows it.
            self.clear_pending_prompt();
            if continued {
                let pending = unterminated_tail(&self.output_window).len();
                let keep = self.output_window.len() - pending;
                self.output_window.truncate(keep);
                self.output_window_lower.truncate(keep);
                self.output_bytes_since_detection =
                    self.output_bytes_since_detection.saturating_sub(pending);
            }
            // ASCII folding preserves the byte offsets of the decoded line.
            filtered = [&text[..span.start], &text[span.end..]].concat();
            if filtered.is_empty() {
                return None;
            }
            text_lower.replace_range(span, "");
            filtered.as_str()
        } else {
            text
        };
        // Detection can itself return to an ancestor. Commit the scanned
        // bytes only on paths that keep this frame's evidence.
        let mut window = std::mem::take(&mut self.output_window);
        let mut window_lower = std::mem::take(&mut self.output_window_lower);
        window.push_str(text);
        window_lower.push_str(&text_lower);
        trim_to_recent_chars(&mut window, OUTPUT_WINDOW_LIMIT);
        trim_to_recent_chars(&mut window_lower, OUTPUT_WINDOW_LIMIT);
        self.output_bytes_since_detection =
            self.output_bytes_since_detection.saturating_add(text.len());

        if self
            .pending_remote
            .as_ref()
            .is_some_and(|pending| contains_remote_open_failure(&window_lower, pending.policy))
        {
            self.pending_remote = None;
            self.clear_output_window();
            self.clear_pending_prompt();
            return None;
        }

        if !context.force_profile_detection
            && !paid_line_ended
            && !self.should_detect_profiles(text)
        {
            self.output_window = window;
            self.output_window_lower = window_lower;
            return None;
        }
        self.output_bytes_since_detection = 0;

        // A client started by name at the local shell is over once the local
        // prompt waits again. This pass may still hold its last prompt line.
        let local_client = self.local_client;
        if local_client.is_some()
            && self.at_local_baseline(store)
            && store
                .active_specific_profile(&self.active_profiles)
                .is_some_and(|profile| waiting_at_prompt(&window, store, profile))
        {
            self.local_client = None;
        }

        // Gate on the evidence from before this read, so a read carrying a
        // banner and a prompt can never block that banner's own switch.
        let banner_and_prompt = self.active_evidence == ActiveEvidence::BannerAndPrompt;
        if self.active_evidence == ActiveEvidence::Banner
            && store
                .active_specific_profile(&self.active_profiles)
                .is_some_and(|profile| store.matches_runtime_prompt(profile, &window))
        {
            self.active_evidence = ActiveEvidence::BannerAndPrompt;
        }

        let detected = store.detect_profiles_with_lowercase(&window, &window_lower);
        if is_generic_profile_set(&detected) {
            self.retain_unterminated_tail(window, window_lower);
            self.clear_pending_prompt();
            return None;
        }
        if detected == self.active_profiles {
            if let Some(remote_attempt) = self.pending_remote.take() {
                let profiles = self.active_profiles.clone();
                self.clear_output_window();
                self.clear_pending_prompt();
                return self.switch_to(profiles, Some(remote_attempt), false);
            }
            self.retain_unterminated_tail(window, window_lower);
            self.clear_pending_prompt();
            return None;
        }

        if self.should_learn_baseline(&detected, store) {
            self.baseline_profiles = detected.clone();
            self.active_profiles = detected.clone();
            self.active_evidence = ActiveEvidence::Weak;
            self.baseline_locked = true;
            self.clear_output_window();
            self.clear_pending_prompt();
            return Some(detected);
        }

        let active_profile = store.active_specific_profile(&self.active_profiles);
        let at_local_baseline = self.at_local_baseline(store);
        let unresolved_remote = self
            .stack
            .last()
            .is_some_and(|frame| frame.unresolved_detection);
        let has_remote_hint = self.pending_remote.is_some() || unresolved_remote;
        // Once a banner-identified device shows its prompt, another vendor's
        // strong signal is command output, such as an LLDP or CDP neighbor's
        // system description, unless a remote command was typed.
        let identified_remote = banner_and_prompt
            && !has_remote_hint
            && active_profile.is_some_and(|profile| !store.is_local_baseline_profile(profile));
        let strong_profile = if identified_remote {
            None
        } else {
            store.strong_transition_profile(&detected, &window_lower, active_profile)
        };
        if let Some(profile) = strong_profile {
            let remote_attempt = self.pending_remote.take();
            let evidence = if waiting_at_prompt(&window, store, &profile) {
                ActiveEvidence::BannerAndPrompt
            } else {
                ActiveEvidence::Banner
            };
            self.clear_output_window();
            self.clear_pending_prompt();
            let transition =
                self.switch_to(profile_set(&profile), remote_attempt, at_local_baseline);
            self.active_evidence = evidence;
            return transition;
        }

        let prompt_detection = if context.skip_first_line_prompt_detection {
            let prompt_window = text
                .find(is_line_terminator)
                .map_or("", |end| &text[end + 1..]);
            let prompt_window_lower = prompt_window.to_ascii_lowercase();
            Some((
                store.detect_profiles_with_lowercase(prompt_window, &prompt_window_lower),
                prompt_window,
            ))
        } else {
            None
        };
        let (prompt_detected, prompt_window) = prompt_detection
            .as_ref()
            .map_or((detected.as_slice(), window.as_str()), |value| {
                (value.0.as_slice(), value.1)
            });

        if !prompt_window.is_empty()
            && (has_remote_hint || active_profile.is_none() || at_local_baseline)
        {
            // The lines a local client asks for input on are its own prompt,
            // whatever their shape.
            let prompt_profile = match local_client {
                Some(client) => store.prompt_transition_profile(
                    prompt_detected,
                    &without_prompt_lines(prompt_window, client.prompt()),
                    active_profile,
                ),
                None => {
                    store.prompt_transition_profile(prompt_detected, prompt_window, active_profile)
                }
            };
            if let Some(profile) = prompt_profile {
                // Without a remote hint, only a prompt waiting for input (the
                // unterminated last line) is trusted on first sight; a
                // prompt-shaped line in local output must repeat.
                if store.prompt_switches_on_first_detection(
                    &profile,
                    has_remote_hint,
                    at_local_baseline,
                ) && (has_remote_hint || waiting_at_prompt(&window, store, &profile))
                {
                    let remote_attempt = self.pending_remote.take();
                    self.clear_output_window();
                    self.clear_pending_prompt();
                    return self.switch_to(
                        profile_set(&profile),
                        remote_attempt,
                        at_local_baseline,
                    );
                }
                return self.note_prompt_detection(
                    profile_set(&profile),
                    at_local_baseline,
                    window,
                    window_lower,
                );
            }
        }

        if active_profile.is_some() && !context.retain_later_tail {
            self.clear_output_window();
            // A prompt's line may go on with a close line, as after an
            // idle timeout; another line's start is lost here.
            let tail = unterminated_tail(&window);
            self.line_start_dropped =
                !tail.trim().is_empty() && !looks_like_prompt_detection_boundary(tail);
        } else {
            self.retain_unterminated_tail(window, window_lower);
        }
        self.clear_pending_prompt();
        None
    }

    pub(crate) fn accept_transition(&mut self) {
        self.transition_rollback = None;
    }

    pub(crate) fn reject_transition(&mut self) {
        let Some(rollback) = self.transition_rollback.take() else {
            return;
        };
        let rejected_remote = rollback.pending_remote;
        self.active_profiles = rollback.active_profiles;
        self.active_evidence = rollback.active_evidence;
        self.baseline_profiles = rollback.baseline_profiles;
        self.stack = rollback.stack;
        self.pending_remote = None;
        self.baseline_locked = rollback.baseline_locked;
        self.pending_prompt_profiles = rollback.pending_prompt_profiles;
        self.pending_prompt_hits = rollback.pending_prompt_hits;
        // A connection a `logout` ended in the rejected step is back: its
        // close line ends it. When the step pushed and popped no frame, a
        // close line owed from before it is still owed.
        if self.stack_generation != rollback.stack_generation {
            self.clear_logout_close_tracking();
        }
        if let Some(rejected_remote) = rejected_remote {
            // A transition banner confirms this nested connection exists even
            // though its highlighter could not be built. Keep a no-op frame
            // with the previous active profiles so this connection's close is
            // accounted for independently of its parent and later children.
            self.push_frame_with_detection_state(rejected_remote, true);
            // The frame it replaces saw the prompt in this read; so has this
            // one, or the exit rule could never be armed in it.
            self.note_child_prompt();
        }
        // Do not repeatedly reconsider the same hostile banner or failed
        // command after its profile set was rejected by the compiler.
        self.clear_output_window();
        self.clear_pending_prompt();
    }

    pub(crate) fn profile_sets_for_reload(&self) -> Vec<Vec<String>> {
        let mut profile_sets = vec![self.baseline_profiles.clone()];
        for frame in &self.stack {
            if !profile_sets.contains(&frame.profiles) {
                profile_sets.push(frame.profiles.clone());
            }
        }
        profile_sets
    }

    pub(crate) fn accept_reload_generation(&mut self) {
        // The session validated and cached every hidden profile set before it
        // committed the new store/config generation. Preserve exact nesting,
        // pending remote evidence, and baseline locking; only discard detection
        // bytes and a rollback proposal produced under the old generation.
        self.transition_rollback = None;
        self.clear_logout_close_tracking();
        self.clear_output_window();
        self.clear_pending_prompt();
    }

    fn transition_state(&self) -> ProfileTransitionState {
        ProfileTransitionState {
            active_profiles: self.active_profiles.clone(),
            active_evidence: self.active_evidence,
            baseline_profiles: self.baseline_profiles.clone(),
            stack: self.stack.clone(),
            pending_remote: self.pending_remote.clone(),
            baseline_locked: self.baseline_locked,
            pending_prompt_profiles: self.pending_prompt_profiles.clone(),
            pending_prompt_hits: self.pending_prompt_hits,
            stack_generation: self.stack_generation,
        }
    }

    fn submit_input_line(&mut self) {
        let typed = std::mem::take(&mut self.input_line);
        match self.typed_remote_attempt(typed.trim_start()) {
            Some(attempt) => {
                let parent_prompt = self
                    .line_start_prompt
                    .clone()
                    .flatten()
                    .or_else(|| self.waiting_prompt_before(&typed))
                    .filter(|prompt| !self.prompt_untrusted(prompt));
                self.arm_remote_attempt(attempt.clone());
                self.pending_parent_prompt = parent_prompt.map(|prompt| (attempt, prompt));
            }
            None => self.age_pending_remote(),
        }
        if let Some(frame) = self.stack.last_mut().filter(|frame| !frame.prompt_seen) {
            frame.typed_before_prompt = true;
        }
        let word = typed.trim().to_ascii_lowercase();
        if matches!(word.as_str(), "exit" | "quit" | "logout") {
            self.arm_exit_intent(word, false);
        }
        self.input_line = typed;
        self.remember_local_client();
    }

    /// `exit`, `quit` or `logout` typed, or Ctrl-D on an empty line, in the
    /// innermost connection: C-2b watches for the proof that it ended.
    fn arm_exit_intent(&mut self, word: String, ctrl_d: bool) {
        let confirming = self
            .exit_intent
            .as_ref()
            .is_some_and(|intent| intent.line_echo.is_some());
        if !confirming
            && self.stack.last().is_some_and(|frame| {
                frame.target.is_some()
                    && frame.parent_prompt.is_some()
                    && frame.prompt_seen
                    && !frame.typed_before_prompt
                    && matches!(
                        frame.close_policy,
                        ClosePolicy::SshLike | ClosePolicy::Telnet | ClosePolicy::TelnetOtherEscape
                    )
            })
        {
            self.exit_intent = Some(ExitIntent {
                depth: self.stack.len(),
                armed_at: self.now(),
                word,
                ctrl_d,
                seen: Vec::new(),
                origin: None,
                scanned: 0,
                bracket_seen: false,
                parent_waiting: false,
                line_echo: None,
                after_empty_line: false,
            });
        }
    }

    /// The connection an exit intent may end: its target and the prompt its
    /// parent showed, while it is still the top frame.
    fn exit_intent_frame(&self) -> Option<(String, String)> {
        let intent = self.exit_intent.as_ref()?;
        let frame = self
            .stack
            .last()
            .filter(|_| self.stack.len() == intent.depth)?;
        Some((frame.target.clone()?, frame.parent_prompt.clone()?))
    }

    /// C-2b: after a typed exit, a `[Connection to X closed by foreign host]`
    /// line naming the top connection ends it only when, reading the output
    /// since the Enter line by line in the order it came, the first prompt
    /// after that line is the one its parent showed when the connection was
    /// opened, ending within the first `EXIT_CONFIRM_WINDOW` bytes after the
    /// echo of the exit line and shown within `EXIT_CONFIRM_TIME`. The first
    /// prompt decides either way. A complete line decides at once. The
    /// unterminated last line is the waiting prompt only once the whole line
    /// typed at it comes back as its echo, up to the line end of its Enter
    /// (`exit_key_typed`, `match_line_echo`); a line that goes on is judged
    /// when it ends. Bytes are counted as they arrive, so read grouping and
    /// typing speed do not change the result.
    fn confirm_exit_close(&mut self, visible: &[u8]) -> Option<ExitDecision> {
        let Some((target, parent_prompt)) = self.exit_intent_frame() else {
            self.exit_intent = None;
            return None;
        };
        let now = self.now();
        let intent = self.exit_intent.as_mut()?;
        if intent.line_echo.is_some() {
            return self.match_line_echo(visible, parent_prompt);
        }
        // Output after an empty line answers that line, not the exit: the
        // bytes bound it from here on, the clock does not.
        if !intent.after_empty_line
            && now.saturating_duration_since(intent.armed_at) > EXIT_CONFIRM_TIME
        {
            self.exit_intent = None;
            return None;
        }
        intent.parent_waiting = false;
        let room = (EXIT_ECHO_LIMIT + EXIT_CONFIRM_WINDOW + 1).saturating_sub(intent.seen.len());
        intent
            .seen
            .extend_from_slice(&visible[..visible.len().min(room)]);
        if intent.origin.is_none() {
            let Some(end) = intent
                .seen
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'))
            else {
                if intent.seen.len() > EXIT_ECHO_LIMIT {
                    intent.origin = Some(0);
                }
                return None;
            };
            let first = String::from_utf8_lossy(&intent.seen[..end]);
            let first = first.trim();
            let echo = first.is_empty()
                || first.eq_ignore_ascii_case(&intent.word)
                || (intent.ctrl_d
                    && ["exit", "logout", "^d"]
                        .iter()
                        .any(|shown| first.eq_ignore_ascii_case(shown)));
            let origin = if echo {
                let crlf = intent.seen[end] == b'\r' && intent.seen.get(end + 1) == Some(&b'\n');
                if intent.seen[end] == b'\r' && end + 1 == intent.seen.len() {
                    // The `\n` of the echo's line end may follow.
                    return None;
                }
                end + 1 + usize::from(crlf)
            } else {
                0
            };
            intent.origin = Some(origin);
            intent.scanned = origin;
        }
        let origin = intent.origin.unwrap_or(0);
        let mut decision = None;
        while let Some(length) = intent.seen[intent.scanned..]
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'))
        {
            let start = intent.scanned;
            let end = start + length;
            intent.scanned = end + 1;
            let line = String::from_utf8_lossy(&intent.seen[start..end]);
            if is_foreign_host_bracket(&line, &target) {
                intent.bracket_seen = true;
            } else if !line.trim().is_empty() && looks_like_prompt_detection_boundary(&line) {
                let parent = waiting_prompt_text(&line) == parent_prompt;
                if parent && intent.after_empty_line {
                    // The prompt line an empty line ended, or the parent
                    // prompt shown again for it.
                    continue;
                }
                decision =
                    Some(intent.bracket_seen && end - origin <= EXIT_CONFIRM_WINDOW && parent);
                break;
            }
        }
        match decision {
            Some(true) => {
                self.exit_intent = None;
                Some(ExitDecision {
                    transition: self.pop_exited_connection(),
                    boundary: ExitBoundary::ParentPrompt,
                })
            }
            Some(false) => {
                self.exit_intent = None;
                None
            }
            None if intent.seen.len() - origin > EXIT_CONFIRM_WINDOW => {
                // Nothing that ends past the window can confirm.
                self.exit_intent = None;
                None
            }
            None => {
                let rest = String::from_utf8_lossy(&intent.seen[intent.scanned..]);
                intent.parent_waiting =
                    intent.bracket_seen && waiting_prompt_text(&rest) == parent_prompt;
                None
            }
        }
    }

    /// The output after the first key typed at the waiting parent prompt:
    /// each visible byte must be the next typed byte not yet echoed. The
    /// echo of the Enter (a line end) proves the prompt was waiting, so the
    /// connection ends there; anything else, or output with nothing typed
    /// left to echo, keeps the child.
    fn match_line_echo(&mut self, visible: &[u8], parent_prompt: String) -> Option<ExitDecision> {
        let line = self.exit_intent.as_mut()?.line_echo.as_mut()?;
        for (at, byte) in visible.iter().enumerate() {
            let expected = line.typed.get(line.matched).copied();
            let echoed = match expected {
                None => false,
                Some(b'\r') => matches!(byte, b'\r' | b'\n'),
                Some(expected) => *byte == expected,
            };
            if !echoed {
                self.line_echo_failed(parent_prompt);
                return None;
            }
            if expected == Some(b'\r') {
                let remote_armed = line.remote_armed;
                self.exit_intent = None;
                return Some(ExitDecision {
                    transition: self.pop_confirmed_exit(remote_armed),
                    boundary: ExitBoundary::CommandEcho(at + 1),
                });
            }
            line.matched += 1;
        }
        None
    }

    /// The line typed at the candidate prompt was typed in the child: the
    /// candidate was not its parent prompt, for that line or for anything
    /// it opened.
    fn line_echo_failed(&mut self, parent_prompt: String) {
        let submitted = self
            .exit_intent
            .as_ref()
            .and_then(|intent| intent.line_echo.as_ref())
            .is_some_and(|line| line.typed.last() == Some(&b'\r'));
        self.exit_intent = None;
        if submitted {
            if self
                .pending_parent_prompt
                .as_ref()
                .is_some_and(|(_, prompt)| *prompt == parent_prompt)
            {
                self.pending_parent_prompt = None;
            }
        } else {
            self.untrusted_prompt = Some((self.stack_generation, parent_prompt));
        }
    }

    fn prompt_untrusted(&self, prompt: &str) -> bool {
        self.untrusted_prompt
            .as_ref()
            .is_some_and(|(generation, untrusted)| {
                *generation == self.stack_generation && untrusted == prompt
            })
    }

    /// A key typed while an exit intent is set. At the parent's waiting
    /// prompt it starts the line whose echo confirms the prompt; after that,
    /// each key up to the Enter joins the line. A key whose echo cannot be
    /// matched, a line too long, or a key typed at the child's prompt or
    /// ahead of the output ends the intent. Keys after the Enter belong to
    /// the next command.
    fn exit_key_typed(&mut self, byte: u8) {
        let Some(intent) = self.exit_intent.as_mut() else {
            return;
        };
        let key = line_echo_key(byte);
        match intent.line_echo.as_mut() {
            Some(line) if line.typed.last() == Some(&b'\r') => {}
            Some(line) => match key {
                Some(key) if line.typed.len() < LINE_ECHO_LIMIT => line.typed.push(key),
                _ => {
                    if let Some((_, parent_prompt)) = self.exit_intent_frame() {
                        self.line_echo_failed(parent_prompt);
                    } else {
                        self.exit_intent = None;
                    }
                }
            },
            None => match key.filter(|_| intent.parent_waiting) {
                Some(b'\r') => {
                    // An empty line: its line end proves nothing. Keys typed
                    // before the parent's next prompt are typed ahead of it.
                    intent.after_empty_line = true;
                    intent.parent_waiting = false;
                }
                Some(key) => {
                    intent.line_echo = Some(LineEcho {
                        typed: vec![key],
                        ..LineEcho::default()
                    });
                }
                None => self.exit_intent = None,
            },
        }
    }

    /// The return proven by the echo of a line typed at the parent prompt.
    /// A connection that line started was opened from the parent, so it
    /// stays pending through the pop.
    fn pop_confirmed_exit(&mut self, remote_armed: bool) -> Option<Vec<String>> {
        let pending = remote_armed.then(|| {
            (
                self.pending_remote.clone(),
                self.pending_remote_lines,
                self.pending_parent_prompt.clone(),
            )
        });
        let transition = self.pop_exited_connection();
        if let Some((remote, lines, parent_prompt)) = pending {
            self.pending_remote = remote;
            self.pending_remote_lines = lines;
            self.pending_parent_prompt = parent_prompt;
        }
        transition
    }

    fn pop_exited_connection(&mut self) -> Option<Vec<String>> {
        self.pending_remote = None;
        self.clear_output_window();
        self.clear_pending_prompt();
        let before = self.active_profiles.clone();
        self.pop_profile();
        (self.active_profiles != before).then(|| self.active_profiles.clone())
    }

    /// C-2c: after the Ctrl-], telnet's own `telnet> COMMAND` line must end
    /// within `TELNET_ESCAPE_ECHO_WINDOW` bytes, after the Enter that
    /// submitted the command, and the first non-blank line after it must be
    /// a bare `Connection closed.` that starts within another
    /// `TELNET_EXCHANGE_WINDOW` bytes. Lines are read in the order they came:
    /// a close message before the echo changes the stack first (the
    /// close-marker path), which cancels the exchange. Returns whether the
    /// exchange completed.
    fn telnet_quit_confirmed(&mut self, visible: &[u8]) -> bool {
        let Some(exchange) = self.telnet_exchange.as_mut() else {
            return false;
        };
        if exchange.stack_generation != self.stack_generation {
            self.telnet_exchange = None;
            return false;
        }
        let limit = TELNET_ESCAPE_ECHO_WINDOW + TELNET_EXCHANGE_WINDOW + 64;
        let room = limit.saturating_sub(exchange.seen.len());
        exchange
            .seen
            .extend_from_slice(&visible[..visible.len().min(room)]);
        let enter_at = exchange.enter_at;
        let echo = format!("telnet> {}", exchange.command);
        let mut offset = 0usize;
        let mut echo_end = None;
        let mut decided = None;
        for piece in exchange
            .seen
            .split_inclusive(|byte| matches!(byte, b'\r' | b'\n'))
        {
            let start = offset;
            offset += piece.len();
            if !matches!(piece.last(), Some(b'\r' | b'\n')) {
                break;
            }
            let line = String::from_utf8_lossy(piece).trim().to_ascii_lowercase();
            match echo_end {
                None => {
                    if !observed_close_markers(&line).is_empty() {
                        // A close message before telnet's echo: the stack
                        // changes first, and the exchange with it.
                        decided = Some(false);
                        break;
                    }
                    // The echo ends with the line end that follows the
                    // user's Enter; a `telnet> q` line already complete
                    // before it is not this command's echo.
                    if line == echo && enter_at.is_some_and(|enter_at| offset > enter_at) {
                        if offset > TELNET_ESCAPE_ECHO_WINDOW {
                            decided = Some(false);
                            break;
                        }
                        echo_end = Some(offset);
                    }
                }
                Some(end) => {
                    if line.is_empty() {
                        continue;
                    }
                    decided = Some(
                        matches!(line.as_str(), "connection closed" | "connection closed.")
                            && start - end <= TELNET_EXCHANGE_WINDOW,
                    );
                    break;
                }
            }
        }
        match decided {
            Some(confirmed) => {
                self.telnet_exchange = None;
                confirmed
            }
            None => {
                // The echo line must end within the first window; the close
                // line must start within one more window after it.
                let bound = echo_end.map_or(TELNET_ESCAPE_ECHO_WINDOW, |end| {
                    end + TELNET_EXCHANGE_WINDOW
                });
                if offset > bound || exchange.seen.len() >= limit {
                    self.telnet_exchange = None;
                }
                false
            }
        }
    }

    /// `sftp` or `mysql` started by name where the local baseline's profiles
    /// are active and no connection is open.
    fn remember_local_client(&mut self) {
        if !self.stack.is_empty() || self.active_profiles != self.baseline_profiles {
            return;
        }
        if let Some(client) = self
            .input_line
            .split_whitespace()
            .next()
            .and_then(LocalClient::from_command)
        {
            self.local_client = Some(client);
        }
    }

    /// Where the local baseline's profiles are active (the local shell or a
    /// host like it), `ssh` is OpenSSH. A network device's own `ssh` takes
    /// keywords after the host (`vrf management`, `routing-instance mgmt`),
    /// so OpenSSH's rules for commands that open no session do not apply.
    fn typed_remote_attempt(&self, line: &str) -> Option<RemoteAttempt> {
        remote_attempt(line, self.active_profiles == self.baseline_profiles)
    }

    /// A login can take a few typed lines (user name, password, the Enter
    /// that redraws a prompt-only device's prompt) before output resolves
    /// the attempt, so ordinary lines expire it only after a grace period.
    fn age_pending_remote(&mut self) {
        if self.pending_remote.is_none() {
            return;
        }
        self.pending_remote_lines = self.pending_remote_lines.saturating_add(1);
        if self.pending_remote_lines > REMOTE_ATTEMPT_LINE_GRACE {
            self.pending_remote = None;
        }
    }

    fn arm_remote_attempt(&mut self, attempt: RemoteAttempt) {
        if let Some(line) = self
            .exit_intent
            .as_mut()
            .and_then(|intent| intent.line_echo.as_mut())
        {
            line.remote_armed = true;
        }
        // Frames decide what a remote session's prompts mean.
        self.end_command_watch();
        self.pending_parent_prompt = None;
        self.pending_telnet_escape = None;
        self.pending_remote = Some(attempt);
        self.pending_remote_lines = 0;
        if let Some(frame) = self.stack.last_mut() {
            frame.nested_attempt_seen = true;
        }
        self.baseline_locked = true;
        self.clear_output_window();
        self.clear_pending_prompt();
        self.local_client = None;
    }

    fn should_detect_profiles(&self, text: &str) -> bool {
        self.pending_remote.is_some()
            || self.output_bytes_since_detection >= DETECTION_BYTE_INTERVAL
            || text.bytes().any(|byte| matches!(byte, b'\r' | b'\n'))
            || looks_like_prompt_detection_boundary(text)
    }

    fn at_local_baseline(&self, store: &ProfileStore) -> bool {
        self.stack.is_empty()
            && self.active_profiles == self.baseline_profiles
            && store.profiles_are_local_baseline(&self.active_profiles)
    }

    fn should_learn_baseline(&self, detected: &[String], store: &ProfileStore) -> bool {
        !self.baseline_locked
            && self.stack.is_empty()
            && is_generic_profile_set(&self.active_profiles)
            && !is_generic_profile_set(detected)
            && store.profiles_are_local_baseline(detected)
    }

    fn note_prompt_detection(
        &mut self,
        detected: Vec<String>,
        at_local_baseline: bool,
        window: String,
        window_lower: String,
    ) -> Option<Vec<String>> {
        if self
            .pending_prompt_profiles
            .as_ref()
            .is_some_and(|profiles| profiles == &detected)
        {
            self.pending_prompt_hits += 1;
        } else {
            self.pending_prompt_profiles = Some(detected.clone());
            self.pending_prompt_hits = 1;
        }

        if self.pending_prompt_hits >= 2 {
            let remote_attempt = self.pending_remote.take();
            self.clear_output_window();
            self.clear_pending_prompt();
            self.switch_to(detected, remote_attempt, at_local_baseline)
        } else {
            // The repeat must come from new output, not from the next pass
            // finding the same complete line again. A prompt waiting for
            // input is the unterminated tail and stays.
            self.retain_unterminated_tail(window, window_lower);
            None
        }
    }

    fn switch_to(
        &mut self,
        profiles: Vec<String>,
        remote_attempt: Option<RemoteAttempt>,
        open_baseline_frame: bool,
    ) -> Option<Vec<String>> {
        if is_generic_profile_set(&profiles) {
            return None;
        }
        if remote_attempt.is_none() {
            if let Some(frame) = self.stack.last_mut() {
                frame.unresolved_detection = false;
            }
        }
        if let Some(remote_attempt) = remote_attempt {
            self.push_frame(remote_attempt);
            let changed = profiles != self.active_profiles;
            self.active_profiles = profiles;
            self.active_evidence = ActiveEvidence::Weak;
            return changed.then(|| self.active_profiles.clone());
        }
        if profiles == self.active_profiles {
            return None;
        }
        self.active_evidence = ActiveEvidence::Weak;
        if let Some(stack_index) = self
            .stack
            .iter()
            .position(|frame| frame.profiles == profiles)
        {
            self.clear_logout_close_tracking();
            self.stack.truncate(stack_index);
            self.stack_generation += 1;
            self.telnet_exchange = None;
            self.exit_intent = None;
            self.active_profiles = profiles;
            return Some(self.active_profiles.clone());
        }
        if profiles == self.baseline_profiles {
            self.clear_logout_close_tracking();
            self.stack.clear();
            self.stack_generation += 1;
            self.telnet_exchange = None;
            self.exit_intent = None;
            self.active_profiles = self.baseline_profiles.clone();
            return Some(self.active_profiles.clone());
        }

        if open_baseline_frame {
            self.push_frame(RemoteAttempt {
                policy: ClosePolicy::Generic,
                target: None,
            });
        }

        // A new strong banner without a newly observed remote command is a
        // refinement of the current connection, not another nested session.
        self.active_profiles = profiles;
        Some(self.active_profiles.clone())
    }

    fn pop_profile(&mut self) -> Option<Vec<String>> {
        self.clear_logout_close_tracking();
        self.active_evidence = ActiveEvidence::Weak;
        self.exit_intent = None;
        self.stack_generation += 1;
        let next = self
            .stack
            .pop()
            .map(|frame| frame.profiles)
            .unwrap_or_else(|| self.baseline_profiles.clone());
        self.local_client = None;
        if next == self.active_profiles {
            None
        } else {
            self.active_profiles = next;
            Some(self.active_profiles.clone())
        }
    }

    /// Pops the connection the first of `markers` closed, then walks later
    /// markers in order. Every `logout` accepted by the current top frame is
    /// another exit, and the non-`logout` marker immediately after it is that
    /// exit's close line. Other later markers pop only when they name the
    /// current top connection.
    fn pop_profiles_closed_from(&mut self, markers: &[ObservedCloseMarker]) -> Option<Vec<String>> {
        let before = self.active_profiles.clone();
        let mut index = 0;
        let mut logout_owes_close = false;
        while index < markers.len() {
            let marker = &markers[index];
            let closes_top = index == 0
                || self.stack.last().is_some_and(|frame| {
                    if marker.kind == CloseMarkerKind::Logout {
                        close_marker_matches(marker, frame.close_policy, &frame.target)
                    } else {
                        marker.target.is_some()
                            && marker.target == frame.target
                            && close_marker_matches(marker, frame.close_policy, &frame.target)
                    }
                });
            if !closes_top {
                index += 1;
                continue;
            }

            self.pop_profile();
            logout_owes_close = marker.kind == CloseMarkerKind::Logout;
            index += 1;
            if logout_owes_close
                && markers
                    .get(index)
                    .is_some_and(|next| next.kind != CloseMarkerKind::Logout)
            {
                // The line belongs to the connection just popped, whichever
                // host it names.
                logout_owes_close = false;
                index += 1;
            }
        }
        if logout_owes_close {
            // A later read may bring the close line.
            self.logout_close_due = Some(LogoutCloseWait::LaterLine(self.stack_generation));
        }
        (self.active_profiles != before).then(|| self.active_profiles.clone())
    }

    fn push_frame(&mut self, remote_attempt: RemoteAttempt) {
        self.push_frame_with_detection_state(remote_attempt, false);
    }

    fn push_frame_with_detection_state(
        &mut self,
        remote_attempt: RemoteAttempt,
        unresolved_detection: bool,
    ) {
        self.clear_logout_close_tracking();
        self.local_client = None;
        if self.stack.len() >= PROFILE_STACK_LIMIT {
            // The first frame is the route back to the local baseline. Preserve
            // it and collapse the oldest interior nesting level instead.
            self.stack.remove(1);
        }
        let parent_prompt = self
            .pending_parent_prompt
            .as_ref()
            .filter(|(attempt, _)| *attempt == remote_attempt)
            .map(|(_, prompt)| prompt.clone());
        self.exit_intent = None;
        self.stack.push(ProfileFrame {
            profiles: self.active_profiles.clone(),
            close_policy: remote_attempt.policy,
            target: remote_attempt.target,
            unresolved_detection,
            nested_attempt_seen: false,
            parent_prompt,
            telnet_keyboard_lost: false,
            prompt_seen: false,
            typed_before_prompt: false,
            telnet_escape: match remote_attempt.policy {
                ClosePolicy::TelnetOtherEscape => TelnetEscape::Other,
                ClosePolicy::Telnet => self.pending_telnet_escape.take().unwrap_or_default(),
                _ => TelnetEscape::Unknown,
            },
        });
        self.stack_generation += 1;
        self.telnet_exchange = None;
    }

    fn clear_pending_prompt(&mut self) {
        self.pending_prompt_profiles = None;
        self.pending_prompt_hits = 0;
    }

    fn clear_logout_close_tracking(&mut self) {
        self.logout_close_due = None;
    }

    fn clear_output_window(&mut self) {
        self.output_window.clear();
        self.output_window_lower.clear();
        self.line_start_dropped = false;
        self.output_bytes_since_detection = 0;
    }

    /// Drops the complete lines a detection pass already examined. Signals
    /// and prompts are matched per line, so only an unterminated trailing
    /// line, such as a banner or prompt split across reads, needs another
    /// look once the rest of it arrives.
    fn retain_unterminated_tail(&mut self, window: String, window_lower: String) {
        self.output_window = window;
        self.output_window_lower = window_lower;
        if let Some(end) = self.output_window.rfind(is_line_terminator) {
            // ASCII lowercasing keeps byte offsets, so both windows share them.
            self.output_window.drain(..=end);
            self.output_window_lower.drain(..=end);
        }
        // Output without line terminators is not a prompt line; keep only
        // enough of it for a signal split across the next read.
        trim_to_recent_chars(&mut self.output_window, DETECTION_BYTE_INTERVAL);
        trim_to_recent_chars(&mut self.output_window_lower, DETECTION_BYTE_INTERVAL);
    }
}

fn profile_set(profile: &str) -> Vec<String> {
    vec!["generic".to_string(), profile.to_string()]
}

fn remote_attempt(line: &str, openssh_client: bool) -> Option<RemoteAttempt> {
    let words = split_shell_words(line);
    let command = words
        .as_ref()
        .and_then(|words| words.first())
        .map(|word| word.as_str())
        .or_else(|| line.split_whitespace().next())?
        .to_ascii_lowercase();
    let mut policy = match command.as_str() {
        "ssh" | "mosh" => ClosePolicy::SshLike,
        "telnet" => ClosePolicy::Telnet,
        "screen" => ClosePolicy::Screen,
        "cu" | "minicom" | "picocom" => ClosePolicy::Serial,
        _ => return None,
    };
    let Some(words) = words else {
        return Some(RemoteAttempt {
            policy,
            target: None,
        });
    };
    let mut skip_option_value = false;
    let mut options_ended = false;
    let mut target = None;
    let mut target_seen = false;
    let mut remote_command = false;
    let mut force_tty = false;
    let mut no_session = false;
    for word in words.iter().skip(1) {
        if skip_option_value {
            skip_option_value = false;
            continue;
        }
        if !options_ended && word == "--" {
            options_ended = true;
            continue;
        }
        if !options_ended && word.starts_with('-') {
            if command == "telnet" && telnet_option_changes_escape(word) {
                policy = ClosePolicy::TelnetOtherEscape;
            }
            skip_option_value = remote_option_takes_value(&command, word);
            no_session |= remote_option_opens_no_session(&command, word);
            force_tty |= command == "ssh" && ssh_option_flags(word).contains(&'t');
            continue;
        }
        if target_seen {
            // OpenSSH parses options again after the host, so the first
            // other word after it starts a remote command.
            remote_command = true;
            break;
        }
        target_seen = true;
        if is_literal_remote_target(word) {
            target = Some(normalize_remote_target(word));
        }
        if command != "ssh" {
            break;
        }
    }
    // A remote command without a forced tty, a session without a tty, or a
    // query or background invocation never opens an interactive session
    // to close again.
    if openssh_client && (no_session || (remote_command && !force_tty)) {
        return None;
    }
    Some(RemoteAttempt { policy, target })
}

/// `[Connection to X closed by foreign host]` naming `target`.
fn is_foreign_host_bracket(line: &str, target: &str) -> bool {
    observed_close_markers(&line.to_ascii_lowercase())
        .iter()
        .any(|marker| {
            marker.kind == CloseMarkerKind::ForeignHostBracket
                && marker.target.as_deref() == Some(target)
        })
}

/// A prompt line as it is compared: trailing blanks and leading control
/// characters dropped.
fn waiting_prompt_text(line: &str) -> &str {
    line.trim_end()
        .trim_start_matches(|ch: char| ch.is_ascii_control())
}

/// `-e` (another escape character), `-E` (none) and `-r` (rlogin-style `~`)
/// among a telnet option word's flags, up to the first flag that takes a
/// value.
fn telnet_option_changes_escape(option: &str) -> bool {
    let Some(flags) = option.strip_prefix('-') else {
        return false;
    };
    for flag in flags.chars() {
        if matches!(flag, 'e' | 'E' | 'r') {
            return true;
        }
        if remote_option_word_takes_value("telnet", &format!("-{flag}")) {
            return false;
        }
    }
    false
}

fn remote_option_opens_no_session(command: &str, option: &str) -> bool {
    match command {
        "ssh" => ssh_option_flags(option)
            .iter()
            .any(|flag| matches!(flag, 'V' | 'G' | 'N' | 'f' | 'Q' | 'O' | 'T')),
        "screen" => matches!(
            option,
            "-ls" | "-list" | "-wipe" | "-v" | "-version" | "-Q" | "-X"
        ),
        _ => false,
    }
}

/// The getopt flags of one ssh option word, up to the first flag that takes
/// a value (the rest of the word or the next word).
fn ssh_option_flags(option: &str) -> Vec<char> {
    let mut flags = Vec::new();
    let Some(cluster) = option.strip_prefix('-') else {
        return flags;
    };
    if cluster.starts_with('-') {
        return flags;
    }
    for flag in cluster.chars() {
        flags.push(flag);
        if remote_option_word_takes_value("ssh", &format!("-{flag}")) {
            break;
        }
    }
    flags
}

fn split_shell_words(line: &str) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = Quote::None;
    let mut started = false;
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        match quote {
            Quote::None if character.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            Quote::None if character == '\'' => {
                quote = Quote::Single;
                started = true;
            }
            Quote::None if character == '"' => {
                quote = Quote::Double;
                started = true;
            }
            Quote::None if character == '\\' => {
                word.push(characters.next()?);
                started = true;
            }
            Quote::Single if character == '\'' => quote = Quote::None,
            Quote::Double if character == '"' => quote = Quote::None,
            Quote::Double if character == '\\' => {
                word.push(characters.next()?);
                started = true;
            }
            _ => {
                word.push(character);
                started = true;
            }
        }
    }
    if quote != Quote::None {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn is_literal_remote_target(word: &str) -> bool {
    !word.starts_with('~')
        && !word
            .chars()
            .any(|character| matches!(character, '$' | '`' | '*' | '?' | '[' | ']'))
}

fn remote_option_takes_value(command: &str, option: &str) -> bool {
    if remote_option_word_takes_value(command, option) {
        return true;
    }
    // Combined getopt-style short flags (`-4p 2222`, `-vp 2222`): the first
    // flag that takes a value consumes the rest of the word as an attached
    // value (`-p2222`), so only a value-taking flag in the last position
    // leaves its value to the next word.
    let Some(flags) = option.strip_prefix('-') else {
        return false;
    };
    if flags.starts_with('-') || flags.chars().count() < 2 {
        return false;
    }
    let mut flags = flags.chars().peekable();
    while let Some(flag) = flags.next() {
        if remote_option_word_takes_value(command, &format!("-{flag}")) {
            return flags.peek().is_none();
        }
    }
    false
}

fn remote_option_word_takes_value(command: &str, option: &str) -> bool {
    match command {
        "ssh" => matches!(
            option,
            "-B" | "-b"
                | "-c"
                | "-D"
                | "-E"
                | "-e"
                | "-F"
                | "-I"
                | "-i"
                | "-J"
                | "-L"
                | "-l"
                | "-m"
                | "-O"
                | "-o"
                | "-P"
                | "-p"
                | "-Q"
                | "-R"
                | "-S"
                | "-W"
                | "-w"
        ),
        "mosh" => matches!(option, "-p" | "--port" | "--ssh"),
        "telnet" => matches!(option, "-e" | "-k" | "-l" | "-n" | "-S" | "-s" | "-X"),
        "screen" => matches!(option, "-c" | "-d" | "-m" | "-S" | "-T"),
        "cu" => matches!(option, "-l" | "-s"),
        "minicom" => matches!(option, "-D" | "-b" | "-c" | "-t"),
        "picocom" => matches!(option, "-b" | "--baud" | "--imap" | "--omap" | "--emap"),
        _ => false,
    }
}

fn normalize_remote_target(target: &str) -> String {
    target
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(target)
        .trim_matches(['[', ']'])
        .to_ascii_lowercase()
}

fn physical_line_end(bytes: &[u8]) -> Option<usize> {
    let end = bytes
        .iter()
        .position(|byte| matches!(byte, b'\r' | b'\n'))?;
    Some(
        if bytes[end] == b'\r' && bytes.get(end + 1) == Some(&b'\n') {
            end + 2
        } else {
            end + 1
        },
    )
}

fn unfinished_line_shape(text: &str) -> UnfinishedLineShape {
    if text.trim().is_empty() {
        return if text.len() > CLOSE_MARKER_WINDOW_LIMIT {
            UnfinishedLineShape::Overlong
        } else {
            UnfinishedLineShape::Blanks
        };
    }
    match unterminated_line_that_can_become_close_marker(&text.to_ascii_lowercase()) {
        Some("") => UnfinishedLineShape::Overlong,
        Some(_) => UnfinishedLineShape::Candidate,
        None => UnfinishedLineShape::Ordinary,
    }
}

fn tracks_ordinary_line(line_state: &UnfinishedOutputLine) -> bool {
    matches!(
        line_state,
        UnfinishedOutputLine::Ordinary(_)
            | UnfinishedOutputLine::Overlong(_)
            | UnfinishedOutputLine::Blanks(_, _)
            | UnfinishedOutputLine::Candidate(_, _)
    )
}

fn mark_tracked_prompt_after_exit(line_state: &mut UnfinishedOutputLine) {
    if let UnfinishedOutputLine::Ordinary(evidence) | UnfinishedOutputLine::Overlong(evidence) =
        line_state
    {
        *evidence = TrackedLineEvidence::PromptAfterExit;
    }
}

fn advance_unfinished_output_line(
    line_state: UnfinishedOutputLine,
    unfinished: &[u8],
    owed_close_still_due: bool,
    track_ordinary_line: bool,
    new_line_evidence: TrackedLineEvidence,
) -> (UnfinishedOutputLine, bool) {
    use UnfinishedOutputLine as Line;
    if unfinished.is_empty() {
        return (line_state, false);
    }
    match line_state {
        Line::Start if !track_ordinary_line => (Line::Start, false),
        Line::Start => {
            let text = String::from_utf8_lossy(unfinished).into_owned();
            match unfinished_line_shape(&text) {
                UnfinishedLineShape::Blanks if owed_close_still_due => {
                    (Line::Blanks(text, new_line_evidence), false)
                }
                UnfinishedLineShape::Candidate if owed_close_still_due => {
                    (Line::Candidate(text, new_line_evidence), false)
                }
                UnfinishedLineShape::Blanks | UnfinishedLineShape::Candidate => {
                    if new_line_evidence == TrackedLineEvidence::BeganInExitRead {
                        (Line::MarkerOnly, false)
                    } else {
                        (Line::Start, false)
                    }
                }
                UnfinishedLineShape::Ordinary => (Line::Ordinary(new_line_evidence), false),
                UnfinishedLineShape::Overlong
                    if owed_close_still_due
                        || new_line_evidence == TrackedLineEvidence::BeganInExitRead =>
                {
                    (Line::Overlong(new_line_evidence), true)
                }
                UnfinishedLineShape::Overlong => (Line::Start, false),
            }
        }
        Line::MarkerOnly | Line::Ordinary(_) | Line::Overlong(_) => (line_state, true),
        Line::Blanks(mut text, evidence) | Line::Candidate(mut text, evidence) => {
            let evidence = if evidence == TrackedLineEvidence::BeganInExitRead {
                TrackedLineEvidence::KeepOnCompletion
            } else {
                evidence
            };
            if !owed_close_still_due {
                return (Line::Ordinary(evidence), true);
            }
            text.push_str(&String::from_utf8_lossy(unfinished));
            match unfinished_line_shape(&text) {
                UnfinishedLineShape::Blanks => (Line::Blanks(text, evidence), true),
                UnfinishedLineShape::Candidate => (Line::Candidate(text, evidence), true),
                UnfinishedLineShape::Ordinary => (Line::Ordinary(evidence), true),
                UnfinishedLineShape::Overlong => (Line::Overlong(evidence), true),
            }
        }
    }
}

fn trim_to_recent_chars(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.drain(..start);
}

// Scan every complete line of `text`, the first joined with its start in
// `prefix`, without storing marker-only bytes in either profile window.
// Keep a byte past the line limit so a clipped leading line cannot become a
// marker.
fn close_markers_after(prefix: &str, text: &str) -> (Vec<ObservedCloseMarker>, Option<usize>) {
    let Some(end) = text.rfind(is_line_terminator) else {
        return (
            observed_close_markers(recent_complete_lines(prefix, CLOSE_MARKER_WINDOW_LIMIT)),
            None,
        );
    };
    let complete = &text[..=end];
    if prefix.is_empty() {
        return close_markers_in_lines(complete);
    }
    let prefix = recent_chars(prefix, CLOSE_MARKER_WINDOW_LIMIT + 4);
    let mut joined = String::with_capacity(prefix.len() + complete.len());
    joined.push_str(prefix);
    joined.push_str(complete);
    close_markers_in_lines(&joined)
}

/// The close markers of the terminated lines of `text`, which starts at a
/// line start, in order. A line longer than `CLOSE_MARKER_WINDOW_LIMIT`
/// bytes, its line end counted, is no marker wherever it is. Blank lines
/// are skipped cheaply. The distance is from the start of the first marker
/// line to the end of `text`.
fn close_markers_in_lines(text: &str) -> (Vec<ObservedCloseMarker>, Option<usize>) {
    let mut markers = Vec::new();
    let mut first_from_end = None;
    let mut start = 0;
    while let Some(len) = physical_line_end(&text.as_bytes()[start..]) {
        let line = &text[start..start + len];
        if len <= CLOSE_MARKER_WINDOW_LIMIT && !line.trim().is_empty() {
            let (found, _) = scan_close_markers(line);
            if !found.is_empty() {
                first_from_end.get_or_insert(text.len() - start);
            }
            markers.extend(found);
        }
        start += len;
    }
    (markers, first_from_end)
}

fn observed_close_markers(text: &str) -> Vec<ObservedCloseMarker> {
    scan_close_markers(text).0
}

// Distance from the first matched physical line's start to the end of
// this scan survives clipping the head or prepending a previous read.
fn scan_close_markers(text: &str) -> (Vec<ObservedCloseMarker>, Option<usize>) {
    // Anchored to whole-line teardown shapes so benign output that merely
    // mentions these words (e.g. a log line "... connection to X closed and
    // reopened") does not pop a still-live remote profile. The caller passes
    // lowercased text.
    let mut first_from_end = None;
    let mut remaining = text.len();
    let markers = text
        .split_inclusive(is_line_terminator)
        .filter_map(|line| {
            let distance = remaining;
            remaining -= line.len();
            let line = line.trim();
            let marker = if line == "logout" {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::Logout,
                    target: None,
                })
            } else if matches!(
                line,
                "connection closed"
                    | "connection closed."
                    | "connection closed by remote host"
                    | "connection closed by remote host."
            ) {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::SshLike,
                    target: None,
                })
            } else if let Some(target) = line
                .strip_prefix("[connection to ")
                .and_then(|rest| rest.strip_suffix(" closed by foreign host]"))
                .filter(|target| !target.is_empty() && !target.contains(char::is_whitespace))
            {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::ForeignHostBracket,
                    target: Some(normalize_remote_target(target)),
                })
            } else if let Some(target) = ssh_close_target(line) {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::SshLike,
                    target: Some(normalize_remote_target(target)),
                })
            } else if matches!(
                line,
                "connection closed by foreign host" | "connection closed by foreign host."
            ) {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::Telnet,
                    target: None,
                })
            } else if line == "[screen is terminating]"
                || (line.starts_with("[detached from ") && line.ends_with(']'))
            {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::Screen,
                    target: None,
                })
            } else if matches!(
                line,
                "disconnected"
                    | "disconnected."
                    | "leaving minicom.."
                    | "terminating..."
                    | "thanks for using picocom"
            ) {
                Some(ObservedCloseMarker {
                    kind: CloseMarkerKind::Serial,
                    target: None,
                })
            } else {
                None
            }?;
            first_from_end.get_or_insert(distance);
            Some(marker)
        })
        .collect();
    (markers, first_from_end)
}

/// The bounded unterminated last line when it can still become a close marker.
/// A saved `logout` is read as the next exit once its line is complete.
fn unterminated_line_that_can_become_close_marker(text: &str) -> Option<&str> {
    let unfinished = text.rsplit(is_line_terminator).next().unwrap_or(text);
    let line = unfinished.trim_start();
    if line.is_empty() {
        return None;
    }
    const CLOSE_LINE_STARTS: &[&str] = &[
        "connection to ",
        "shared connection to ",
        "connection closed",
        "[connection to ",
        "[screen is terminating]",
        "[detached from ",
        "disconnected",
        "leaving minicom..",
        "terminating...",
        "thanks for using picocom",
    ];
    let possible_logout = "logout".starts_with(line) || line.trim_end() == "logout";
    let possible = possible_logout
        || CLOSE_LINE_STARTS
            .iter()
            .any(|start| start.starts_with(line) || line.starts_with(start));
    if !possible {
        return None;
    }
    if unfinished.len() > CLOSE_MARKER_WINDOW_LIMIT {
        Some("")
    } else {
        Some(unfinished)
    }
}

/// The host an ssh close line names. Through a shared connection (OpenSSH's
/// ControlMaster) the client says `Shared connection to X closed.` instead;
/// this matcher takes that form only with a host that has no blank in it,
/// where the plain form has always taken any text.
fn ssh_close_target(line: &str) -> Option<&str> {
    let shared = line.strip_prefix("shared connection to ");
    let (remainder, suffixes): (&str, &[&str]) = match shared {
        Some(remainder) => (remainder, &[" closed.", " closed"]),
        None => (
            line.strip_prefix("connection to ")?,
            &[
                " closed by remote host.",
                " closed by remote host",
                " closed.",
                " closed",
            ],
        ),
    };
    for suffix in suffixes {
        if let Some(target) = remainder.strip_suffix(suffix) {
            let blank = shared.is_some() && target.contains(char::is_whitespace);
            return (!target.is_empty() && !blank).then_some(target);
        }
    }
    None
}

/// A targeted ssh close naming no tracked connection's target.
fn is_untracked_ssh_close(marker: &ObservedCloseMarker, stack: &[ProfileFrame]) -> bool {
    marker.kind == CloseMarkerKind::SshLike
        && marker.target.as_ref().is_some_and(|target| {
            !stack
                .iter()
                .any(|frame| frame.target.as_ref() == Some(target))
        })
}

fn close_marker_matches(
    marker: &ObservedCloseMarker,
    policy: ClosePolicy,
    expected_target: &Option<String>,
) -> bool {
    if !policy.accepts(marker.kind) {
        return false;
    }
    match (&marker.target, expected_target) {
        (Some(observed), Some(expected)) => observed == expected,
        _ => true,
    }
}

#[cfg(test)]
fn contains_close_marker(text: &str) -> bool {
    !observed_close_markers(text).is_empty()
}

fn contains_remote_open_failure(text: &str, policy: ClosePolicy) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        match policy {
            ClosePolicy::SshLike => {
                line.starts_with("ssh: could not resolve hostname ")
                    || ((line.starts_with("permission denied (")
                        || line.contains(": permission denied ("))
                        && line.ends_with(")."))
                    || line == "host key verification failed."
                    || line == "warning: remote host identification has changed!"
                    || line
                        .strip_prefix("kex_exchange_identification: ")
                        .is_some_and(|failure| {
                            matches!(
                                failure,
                                "read: connection reset by peer" | "connection reset by peer"
                            )
                        })
                    || (line.starts_with("ssh: connect to host ")
                        && [
                            "connection refused",
                            "connection timed out",
                            "network is unreachable",
                            "no route to host",
                            "operation timed out",
                        ]
                        .iter()
                        .any(|failure| line.ends_with(failure)))
            }
            ClosePolicy::Telnet | ClosePolicy::TelnetOtherEscape => {
                line.starts_with("telnet: unable to connect to remote host:")
                    || line.starts_with("telnet: could not resolve ")
            }
            ClosePolicy::Screen => {
                line.starts_with("cannot open your terminal") || line.starts_with("cannot exec ")
            }
            ClosePolicy::Serial => {
                line.starts_with("fatal: cannot open ")
                    || line.starts_with("minicom: cannot open ")
                    || line.starts_with("cu: open (")
            }
            ClosePolicy::Generic => false,
        }
    })
}

/// The trailing line of `text` that no line terminator has ended yet.
fn unterminated_tail(text: &str) -> &str {
    text.rfind(is_line_terminator)
        .map_or(text, |end| &text[end + 1..])
}

fn waiting_at_prompt(window: &str, store: &ProfileStore, profile: &str) -> bool {
    let tail = unterminated_tail(window);
    looks_like_prompt_detection_boundary(tail) && store.matches_runtime_prompt(profile, tail)
}

fn looks_like_prompt_detection_boundary(text: &str) -> bool {
    let trimmed = text.trim_end();
    matches!(trimmed.as_bytes().last(), Some(b'#' | b'>' | b'$' | b'%'))
}

fn recent_chars(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Line terminators for close-marker inspection. A bare carriage return
/// counts too: some devices end every line with `\r` only, and their teardown
/// lines must still be seen as complete.
fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r')
}

/// `text` without the lines whose first word is `prompt`.
fn without_prompt_lines(text: &str, prompt: &str) -> String {
    text.split_inclusive(is_line_terminator)
        .filter(|line| line.split_whitespace().next() != Some(prompt))
        .collect()
}

/// The most recent terminated lines of `text`, at most `limit` bytes.
///
/// A trailing unterminated line is excluded: a read boundary can split
/// `Connection to X closed by administrator.` right after `closed`, and that
/// prefix must not count as a teardown marker before the line is complete.
/// A leading line cut by the byte limit is excluded for the same reason.
fn recent_complete_lines(text: &str, limit: usize) -> &str {
    let Some(last_terminator) = text.rfind(is_line_terminator) else {
        return "";
    };
    let terminated = &text[..=last_terminator];
    if terminated.len() <= limit {
        return terminated;
    }
    let recent = recent_chars(terminated, limit);
    let start = terminated.len() - recent.len();
    if start == 0 || matches!(terminated.as_bytes()[start - 1], b'\n' | b'\r') {
        return recent;
    }
    recent
        .split_once(is_line_terminator)
        .map_or("", |(_, complete_lines)| complete_lines)
}

#[cfg(test)]
mod tests {
    use super::ProfileRuntime;
    use crate::profiles::ProfileStore;

    const VENDOR_NAMES: &[&str] = &[
        "arista",
        "arubacx",
        "cisco",
        "fortinet",
        "juniper",
        "linux-unix",
        "palo-alto",
        "versa",
    ];

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn runtime_source_has_no_static_vendor_priority_array() {
        let source = include_str!("profile_runtime.rs");
        let runtime_source = source.split("#[cfg(test)]").next().unwrap_or(source);

        assert!(
            !runtime_source.contains("PROFILE_PRIORITY"),
            "profile_runtime.rs must get vendor priority from ProfileStore metadata, not a static array"
        );
    }

    #[test]
    fn runtime_source_has_no_vendor_string_match_arms() {
        let source = include_str!("profile_runtime.rs");
        let runtime_source = source.split("#[cfg(test)]").next().unwrap_or(source);

        for vendor in VENDOR_NAMES {
            let match_arm = format!("\"{vendor}\" =>");
            assert!(
                !runtime_source.contains(&match_arm),
                "profile_runtime.rs must not dispatch vendor behavior with a hardcoded {match_arm} arm"
            );
            let match_or_pattern = format!("| \"{vendor}\"");
            assert!(
                !runtime_source.contains(&match_or_pattern),
                "profile_runtime.rs must not dispatch vendor behavior with a hardcoded {match_or_pattern} pattern"
            );
            let leading_match_or_pattern = format!("\"{vendor}\" |");
            assert!(
                !runtime_source.contains(&leading_match_or_pattern),
                "profile_runtime.rs must not dispatch vendor behavior with a hardcoded {leading_match_or_pattern} pattern"
            );
            let equality = format!("== \"{vendor}\"");
            assert!(
                !runtime_source.contains(&equality),
                "profile_runtime.rs must not dispatch vendor behavior with a hardcoded {equality} comparison"
            );
        }
    }

    #[test]
    fn learns_linux_baseline_from_local_shell_output() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic"]));

        let changed = runtime.observe_output(
            b"OS: Ubuntu 24.04.4 LTS\nKernel: Linux 6.8.0\nTerminal: /dev/pts/1\n",
            &store,
        );

        assert_eq!(changed, Some(names(&["generic", "linux-unix"])));
        assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
    }

    // Profiles that startup detection finds after the first read are the
    // baseline as those of the first read are.
    #[test]
    fn start_from_makes_the_profiles_the_baseline_that_new_makes_them() {
        let store = ProfileStore::builtin();
        let cisco = names(&["generic", "cisco"]);
        let begun = ProfileRuntime::new(cisco.clone());
        let mut later = ProfileRuntime::new(names(&["generic"]));
        // A prompt the session rule has noted once is not half a switch
        // any more.
        assert_eq!(later.observe_output(b"hello\r\nrouter# ", &store), None);
        assert_eq!(later.pending_prompt_hits, 1);

        later.start_from(cisco.clone());

        assert_eq!(later.active_profiles, begun.active_profiles);
        assert_eq!(later.baseline_profiles, begun.baseline_profiles);
        assert_eq!(later.baseline_locked, begun.baseline_locked);
        assert_eq!(later.active_evidence, begun.active_evidence);
        assert_eq!(later.pending_prompt_profiles, begun.pending_prompt_profiles);
        assert_eq!(later.pending_prompt_hits, begun.pending_prompt_hits);
        assert_eq!(later.stack_len(), 0);
        // The line that closes a connection takes no baseline away.
        assert_eq!(
            later.observe_output(b"exit\r\nConnection to sw1 closed.\r\n$ ", &store),
            None
        );
        assert_eq!(later.active_profiles(), cisco);
    }

    #[test]
    fn promotes_to_remote_vendor_after_ssh_input_hint() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        let changed = runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);

        assert_eq!(changed, Some(names(&["generic", "juniper"])));
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn strong_banner_cycle_unwinds_existing_profiles_instead_of_growing_stack() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(
            runtime.observe_output(b"Version: FortiGate v7.2.8\n", &store),
            Some(names(&["generic", "fortinet"]))
        );

        for _ in 0..4 {
            assert_eq!(
                runtime.observe_output(b"Cisco IOS Software\n", &store),
                Some(names(&["generic", "cisco"]))
            );
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"]))
            );
            assert_eq!(
                runtime.observe_output(b"Version: FortiGate v7.2.8\n", &store),
                Some(names(&["generic", "fortinet"]))
            );
        }

        assert!(
            runtime.stack_len() <= 3,
            "cycling through known strong profiles should not grow the profile stack without bound"
        );
    }

    #[test]
    fn dynamic_detection_defers_small_banner_chunks_until_newline() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        assert_eq!(
            runtime.observe_output(b"Cisco Nexus Operating System (NX-OS) Software", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));

        assert_eq!(
            runtime.observe_output(b"\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
    }

    // A detection pass that changes nothing must not leave its examined lines
    // in the window, or every later read rescans up to 64 KiB of old output.
    #[test]
    fn no_change_detection_does_not_rescan_examined_lines() {
        let store = ProfileStore::builtin();
        let filler = "plain log line without vendor words 0123456789\n".repeat(2048);

        // Generic-only detection.
        let mut runtime = ProfileRuntime::new(names(&["generic"]));
        assert_eq!(runtime.observe_output(filler.as_bytes(), &store), None);
        assert!(runtime.output_window.is_empty());
        assert!(runtime.output_window_lower.is_empty());

        // Weak hints with no specific profile active.
        let mut runtime = ProfileRuntime::new(names(&["generic"]));
        assert_eq!(
            runtime.observe_output(b"Gi1/0/1 is up, line protocol is up\n", &store),
            None
        );
        assert!(runtime.output_window.is_empty());

        // Detection that only confirms the active profile.
        let mut runtime = ProfileRuntime::new(names(&["generic", "juniper"]));
        assert_eq!(runtime.observe_output(b"--- JUNOS 22.4R3\n", &store), None);
        assert!(runtime.output_window.is_empty());

        // An unterminated tail survives so a split banner still completes.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        assert_eq!(runtime.observe_output(filler.as_bytes(), &store), None);
        assert_eq!(runtime.observe_output(b"x\nCisco I", &store), None);
        assert_eq!(runtime.output_window, "Cisco I");
        assert_eq!(runtime.output_window_lower, "cisco i");
        assert_eq!(
            runtime.observe_output(b"OS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );

        // Output without line terminators keeps only a bounded tail.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        assert_eq!(runtime.observe_output(&[b'a'; 70_000], &store), None);
        assert!(runtime.output_window.len() <= super::DETECTION_BYTE_INTERVAL);
        assert_eq!(
            runtime.output_window.len(),
            runtime.output_window_lower.len()
        );

        // An armed remote attempt at an unrecognised prompt stays bounded too,
        // although every echoed keystroke runs a detection pass.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh web01\r");
        assert_eq!(runtime.observe_output(filler.as_bytes(), &store), None);
        assert_eq!(runtime.observe_output(b"[admin@web01 ~]$ ", &store), None);
        assert_eq!(runtime.observe_output(b"l", &store), None);
        assert!(runtime.pending_remote.is_some());
        assert_eq!(runtime.output_window, "[admin@web01 ~]$ l");
    }

    #[test]
    fn oversized_input_line_is_invalidated_until_newline() {
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(&vec![b'a'; 8192]);

        assert!(runtime.input_line.is_empty());
        assert!(!runtime.input_line_reliable);
        runtime.observe_input(b"\rssh router-a\r");
        assert!(runtime.input_line_reliable);
        assert_eq!(
            runtime
                .pending_remote
                .as_ref()
                .and_then(|attempt| attempt.target.as_deref()),
            Some("router-a")
        );
    }

    // getopt-style commands accept combined short flags (`-4p 2222`) and
    // attached values (`-p2222`); the close target must still be the host.
    #[test]
    fn combined_short_options_do_not_shift_the_remote_target() {
        for line in [
            "ssh -4p 2222 router-a\r",
            "ssh -vp 2222 router-a\r",
            "ssh -p2222 router-a\r",
            "ssh -4p2222 router-a\r",
            "ssh -46 router-a\r",
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(line.as_bytes());
            assert_eq!(
                runtime
                    .pending_remote
                    .as_ref()
                    .and_then(|attempt| attempt.target.as_deref()),
                Some("router-a"),
                "{line:?}"
            );
        }
    }

    // These commands never open an interactive session, so nothing would ever
    // close a frame pushed for them.
    #[test]
    fn non_interactive_remote_commands_do_not_leave_profile_frames() {
        let store = ProfileStore::builtin();
        for command in [
            "ssh backup01 uptime\r",
            "ssh backup01 -p 2222 uptime\r",
            "ssh -V\r",
            "ssh -G router-a\r",
            "ssh -fN -L 8080:localhost:80 jump\r",
            "ssh -O check router-a\r",
            "ssh -Q cipher\r",
            "ssh -T git@git.example.com\r",
            "screen -ls\r",
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(command.as_bytes());
            assert_eq!(runtime.pending_remote, None, "{command:?}");
            runtime.observe_output(b"some output\r\nuser@laptop:~$ ", &store);
            assert_eq!(runtime.stack_len(), 0, "{command:?} left a profile frame");
            runtime.observe_input(b"fw\r");
            assert_eq!(
                runtime.observe_output(b"fw\r\nFW-EDGE # ", &store),
                Some(names(&["generic", "fortinet"])),
                "{command:?}"
            );
            assert_eq!(
                runtime.observe_output(b"Connection to fw closed.\n", &store),
                Some(names(&["generic", "linux-unix"])),
                "{command:?}"
            );
        }
    }

    // A network device's own ssh takes keywords after the host, so a nested
    // jump typed there still opens a session that closes again.
    #[test]
    fn device_ssh_keywords_after_the_host_still_track_the_nested_session() {
        let store = ProfileStore::builtin();
        for (login, outer, jump, banner, nested, close) in [
            (
                &b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@mx1> "[..],
                "juniper",
                &b"ssh 192.0.2.1 routing-instance mgmt_junos\r"[..],
                &b"Cisco IOS Software, C3750E Software\r\ncore-sw#"[..],
                "cisco",
                &b"Connection to 192.0.2.1 closed.\r\nlab@mx1> "[..],
            ),
            (
                b"Cisco Nexus Operating System (NX-OS) Software\r\ncore-sw# ",
                "cisco",
                b"ssh admin@192.0.2.5 vrf management\r",
                b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@mx1> ",
                "juniper",
                b"Connection to 192.0.2.5 closed.\r\ncore-sw# ",
            ),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh outer\r");
            assert_eq!(
                runtime.observe_output(login, &store),
                Some(names(&["generic", outer]))
            );
            runtime.accept_transition();
            runtime.observe_input(jump);
            assert!(
                runtime.pending_remote.is_some(),
                "{:?}",
                String::from_utf8_lossy(jump)
            );
            assert_eq!(
                runtime.observe_output(banner, &store),
                Some(names(&["generic", nested]))
            );
            runtime.accept_transition();
            assert_eq!(runtime.stack_len(), 2);
            assert_eq!(
                runtime.observe_output(close, &store),
                Some(names(&["generic", outer]))
            );
            assert_eq!(runtime.stack_len(), 1);
        }
    }

    // OpenSSH parses options again after the host, and a forced tty keeps a
    // remote command interactive.
    #[test]
    fn interactive_ssh_commands_keep_their_close_target() {
        for line in [
            "ssh router-a -p 2222\r",
            "ssh router-a -l admin -o ServerAliveInterval=30\r",
            "ssh -t router-a ssh core-sw\r",
            "ssh router-a -tt ssh core-sw\r",
            "ssh -vt router-a show version\r",
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(line.as_bytes());
            assert_eq!(
                runtime
                    .pending_remote
                    .as_ref()
                    .and_then(|attempt| attempt.target.as_deref()),
                Some("router-a"),
                "{line:?}"
            );
        }

        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh -t jump ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        assert_eq!(
            runtime.observe_output(b"Connection to jump closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    #[test]
    fn split_close_marker_pops_remote_profile() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );

        assert_eq!(runtime.observe_output(b"Connection clo", &store), None);
        let changed = runtime.observe_output(b"sed\r\n", &store);

        assert_eq!(changed, Some(names(&["generic", "linux-unix"])));
        assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
    }

    // A read boundary can split a benign line right after a marker-shaped
    // prefix; only terminated lines may count as teardown markers.
    #[test]
    fn partial_trailing_line_is_not_a_close_marker() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );

        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed", &store),
            None
        );
        assert_eq!(
            runtime.observe_output(b" by administrator.\r\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));

        // The genuine marker still pops once its line is complete.
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    // Some devices end lines with a bare carriage return; a CR-terminated
    // marker is complete, and a CR-split benign line still is not.
    #[test]
    fn carriage_return_terminates_close_marker_lines() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\r", &store),
            Some(names(&["generic", "juniper"]))
        );

        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed", &store),
            None
        );
        assert_eq!(
            runtime.observe_output(b" by administrator.\r", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));

        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\r", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    #[test]
    fn unsolicited_close_marker_does_not_change_an_unarmed_profile() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.switch_to(names(&["generic", "juniper"]), None, false);

        let changed = runtime.observe_output(b"Connection to unrelated-host closed.\n", &store);

        assert_eq!(changed, None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 0);
    }

    // Only a teardown-shaped line should count as a close marker; benign output
    // that merely contains the words must not pop the profile.
    #[test]
    fn close_marker_requires_a_teardown_shaped_line() {
        assert!(super::contains_close_marker(
            "connection to 192.0.2.5 closed.\n"
        ));
        assert!(super::contains_close_marker(
            "connection closed by remote host\r\n"
        ));
        assert!(super::contains_close_marker("logout\n"));
        assert!(super::contains_close_marker(
            "shared connection to 192.0.2.5 closed.\r\n"
        ));
        assert!(super::contains_close_marker(
            "shared connection to 192.0.2.5 closed\n"
        ));
        // The shared form is the same marker as the plain one.
        assert_eq!(
            super::observed_close_markers("shared connection to 192.0.2.5 closed.\n"),
            super::observed_close_markers("connection to 192.0.2.5 closed.\n")
        );

        assert!(!super::contains_close_marker(
            "apr 01 connection to 192.0.2.5 closed and reopened\n"
        ));
        assert!(!super::contains_close_marker(
            "the connection closed flag is documented here\n"
        ));
        assert!(!super::contains_close_marker(
            "connection closed flag is false\n"
        ));
        assert!(!super::contains_close_marker(
            "apr 01 shared connection to 192.0.2.5 closed and reopened\n"
        ));
        assert!(!super::contains_close_marker(
            "shared connection to 192.0.2.5 closed and reopened\n"
        ));
        // OpenSSH's client prints no such line for a shared connection.
        assert!(!super::contains_close_marker(
            "shared connection to 192.0.2.5 closed by remote host.\n"
        ));
        // Text before the shared line, and text after its close that ends in
        // a second one: a host has no blank in it.
        assert!(!super::contains_close_marker(
            "note: shared connection to 192.0.2.5 closed.\n"
        ));
        assert!(!super::contains_close_marker(
            "shared connection to 192.0.2.5 closed. and reopened closed.\n"
        ));
        assert!(!super::contains_close_marker(
            "shared connection to 192.0.2.5 closed and reopened closed\n"
        ));
    }

    // Through a shared connection (OpenSSH's ControlMaster) the client prints
    // `Shared connection to X closed.` instead. For a device that prints no
    // `logout`, that line alone ends the connection, as the plain one does.
    #[test]
    fn a_shared_connection_s_close_line_pops_the_device_profile() {
        let store = ProfileStore::builtin();
        for close in [
            "Connection to 192.0.2.50 closed.",
            "Shared connection to 192.0.2.50 closed.",
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh 192.0.2.50\r");
            assert_eq!(
                runtime.observe_output(
                    b"Cisco IOS Software, C2960 Software (C2960-LANBASEK9-M), Version 15.0(2)SE11\r\nsw1#",
                    &store
                ),
                Some(names(&["generic", "cisco"])),
                "{close}"
            );
            runtime.accept_transition();
            runtime.observe_input(b"exit\r");
            assert_eq!(
                runtime.observe_output(
                    format!("exit\r\n{close}\r\nuser@laptop:~$ ").as_bytes(),
                    &store
                ),
                Some(names(&["generic", "linux-unix"])),
                "{close}"
            );
            assert_eq!(runtime.stack_len(), 0, "{close}");
        }
    }

    // The shared form names its host as the plain one does and ends a
    // connection under the same rules: a close naming another connection's
    // host is not this one's, an alias closes under its HostName while no
    // nested attempt was typed, and a failed nested attempt's close keeps
    // the parent.
    #[test]
    fn a_shared_connection_s_close_line_ends_the_connections_the_plain_line_does() {
        let store = ProfileStore::builtin();
        for prefix in ["Connection", "Shared connection"] {
            let close = |host: &str| format!("{prefix} to {host} closed.\n");
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh router-a\r");
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"])),
                "{prefix}"
            );
            runtime.accept_transition();
            runtime.observe_input(b"ssh rtr2\r");
            assert_eq!(
                runtime.observe_output(b"Cisco IOS Software\n", &store),
                Some(names(&["generic", "cisco"])),
                "{prefix}"
            );
            runtime.accept_transition();
            assert_eq!(runtime.stack_len(), 2, "{prefix}");

            // A close naming the parent's target is not the child's alias close.
            assert_eq!(
                runtime.observe_output(close("router-a").as_bytes(), &store),
                None,
                "{prefix}"
            );
            assert_eq!(runtime.stack_len(), 2, "{prefix}");
            assert_eq!(
                runtime.observe_output(close("192.0.2.2").as_bytes(), &store),
                Some(names(&["generic", "juniper"])),
                "{prefix}"
            );
            runtime.accept_transition();
            assert_eq!(runtime.stack_len(), 1, "{prefix}");
            // The parent saw a nested attempt, so only its own target closes it.
            assert_eq!(
                runtime.observe_output(close("192.0.2.1").as_bytes(), &store),
                None,
                "{prefix}"
            );
            assert_eq!(runtime.stack_len(), 1, "{prefix}");
            // A nested attempt that failed closes under its own name.
            runtime.observe_input(b"ssh missing-host\r");
            assert_eq!(
                runtime.observe_output(close("missing-host").as_bytes(), &store),
                None,
                "{prefix}"
            );
            assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
            assert_eq!(runtime.stack_len(), 1, "{prefix}");
            assert_eq!(
                runtime.observe_output(close("router-a").as_bytes(), &store),
                Some(names(&["generic", "linux-unix"])),
                "{prefix}"
            );
            assert_eq!(runtime.stack_len(), 0, "{prefix}");

            // With no connection open, a close changes nothing.
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.switch_to(names(&["generic", "juniper"]), None, false);
            assert_eq!(
                runtime.observe_output(close("unrelated-host").as_bytes(), &store),
                None,
                "{prefix}"
            );
            assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
            assert_eq!(runtime.stack_len(), 0, "{prefix}");
        }
    }

    #[test]
    fn remote_hint_promotes_fortinet_on_first_prompt() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh firewall-a\r");
        let changed = runtime.observe_output(b"FW-EDGE # ", &store);

        assert_eq!(changed, Some(names(&["generic", "fortinet"])));
        assert_eq!(runtime.active_profiles(), names(&["generic", "fortinet"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to firewall-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    #[test]
    fn local_shell_wrapper_command_promotes_fortinet_on_first_prompt() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"fw\r");
        let changed = runtime.observe_output(b"FW-EDGE # ", &store);

        assert_eq!(changed, Some(names(&["generic", "fortinet"])));
        assert_eq!(runtime.active_profiles(), names(&["generic", "fortinet"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to fw closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    #[test]
    fn promotes_all_builtin_remote_profiles_from_strong_banners() {
        let store = ProfileStore::builtin();

        for (sample, expected) in [
            (
                "--- JUNOS 22.4R3 Kernel 64-bit\n",
                names(&["generic", "juniper"]),
            ),
            (
                "Cisco Nexus Operating System (NX-OS) Software\n",
                names(&["generic", "cisco"]),
            ),
            (
                "Version: FortiGate-VM64 v7.4\n",
                names(&["generic", "fortinet"]),
            ),
            ("ArubaOS-CX Version 10.13\n", names(&["generic", "arubacx"])),
            (
                "Arista Networks EOS version 4.31\n",
                names(&["generic", "arista"]),
            ),
            ("PAN-OS 11.1\n", names(&["generic", "palo-alto"])),
            ("Versa Director 22.1\n", names(&["generic", "versa"])),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            assert_eq!(
                runtime.observe_output(sample.as_bytes(), &store),
                Some(expected)
            );
            assert_eq!(runtime.stack_len(), 1);
            assert_eq!(
                runtime.observe_output(b"Connection closed.\n", &store),
                Some(names(&["generic", "linux-unix"]))
            );
        }
    }

    #[test]
    fn weak_generic_output_does_not_downgrade_remote_profile() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "juniper"]));

        let changed = runtime.observe_output(b"show configuration | display set\n", &store);

        assert_eq!(changed, None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn active_remote_ignores_weak_command_output_from_other_profiles() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );

        let changed = runtime.observe_output(
            b"show interfaces descriptions\nshow ip route\nrouter ospf 1\ndiagnose debug flow\n",
            &store,
        );

        assert_eq!(changed, None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn active_remote_does_not_accumulate_multiple_specific_profiles() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\nlabuser@mx480>\n", &store,),
            Some(names(&["generic", "juniper"]))
        );

        for chunk in [
            b"labuser@mx480> show interfaces descriptions\nshow ip route\n".as_slice(),
            b"labuser@mx480> show interfaces descriptions\nshow ip route\n".as_slice(),
        ] {
            assert_eq!(runtime.observe_output(chunk, &store), None);
        }

        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn locked_remote_requires_remote_hint_before_prompt_based_switch() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "juniper"]));

        assert_eq!(runtime.observe_output(b"CoreSW#\n", &store), None);
        assert_eq!(runtime.observe_output(b"CoreSW#\n", &store), None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));

        runtime.observe_input(b"ssh core-sw\r");
        assert_eq!(runtime.observe_output(b"CoreSW#\n", &store), None);
        assert_eq!(
            runtime.observe_output(b"CoreSW#\n", &store),
            Some(names(&["generic", "cisco"]))
        );
    }

    // A prompt-only device prints its second prompt only after Enter, so
    // that keystroke must not drop the typed remote hint.
    #[test]
    fn nested_prompt_only_device_survives_the_enter_that_redraws_its_prompt() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh mx1\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 21.4R3.15 Kernel 64-bit\r\nlab@mx1> ", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh core-sw\r");
        assert_eq!(runtime.observe_output(b"\r\ncore-sw#", &store), None);
        runtime.observe_input(b"\r");
        assert_eq!(
            runtime.observe_output(b"\r\ncore-sw#", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(
            runtime.observe_output(b"Connection to core-sw closed.\r\n", &store),
            Some(names(&["generic", "juniper"]))
        );
    }

    #[test]
    fn password_line_keeps_the_ssh_close_target() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh mx1\r");
        assert_eq!(
            runtime.observe_output(b"lab@mx1's password: ", &store),
            None
        );
        runtime.observe_input(b"hunter2\r");
        assert_eq!(
            runtime.observe_output(
                b"\r\n--- JUNOS 21.4R3.15 Kernel 64-bit\r\nlab@mx1> ",
                &store
            ),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(
            runtime
                .stack
                .last()
                .and_then(|frame| frame.target.as_deref()),
            Some("mx1")
        );

        // An attempt that no output resolves expires after a few lines.
        runtime.observe_input(b"ssh core-sw\r");
        for line in [
            &b"show clock\r"[..],
            b"exit\r",
            b"show version\r",
            b"show route\r",
        ] {
            runtime.observe_input(line);
            assert!(runtime.pending_remote.is_some());
        }
        runtime.observe_input(b"show arp\r");
        assert_eq!(runtime.pending_remote, None, "a stale attempt must expire");

        assert_eq!(
            runtime.observe_output(b"Connection to core-sw closed.\r\nlab@mx1> ", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(
            runtime.observe_output(b"exit\r\n\r\nConnection to mx1 closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    // Compiler arrows, `C#` and `word # comment` lines look like vendor
    // prompts, but one such line of local output must not switch the shell.
    #[test]
    fn single_prompt_shaped_local_lines_do_not_switch_local_baseline() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        for chunk in [
            &b"user@host:~$ "[..],
            b"cargo build\r\nwarning: unused variable: `x`\r\n  --> src/main.rs:3:9\r\n",
            b"user@host:~$ ",
            b"echo 'C# rocks'\r\nC# rocks\r\n",
            b"user@host:~$ ",
            b"printf 'C# rocks\\ndone\\n'\r\nC# rocks\r\n",
            b"done\r\n",
            b"user@host:~$ ",
            b"cat build.sh\r\nfor target in a b; do\r\n  make \"$target\"\r\ndone # build every target\r\n",
            b"user@host:~$ ",
        ] {
            assert_eq!(
                runtime.observe_output(chunk, &store),
                None,
                "{:?}",
                String::from_utf8_lossy(chunk)
            );
        }
        assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
        assert_eq!(runtime.stack_len(), 0);

        // A Fortinet prompt waiting for input still switches on first sight.
        runtime.observe_input(b"fw\r");
        assert_eq!(
            runtime.observe_output(b"fw\r\nFW-EDGE # ", &store),
            Some(names(&["generic", "fortinet"]))
        );
    }

    // `sftp> ` and `mysql> ` have the shape of a device prompt. Started by
    // name from the local shell, the client is known, and its prompt is its
    // own: the local shell used to become a Cisco session and stay one.
    #[test]
    fn local_sftp_and_mysql_prompts_are_not_device_prompts() {
        let store = ProfileStore::builtin();
        for (launch, banner, prompt, command, leave) in [
            ("sftp host", "Connected to host.", "sftp> ", "ls", "bye"),
            (
                "mysql -u root",
                "Welcome to the MySQL monitor.  Commands end with ; or \\g.",
                "mysql> ",
                "show databases;",
                "quit",
            ),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            assert_eq!(runtime.observe_output(b"user@laptop:~$ ", &store), None);
            runtime.observe_input(format!("{launch}\r").as_bytes());
            assert_eq!(
                runtime.observe_output(
                    format!("{launch}\r\n{banner}\r\n{prompt}").as_bytes(),
                    &store
                ),
                None,
                "{launch}"
            );
            for _ in 0..2 {
                runtime.observe_input(format!("{command}\r").as_bytes());
                assert_eq!(
                    runtime.observe_output(
                        format!("{command}\r\nfirst  second\r\n{prompt}").as_bytes(),
                        &store
                    ),
                    None,
                    "{launch}"
                );
            }
            assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
            assert_eq!(runtime.stack_len(), 0, "{launch}");

            runtime.observe_input(format!("{leave}\r").as_bytes());
            assert_eq!(
                runtime.observe_output(format!("{leave}\r\nuser@laptop:~$ ").as_bytes(), &store),
                None,
                "{launch}"
            );
            assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
            assert_eq!(runtime.stack_len(), 0, "{launch}");
            assert_eq!(runtime.local_client, None, "{launch}");

            // The local shell still finds a device behind a wrapper command.
            runtime.observe_input(b"fw\r");
            assert_eq!(
                runtime.observe_output(b"fw\r\nFW-EDGE # ", &store),
                Some(names(&["generic", "fortinet"])),
                "{launch}"
            );
        }
    }

    // The same prompt from a device still counts: a host named like the
    // client and reached with a typed ssh, and any other prompt while the
    // client is remembered.
    #[test]
    fn a_remembered_local_client_hides_only_its_own_prompt() {
        let store = ProfileStore::builtin();

        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh mysql\r");
        assert_eq!(runtime.local_client, None);
        assert_eq!(runtime.observe_output(b"\r\nmysql> ", &store), None);
        runtime.observe_input(b"\r");
        assert_eq!(
            runtime.observe_output(b"\r\nmysql> ", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(b"exit\r\nConnection to mysql closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );

        // A local prompt the profile does not recognize never ends the
        // client, so it is still remembered when a device is reached.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"mysql\r");
        assert_eq!(
            runtime.observe_output(
                b"mysql\r\nERROR 2002 (HY000): Can't connect to local MySQL server\r\n\xe2\x9d\xaf ",
                &store
            ),
            None
        );
        assert_eq!(runtime.local_client, Some(super::LocalClient::Mysql));
        runtime.observe_input(b"sw\r");
        assert_eq!(runtime.observe_output(b"sw\r\nsw1#", &store), None);
        runtime.observe_input(b"show clock\r");
        assert_eq!(
            runtime.observe_output(b"show clock\r\n12:00:00.000 UTC\r\nsw1#", &store),
            Some(names(&["generic", "cisco"]))
        );
        assert_eq!(
            runtime.local_client, None,
            "a new connection ends the client"
        );
    }

    #[test]
    fn a_local_client_is_remembered_only_from_its_own_name_at_the_local_shell() {
        let store = ProfileStore::builtin();
        for (line, client) in [
            ("sftp host", Some(super::LocalClient::Sftp)),
            ("  sftp -P 2222 user@host", Some(super::LocalClient::Sftp)),
            ("mysql", Some(super::LocalClient::Mysql)),
            ("sudo mysql", None),
            ("mysqldump db", None),
            ("man sftp", None),
            ("SFTP host", None),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(format!("{line}\r").as_bytes());
            assert_eq!(runtime.local_client, client, "{line:?}");
        }

        // An edited line is not known, and a typed ssh is a connection.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"sft\tp host\r");
        assert_eq!(runtime.local_client, None);
        runtime.observe_input(b"mysql\r");
        runtime.observe_input(b"ssh sw1\r");
        assert_eq!(runtime.local_client, None);

        // Inside a connection the shell is not the local one.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\r\nuser@router-a> ", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"mysql\r");
        assert_eq!(runtime.local_client, None);
    }

    // Neighbor tables (LLDP/CDP) print other vendors' banners as command
    // output once a banner-identified device is at its prompt.
    #[test]
    fn locked_remote_ignores_vendor_strong_signals_in_neighbor_output() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh mx1\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.observe_output(b"lab@mx1> ", &store), None);
        runtime.observe_input(b"show lldp neighbors interface ge-0/0/0\r");
        assert_eq!(
            runtime.observe_output(
                b"show lldp neighbors interface ge-0/0/0\r\nSystem Description : Cisco IOS Software, C3750E Software (C3750E-UNIVERSALK9-M), Version 15.0(2)SE11\r\n\r\nlab@mx1> ",
                &store
            ),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(
            runtime.observe_output(b"Connection to mx1 closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    #[test]
    fn locked_remote_with_banner_and_prompt_in_one_read_ignores_neighbor_output() {
        let store = ProfileStore::builtin();
        for (neighbor, profile) in [
            (
                &b"System Description: \r\nJuniper Networks, Inc. mx480 internet router, kernel JUNOS 18.4R1-S5\r\ncore-sw1#"[..],
                "juniper",
            ),
            (b"Gi1/0/2  up  up  ubuntu-build01 eth0\r\ncore-sw1#", "linux-unix"),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh core-sw1\r");
            assert_eq!(
                runtime.observe_output(
                    b"Cisco Nexus Operating System (NX-OS) Software\r\ncore-sw1# ",
                    &store
                ),
                Some(names(&["generic", "cisco"]))
            );
            runtime.accept_transition();
            runtime.observe_input(b"show lldp neighbors detail\r");
            assert_eq!(
                runtime.observe_output(neighbor, &store),
                None,
                "{profile} neighbor output switched the profile"
            );
            assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
            assert_eq!(runtime.stack_len(), 1);

            // A typed remote command still lets the next banner switch.
            runtime.observe_input(b"ssh mx1\r");
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"]))
            );
            assert_eq!(runtime.stack_len(), 2);
        }
    }

    // A prompt alone cannot tell apart vendors that share a prompt shape, so
    // `show version` output may still refine a prompt-detected profile.
    #[test]
    fn prompt_detected_remote_still_refines_from_show_version() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh lab-aruba-01\r");
        assert_eq!(runtime.observe_output(b"\r\nLAB-ARUBA-01# ", &store), None);
        runtime.observe_input(b"\r");
        assert_eq!(
            runtime.observe_output(b"\r\nLAB-ARUBA-01# ", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"show version\r");
        assert_eq!(
            runtime.observe_output(
                b"show version\r\nArubaOS-CX 10.13.1000\r\nLAB-ARUBA-01# ",
                &store
            ),
            Some(names(&["generic", "arubacx"]))
        );
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn command_output_words_do_not_arm_remote_candidate() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "cisco"]));

        assert_eq!(runtime.observe_output(b"cu\n", &store), None);
        assert_eq!(runtime.observe_output(b"FW-EDGE #\n", &store), None);
        assert_eq!(runtime.observe_output(b"FW-EDGE #\n", &store), None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
    }

    #[test]
    fn active_cisco_ignores_fortinet_words_in_interface_descriptions() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "cisco"]));

        let changed = runtime.observe_output(
            b"Eth1/46       eth  40G     [VPC37] FortiGate firewall uplink Eth1/49\n",
            &store,
        );

        assert_eq!(changed, None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
    }

    #[test]
    fn nested_remote_close_pops_to_previous_profile() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.observe_input(b"ssh core-sw\r");
        assert_eq!(
            runtime.observe_output(b"Cisco Nexus Operating System (NX-OS) Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );

        assert_eq!(
            runtime.observe_output(b"Connection to core-sw closed.\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    // Leaving two nested connections at once puts both teardown lines in one
    // read. The first one popped its connection and the second was dropped.
    #[test]
    fn two_nested_closes_in_one_read_unwind_both_connections() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.observe_input(b"ssh core-sw\r");
        assert_eq!(
            runtime.observe_output(b"Cisco Nexus Operating System (NX-OS) Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );

        assert_eq!(
            runtime.observe_output(
                b"Connection to core-sw closed.\r\nConnection to router-a closed.\r\nuser@laptop:~$ ",
                &store
            ),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // A profile file may not set runtime metadata, so a profiles.d profile
    // that took a built-in's name, to change its colors, lost that vendor's
    // dynamic detection with no way to get it back.
    #[test]
    fn a_user_profile_that_shadows_a_builtin_keeps_its_dynamic_detection() {
        let mut store = ProfileStore::builtin();
        assert!(
            store
                .try_insert_user_profile(
                    "cisco".to_string(),
                    vec!["generic".to_string()],
                    Vec::new(),
                    Vec::new(),
                )
                .expect("metadata within limits"),
            "the user profile shadows the built-in"
        );

        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh core-sw\r");
        assert_eq!(
            runtime.observe_output(b"Cisco Nexus Operating System (NX-OS) Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
    }

    // One ssh exit prints two lines, `logout` and the close. With an alias
    // the close names the host, not what was typed, so `logout` is what ends
    // the inner connection; the close line must not go on to end the outer.
    #[test]
    fn one_teardown_of_two_lines_ends_one_connection() {
        let store = ProfileStore::builtin();
        for close in [
            "Connection to core-sw closed.",
            "Connection to 192.0.2.9 closed.",
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh router-a\r");
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"]))
            );
            runtime.observe_input(b"ssh core-sw\r");
            assert_eq!(
                runtime.observe_output(b"Cisco Nexus Operating System (NX-OS) Software\n", &store),
                Some(names(&["generic", "cisco"]))
            );

            assert_eq!(
                runtime.observe_output(format!("logout\r\n{close}\r\n").as_bytes(), &store),
                Some(names(&["generic", "juniper"])),
                "{close}"
            );
            assert_eq!(runtime.stack_len(), 1, "{close}");
        }
    }

    // The close line after `logout` belongs to the same exit, also when the
    // host it names is the one the outer connection went to.
    #[test]
    fn a_close_line_after_logout_does_not_end_the_outer_connection_it_names() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        // An alias for the same router, typed on it.
        runtime.observe_input(b"ssh alias-a\r");
        runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);
        assert_eq!(runtime.stack_len(), 2);

        runtime.observe_output(b"logout\r\nConnection to router-a closed.\r\n", &store);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
    }

    // A banner in the read of a `logout` is not used; in a later read it is.
    #[test]
    fn a_banner_in_the_read_of_a_logout_counts_only_when_it_arrives_again() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let bytes = b"logout\r\nCisco IOS Software\r\ncab@sw1> ";
        let run = |reads: &[&[u8]]| later_read_states(&mut initial.clone(), &store, reads);

        assert_eq!(run(&[bytes]), ["1:juniper"]);
        for cut in 0..=bytes.len() {
            // Only a cut at the end of the `logout` line puts the whole
            // banner in a later read.
            let expected = if cut == 7 || cut == 8 {
                "1:cisco"
            } else {
                "1:juniper"
            };
            let states = run(&[&bytes[..cut], &bytes[cut..]]);
            assert_eq!(states[1], expected, "cut at byte {cut}");
        }
        assert_eq!(
            run(&[bytes, b"\r\nCisco IOS Software\r\n"]),
            ["1:juniper", "1:cisco"]
        );
    }

    // A banner in the read of a close line is not used; in a later read it is.
    #[test]
    fn a_banner_in_the_read_of_a_close_line_counts_only_when_it_arrives_again() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw2");
        let bytes = b"Connection to sw2 closed.\r\nCisco IOS Software\r\ncab@sw1> ";
        let run = |reads: &[&[u8]]| later_read_states(&mut initial.clone(), &store, reads);

        assert_eq!(run(&[bytes]), ["1:juniper"]);
        for cut in 0..=bytes.len() {
            let expected = if cut == 26 || cut == 27 {
                "1:cisco"
            } else {
                "1:juniper"
            };
            let states = run(&[&bytes[..cut], &bytes[cut..]]);
            assert_eq!(states[1], expected, "cut at byte {cut}");
        }
    }

    // A close line a read after its `logout` ends nothing; output after counts.
    #[test]
    fn a_banner_after_the_close_line_of_an_earlier_logout_counts_however_it_is_cut() {
        let store = ProfileStore::builtin();
        let mut initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        assert_eq!(
            later_read_states(&mut initial, &store, &[b"logout\r\n"]),
            ["1:juniper"]
        );
        let bytes = b"Connection to sw1 closed.\r\nCisco IOS Software\r\ncab@sw1> ";
        let run = |reads: &[&[u8]]| later_read_states(&mut initial.clone(), &store, reads);

        assert_eq!(run(&[bytes]), ["1:cisco"]);
        for cut in 0..=bytes.len() {
            let states = run(&[&bytes[..cut], &bytes[cut..]]);
            assert_eq!(states[1], "1:cisco", "cut at byte {cut}");
        }
    }

    // Review find 5a (reviewer's probe rows N9 and N8): an exit line followed
    // in the same read by more than 256 bytes of complete lines is not seen.
    // The expected values are the same bytes with a read boundary right
    // after the exit line, which main already ends at the laptop.
    const LONG_GOODBYE: &str = "Goodbye. Your session has been logged.\r\n";

    #[test]
    fn a_logout_followed_by_a_long_message_in_its_read_still_ends_its_connection() {
        let store = ProfileStore::builtin();
        let exit = format!(
            "logout\r\n{}Connection to router-a closed.\r\n",
            LONG_GOODBYE.repeat(8)
        );
        let leave_both = |reads: &[&[u8]]| {
            let mut runtime = juniper_in_juniper(&store, "ssh router-a", "ssh alias-a");
            for read in reads {
                runtime.observe_output(read, &store);
            }
            runtime.observe_output(
                b"logout\r\nConnection to router-a closed.\r\nuser@laptop:~$ ",
                &store,
            );
            (runtime.stack_len(), runtime.active_profiles())
        };

        let split = leave_both(&[b"logout\r\n", &exit.as_bytes()[8..]]);
        assert_eq!(split, (0, names(&["generic", "linux-unix"])));
        // Today: the first `logout` is not seen, the close line names the
        // outer host, and the laptop is left in the Junos colors.
        assert_eq!(leave_both(&[exit.as_bytes()]), split);
    }

    #[test]
    fn a_close_line_followed_by_long_local_output_in_its_read_still_ends_its_connection() {
        let store = ProfileStore::builtin();
        let exit = format!(
            "Connection to sw1 closed.\r\n{}user@laptop:~$ ",
            LONG_GOODBYE.repeat(8)
        );
        let leave = |reads: &[&[u8]]| {
            let mut runtime = one_juniper_frame(&store, "ssh sw1");
            for read in reads {
                runtime.observe_output(read, &store);
            }
            (runtime.stack_len(), runtime.active_profiles())
        };

        let close_end = "Connection to sw1 closed.\r\n".len();
        let split = leave(&[&exit.as_bytes()[..close_end], &exit.as_bytes()[close_end..]]);
        assert_eq!(split, (0, names(&["generic", "linux-unix"])));
        assert_eq!(leave(&[exit.as_bytes()]), split);
    }

    // The same result wherever the reads of a quiet exit are cut.
    #[test]
    fn a_logout_before_a_long_message_ends_its_connection_however_it_is_cut() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let exit = format!("logout\r\n{}user@laptop:~$ ", LONG_GOODBYE.repeat(8));
        let bytes = exit.as_bytes();
        for cut in 0..=bytes.len() {
            let reads = [&bytes[..cut], &bytes[cut..]];
            let states = later_read_states(&mut initial.clone(), &store, &reads);
            assert_eq!(states[1], "0:linux-unix", "cut at byte {cut}");
        }
    }

    // Each kind of close line, followed by 320 bytes in its read.
    #[test]
    fn every_close_line_ends_its_connection_before_long_output_in_its_read() {
        let store = ProfileStore::builtin();
        for (command, marker) in [
            ("ssh router", "Connection to router closed."),
            ("ssh router", "logout"),
            ("mosh router", "Connection closed."),
            ("telnet router", "Connection closed by foreign host."),
            ("screen /dev/ttyUSB0", "[screen is terminating]"),
            ("cu -l /dev/ttyUSB0", "Disconnected."),
            ("minicom router", "Leaving Minicom.."),
            ("picocom /dev/ttyUSB0", "Terminating..."),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(format!("{command}\r").as_bytes());
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"]))
            );
            let read = format!("{marker}\r\n{}user@laptop:~$ ", LONG_GOODBYE.repeat(8));
            assert_eq!(
                runtime.observe_output(read.as_bytes(), &store),
                Some(names(&["generic", "linux-unix"])),
                "{command} did not unwind on {marker:?}"
            );
            assert_eq!(runtime.stack_len(), 0);
        }
    }

    // A close line counts up to 256 bytes with its line end, in any place.
    #[test]
    fn a_close_line_of_at_most_256_bytes_ends_its_connection_in_a_long_read() {
        let store = ProfileStore::builtin();
        let close = "Connection to sw1 closed.";
        for (width, expected) in [(254, "0:linux-unix"), (255, "1:juniper")] {
            let read = format!("{close:>width$}\r\n{}", LONG_GOODBYE.repeat(8));
            let mut runtime = one_juniper_frame(&store, "ssh sw1");
            let states = later_read_states(&mut runtime, &store, &[read.as_bytes()]);
            assert_eq!(states, [expected], "{width} bytes before the line end");
        }
    }

    // A known limit: a saved log with a `logout` line ends the colors.
    #[test]
    fn a_logout_line_early_in_a_long_read_of_device_output_ends_its_connection() {
        let store = ProfileStore::builtin();
        let line = "Dec  6 14:05:01 sw1 mgd[4001]: UI_CMDLINE_READ_LINE: user lab ok\r\n";
        let log = format!("logout\r\n{}lab@sw1> ", line.repeat(60));
        let mut runtime = one_juniper_frame(&store, "ssh sw1");
        let states = later_read_states(&mut runtime, &store, &[log.as_bytes()]);
        assert_eq!(states, ["0:linux-unix"]);
    }

    /// Shell history shown on a Junos device: the lines look like another
    /// system's output, so the detection pass does not keep `  717 `.
    fn history_cut_before_logout() -> String {
        let mut history = String::from("\r\n");
        for number in 680..717 {
            let command = ["ls -la", "cd /var/log", "sudo -i", "grep -r bgp ."][number % 4];
            history.push_str(&format!("  {number}  {command}\r\n"));
        }
        history.push_str("  717 ");
        history
    }

    #[test]
    fn a_line_cut_before_its_last_word_is_no_logout_in_a_long_read() {
        let store = ProfileStore::builtin();
        let rest = format!(
            " logout\r\n{}user@jump:~$ ",
            "  718  vi notes.txt\r\n".repeat(20)
        );
        let mut runtime = one_juniper_frame(&store, "ssh jump");
        let history = history_cut_before_logout();
        let states =
            later_read_states(&mut runtime, &store, &[history.as_bytes(), rest.as_bytes()]);
        // The physical line is `  717  logout`, which is no close line.
        assert_eq!(states, ["1:juniper", "1:juniper"]);
    }

    #[test]
    fn a_line_cut_before_its_last_word_is_no_logout_in_a_short_read() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh jump");
        let history = history_cut_before_logout();
        let reads: [&[u8]; 2] = [history.as_bytes(), b" logout\r\nuser@jump:~$ "];
        let states = later_read_states(&mut runtime, &store, &reads);
        assert_eq!(states, ["1:juniper", "1:juniper"]);
    }

    // Only the end of the cut line is ordinary; the next line is read as usual.
    #[test]
    fn a_logout_after_the_end_of_a_cut_line_ends_its_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh jump");
        let history = history_cut_before_logout();
        let reads: [&[u8]; 3] = [
            history.as_bytes(),
            b" vi notes.txt\r\n",
            b"logout\r\nuser@laptop:~$ ",
        ];
        let states = later_read_states(&mut runtime, &store, &reads);
        assert_eq!(states, ["1:juniper", "1:juniper", "0:linux-unix"]);
    }

    // Reads without a line end leave the line cut: `  717  logout` again.
    #[test]
    fn a_line_cut_before_its_last_word_is_no_logout_across_reads() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh jump");
        let history = history_cut_before_logout();
        let reads: [&[u8]; 3] = [history.as_bytes(), b" lo", b"gout\r\nuser@jump:~$ "];
        let states = later_read_states(&mut runtime, &store, &reads);
        assert_eq!(states, ["1:juniper", "1:juniper", "1:juniper"]);
    }

    // Blanks before a `logout` are an indented `logout`.
    #[test]
    fn a_logout_after_a_cut_line_of_blanks_ends_its_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh jump");
        let history = history_cut_before_logout().replace("  717 ", "    ");
        let reads: [&[u8]; 2] = [history.as_bytes(), b"logout\r\nuser@laptop:~$ "];
        let states = later_read_states(&mut runtime, &store, &reads);
        assert_eq!(states, ["1:juniper", "0:linux-unix"]);
    }

    // A prompt is a whole line before what is written after it.
    #[test]
    fn a_close_line_after_a_prompt_that_a_long_read_left_ends_its_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh jump");
        let history = history_cut_before_logout().replace("  717 ", "lab@jump> ");
        let reads: [&[u8]; 2] = [
            history.as_bytes(),
            b"Connection to jump closed.\r\nuser@laptop:~$ ",
        ];
        let states = later_read_states(&mut runtime, &store, &reads);
        assert_eq!(states, ["1:juniper", "0:linux-unix"]);
    }

    /// `outer` typed at the local shell and `inner` typed on the device it
    /// opened, each answered by a Junos banner: two nested connections.
    fn juniper_in_juniper(store: &ProfileStore, outer: &str, inner: &str) -> ProfileRuntime {
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(format!("{outer}\r").as_bytes());
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(format!("{inner}\r").as_bytes());
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", store),
            None
        );
        assert_eq!(runtime.stack_len(), 2);
        runtime
    }

    #[test]
    fn a_tracked_ordinary_banner_continuation_remains_profile_evidence() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let run = |reads: &[&[u8]]| {
            let mut runtime = initial.clone();
            runtime.observe_output(b"logout\r\n", &store);
            for read in reads {
                runtime.observe_output(read, &store);
            }
            assert_eq!(runtime.stack_len(), 1);
            assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
        };

        run(&[b"Cisco IOS Software\r\n"]);
        run(&[b"Cisco IOS Sof", b"tware\r\n"]);
    }

    #[test]
    fn an_overlong_close_candidate_remains_profile_evidence() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let line = format!("Connection to {} Cisco IOS Software\r\n", "x".repeat(260));
        let cut = "Connection to xx".len();
        let run = |reads: &[&[u8]]| {
            let mut runtime = initial.clone();
            runtime.observe_output(b"logout\r\n", &store);
            for read in reads {
                runtime.observe_output(read, &store);
            }
            assert_eq!(runtime.stack_len(), 1);
            assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
        };

        run(&[line.as_bytes()]);
        run(&[&line.as_bytes()[..cut], &line.as_bytes()[cut..]]);
    }

    fn assert_evidence_line_matches_one_read_at_every_cut(
        store: &ProfileStore,
        initial: &ProfileRuntime,
        case: &str,
        line: &[u8],
        last_cut: usize,
    ) {
        let run = |reads: &[&[u8]]| {
            let mut runtime = initial.clone();
            runtime.observe_output(b"logout\r\n", store);
            for read in reads {
                runtime.observe_output(read, store);
            }
            (
                runtime.stack_len(),
                runtime.active_profiles(),
                runtime.output_window.clone(),
                runtime.output_window_lower.clone(),
                runtime.last_output_line.clone(),
            )
        };
        let whole = run(&[line]);
        assert_eq!(whole.0, 1, "{case}, whole read");
        assert_eq!(whole.1, names(&["generic", "cisco"]), "{case}, whole read");

        for cut in 0..=last_cut {
            let split = run(&[&line[..cut], &line[cut..]]);
            assert_eq!(split.0, 1, "{case}, cut at byte {cut}");
            assert_eq!(
                split.1,
                names(&["generic", "cisco"]),
                "{case}, cut at byte {cut}"
            );
            assert_eq!(split, whole, "{case}, cut at byte {cut}");
        }
    }

    #[test]
    fn profile_evidence_matches_one_read_at_every_cut() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let ordinary_candidate = b"Connection to sw1 Cisco IOS Software\r\n";
        let blank_prefix = b"  Cisco IOS Software\r\n";
        let overlong = format!("Connection to {} Cisco IOS Software\r\n", "x".repeat(260));

        for (case, line) in [
            ("banner", b"Cisco IOS Software\r\n".as_slice()),
            ("ordinary candidate", ordinary_candidate.as_slice()),
            ("blank prefix", blank_prefix.as_slice()),
        ] {
            assert_evidence_line_matches_one_read_at_every_cut(
                &store,
                &initial,
                case,
                line,
                line.len(),
            );
        }
        assert_evidence_line_matches_one_read_at_every_cut(
            &store,
            &initial,
            "overlong candidate",
            overlong.as_bytes(),
            overlong.len().min(300),
        );
    }

    fn observe_later_read_parts(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        reads: &[&[u8]],
    ) {
        for read in reads {
            if runtime.observe_output(read, store).is_some() {
                runtime.accept_transition();
            }
        }
    }

    fn assert_one_cisco_frame(runtime: &ProfileRuntime) {
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "cisco"]));
    }

    #[test]
    fn later_read_whole_banner_after_exit_blanks_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[b"logout\r\n  ", b"Cisco IOS Software\r\n"],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_split_banner_after_exit_blanks_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[b"logout\r\n  ", b"Ci", b"sco IOS Software\r\n"],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_split_banner_after_exit_text_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[b"logout\r\nla", b"b@sw1> Cisco IOS Sof", b"tware\r\n"],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_split_banner_after_overlong_exit_text_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let exit_read = format!("logout\r\n{}", "x".repeat(260));

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[exit_read.as_bytes(), b"C", b"isco IOS Software\r\n"],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_split_banner_after_close_read_text_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                b"Connection to sw1 closed.\r\nlab",
                b"@sw1> Cisco ",
                b"IOS Software\r\n",
            ],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_split_banner_after_input_and_exit_blanks_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(&mut runtime, &store, &[b"logout\r\n  "]);
        runtime.observe_input(b"x");
        observe_later_read_parts(&mut runtime, &store, &[b"Ci", b"sco IOS Software\r\n"]);

        assert_one_cisco_frame(&runtime);
    }

    // A line held in the exit read and released by a later fragment leaves
    // its exit-read bytes out of the evidence; every later byte stays.
    #[test]
    fn later_read_fragment_releases_a_held_line_without_its_exit_read_bytes() {
        let store = ProfileStore::builtin();
        for (reads, profile) in [
            (["logout\r\nC", "i", "sco IOS Software\r\n"], "juniper"),
            (["logout\r\n  C", "i", "sco IOS Software\r\n"], "juniper"),
            (["logout\r\n  ", "Ci", "sco IOS Software\r\n"], "cisco"),
        ] {
            let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
            let parts: Vec<&[u8]> = reads.iter().map(|read| read.as_bytes()).collect();
            observe_later_read_parts(&mut runtime, &store, &parts);

            assert_eq!(runtime.stack_len(), 1, "{reads:?}");
            assert_eq!(
                runtime.active_profiles(),
                names(&["generic", profile]),
                "{reads:?}"
            );
        }
    }

    #[test]
    fn later_read_banner_before_owed_telnet_close_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                b"logout\r\n",
                b"Cisco IOS Software\r\nConnection closed by foreign host.\r\n",
            ],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_banner_after_a_held_prefix_and_before_owed_close_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let output = concat!(
            "logout\r\n",
            "Cisco IOS Software\r\n",
            "Cisco IOS Software\r\n",
            "Connection closed by foreign host.\r\n"
        );

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[&output.as_bytes()[..9], &output.as_bytes()[9..]],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_banner_after_owed_close_begun_with_logout_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                b"logout\r\nConnection t",
                b"o sw1 closed.\r\nCisco IOS Software\r\n",
            ],
        );

        assert_one_cisco_frame(&runtime);
    }

    #[test]
    fn later_read_banner_between_owed_and_later_telnet_closes_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                b"logout\r\n",
                b"Connection closed by foreign host.\r\nCisco IOS Software\r\n",
            ],
        );
        assert_one_cisco_frame(&runtime);

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[b"Connection closed by foreign host.\r\n"],
        );
        assert_one_cisco_frame(&runtime);
    }

    // 260 `x` and a banner on one physical line are no banner, as in one
    // read. Main ends on cisco only because the detection of its second read
    // clears the window, the `x` with it.
    #[test]
    fn later_read_overlong_line_ending_in_a_banner_is_no_banner() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let output = format!(
            "Connection to sw1 closed.\r\nCisco IOS Software\r\n{}Cisco IOS Software\r\n",
            "x".repeat(260)
        );

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                &output.as_bytes()[..29],
                &output.as_bytes()[29..307],
                &output.as_bytes()[307..],
            ],
        );

        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    // The two `logout` lines end both connections. The close line in the
    // later read ends nothing, and the banner before it opens a frame at the
    // local shell. Main ends one connection for the two `logout` lines, then
    // pops the other on the close line and drops the rest of its read.
    #[test]
    fn later_read_banner_before_an_owed_close_opens_a_frame_after_two_logouts() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let output = concat!(
            "logout\r\n",
            "logout\r\n",
            "Cisco IOS Software\r\n",
            "Connection to sw1 closed.\r\n"
        );

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                &output.as_bytes()[..1],
                &output.as_bytes()[1..16],
                &output.as_bytes()[16..],
            ],
        );

        assert_one_cisco_frame(&runtime);
    }

    // The two `logout` lines end both connections, and the `lab` that shares
    // their read is no evidence. What the later reads bring opens no frame,
    // as in one read. Main ends one connection and stays on juniper.
    #[test]
    fn later_read_prompts_after_two_logouts_open_no_frame() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let output = concat!("logout\r\n", "logout\r\n", "lab@sw1> ", "lab@sw1> ");

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                &output.as_bytes()[..19],
                &output.as_bytes()[19..25],
                &output.as_bytes()[25..],
            ],
        );

        assert_eq!(runtime.stack_len(), 0);
        assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
    }

    // The two close lines end both connections, and the `lab@` that shares
    // their read is no evidence. The later reads then begin with `sw1> `,
    // which reads as an IOS user prompt, so this Junos prompt opens a Cisco
    // frame at the local shell, as on main.
    #[test]
    fn later_read_prompt_excludes_the_exit_prefix_before_more_evidence() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let output = concat!(
            "Connection to sw1 closed.\r\n",
            "Connection to sw1 closed.\r\n",
            "lab@sw1> ",
            "lab@sw1> "
        );

        observe_later_read_parts(
            &mut runtime,
            &store,
            &[
                &output.as_bytes()[..58],
                &output.as_bytes()[58..63],
                &output.as_bytes()[63..],
            ],
        );

        assert_one_cisco_frame(&runtime);
    }

    // Bytes after the exit in the same read are no evidence, so a prompt
    // there is no first sighting either: at the local shell a frame opens on
    // two prompts that later reads bring, as on main and in one read.
    #[test]
    fn a_prompt_in_the_exit_read_is_no_sighting_for_a_later_read() {
        let store = ProfileStore::builtin();
        let one_frame = one_juniper_frame(&store, "ssh sw1");
        let two_frames = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let mut typed_exit = one_frame.clone();
        typed_exit.observe_input(b"exit\r");
        let two_logouts = b"logout\r\nlogout\r\nlab@sw1> lab@sw1> ";

        // Two prompts wholly in later reads still open the frame.
        let mut runtime = one_frame.clone();
        assert_eq!(
            later_read_states(
                &mut runtime,
                &store,
                &[b"logout\r\n", b"lab@sw1> ", b"lab@sw1> "]
            ),
            ["0:linux-unix", "0:linux-unix", "1:juniper"]
        );
        // Main ends one connection on two `logout` lines and stays on
        // juniper, so the two `-:LLPP` cuts below compare with one read.
        let mut runtime = two_frames.clone();
        assert_eq!(
            later_read_states(&mut runtime, &store, &[two_logouts]),
            ["0:linux-unix"]
        );

        let cases: [(&str, &ProfileRuntime, &[&[u8]]); 5] = [
            (
                "one frame, -:LPP@16",
                &one_frame,
                &[&b"logout\r\nlab@sw1>"[..], b" lab@sw1> "],
            ),
            (
                "two frames, -:CCPP@63",
                &two_frames,
                &[
                    &b"Connection to sw1 closed.\r\nConnection to sw1 closed.\r\nlab@sw1> "[..],
                    b"lab@sw1> ",
                ],
            ),
            (
                "one frame, typed exit",
                &typed_exit,
                &[&b"Connection to sw1 closed.\r\nlab@sw1> "[..], b"lab@sw1> "],
            ),
            (
                "two frames, -:LLPP@24",
                &two_frames,
                &[&two_logouts[..24], &two_logouts[24..]],
            ),
            (
                "two frames, -:LLPP@25",
                &two_frames,
                &[&two_logouts[..25], &two_logouts[25..]],
            ),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(case, initial, reads)| {
                let mut runtime = (*initial).clone();
                let states = later_read_states(&mut runtime, &store, reads);
                (states != ["0:linux-unix", "0:linux-unix"]).then(|| format!("{case}: {states:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn later_read_banner_evidence_survives_every_pair_of_cuts() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let banner = b"Cisco IOS Software\r\n";
        let exit_reads = [
            "logout\r\n  ".to_owned(),
            "logout\r\nla".to_owned(),
            format!("logout\r\n{}", "x".repeat(260)),
        ];

        for exit_read in &exit_reads {
            for first_cut in 0..=banner.len() {
                for second_cut in first_cut..=banner.len() {
                    let mut runtime = initial.clone();
                    observe_later_read_parts(
                        &mut runtime,
                        &store,
                        &[
                            exit_read.as_bytes(),
                            &banner[..first_cut],
                            &banner[first_cut..second_cut],
                            &banner[second_cut..],
                        ],
                    );
                    assert_eq!(
                        runtime.stack_len(),
                        1,
                        "exit read {exit_read:?}, cuts {first_cut},{second_cut}"
                    );
                    assert_eq!(
                        runtime.active_profiles(),
                        names(&["generic", "cisco"]),
                        "exit read {exit_read:?}, cuts {first_cut},{second_cut}"
                    );
                }
            }
        }
    }

    #[test]
    fn later_read_owed_telnet_close_sweeps_keep_main_banner_results() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let outputs = [
            concat!(
                "Cisco IOS Software\r\n",
                "Connection closed by foreign host.\r\n"
            ),
            concat!(
                "Connection closed by foreign host.\r\n",
                "Cisco IOS Software\r\n"
            ),
        ];

        for output in outputs {
            for cut in 0..=output.len() {
                let mut runtime = initial.clone();
                observe_later_read_parts(
                    &mut runtime,
                    &store,
                    &[
                        b"logout\r\n",
                        &output.as_bytes()[..cut],
                        &output.as_bytes()[cut..],
                    ],
                );
                assert_eq!(runtime.stack_len(), 1, "output {output:?}, cut {cut}");
                assert_eq!(
                    runtime.active_profiles(),
                    names(&["generic", "cisco"]),
                    "output {output:?}, cut {cut}"
                );
            }
        }
    }

    /// `client` typed at the local shell and answered by a Junos banner, as
    /// `juniper_in_juniper` opens its first connection: one connection.
    fn one_juniper_frame(store: &ProfileStore, client: &str) -> ProfileRuntime {
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(format!("{client}\r").as_bytes());
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 1);
        runtime
    }

    /// The stack count and the top profile after each read, as `1:cisco`.
    fn later_read_states(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        reads: &[&[u8]],
    ) -> Vec<String> {
        reads
            .iter()
            .map(|read| {
                observe_later_read_parts(runtime, store, &[*read]);
                let profiles = runtime.active_profiles();
                format!(
                    "{}:{}",
                    runtime.stack_len(),
                    profiles.last().map_or("", String::as_str)
                )
            })
            .collect()
    }

    fn check_marker_keyword_cuts(
        initial: ProfileRuntime,
        store: &ProfileStore,
        exit: &[u8],
        parent: &str,
    ) {
        let marker = b"Connection to Cisco IOS Software closed.\r\n";
        // With the tail absent, neither later suffix contains the keyword.
        // Keeping the same suffix after a prefix from the exit must agree.
        for cut in [
            b"Connection to Cisco".len(),
            b"Connection to Cisco IOS Software".len(),
        ] {
            let mut runtime = initial.clone();
            let absent = later_read_states(&mut runtime, store, &[exit, &marker[cut..]]);
            assert_eq!(absent, [parent, parent]);
            let mut runtime = initial.clone();
            let first = [exit, &marker[..cut]].concat();
            let split = later_read_states(&mut runtime, store, &[&first, &marker[cut..]]);
            assert_eq!(split, absent, "cut at byte {cut}");
        }
    }

    #[test]
    fn marker_evidence_rejected_close_keeps_the_parent_profile() {
        let store = ProfileStore::builtin();
        check_marker_keyword_cuts(
            juniper_in_juniper(&store, "ssh sw1", "ssh sw2"),
            &store,
            b"Connection to sw2 closed.\r\n",
            "1:juniper",
        );
    }

    #[test]
    fn marker_evidence_rejected_close_keeps_the_local_profile() {
        let store = ProfileStore::builtin();
        check_marker_keyword_cuts(
            one_juniper_frame(&store, "ssh sw1"),
            &store,
            b"Connection to sw1 closed.\r\n",
            "0:linux-unix",
        );
    }

    #[test]
    fn marker_evidence_held_close_keeps_the_parent_profile() {
        let store = ProfileStore::builtin();
        check_marker_keyword_cuts(
            juniper_in_juniper(&store, "ssh sw1", "ssh sw2"),
            &store,
            b"logout\r\n",
            "1:juniper",
        );
    }

    #[test]
    fn marker_evidence_held_close_keeps_the_local_profile() {
        let store = ProfileStore::builtin();
        check_marker_keyword_cuts(
            one_juniper_frame(&store, "ssh sw1"),
            &store,
            b"logout\r\n",
            "0:linux-unix",
        );
    }

    #[test]
    fn marker_evidence_keyword_wholly_in_later_reads_can_switch() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw2");
        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"Connection to sw2 closed.\r\nConnection to ",
                b"Cisco IOS Software",
                b" closed.\r\n",
            ],
        );
        // 1.6.6 reaches the same states when the exit read has no tail.
        assert_eq!(states, ["1:juniper", "1:juniper", "1:cisco"]);
    }

    #[test]
    fn marker_evidence_an_empty_read_preserves_the_open_close_line() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw2");
        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"Connection to sw2 closed.\r\nC",
                b"",
                b"onnection to sw1 closed.\r\n",
            ],
        );
        // Two complete matching close lines in one read return to local.
        assert_eq!(states, ["1:juniper", "1:juniper", "0:linux-unix"]);
    }

    #[test]
    fn marker_evidence_carriage_return_completes_the_open_close_line() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw2");
        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"Connection to sw2 closed.\r\nC",
                b"onnection to sw1 closed.\r",
            ],
        );
        // A whole later close ending with a lone CR pops on 1.6.6.
        assert_eq!(states, ["1:juniper", "0:linux-unix"]);
    }

    #[test]
    fn marker_evidence_close_after_an_ancestor_banner_matches_the_whole_close() {
        let store = ProfileStore::builtin();
        let mut initial = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        for banner in [
            &b"Cisco IOS Software\n"[..],
            b"--- JUNOS 22.4R3 Kernel 64-bit\n",
        ] {
            initial.observe_input(b"ssh sw1\r");
            observe_later_read_parts(&mut initial, &store, &[banner]);
        }
        assert_eq!(initial.stack_len(), 2);
        let bytes = b"Cisco IOS Software\r\nConnection to sw1 closed.\r\nCisco IOS Software\r\n";
        // At cut 20 the whole close follows the return to Cisco. 1.6.6
        // goes local there. Cut 21 puts its first C in the return read.
        for cut in [20, 21] {
            let states = later_read_states(
                &mut initial.clone(),
                &store,
                &[&bytes[..cut], &bytes[cut..]],
            );
            assert_eq!(states, ["1:cisco", "0:linux-unix"], "cut at byte {cut}");
        }
    }

    #[test]
    fn marker_evidence_a_later_banner_can_open_before_the_owed_line_ends() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        for exit in [&b"logout\r\n"[..], b"logout\r\nC"] {
            // The entire keyword and its prompt boundary arrive on read two.
            // The tail-absent control and 1.6.6 already open Cisco there.
            let states = later_read_states(
                &mut initial.clone(),
                &store,
                &[exit, b"onnection to Cisco IOS Software#", b" closed.\r\n"],
            );
            assert_eq!(states, ["0:linux-unix", "1:cisco", "1:cisco"]);
        }
    }

    #[test]
    fn marker_evidence_an_owed_close_consumes_only_its_own_line() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw2");
        let suffix = b" IOS Software closed.\r\nConnection to sw1 closed.\r\n";
        // Two whole physical closes in the later read satisfy the logout
        // and close sw1. With no first marker, the sw1 close pays the debt.
        for (first, second, expected) in [
            (
                &b"logout\r\n"[..],
                &b"Connection to Cisco IOS Software closed.\r\nConnection to sw1 closed.\r\n"[..],
                "0:linux-unix",
            ),
            (b"logout\r\n", &suffix[..], "1:juniper"),
            (
                b"logout\r\nConnection to Cisco",
                &suffix[..],
                "0:linux-unix",
            ),
            (
                b"logout\r\nConnection to Xisco",
                &suffix[..],
                "0:linux-unix",
            ),
        ] {
            let states = later_read_states(&mut initial.clone(), &store, &[first, second]);
            assert_eq!(states, ["1:juniper", expected]);
        }
    }

    #[test]
    fn paid_close_evidence_keeps_a_line_continued_after_a_window_clear() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        // The switch clears its window, but the next read continues the
        // physical prompt line. It is not a whole close line in that read.
        assert_eq!(
            later_read_states(
                &mut runtime,
                &store,
                &[
                    b"logout\r",
                    b"\nCisco IOS Software\r\nlab@sw1> ",
                    b"Connection to arubaos-cx-1 closed.\r\n"
                ],
            ),
            ["1:juniper", "1:cisco", "1:arubacx"],
        );
    }

    #[test]
    fn paid_close_evidence_excludes_only_the_marker_that_paid() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        // Only the first of two eligible closes pays, wherever it is in the
        // read. A close-shaped line longer than 256 bytes is no marker and
        // remains ordinary detector evidence.
        let first = "Connection to pan-os-1 closed.\r\nConnection to junos-sw1 closed.\r\n";
        let far = format!(
            "Connection to junos-sw1 closed.\r\n{}\r\nConnection to pan-os-1 closed.\r\n",
            "x".repeat(260)
        );
        let long = format!(
            "{:>260}\r\nConnection to pan-os-1 closed.\r\n",
            "Connection to junos-sw1 closed."
        );
        for (read, parent) in [
            (first, "1:juniper"),
            (far.as_str(), "1:palo-alto"),
            (long.as_str(), "1:juniper"),
        ] {
            assert_eq!(
                later_read_states(
                    &mut initial.clone(),
                    &store,
                    &[b"logout\r\n", read.as_bytes()]
                ),
                ["0:linux-unix", parent]
            );
        }
    }

    #[test]
    fn paid_close_evidence_keeps_a_banner_next_to_a_split_marker() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let states = later_read_states(
            &mut initial.clone(),
            &store,
            &[
                b"logout\r\n",
                b"Connection to junos-sw1",
                b" closed.\r\nCisco IOS Software\r\n",
            ],
        );
        // A paid line contributes no pending keyword to this pass. The
        // separate later Cisco banner supplies the same switch on its own.
        assert_eq!(states, ["0:linux-unix", "0:linux-unix", "1:cisco"]);
    }

    #[test]
    fn paid_close_evidence_does_not_identify_a_device_at_local() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh junos-sw1");
        // Rule: a whole line that pays the debt has the same device
        // evidence as an empty read. Ordinary later output still counts.
        for close in [
            "Connection to junos-sw1 closed.\r\n",
            "Shared connection to ios-xe-1 closed.\r",
            "Connection to Cisco IOS Software closed.\n",
        ] {
            let states = later_read_states(
                &mut initial.clone(),
                &store,
                &[
                    b"logout\r\n",
                    close.as_bytes(),
                    b"test\r\n",
                    b"backup of junos-sw1 done\r\n",
                ],
            );
            assert_eq!(
                states,
                ["0:linux-unix", "0:linux-unix", "0:linux-unix", "1:juniper"],
                "{close:?}"
            );
        }
    }

    #[test]
    fn paid_close_evidence_preserves_surrounding_later_evidence() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh junos-sw1");
        // Removing the one paid line leaves the genuine Cisco banner,
        // before or after it, exactly as on the marker-free control.
        for (before, after) in [
            ("Cisco IOS Software\r\n", "ordinary\r\n"),
            ("ordinary\r\n", "Cisco IOS Software\r\n"),
        ] {
            for marker in ["", "Connection to junos-sw1 closed.\r\n"] {
                let read = format!("{before}{marker}{after}");
                let states = later_read_states(
                    &mut initial.clone(),
                    &store,
                    &[b"logout\r\n", read.as_bytes()],
                );
                assert_eq!(states, ["0:linux-unix", "1:cisco"], "{read:?}");
            }
        }
    }

    #[test]
    fn paid_close_evidence_drops_a_pending_split_marker_and_honors_a_cancelled_wait() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh junos-sw1");
        // The split line pays the same debt as a whole marker. A key
        // before the line starts cancels the wait, so that line pays nothing.
        let mut split = initial.clone();
        let states = later_read_states(
            &mut split,
            &store,
            &[b"logout\r\n", b"Con", b"nection to junos-sw1 closed.\r\n"],
        );
        assert_eq!(states, ["0:linux-unix", "0:linux-unix", "0:linux-unix"]);
        let mut cancelled = initial;
        cancelled.observe_output(b"logout\r\n", &store);
        cancelled.observe_input(b"x");
        assert_eq!(
            later_read_states(
                &mut cancelled,
                &store,
                &[b"Connection to junos-sw1 closed.\r\n"]
            ),
            ["1:juniper"]
        );
    }

    #[test]
    fn paid_close_evidence_leaves_no_prompt_sighting() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let states = |reads: &[&[u8]]| later_read_states(&mut initial.clone(), &store, reads);
        // Control: one prompt after the exit is one sighting, which opens
        // nothing at the local shell.
        assert_eq!(
            states(&[b"logout\r\n", b"sw1#"]),
            ["0:linux-unix", "0:linux-unix"]
        );
        // A start of the paid line that ends like a prompt is no first
        // sighting for the prompt that follows the line, in this read or
        // in the next: the end is the control's.
        assert_eq!(
            states(&[
                b"logout\r\nConnection to ",
                b"router#",
                b" closed.\r\n",
                b"sw1#"
            ]),
            ["0:linux-unix"; 4]
        );
        assert_eq!(
            states(&[b"logout\r\nConnection to ", b"router#", b" closed.\r\nsw1#"]),
            ["0:linux-unix"; 3]
        );
        assert_eq!(
            states(&[b"logout\r\n", b"Connection to router# closed.\r\n", b"sw1#"]),
            ["0:linux-unix"; 3]
        );
    }

    #[test]
    fn paid_close_evidence_resets_prompt_sightings_however_the_reads_are_cut() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let states = |reads: &[&[u8]]| later_read_states(&mut initial.clone(), &store, reads);
        // Without a close line, the second prompt opens the connection.
        assert_eq!(
            states(&[b"logout\r\n", b"sw1#\r\n", b"sw1#\r\n"]),
            ["0:linux-unix", "0:linux-unix", "1:cisco"]
        );
        // A prompt from before the paid line does not count with one from
        // after it. With the line alone in its read this is the result of
        // the code before the paid line was filtered.
        assert_eq!(
            states(&[
                b"logout\r\n",
                b"sw1#\r\n",
                b"Connection to sw1 closed.\r\n",
                b"sw1#\r\n"
            ]),
            ["0:linux-unix"; 4]
        );
        // The same bytes with the second prompt in the paying read end
        // alike. The code before counted two sightings there (`1:cisco`).
        assert_eq!(
            states(&[
                b"logout\r\n",
                b"sw1#\r\n",
                b"Connection to sw1 closed.\r\nsw1#\r\n"
            ]),
            ["0:linux-unix"; 3]
        );
    }

    #[test]
    fn paid_close_evidence_holds_across_a_split_line_end_and_after_invalid_utf8() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let states = |reads: &[&[u8]]| later_read_states(&mut initial.clone(), &store, reads);
        // Controls: CR ends the paid line and the LF of the next read is an
        // empty line; bytes that are no UTF-8 before the line do not move
        // the cut. Ordinary later output still names the device.
        assert_eq!(
            states(&[
                b"logout\r\n",
                b"Connection to junos-sw1 closed.\r",
                b"\n",
                b"backup of junos-sw1 done\r\n"
            ]),
            ["0:linux-unix", "0:linux-unix", "0:linux-unix", "1:juniper"]
        );
        assert_eq!(
            states(&[
                b"logout\r\n",
                b"\xff\xfe\r\nConnection to junos-sw1 closed.\r\n",
                b"backup of junos-sw1 done\r\n"
            ]),
            ["0:linux-unix", "0:linux-unix", "1:juniper"]
        );
    }

    #[test]
    fn paid_close_evidence_counts_a_prompt_after_the_paid_line_once() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        // Controls, the same before the filter: the prompt after the paid
        // line, in the read that completes it, is a first sighting and the
        // next one opens the device.
        assert_eq!(
            later_read_states(
                &mut initial.clone(),
                &store,
                &[
                    b"logout\r\n",
                    b"Connection to sw1 closed.\r\nsw1#\r\n",
                    b"sw1#\r\n"
                ]
            ),
            ["0:linux-unix", "0:linux-unix", "1:cisco"]
        );
        // A connection typed after the close line began: the begun line
        // still pays, the typed attempt stays, and its prompt counts.
        let mut runtime = initial.clone();
        assert_eq!(
            later_read_states(&mut runtime, &store, &[b"logout\r\n", b"Connection to "]),
            ["0:linux-unix", "0:linux-unix"]
        );
        runtime.observe_input(b"ssh sw9\r");
        assert_eq!(
            later_read_states(&mut runtime, &store, &[b"sw1 closed.\r\nsw9#"]),
            ["0:linux-unix"]
        );
        assert!(runtime.pending_remote.is_some());
        assert_eq!(
            later_read_states(&mut runtime, &store, &[b"\r\nsw9#"]),
            ["1:cisco"]
        );
    }

    #[test]
    fn marker_tail_an_exit_read_contributes_no_banner_bytes() {
        let store = ProfileStore::builtin();
        let three_juniper_frames = || {
            let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
            runtime.observe_input(b"ssh sw1\r");
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                None
            );
            assert_eq!(runtime.stack_len(), 3);
            runtime
        };

        // These split observations come from the 1.6.6 trace and differ from
        // 1.6.7, which detects Cisco from the exit read's trailing bytes.
        for (mut runtime, expected) in [
            (one_juniper_frame(&store, "ssh sw1"), "0:linux-unix"),
            (
                juniper_in_juniper(&store, "ssh sw1", "ssh sw1"),
                "1:juniper",
            ),
        ] {
            let states = later_read_states(
                &mut runtime,
                &store,
                &[b"Connection to sw1 closed.\r\nC", b"isco IOS Software\r\n"],
            );
            assert_eq!(states, [expected, expected]);
        }

        // The CKB-cut values are from checks/oracles-166.txt and differ from
        // 1.6.7, which detects Cisco when the rest arrives.
        for (mut runtime, expected) in [
            (one_juniper_frame(&store, "ssh sw1"), "0:linux-unix"),
            (
                juniper_in_juniper(&store, "ssh sw1", "ssh sw1"),
                "1:juniper",
            ),
            (three_juniper_frames(), "2:juniper"),
        ] {
            let states = later_read_states(
                &mut runtime,
                &store,
                &[
                    b"Connection to sw1 closed.\r\nConnection to Cisco",
                    b" IOS Software\r\n",
                ],
            );
            assert_eq!(states, [expected, expected]);
        }
    }

    #[test]
    fn marker_tail_later_banner_keeps_its_first_byte() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"Connection to sw1 closed.\r\nC",
                b"isco IOS Software\r\nC",
                b"isco IOS Software\r\n",
            ],
        );
        // The first two states are from the 1.6.6 prefix-splits-banner-CBB
        // trace; the last is its one-later-read control, not the prototype.
        assert_eq!(states, ["1:juniper", "1:juniper", "1:cisco"]);
    }

    #[test]
    fn marker_tail_later_banner_can_switch_before_the_line_ends() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh sw1");
        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"Connection to sw1 closed.\r\nConnection to ",
                b"Cisco IOS Software#",
                b" closed.\r\n",
            ],
        );
        // The last state is the separate-whole-after-switch control from both
        // releases; 1.6.7 instead keeps the new Cisco frame open here.
        assert_eq!(states, ["0:linux-unix", "1:cisco", "0:linux-unix"]);
    }

    #[test]
    fn marker_tail_reload_keeps_only_the_physical_marker() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"Connection to sw1 closed.\r\nC", &store);
        runtime.accept_reload_generation();
        // The whole matching close after the same reload ends locally on both
        // releases; 1.6.7 leaves one Junos frame for this split form.
        assert_eq!(
            later_read_states(&mut runtime, &store, &[b"onnection to sw1 closed.\r\n"]),
            ["0:linux-unix"]
        );
    }

    #[test]
    fn marker_tail_a_later_close_suffix_alone_cannot_pop() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"Connection to sw1 closed.\r\nl",
                b"Connection to sw1 closed.\r\n",
            ],
        );
        // Green guard on 1.6.7: the fake-whole oracle keeps the outer frame.
        assert_eq!(states, ["1:juniper", "1:juniper"]);
    }

    #[test]
    fn marker_tail_second_marker_partition_guards_match_whole_reads() {
        let store = ProfileStore::builtin();
        let first = "Connection to sw1 closed.\r\n";

        // Green guards on 1.6.7. The expected final state is the whole-read
        // result in checks/oracles-167.txt for 2/CC-whole and 2/CL-whole.
        for (case, second) in [
            ("CC", "Connection to sw1 closed.\r\n"),
            ("CL", "logout\r\n"),
        ] {
            for cut in 0..=second.len() {
                let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
                let exit_read = format!("{first}{}", &second[..cut]);
                observe_later_read_parts(
                    &mut runtime,
                    &store,
                    &[exit_read.as_bytes(), &second.as_bytes()[cut..]],
                );
                assert_eq!(runtime.stack_len(), 0, "{case}, cut at byte {cut}");
                assert_eq!(
                    runtime.active_profiles(),
                    names(&["generic", "linux-unix"]),
                    "{case}, cut at byte {cut}"
                );
            }

            let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
            let exit_read = format!("{first}{}", &second[..1]);
            observe_later_read_parts(&mut runtime, &store, &[exit_read.as_bytes()]);
            for byte in second.as_bytes()[1..].chunks(1) {
                observe_later_read_parts(&mut runtime, &store, &[byte]);
            }
            assert_eq!(runtime.stack_len(), 0, "{case}, one byte per later read");
            assert_eq!(
                runtime.active_profiles(),
                names(&["generic", "linux-unix"]),
                "{case}, one byte per later read"
            );
        }
    }

    #[test]
    fn one_frame_banner_after_an_owed_close_in_a_later_read_opens_a_frame() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh sw1");

        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"logout\r\nConnection t",
                b"o sw1 closed.\r\nCisco IOS Software\r\n",
            ],
        );

        assert_eq!(states, ["0:linux-unix", "1:cisco"]);
    }

    #[test]
    fn one_frame_split_banner_after_overlong_exit_text_opens_a_frame() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh sw1");
        let exit_read = format!("logout\r\n{}", "x".repeat(260));

        let states = later_read_states(
            &mut runtime,
            &store,
            &[exit_read.as_bytes(), b"C", b"isco IOS Software\r\n"],
        );

        assert_eq!(states, ["0:linux-unix", "0:linux-unix", "1:cisco"]);
    }

    // 260 `x` and a banner on one physical line are no banner, however the
    // later reads cut that line.
    #[test]
    fn one_frame_overlong_line_ending_in_a_banner_opens_no_frame() {
        let store = ProfileStore::builtin();
        let mut runtime = one_juniper_frame(&store, "ssh sw1");
        let later_text = "x".repeat(259);

        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"logout\r\nx",
                later_text.as_bytes(),
                b"Cisco IOS Software\r\n",
            ],
        );

        assert_eq!(states, ["0:linux-unix", "0:linux-unix", "0:linux-unix"]);
    }

    #[test]
    fn one_frame_banner_after_exit_blanks_survives_every_pair_of_cuts() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let banner = b"Cisco IOS Software\r\n";

        for first_cut in 0..=banner.len() {
            for second_cut in first_cut..=banner.len() {
                let mut runtime = initial.clone();
                observe_later_read_parts(
                    &mut runtime,
                    &store,
                    &[
                        b"logout\r\n  ",
                        &banner[..first_cut],
                        &banner[first_cut..second_cut],
                        &banner[second_cut..],
                    ],
                );
                assert_eq!(
                    (runtime.stack_len(), runtime.active_profiles()),
                    (1, names(&["generic", "cisco"])),
                    "cuts {first_cut},{second_cut}"
                );
            }
        }
    }

    // One connection, so its `logout` leaves the local shell, then a banner
    // and the owed close line in either order, whole or cut once.
    #[test]
    fn one_frame_owed_close_sweeps_end_as_main_or_close_the_banner_s_frame() {
        let store = ProfileStore::builtin();
        let initial = one_juniper_frame(&store, "ssh sw1");
        let banner = "Cisco IOS Software\r\n";

        for close in [
            "Connection closed by foreign host.\r\n",
            "Connection to sw1 closed.\r\n",
        ] {
            for banner_first in [true, false] {
                let output = if banner_first {
                    format!("{banner}{close}")
                } else {
                    format!("{close}{banner}")
                };
                for cut in 0..=output.len() {
                    let mut runtime = initial.clone();
                    observe_later_read_parts(
                        &mut runtime,
                        &store,
                        &[
                            b"logout\r\n",
                            &output.as_bytes()[..cut],
                            &output.as_bytes()[cut..],
                        ],
                    );
                    // Main: a Cisco frame, except where the banner's line
                    // (ended by its `\r`) is whole in the read before the
                    // close line and the whole close line follows; that close
                    // line ends the frame the banner opened.
                    let mut frame =
                        !(banner_first && (banner.len() - 1..=banner.len()).contains(&cut));
                    // Here also where only part of the close line follows.
                    // The banner opened a frame at the local shell, which
                    // ends the wait for the owed close line, so that line
                    // closes the new frame. Main keeps the frame at these
                    // cuts only because its switch to it drops the close
                    // line's first bytes from the window.
                    if banner_first && (banner.len() + 1..=output.len() - 2).contains(&cut) {
                        frame = false;
                    }
                    let expected = if frame {
                        (1, names(&["generic", "cisco"]))
                    } else {
                        (0, names(&["generic", "linux-unix"]))
                    };
                    assert_eq!(
                        (runtime.stack_len(), runtime.active_profiles()),
                        expected,
                        "output {output:?}, cut {cut}"
                    );
                }
            }
        }
    }

    // Main reads the second read in one pass: `sco IOS Software` is no
    // banner, and the detection that finds none clears the window, the
    // unfinished `Cisc` with it, so main ends on juniper. Every byte of a
    // later read is evidence, so the banner split over the last two reads is
    // one.
    #[test]
    fn a_banner_split_over_two_later_reads_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"logout\r\nCi",
                b"sco IOS Software\r\nCisc",
                b"o IOS Software\r\n",
            ],
        );

        assert_eq!(states, ["1:juniper", "1:juniper", "1:cisco"]);
    }

    // Junos under Cisco. Main pops the Junos connection too on the close line
    // its `logout` owed and ends at the local shell; here that line ends
    // nothing, and the banner split over the next two reads switches the
    // Junos connection.
    #[test]
    fn a_banner_split_after_an_owed_close_line_switches_junos_under_cisco() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_then_cisco(&store, "ssh", "sw1", "sw1");

        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"logout\r\nCi",
                b"sco IOS Software\r\nConnection to sw1 closed.\r\nCi",
                b"sco IOS Software\r\n",
            ],
        );

        assert_eq!(states, ["1:juniper", "1:juniper", "1:cisco"]);
    }

    // Junos under Cisco. Two `logout` lines end both connections (main ends
    // one); the Junos banner then opens a frame and the Cisco banner split
    // over the next two reads switches it, as on main.
    #[test]
    fn a_banner_split_after_a_junos_banner_switches_after_two_logouts() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_then_cisco(&store, "ssh", "sw1", "sw1");

        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"logout\r\nlogout\r\n-",
                b"-- JUNOS 22.4R3 Kernel 64-bit\r\nCi",
                b"sco IOS Software\r\n",
            ],
        );

        assert_eq!(states, ["0:linux-unix", "1:juniper", "1:cisco"]);
    }

    // The tail of the exit read is no evidence, also a byte held there while
    // it could still begin a close line, whichever read completes its line.
    #[test]
    fn a_held_exit_read_byte_is_no_evidence_when_its_line_completes() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        for (reads, expected) in [
            (
                &[&b"logout\r\nC"[..], b"isco IOS Software\r\n"][..],
                &["1:juniper", "1:juniper"][..],
            ),
            (
                &[&b"logout\r\nC"[..], b"i", b"sco IOS Software\r\n"][..],
                &["1:juniper", "1:juniper", "1:juniper"][..],
            ),
            (
                &[&b"logout\r\nCisco IOS Software\r\n"[..]][..],
                &["1:juniper"][..],
            ),
        ] {
            let mut runtime = initial.clone();
            assert_eq!(
                later_read_states(&mut runtime, &store, reads),
                expected,
                "{reads:?}"
            );
        }
    }

    #[test]
    fn a_held_exit_read_byte_is_no_evidence_before_an_owed_close_line() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        let states = later_read_states(
            &mut runtime,
            &store,
            &[
                b"l",
                b"ogout\r\nC",
                b"isco IOS Software\r\nConnection closed by foreign host.\r\n",
            ],
        );

        assert_eq!(states, ["2:juniper", "1:juniper", "1:juniper"]);
    }

    // Every byte of every later read is evidence, in order, however the later
    // reads are cut (an owed close line that pays its `logout` is the one
    // exception): with every exit and close line in the first read, the rest
    // cut once more ends as the rest in one read.
    #[test]
    fn later_reads_end_alike_however_they_are_cut_after_the_exits() {
        let store = ProfileStore::builtin();
        let banner = "Cisco IOS Software\r\n";
        let scripts = [
            ("logout\r\n", format!("  {banner}")),
            ("logout\r\n", format!("lab@sw1> {banner}")),
            ("logout\r\n", format!("hello world\r\n{banner}")),
            ("logout\r\n", format!("{banner}{banner}")),
            ("logout\r\nlogout\r\n", format!("  {banner}")),
            ("logout\r\nlogout\r\n", format!("lab@sw1> {banner}")),
            ("logout\r\nlogout\r\n", format!("hello world\r\n{banner}")),
            ("logout\r\nlogout\r\n", format!("{banner}{banner}")),
            ("logout\r\nConnection to sw1 closed.\r\n", banner.to_owned()),
            (
                "logout\r\nConnection closed by foreign host.\r\n",
                banner.to_owned(),
            ),
        ];

        for initial in [
            one_juniper_frame(&store, "ssh sw1"),
            juniper_in_juniper(&store, "ssh sw1", "ssh sw1"),
        ] {
            for (exits, rest) in &scripts {
                let output = format!("{exits}{rest}");
                let bytes = output.as_bytes();
                let run = |reads: &[&[u8]]| {
                    let mut runtime = initial.clone();
                    observe_later_read_parts(&mut runtime, &store, reads);
                    (runtime.stack_len(), runtime.active_profiles())
                };
                for first in exits.len()..bytes.len() {
                    let merged = run(&[&bytes[..first], &bytes[first..]]);
                    for second in first + 1..bytes.len() {
                        assert_eq!(
                            run(&[&bytes[..first], &bytes[first..second], &bytes[second..]]),
                            merged,
                            "{} frames, {output:?}, cuts {first},{second}",
                            initial.stack_len()
                        );
                    }
                }
            }
        }
    }

    fn juniper_then_cisco(
        store: &ProfileStore,
        client: &str,
        outer: &str,
        inner: &str,
    ) -> ProfileRuntime {
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(format!("{client} {outer}\r").as_bytes());
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(format!("{client} {inner}\r").as_bytes());
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 2);
        runtime
    }

    fn assert_every_two_read_cut_matches_whole(
        store: &ProfileStore,
        case: &str,
        initial: &ProfileRuntime,
        output: &str,
        last_cut: usize,
        expected_stack_len: usize,
        expected_profiles: &[&str],
    ) {
        let bytes = output.as_bytes();
        assert!(last_cut <= bytes.len(), "{case}, invalid last cut");
        let mut whole = initial.clone();
        whole.observe_output(bytes, store);
        let expected = (whole.stack_len(), whole.active_profiles());
        assert_eq!(expected.0, expected_stack_len, "{case}, whole read");
        assert_eq!(expected.1, names(expected_profiles), "{case}, whole read");

        let assert_cut = |cut| {
            let mut split = initial.clone();
            split.observe_output(&bytes[..cut], store);
            split.observe_output(&bytes[cut..], store);
            assert_eq!(
                (split.stack_len(), split.active_profiles()),
                expected,
                "{case}, cut at byte {cut}"
            );
        };

        // No input occurs between these two reads. PTY output may be cut at
        // any byte, including inside a marker or its line ending.
        for cut in 0..=last_cut {
            assert_cut(cut);
        }
    }

    /// With `later_window_from`, `output[start..]` is a parent prompt, and the
    /// detection window must hold the part of it that arrived after the read
    /// that ended a connection, in place of the window of one read. Where the
    /// later reads begin after its `@` and before its `>`, the window holds
    /// only what came after the later read that brought the `>`.
    fn assert_every_three_read_partition_matches_whole(
        store: &ProfileStore,
        case: &str,
        initial: &ProfileRuntime,
        output: &str,
        later_window_from: Option<usize>,
    ) {
        let bytes = output.as_bytes();
        let mut whole = initial.clone();
        whole.observe_output(bytes, store);
        let expected = (
            whole.stack_len(),
            whole.active_profiles(),
            whole.last_output_line.clone(),
            whole.output_window.clone(),
        );

        for first in 0..=bytes.len() {
            for second in first..=bytes.len() {
                let mut split = initial.clone();
                let mut exit_read_end = None;
                for (start, end) in [(0, first), (first, second), (second, bytes.len())] {
                    split.observe_output(&bytes[start..end], store);
                    if exit_read_end.is_none() && split.stack_len() < initial.stack_len() {
                        exit_read_end = Some(end);
                    }
                }
                let actual = (
                    split.stack_len(),
                    split.active_profiles(),
                    split.last_output_line.clone(),
                    split.output_window.clone(),
                );
                assert_eq!(
                    (&actual.0, &actual.1, &actual.2),
                    (&expected.0, &expected.1, &expected.2),
                    "{case}, cuts at bytes {first} and {second}"
                );
                let Some(start) = later_window_from else {
                    assert_eq!(
                        actual.3, expected.3,
                        "{case}, cuts at bytes {first} and {second}"
                    );
                    continue;
                };
                let later_from = exit_read_end.expect("a connection ends").max(start);
                let later = &output[later_from..];
                if output[..later_from].contains('@') {
                    // Later reads that begin inside `sw1` read as an IOS user
                    // prompt. At the Junos frame the later read that brings
                    // the `>` detects it, switches nothing and clears the
                    // window, which keeps only what came after that read.
                    let gt = output.find('>').expect("the prompt ends in `>`");
                    let window_from = if later_from < gt {
                        [first, second, bytes.len()]
                            .into_iter()
                            .find(|&end| end > gt)
                            .expect("the last read ends after `>`")
                    } else {
                        later_from
                    };
                    assert_eq!(
                        actual.3,
                        &output[window_from..],
                        "{case}, cuts at bytes {first} and {second}"
                    );
                } else {
                    assert_eq!(
                        actual.3, later,
                        "{case}, cuts at bytes {first} and {second}"
                    );
                }
            }
        }
    }

    #[test]
    fn teardown_final_state_does_not_depend_on_output_read_boundaries() {
        let store = ProfileStore::builtin();

        let same_host = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        for (case, output) in [
            (
                "one plain ssh exit to the same host",
                "logout\r\nConnection to sw1 closed.\r\n",
            ),
            (
                "one shared ssh exit to the same host",
                "logout\r\nShared connection to sw1 closed.\r\n",
            ),
            (
                "one bracketed ssh exit to the same host",
                "logout\r\n[Connection to sw1 closed by foreign host]\r\n",
            ),
            (
                "a short unrelated line before the ssh close",
                "logout\r\ns\r\nConnection to sw1 closed.\r\n",
            ),
            (
                "a longer unrelated line before the ssh close",
                "logout\r\nstatus\r\nConnection to sw1 closed.\r\n",
            ),
        ] {
            assert_every_two_read_cut_matches_whole(
                &store,
                case,
                &same_host,
                output,
                output.len(),
                1,
                &["generic", "juniper"],
            );
        }
        let nested_telnet = juniper_then_cisco(&store, "telnet", "router-a", "core-sw");
        assert_every_two_read_cut_matches_whole(
            &store,
            "one nested telnet exit",
            &nested_telnet,
            "logout\r\nConnection closed by foreign host.\r\n",
            "logout\r\nConnection closed by foreign host.\r\n".len(),
            1,
            &["generic", "juniper"],
        );
        // The different-host plain and shared sequences and the older
        // same-host ssh and nested telnet two-exit sequences have
        // cut-dependent results on main. Keep them out of this invariant.
    }

    #[test]
    fn selected_one_exit_states_match_one_read_across_every_three_read_partition() {
        let store = ProfileStore::builtin();
        let same_host = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        for (case, output) in [
            (
                "one plain ssh exit to the same host",
                "logout\r\nConnection to sw1 closed.\r\n",
            ),
            (
                "one shared ssh exit to the same host",
                "logout\r\nShared connection to sw1 closed.\r\n",
            ),
            (
                "one bracketed ssh exit to the same host",
                "logout\r\n[Connection to sw1 closed by foreign host]\r\n",
            ),
            (
                "a short unrelated line before the ssh close",
                "logout\r\ns\r\nConnection to sw1 closed.\r\n",
            ),
            (
                "a longer unrelated line before the ssh close",
                "logout\r\nstatus\r\nConnection to sw1 closed.\r\n",
            ),
            (
                "close-like text after a prompt on the same physical line",
                concat!(
                    "logout\r\n",
                    "lab@sw1> Connection to sw1 closed.\r\n",
                    "Connection to sw1 closed.\r\n"
                ),
            ),
        ] {
            assert_every_three_read_partition_matches_whole(&store, case, &same_host, output, None);
        }
        // Bytes of the prompt that share the exit read are not later-read
        // profile evidence: the window holds exactly the part of the prompt
        // that later reads brought. Its stack, profile, and physical line
        // remain independent of all three-read partitions.
        let prompt_from = Some("logout\r\n".len());
        assert_every_three_read_partition_matches_whole(
            &store,
            "a parent prompt after logout",
            &same_host,
            "logout\r\nlab@sw1> ",
            prompt_from,
        );
        assert_every_three_read_partition_matches_whole(
            &store,
            "a parent prompt with leading blanks after logout",
            &same_host,
            "logout\r\n  cab@sw1> ",
            prompt_from,
        );

        let nested_telnet = juniper_then_cisco(&store, "telnet", "router-a", "core-sw");
        assert_every_three_read_partition_matches_whole(
            &store,
            "one nested telnet exit",
            &nested_telnet,
            "logout\r\nConnection closed by foreign host.\r\n",
            None,
        );
    }

    fn assert_teardown_reads_match_whole_with_prompt_state(
        store: &ProfileStore,
        case: &str,
        initial: &ProfileRuntime,
        output: &str,
        reads: &[&str],
    ) {
        let run = |reads: &[&str]| {
            let mut runtime = initial.clone();
            for read in reads {
                runtime.observe_output(read.as_bytes(), store);
            }
            let output_state = (
                runtime.stack_len(),
                runtime.active_profiles(),
                runtime.last_output_line.clone(),
            );
            runtime.observe_input(b"ssh sw9\r");
            let saved_parent_prompt = runtime
                .pending_parent_prompt
                .as_ref()
                .map(|(_, prompt)| prompt.clone());
            (output_state, saved_parent_prompt)
        };
        let whole = [output];
        assert_eq!(run(reads), run(&whole), "{case}");
    }

    #[test]
    fn a_logout_from_a_pending_attempt_keeps_the_connection_it_was_typed_in() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw2");
        runtime.observe_input(b"ssh sw9\r");
        runtime.observe_output(b"logout\r\nConnection to sw9 closed.\r\n", &store);
        assert_eq!(
            runtime.stack_len(),
            2,
            "the attempt to sw9 ended, not the connection to sw2"
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert!(runtime.pending_remote.is_none());
    }

    #[test]
    fn leading_blanks_on_a_prompt_are_preserved_across_three_reads() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        assert_teardown_reads_match_whole_with_prompt_state(
            &store,
            "leading blanks",
            &initial,
            "logout\r\n  cab@sw1> ",
            &["logout\r\n  ", "c", "ab@sw1> "],
        );
    }

    #[test]
    fn ordinary_prompt_prefix_is_preserved_before_a_close_like_continuation() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        assert_teardown_reads_match_whole_with_prompt_state(
            &store,
            "ordinary prompt prefix",
            &initial,
            "logout\r\nlab@sw1> Cxxx",
            &["logout\r\nlab@sw1> ", "C", "xxx"],
        );
    }

    #[test]
    fn ordinary_line_continuation_cannot_become_a_fresh_close_line() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        assert_teardown_reads_match_whole_with_prompt_state(
            &store,
            "fabricated close line",
            &initial,
            concat!(
                "logout\r\n",
                "lab@sw1> Connection to sw1 closed.\r\n",
                "Connection to sw1 closed.\r\n"
            ),
            &[
                "logout\r\nlab@sw1> ",
                "C",
                "onnection to sw1 closed.\r\nConnection to sw1 closed.\r\n",
            ],
        );
    }

    fn teardown_line_state(runtime: &ProfileRuntime) -> (usize, Vec<String>, String, String) {
        (
            runtime.stack_len(),
            runtime.active_profiles(),
            runtime.last_output_line.clone(),
            runtime.output_window.clone(),
        )
    }

    #[test]
    fn blank_close_line_prefix_survives_input_in_every_read_grouping() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let run = |reads: &[&[u8]]| {
            let mut runtime = initial.clone();
            for read in reads {
                runtime.observe_output(read, &store);
            }
            runtime.observe_input(b"x");
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);
            teardown_line_state(&runtime)
        };

        let joined = run(&[b"logout\r\n  "]);
        assert_eq!(joined.0, 1);
        assert_eq!(joined.1, names(&["generic", "juniper"]));
        assert_eq!(run(&[b"logout\r\n", b"  "]), joined);
    }

    #[test]
    fn another_blank_read_keeps_a_blank_close_line_prefix_held() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let run = |reads: &[&[u8]]| {
            let mut runtime = initial.clone();
            for read in reads {
                runtime.observe_output(read, &store);
            }
            runtime.observe_input(b"x");
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);
            teardown_line_state(&runtime)
        };

        let joined = run(&[b"logout\r\n   "]);
        assert_eq!(joined.0, 1);
        assert_eq!(joined.1, names(&["generic", "juniper"]));
        assert_eq!(run(&[b"logout\r\n  ", b" "]), joined);
    }

    #[test]
    fn a_released_blank_prefix_reaches_detection_once() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let run = |reads: &[&[u8]]| {
            let mut runtime = initial.clone();
            for read in reads {
                runtime.observe_output(read, &store);
            }
            teardown_line_state(&runtime)
        };

        // In one read the whole line shares the exit read and is no
        // evidence; split, every byte came in a later read and is evidence
        // once.
        let joined = run(&[b"logout\r\n  Cxxx"]);
        assert_eq!(joined.0, 1);
        assert_eq!(joined.1, names(&["generic", "juniper"]));
        assert_eq!(joined.2, "  Cxxx");
        assert_eq!(joined.3, "");
        let split = run(&[b"logout\r\n", b"  ", b"C", b"xxx"]);
        assert_eq!(
            (split.0, &split.1, &split.2),
            (joined.0, &joined.1, &joined.2)
        );
        assert_eq!(split.3, "  Cxxx");
    }

    #[test]
    fn a_long_ordinary_line_keeps_its_start_across_window_trims() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let first = "x".repeat(super::DETECTION_BYTE_INTERVAL);
        let second = format!("Cisco IOS Software{}", "x".repeat(4096));
        let closes = concat!(
            "Connection to sw1 closed.\r\n",
            "Connection to sw1 closed.\r\n"
        );
        let run = |reads: &[&str]| {
            let mut runtime = initial.clone();
            runtime.observe_output(b"logout\r\nlab@sw1> ", &store);
            for read in reads {
                runtime.observe_output(read.as_bytes(), &store);
            }
            runtime.observe_output(closes.as_bytes(), &store);
            teardown_line_state(&runtime)
        };

        let long = format!("{first}{second}");
        let grouped = run(&[&long]);
        assert_eq!(grouped.0, 1);
        assert_eq!(grouped.1, names(&["generic", "juniper"]));
        assert_eq!(run(&[&first, &second]), grouped);

        let all = format!("logout\r\nlab@sw1> {long}{closes}");
        let mut one_read = initial;
        one_read.observe_output(all.as_bytes(), &store);
        assert_eq!(teardown_line_state(&one_read), grouped);
    }

    #[test]
    fn input_partitioning_does_not_change_one_exit_results() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        for (case, before_input, after_input, expected_stack) in [
            (
                "no close line begun",
                "logout\r\n",
                "Connection to sw1 closed.\r\n",
                0,
            ),
            (
                "blank close line prefix begun",
                "logout\r\n  ",
                "Connection to sw1 closed.\r\n",
                1,
            ),
            (
                "close line word begun",
                "logout\r\n  C",
                "onnection to sw1 closed.\r\n",
                1,
            ),
            (
                "begun line resolves as ordinary",
                "logout\r\ns",
                "\r\nConnection to sw1 closed.\r\n",
                0,
            ),
        ] {
            let run = |before_cut: usize, after_cut: usize| {
                let mut runtime = initial.clone();
                runtime.observe_output(&before_input.as_bytes()[..before_cut], &store);
                runtime.observe_output(&before_input.as_bytes()[before_cut..], &store);
                runtime.observe_input(b"x");
                runtime.observe_output(&after_input.as_bytes()[..after_cut], &store);
                runtime.observe_output(&after_input.as_bytes()[after_cut..], &store);
                (runtime.stack_len(), runtime.active_profiles())
            };
            let expected = run(before_input.len(), after_input.len());
            assert_eq!(expected.0, expected_stack, "{case}, whole sides");
            for before_cut in 0..=before_input.len() {
                for after_cut in 0..=after_input.len() {
                    assert_eq!(
                        run(before_cut, after_cut),
                        expected,
                        "{case}, cuts at bytes {before_cut} and {after_cut}"
                    );
                }
            }
        }
    }

    #[test]
    fn blank_only_reads_match_joined_output_at_every_insertion() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let script = "logout\r\nConnection to sw1 closed.\r\n";
        for insertion in 0..=script.len() {
            let joined = format!("{}  {}", &script[..insertion], &script[insertion..]);
            let mut whole = initial.clone();
            whole.observe_output(joined.as_bytes(), &store);

            let mut split = initial.clone();
            split.observe_output(&script.as_bytes()[..insertion], &store);
            split.observe_output(b"  ", &store);
            split.observe_output(&script.as_bytes()[insertion..], &store);
            assert_eq!(
                (split.stack_len(), split.active_profiles()),
                (whole.stack_len(), whole.active_profiles()),
                "blank read inserted at byte {insertion}"
            );
        }
    }

    // Once the owed close and its logout have been consumed, the prompt that
    // follows still begins an ordinary physical line. A window clear cannot
    // turn the continuation of that prompt into another close line.
    #[test]
    fn an_ordinary_line_after_the_owed_close_survives_a_window_clear() {
        let store = ProfileStore::builtin();
        let initial = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let output = concat!(
            "logout\r\n",
            "Connection to sw1 closed.\r\n",
            "lab@sw1> Connection to sw1 closed.\r\n"
        );
        let cut = "logout\r\nConnection to sw1 closed.\r\nlab@sw1> ".len();

        let mut whole = initial.clone();
        whole.observe_output(output.as_bytes(), &store);
        let mut split = initial;
        split.observe_output(&output.as_bytes()[..cut], &store);
        split.observe_output(&output.as_bytes()[cut..], &store);

        assert_eq!(teardown_line_state(&split), teardown_line_state(&whole));
        assert_eq!(split.stack_len(), 1);
        assert_eq!(split.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn a_later_prompt_after_a_tracked_prompt_completion_is_detected() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh sw1\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();

        runtime.observe_output(b"logout\r\nlab@local$ ", &store);
        assert_eq!(runtime.stack_len(), 0);
        assert!(matches!(
            runtime.unfinished_output_line,
            super::UnfinishedOutputLine::Ordinary(super::TrackedLineEvidence::PromptAfterExit)
        ));

        assert_eq!(
            runtime.observe_output(b"continued\r\nFW-EDGE #\r\n", &store),
            None
        );
        assert_eq!(
            runtime.pending_prompt_profiles,
            Some(names(&["generic", "fortinet"]))
        );
        assert_eq!(runtime.pending_prompt_hits, 1);
    }

    #[test]
    fn reload_does_not_erase_a_tracked_ordinary_line_start() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\nlab@sw1> ", &store);
        assert!(matches!(
            runtime.unfinished_output_line,
            super::UnfinishedOutputLine::Ordinary(_)
        ));

        runtime.accept_reload_generation();
        runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);

        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.last_output_line, "");
        assert_eq!(runtime.output_window, "");
    }

    #[test]
    fn a_shared_close_tail_is_not_mistaken_for_a_separate_plain_close() {
        let store = ProfileStore::builtin();
        let output = b"logout\r\nShared connection to sw1 closed.\r\n";
        let cut = b"logout\r\nShared".len();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        runtime.observe_output(&output[..cut], &store);
        runtime.observe_output(&output[cut..], &store);

        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn a_short_non_close_line_does_not_separate_logout_from_its_close() {
        let store = ProfileStore::builtin();
        let output = b"logout\r\ns\r\nConnection to sw1 closed.\r\n";
        let cut = b"logout\r\ns".len();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        runtime.observe_output(&output[..cut], &store);
        runtime.observe_output(&output[cut..], &store);

        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn a_split_second_logout_keeps_trailing_parent_prompt_state() {
        let store = ProfileStore::builtin();
        let mut initial = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        initial.observe_input(b"ssh router-c\r");
        initial.observe_output(b"Cisco IOS Software\n", &store);
        initial.accept_transition();

        let mut whole = initial.clone();
        whole.observe_output(b"logout\r\n", &store);
        whole.observe_output(b"logout\r\nlab@router-a> ", &store);

        let mut split = initial;
        split.observe_output(b"logout\r\nl", &store);
        split.observe_output(b"ogout\r\nlab@router-a> ", &store);

        assert_eq!(split.stack_len(), whole.stack_len());
        assert_eq!(split.active_profiles(), whole.active_profiles());
        assert_eq!(
            split.stack.last().map(|frame| frame.prompt_seen),
            whole.stack.last().map(|frame| frame.prompt_seen)
        );
        assert_eq!(
            split.stack.last().map(|frame| frame.prompt_seen),
            Some(true)
        );
    }

    #[test]
    fn every_cut_in_a_two_logout_burst_unwinds_all_three_connections() {
        let store = ProfileStore::builtin();
        let mut initial = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        initial.observe_input(b"ssh router-c\r");
        initial.observe_output(b"Cisco IOS Software\n", &store);
        initial.accept_transition();
        for (case, output) in [
            (
                "plain logout",
                concat!(
                    "logout\r\n",
                    "logout\r\n",
                    "Connection to router-b closed.\r\n",
                    "Connection to router-a closed.\r\n"
                ),
            ),
            (
                "logout with trailing space",
                concat!(
                    "logout\r\n",
                    "logout \r\n",
                    "Connection to router-b closed.\r\n",
                    "Connection to router-a closed.\r\n"
                ),
            ),
        ] {
            for cut in 0..=output.len() {
                let mut runtime = initial.clone();
                runtime.observe_output(&output.as_bytes()[..cut], &store);
                runtime.observe_output(&output.as_bytes()[cut..], &store);

                assert_eq!(runtime.stack_len(), 0, "{case}, cut at byte {cut}");
                assert_eq!(
                    runtime.active_profiles(),
                    names(&["generic", "linux-unix"]),
                    "{case}, cut at byte {cut}"
                );
            }
        }
    }

    #[test]
    fn two_logout_lines_end_two_connections_at_every_second_logout_cut() {
        let store = ProfileStore::builtin();
        let mut initial = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        initial.observe_input(b"ssh router-c\r");
        initial.observe_output(b"Cisco IOS Software\n", &store);
        initial.accept_transition();
        let output = "logout\r\nlogout\r\nlab@router-a> ";

        let mut whole = initial.clone();
        whole.observe_output(output.as_bytes(), &store);
        assert_eq!(whole.stack_len(), 1, "whole read");
        let expected = (
            whole.stack_len(),
            whole.active_profiles(),
            whole.last_output_line.clone(),
        );

        for cut in 7..=14 {
            let mut split = initial.clone();
            split.observe_output(&output.as_bytes()[..cut], &store);
            split.observe_output(&output.as_bytes()[cut..], &store);
            assert_eq!(
                (
                    split.stack_len(),
                    split.active_profiles(),
                    split.last_output_line.clone(),
                ),
                expected,
                "cut at byte {cut}"
            );
        }
    }

    #[test]
    fn the_close_after_two_logout_lines_is_owed_by_the_second_exit() {
        let store = ProfileStore::builtin();
        let mut initial = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        initial.observe_input(b"ssh router-c\r");
        initial.observe_output(b"Cisco IOS Software\n", &store);
        initial.accept_transition();
        let logouts = "logout\r\nlogout\r\n";
        let close = "Connection to router-b closed.\r\n";

        let mut split = initial.clone();
        split.observe_output(logouts.as_bytes(), &store);
        assert_eq!(split.stack_len(), 1);
        assert!(split.logout_close_due.is_some());
        split.observe_output(close.as_bytes(), &store);
        assert_eq!(split.stack_len(), 1);
        assert_eq!(split.logout_close_due, None);
        split.observe_output(close.as_bytes(), &store);

        let mut whole = initial;
        whole.observe_output(format!("{logouts}{close}{close}").as_bytes(), &store);
        assert_eq!(
            (
                split.stack_len(),
                split.active_profiles(),
                split.last_output_line.clone(),
            ),
            (
                whole.stack_len(),
                whole.active_profiles(),
                whole.last_output_line.clone(),
            )
        );
        assert_eq!(split.stack_len(), 1);
    }

    #[test]
    fn teardown_regression_an_earlier_logout_precedes_a_top_specific_close() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        runtime.observe_input(b"ssh router-c\r");
        runtime.observe_output(b"Cisco IOS Software\n", &store);
        runtime.accept_transition();

        runtime.observe_output(
            concat!(
                "logout\r\n",
                "logout\r\n",
                "Connection to router-c closed.\r\n"
            )
            .as_bytes(),
            &store,
        );

        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    // If the read ends inside a possible close line, later input ends only the
    // wait for a separate line. The rest of this line still belongs to the exit
    // whose `logout` preceded it.
    #[test]
    fn input_does_not_separate_the_two_parts_of_an_owed_close_line() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        runtime.observe_output(b"logout\r\nConnection to sw1 clo", &store);
        runtime.observe_input(b"x");
        assert_eq!(runtime.observe_output(b"sed.\r\n", &store), None);
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));

        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // Once an unfinished candidate completes as ordinary output, input between
    // the reads means a later, complete close line is handled normally.
    #[test]
    fn input_before_a_non_close_partial_leaves_the_next_close_line_unpaired() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");

        runtime.observe_output(b"logout\r\ns", &store);
        runtime.observe_input(b"x");
        assert_eq!(
            runtime.observe_output(b"\r\nConnection to sw1 closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // A line that only starts like a close line is held back while it can
    // still become one, then read as ordinary output. A later close line is
    // still paired with the earlier `logout`.
    #[test]
    fn a_line_that_only_starts_like_a_close_line_does_not_end_the_wait() {
        let store = ProfileStore::builtin();
        for (prefix, remainder) in [("C", "isco IOS Software"), ("s", "w1>")] {
            let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
            runtime.observe_output(format!("logout\r\n{prefix}").as_bytes(), &store);

            assert_eq!(
                runtime.observe_output(
                    format!("{remainder}\r\nConnection to sw1 closed.\r\n").as_bytes(),
                    &store
                ),
                None,
                "{prefix}{remainder}"
            );
            assert_eq!(runtime.stack_len(), 1, "{prefix}{remainder}");
            assert_eq!(
                runtime.active_profiles(),
                names(&["generic", "juniper"]),
                "{prefix}{remainder}"
            );
        }
    }

    // The parent's prompt follows a `logout` that no close line follows. A
    // read that ends inside it, where its first characters could still be
    // the start of a close line, must leave the prompt as readable as one
    // read does: the prompt is seen, it is the last output line, and the
    // typed `ssh` after it is tracked from that prompt.
    #[test]
    fn a_prompt_cut_where_it_could_still_be_a_close_line_is_read_as_a_prompt() {
        let store = ProfileStore::builtin();
        let start = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        let state = |runtime: &ProfileRuntime| {
            (
                runtime.stack_len(),
                runtime.active_profiles(),
                runtime.stack.last().map(|frame| frame.prompt_seen),
                runtime.last_output_line.clone(),
                runtime.pending_parent_prompt.is_some(),
                super::tracks_ordinary_line(&runtime.unfinished_output_line),
            )
        };
        for prompt in [
            "sw1> ",
            "cab@sw1> ",
            "  cab@sw1> ",
            "lab@sw1> ",
            "tab@sw1> ",
            "[lab@sw1 ~]$ ",
            "connor@sw1> ",
        ] {
            let output = format!("logout\r\n{prompt}");
            let run = |cut: Option<usize>| {
                let mut runtime = start.clone();
                runtime.observe_input(b"exit\r");
                match cut {
                    Some(cut) => {
                        runtime.observe_output(&output.as_bytes()[..cut], &store);
                        runtime.observe_output(&output.as_bytes()[cut..], &store);
                    }
                    None => {
                        runtime.observe_output(output.as_bytes(), &store);
                    }
                }
                let at_prompt = state(&runtime);
                runtime.observe_input(b"ssh sw9\r");
                runtime.observe_output(
                    b"ssh sw9\r\n--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@sw9> ",
                    &store,
                );
                (at_prompt, state(&runtime))
            };
            let whole = run(None);
            assert_eq!(whole.0.2, Some(true), "{prompt:?}");
            assert_eq!(whole.0.3, prompt, "{prompt:?}");
            assert!(whole.0.5, "{prompt:?}");
            assert_eq!(whole.1.0, 2, "{prompt:?}");
            for cut in "logout\r\n".len()..output.len() {
                assert_eq!(run(Some(cut)), whole, "{prompt:?} cut at byte {cut}");
            }
        }
    }

    // What cannot be a close line any more is not held back, however much of
    // it comes without a line end.
    #[test]
    fn output_that_stops_looking_like_a_close_line_is_not_held_back() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\nC", &store);
        assert!(matches!(
            runtime.unfinished_output_line,
            super::UnfinishedOutputLine::Candidate(ref text, _) if text == "C"
        ));
        runtime.observe_output(
            "x".repeat(super::CLOSE_MARKER_WINDOW_LIMIT).as_bytes(),
            &store,
        );

        assert!(matches!(
            runtime.unfinished_output_line,
            super::UnfinishedOutputLine::Ordinary(_)
        ));
        assert!(runtime.last_output_line.starts_with("Cxxx"));
        assert_eq!(
            runtime.observe_output(b"\r\nConnection to sw1 closed.\r\n", &store),
            None
        );
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    fn assert_new_partial_close_survives_profile_detection(
        store: &ProfileStore,
        parent: &str,
        child: &str,
        earlier_kept_line: bool,
    ) {
        let output = format!(
            concat!(
                "logout\r\n",
                "Cisco IOS Software\r\n",
                "Connection to {} closed.\r\n",
                "Connection to {} closed.\r\n"
            ),
            child, parent
        );
        let mut whole = juniper_then_cisco(store, "ssh", parent, child);
        whole.observe_output(output.as_bytes(), store);
        let expected = (whole.stack_len(), whole.active_profiles());
        assert_eq!(expected, (0, names(&["generic", "linux-unix"])));

        let first_read = if earlier_kept_line {
            "logout\r\nC"
        } else {
            "logout\r\n"
        };
        let banner_start = if earlier_kept_line { "isco" } else { "Cisco" };
        let second_read = format!("{banner_start} IOS Software\r\nConnection to {child} clo");
        let parent_close = format!("Connection to {parent} closed.\r\n");
        let mut runtime = juniper_then_cisco(store, "ssh", parent, child);
        runtime.observe_output(first_read.as_bytes(), store);
        runtime.observe_output(second_read.as_bytes(), store);
        runtime.observe_output(b"sed.\r\n", store);
        runtime.observe_output(parent_close.as_bytes(), store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            expected,
            "{parent} > {child}"
        );
    }

    #[test]
    fn a_new_partial_close_survives_after_a_kept_line_is_released() {
        let store = ProfileStore::builtin();
        for (parent, child) in [("sw1", "sw1"), ("router-a", "sw1")] {
            assert_new_partial_close_survives_profile_detection(&store, parent, child, true);
        }
    }

    #[test]
    fn a_new_partial_close_survives_without_an_earlier_kept_line() {
        let store = ProfileStore::builtin();
        for (parent, child) in [("sw1", "sw1"), ("router-a", "sw1")] {
            assert_new_partial_close_survives_profile_detection(&store, parent, child, false);
        }
    }

    #[test]
    fn an_overlong_unfinished_close_candidate_is_excluded_through_its_line_end() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\nConnection to ", &store);
        runtime.observe_output(
            "x".repeat(super::CLOSE_MARKER_WINDOW_LIMIT).as_bytes(),
            &store,
        );

        assert!(matches!(
            runtime.unfinished_output_line,
            super::UnfinishedOutputLine::Overlong(_)
        ));
        assert_eq!(
            runtime.observe_output(b"\r\nConnection to sw1 closed.\r\n", &store),
            None
        );
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    #[test]
    fn an_unfinished_candidate_already_overlong_at_logout_is_excluded() {
        let store = ProfileStore::builtin();
        for (unfinished, remainder) in [
            (
                format!(
                    "Connection to {}",
                    "x".repeat(super::CLOSE_MARKER_WINDOW_LIMIT)
                ),
                "Connection to sw1 closed.\r\n",
            ),
            (
                format!("{}C", " ".repeat(super::CLOSE_MARKER_WINDOW_LIMIT)),
                "onnection to sw1 closed.\r\n",
            ),
        ] {
            let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
            runtime.observe_output(format!("logout\r\n{unfinished}").as_bytes(), &store);
            assert!(matches!(
                runtime.unfinished_output_line,
                super::UnfinishedOutputLine::Overlong(_)
            ));

            runtime.observe_input(b"x");
            assert_eq!(runtime.observe_output(remainder.as_bytes(), &store), None);
            assert_eq!(runtime.stack_len(), 1);
            assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        }
    }

    #[test]
    fn teardown_regression_an_overlong_later_line_is_skipped_after_marker_pops() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        runtime.observe_input(b"ssh router-c\r");
        runtime.observe_output(b"Cisco IOS Software\n", &store);
        runtime.accept_transition();
        let unfinished = format!("{}C", " ".repeat(super::CLOSE_MARKER_WINDOW_LIMIT));

        runtime.observe_output(
            format!(
                concat!(
                    "logout\r\n",
                    "logout\r\n",
                    "Connection to router-b closed.\r\n",
                    "{}"
                ),
                unfinished
            )
            .as_bytes(),
            &store,
        );
        assert_eq!(runtime.stack_len(), 1);
        runtime.observe_output(b"Connection to router-a closed.\r\n", &store);
        assert_eq!(runtime.stack_len(), 1);
        runtime.observe_output(b"Connection to router-a closed.\r\n", &store);
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn teardown_with_an_unfinished_close_does_not_hide_the_following_exit() {
        let store = ProfileStore::builtin();
        let nested_ssh = juniper_then_cisco(&store, "ssh", "router-a", "core-sw");
        for (case, child_exit, output) in [
            (
                "plain ssh closes for different hosts",
                "logout\r\nConnection to core-sw closed.\r\n",
                concat!(
                    "logout\r\nConnection to core-sw closed.\r\n",
                    "Connection to router-a closed.\r\n"
                ),
            ),
            (
                "shared ssh closes for different hosts",
                "logout\r\nShared connection to core-sw closed.\r\n",
                concat!(
                    "logout\r\nShared connection to core-sw closed.\r\n",
                    "Shared connection to router-a closed.\r\n"
                ),
            ),
        ] {
            assert_every_two_read_cut_matches_whole(
                &store,
                case,
                &nested_ssh,
                output,
                child_exit.len(),
                0,
                &["generic", "linux-unix"],
            );
        }

        let nested_telnet = juniper_then_cisco(&store, "telnet", "router-a", "core-sw");
        let child_exit = "logout\r\nConnection closed by foreign host.\r\n";
        let output = concat!(
            "logout\r\nConnection closed by foreign host.\r\n",
            "Connection closed by foreign host.\r\n"
        );
        // Two untargeted telnet closes in one read do not unwind two frames
        // on main. Start once CR has completed `logout`; the one-exit test
        // above covers every cut inside that marker. Every later cut through
        // the child close must leave its complete outer close in read two.
        for cut in "logout\r".len()..=child_exit.len() {
            let mut split = nested_telnet.clone();
            split.observe_output(&output.as_bytes()[..cut], &store);
            split.observe_output(&output.as_bytes()[cut..], &store);
            assert_eq!(split.stack_len(), 0, "telnet close cut at byte {cut}");
            assert_eq!(
                split.active_profiles(),
                names(&["generic", "linux-unix"]),
                "telnet close cut at byte {cut}"
            );
        }
    }

    // A read can end between `logout` and the close line after it. That line
    // is still the same exit's, also when it names the outer connection's
    // host: two nested connections to one host have the same target.
    #[test]
    fn a_close_line_in_the_read_after_logout_does_not_end_the_outer_connection() {
        let store = ProfileStore::builtin();
        for close in [
            "Connection to sw1 closed.",
            "Shared connection to sw1 closed.",
        ] {
            for reads in [
                vec![format!("logout\r\n{close}\r\n")],
                vec!["logout\r\n".to_string(), format!("{close}\r\n")],
            ] {
                let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
                runtime.observe_input(b"exit\r");
                for read in &reads {
                    assert_eq!(
                        runtime.observe_output(read.as_bytes(), &store),
                        None,
                        "{reads:?}"
                    );
                }
                assert_eq!(runtime.stack_len(), 1, "{reads:?}");
                // The line is not read again with the output after it.
                assert_eq!(
                    runtime.observe_output(b"lab@sw1> ", &store),
                    None,
                    "{reads:?}"
                );
                assert_eq!(runtime.stack_len(), 1, "{reads:?}");

                // The outer connection still ends on its own close line.
                runtime.observe_input(b"exit\r");
                for read in &reads {
                    runtime.observe_output(read.as_bytes(), &store);
                }
                assert_eq!(
                    runtime.active_profiles(),
                    names(&["generic", "linux-unix"]),
                    "{reads:?}"
                );
                assert_eq!(runtime.stack_len(), 0, "{reads:?}");
            }
        }
    }

    // Telnet's close line names no host, so it can belong to any telnet
    // connection. After a `logout` it is that exit's line in the next read
    // too, not the outer telnet's.
    #[test]
    fn telnet_s_close_line_in_the_read_after_logout_does_not_end_the_outer_telnet() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"telnet router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"telnet core-sw\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 2);

        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(b"logout\r\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(
            runtime.observe_output(b"Connection closed by foreign host.\r\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);

        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(b"logout\r\nConnection closed by foreign host.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // Leaving two nested connections at once prints each one's `logout` and
    // close line. Where the reads end between those lines changes nothing.
    #[test]
    fn leaving_two_nested_connections_at_once_ends_both_in_any_line_grouping() {
        let store = ProfileStore::builtin();
        let lines = [
            "logout\r\n",
            "Connection to core-sw closed.\r\n",
            "logout\r\n",
            "Connection to router-a closed.\r\n",
        ];
        // Bit `index` of `boundaries` ends a read after line `index`.
        for boundaries in 0..8u8 {
            let mut runtime = juniper_in_juniper(&store, "ssh router-a", "ssh core-sw");
            let mut read = String::new();
            for (index, line) in lines.iter().enumerate() {
                read.push_str(line);
                if index == lines.len() - 1 || boundaries & (1 << index) != 0 {
                    runtime.observe_output(read.as_bytes(), &store);
                    read.clear();
                }
            }
            assert_eq!(runtime.stack_len(), 0, "{boundaries:03b}");
            assert_eq!(
                runtime.active_profiles(),
                names(&["generic", "linux-unix"]),
                "{boundaries:03b}"
            );
        }
    }

    // When the close line after a `logout` does not come, the next key ends
    // the wait for it: a close line after that key is read as usual.
    #[test]
    fn after_a_key_the_close_line_ends_the_connection_it_names() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\n", &store);
        assert!(runtime.logout_close_due.is_some());

        runtime.observe_input(b"x");
        assert_eq!(runtime.logout_close_due, None);
        assert_eq!(
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // A focus report is input too, even though it is an escape sequence and
    // not a key that can be part of a command line.
    #[test]
    fn after_a_focus_report_the_close_line_ends_the_connection_it_names() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\n", &store);
        assert!(runtime.logout_close_due.is_some());

        runtime.observe_input(b"\x1b[I");
        assert_eq!(runtime.logout_close_due, None);
        assert_eq!(
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // A parent prompt is output, not input, so it deliberately leaves the
    // wait armed. If no child close line comes, the parent's close is taken
    // as the missing line and the parent's colors stay active.
    #[test]
    fn a_parent_prompt_without_input_leaves_the_close_line_wait_armed() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_then_cisco(&store, "ssh", "router-a", "core-sw");
        runtime.observe_output(b"logout\r\n", &store);
        let due = runtime.logout_close_due;
        assert!(due.is_some());

        runtime.observe_output(b"lab@router-a> ", &store);
        assert_eq!(runtime.logout_close_due, due);
        runtime.observe_output(b"Connection to router-a closed.\r\n", &store);
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
    }

    // `ssh sw2` typed ahead with `exit`, before the first connection's
    // `logout`, or typed between that `logout` and its close line. The next
    // connection's own close line still ends it.
    #[test]
    fn a_connection_typed_ahead_of_the_last_close_line_ends_on_its_own() {
        let store = ProfileStore::builtin();
        for ahead in [true, false] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh sw1\r");
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"])),
                "{ahead}"
            );
            runtime.accept_transition();
            if ahead {
                runtime.observe_input(b"exit\rssh sw2\r");
            } else {
                runtime.observe_input(b"exit\r");
            }
            runtime.observe_output(b"exit\r\nlogout\r\n", &store);
            if !ahead {
                runtime.observe_input(b"ssh sw2\r");
            }
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);
            assert_eq!(runtime.stack_len(), 0, "{ahead}");
            assert_eq!(
                runtime.active_profiles(),
                names(&["generic", "linux-unix"]),
                "{ahead}"
            );

            assert_eq!(
                runtime.observe_output(b"ssh sw2\r\nCisco IOS Software\r\nsw2#", &store),
                Some(names(&["generic", "cisco"])),
                "{ahead}"
            );
            runtime.accept_transition();
            assert_eq!(runtime.stack_len(), 1, "{ahead}");
            assert_eq!(
                runtime.observe_output(b"Connection to sw2 closed.\r\n", &store),
                Some(names(&["generic", "linux-unix"])),
                "{ahead}"
            );
            assert_eq!(runtime.stack_len(), 0, "{ahead}");
        }
    }

    // A connection that opens after a `logout`, with no key typed since,
    // ends on its own close line: the wait for the old one is over.
    #[test]
    fn a_connection_opened_after_logout_ends_on_its_own_close_line() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh sw1\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(b"logout\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        runtime.accept_transition();

        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\r\nsw2#", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // A rejected switch puts back the connection a `logout` ended; its close
    // line then ends it again.
    #[test]
    fn a_close_line_after_a_rejected_logout_return_ends_the_connection_put_back() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh core-sw\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();

        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(b"logout\r\nConnection to core-sw clo", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.reject_transition();
        assert_eq!(runtime.stack_len(), 2);
        assert_eq!(runtime.logout_close_due, None);
        assert!(matches!(
            runtime.unfinished_output_line,
            super::UnfinishedOutputLine::Candidate(ref text, _)
                if text == "Connection to core-sw clo"
        ));
        assert_eq!(
            runtime.observe_output(b"sed.\r\nConnection to core-sw closed.\r\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(runtime.stack_len(), 1);
    }

    // A switch rejected in a later read than the `logout` (its profile set's
    // rules cannot be built) pushed and popped nothing: the connection the
    // `logout` ended is not back. Its close line still ends nothing more, as
    // when the switch is accepted.
    #[test]
    fn a_rejected_switch_after_a_logout_keeps_the_owed_close_line() {
        let store = ProfileStore::builtin();
        let leave = |reject: bool| {
            let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
            runtime.observe_input(b"exit\r");
            assert_eq!(runtime.observe_output(b"logout\r\n", &store), None);
            assert_eq!(
                runtime.observe_output(b"Cisco IOS Software\r\n", &store),
                Some(names(&["generic", "cisco"]))
            );
            if reject {
                runtime.reject_transition();
                assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
            } else {
                runtime.accept_transition();
            }
            runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);
            (runtime.stack_len(), runtime.active_profiles())
        };

        assert_eq!(leave(false), (1, names(&["generic", "cisco"])));
        assert_eq!(leave(true), (1, names(&["generic", "juniper"])));
    }

    // The other shapes whose close line also names the outer connection, with
    // no key typed: an alias of the outer host, telnet in telnet, and the
    // second of two `logout` lines in one read. Each count is the one the
    // same reads give with the switch accepted.
    #[test]
    fn a_rejected_switch_keeps_the_owed_close_line_of_each_nested_shape() {
        let store = ProfileStore::builtin();
        let mut three_deep = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        three_deep.observe_input(b"ssh sw1\r");
        three_deep.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);
        assert_eq!(three_deep.stack_len(), 3);
        for (initial, exit, close) in [
            (
                juniper_in_juniper(&store, "ssh router-a", "ssh alias-a"),
                "logout\r\n",
                "Connection to router-a closed.\r\n",
            ),
            (
                juniper_in_juniper(&store, "telnet sw1", "telnet sw2"),
                "logout\r\n",
                "Connection closed by foreign host.\r\n",
            ),
            (
                three_deep,
                "logout\r\nlogout\r\n",
                "Connection to sw1 closed.\r\n",
            ),
        ] {
            let leave = |reject: bool| {
                let mut runtime = initial.clone();
                assert_eq!(runtime.observe_output(exit.as_bytes(), &store), None);
                assert_eq!(
                    runtime.observe_output(b"Cisco IOS Software\r\n", &store),
                    Some(names(&["generic", "cisco"]))
                );
                if reject {
                    runtime.reject_transition();
                } else {
                    runtime.accept_transition();
                }
                runtime.observe_output(close.as_bytes(), &store);
                (runtime.stack_len(), runtime.active_profiles())
            };
            assert_eq!(leave(false), (1, names(&["generic", "cisco"])), "{close}");
            assert_eq!(leave(true), (1, names(&["generic", "juniper"])), "{close}");
        }
    }

    // The wait still ends when the rejected step popped the connection the
    // `logout` ended, when the close line already came in that step, and
    // when a key was typed before it. The next close line then ends the
    // connection it names.
    #[test]
    fn a_rejected_switch_drops_a_close_line_wait_it_does_not_leave_owed() {
        let store = ProfileStore::builtin();
        let reject = |runtime: &mut ProfileRuntime, read: &[u8], proposed: &[&str]| {
            assert_eq!(runtime.observe_output(read, &store), Some(names(proposed)));
            runtime.reject_transition();
        };
        let cisco_in = |mut runtime: ProfileRuntime| {
            runtime.observe_input(b"ssh c3\r");
            assert_eq!(
                runtime.observe_output(b"Cisco IOS Software\n", &store),
                Some(names(&["generic", "cisco"]))
            );
            runtime.accept_transition();
            runtime
        };

        // The `logout` read itself is rejected: c3 is back.
        let mut runtime = cisco_in(one_juniper_frame(&store, "ssh r1"));
        reject(&mut runtime, b"logout\r\n", &["generic", "juniper"]);
        assert_eq!(runtime.stack_len(), 2);
        runtime.observe_output(b"Connection to c3 closed.\r\n", &store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (1, names(&["generic", "juniper"]))
        );

        // Two `logout` lines in the rejected read: c3 and r2 are back.
        let mut runtime = cisco_in(juniper_in_juniper(&store, "ssh r1", "ssh r2"));
        reject(
            &mut runtime,
            b"logout\r\nlogout\r\n",
            &["generic", "juniper"],
        );
        assert_eq!(runtime.stack_len(), 3);
        runtime.observe_output(b"Connection to c3 closed.\r\n", &store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (2, names(&["generic", "juniper"]))
        );

        // The owed close line came in the rejected read: a second close line
        // is the outer sw1's own.
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\n", &store);
        reject(
            &mut runtime,
            b"Connection to sw1 closed.\r\nCisco IOS Software\r\n",
            &["generic", "cisco"],
        );
        runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (0, names(&["generic", "linux-unix"]))
        );

        // A key typed after the `logout` ended the wait before the switch.
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\n", &store);
        runtime.observe_input(b"\r");
        reject(
            &mut runtime,
            b"Cisco IOS Software\r\n",
            &["generic", "cisco"],
        );
        runtime.observe_output(b"Connection to sw1 closed.\r\n", &store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (0, names(&["generic", "linux-unix"]))
        );
    }

    // A reload keeps the physical line but discards its old wait and detection
    // evidence. Its continuation is ordinary output under the new generation.
    #[test]
    fn a_reload_drops_pending_close_line_tracking() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_input(b"exit\r");
        runtime.observe_output(b"logout\r\nConnection to sw1 clo", &store);
        assert!(runtime.logout_close_due.is_some());
        let line = runtime.unfinished_output_line.clone();
        assert!(matches!(line, super::UnfinishedOutputLine::Candidate(_, _)));

        runtime.accept_reload_generation();
        assert_eq!(runtime.logout_close_due, None);
        assert_eq!(runtime.unfinished_output_line, line);
        assert_eq!(
            runtime.observe_output(b"sed.\r\nConnection to sw1 closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn a_stack_push_or_pop_drops_pending_close_line_tracking() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        runtime.observe_output(b"logout\r\nC", &store);
        let line = runtime.unfinished_output_line.clone();
        assert!(matches!(line, super::UnfinishedOutputLine::Candidate(_, _)));

        runtime.push_frame(super::RemoteAttempt {
            policy: super::ClosePolicy::Generic,
            target: None,
        });
        assert_eq!(runtime.logout_close_due, None);
        assert_eq!(runtime.unfinished_output_line, line);

        runtime.observe_output(b"xxx\r\n", &store);
        runtime.observe_output(b"logout\r\nC", &store);
        let line = runtime.unfinished_output_line.clone();
        assert!(matches!(line, super::UnfinishedOutputLine::Candidate(_, _)));
        let _ = runtime.pop_profile();
        assert_eq!(runtime.logout_close_due, None);
        assert_eq!(runtime.unfinished_output_line, line);
    }

    // Only the first close marker after a `logout` can be its close line. A
    // new `logout` first is the next exit's, and the close line after it in
    // that read is that exit's, as in one read.
    #[test]
    fn a_logout_before_the_close_line_starts_the_next_exit() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_in_juniper(&store, "ssh router-a", "ssh router-b");
        runtime.observe_input(b"ssh router-c\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 3);

        runtime.observe_input(b"exit\rexit\r");
        runtime.observe_output(b"logout\r\n", &store);
        assert_eq!(runtime.stack_len(), 2);
        runtime.observe_output(b"logout\r\nConnection to router-b closed.\r\n", &store);
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // A close line in the exit read still ends that pass. When it arrives in
    // a later read, only the owed line is consumed and the banner remains
    // ordinary profile evidence.
    #[test]
    fn an_owed_close_line_in_a_later_read_leaves_the_rest_of_that_read_as_evidence() {
        let store = ProfileStore::builtin();
        let mut same_read = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        same_read.observe_input(b"exit\r");
        assert_eq!(
            same_read.observe_output(
                b"logout\r\nConnection to sw1 closed.\r\nCisco IOS Software\r\n",
                &store
            ),
            None
        );
        assert_eq!(same_read.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(same_read.stack_len(), 1);

        let mut later_read = juniper_in_juniper(&store, "ssh sw1", "ssh sw1");
        later_read.observe_input(b"exit\r");
        assert_eq!(later_read.observe_output(b"logout\r\n", &store), None);
        assert_eq!(
            later_read.observe_output(
                b"Connection to sw1 closed.\r\nCisco IOS Software\r\n",
                &store
            ),
            Some(names(&["generic", "cisco"]))
        );
        assert_eq!(later_read.active_profiles(), names(&["generic", "cisco"]));
        assert_eq!(later_read.stack_len(), 1);
    }

    #[test]
    fn one_remote_close_unwinds_all_banner_refinements_for_that_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(runtime.stack_len(), 1);

        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn failed_nested_remote_attempt_does_not_pop_the_parent_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);
        runtime.observe_input(b"ssh missing-host\r");

        assert_eq!(
            runtime.observe_output(b"Connection to missing-host closed.\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn edited_nested_attempt_does_not_mask_a_targeted_parent_close() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh hot\x1b[Ds\r");

        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.pending_remote, None);
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn failed_remote_open_followed_by_local_prompt_does_not_create_a_frame() {
        let store = ProfileStore::builtin();

        for failure in [
            "ssh: Could not resolve hostname missing: nodename nor servname provided\nuser@local$ ",
            "ssh: connect to host 192.0.2.10 port 22: Connection refused\nuser@local$ ",
            "user@missing: Permission denied (publickey,password).\nuser@local$ ",
            "Host key verification failed.\nuser@local$ ",
            "kex_exchange_identification: read: Connection reset by peer\nuser@local$ ",
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(b"ssh missing\r");

            assert_eq!(runtime.observe_output(failure.as_bytes(), &store), None);
            assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
            assert_eq!(runtime.stack_len(), 0);
            assert!(runtime.at_local_baseline(&store));

            assert_eq!(
                runtime.observe_output(b"FW-EDGE # ", &store),
                Some(names(&["generic", "fortinet"]))
            );
        }
    }

    #[test]
    fn close_marker_prose_does_not_pop_an_established_remote_profile() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);

        assert_eq!(
            runtime.observe_output(b"Connection closed flag is false\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"warning: channel was not closed by remote host.\n", &store),
            None
        );
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn truncated_close_marker_window_does_not_turn_prose_into_a_teardown_line() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);

        let marker = "connection closed";
        let tail = "x".repeat(super::CLOSE_MARKER_WINDOW_LIMIT - marker.len() - 1);
        let output = format!("status message says {marker}\n{tail}");
        assert_eq!(runtime.observe_output(output.as_bytes(), &store), None);
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn supported_remote_commands_unwind_on_their_protocol_teardown_marker() {
        let store = ProfileStore::builtin();
        for (command, marker) in [
            ("ssh router", "Connection to router closed.\n"),
            ("mosh router", "Connection closed.\n"),
            ("telnet router", "Connection closed by foreign host.\n"),
            ("screen /dev/ttyUSB0", "[screen is terminating]\n"),
            ("cu -l /dev/ttyUSB0", "Disconnected.\n"),
            ("minicom router", "Leaving Minicom..\n"),
            ("picocom /dev/ttyUSB0", "Terminating...\n"),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(format!("{command}\r").as_bytes());
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"]))
            );
            assert_eq!(
                runtime.observe_output(marker.as_bytes(), &store),
                Some(names(&["generic", "linux-unix"])),
                "{command} did not unwind on {marker:?}"
            );
        }
    }

    #[test]
    fn ssh_option_values_with_spaces_preserve_the_close_target() {
        let store = ProfileStore::builtin();

        for command in [
            b"ssh -o \"ProxyCommand foo\" router-a\r".as_slice(),
            b"ssh -o 'ProxyCommand foo' router-a\r".as_slice(),
            b"ssh -o ProxyCommand\\ foo router-a\r".as_slice(),
            b"ssh -P work router-a\r".as_slice(),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(command);
            assert_eq!(
                runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
                Some(names(&["generic", "juniper"]))
            );
            assert_eq!(
                runtime.observe_output(b"Connection to router-a closed.\n", &store),
                Some(names(&["generic", "linux-unix"])),
                "command {command:?} retained the wrong SSH close target"
            );
        }
    }

    #[test]
    fn input_tracking_handles_cancellation_line_kill_and_editing_controls() {
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh cancelled\x03echo ok\r");
        assert_eq!(runtime.pending_remote, None);

        runtime.observe_input(b"ssh cancelled\x15echo ok\r");
        assert_eq!(runtime.pending_remote, None);

        runtime.observe_input(b"ssh hot\x1b[Ds\r");
        assert_eq!(
            runtime.pending_remote,
            Some(super::RemoteAttempt {
                policy: super::ClosePolicy::SshLike,
                target: None,
            })
        );
        runtime.pending_remote = None;

        runtime.observe_input(b"ssh wrong\x17router\r");
        assert_eq!(
            runtime.pending_remote,
            Some(super::RemoteAttempt {
                policy: super::ClosePolicy::SshLike,
                target: None,
            })
        );
        runtime.pending_remote = None;

        runtime.observe_input(b"\x1b[200~ssh router\x1b[201~\r");
        assert_eq!(
            runtime
                .pending_remote
                .as_ref()
                .map(|attempt| attempt.policy),
            Some(super::ClosePolicy::SshLike)
        );
        runtime.pending_remote = None;

        runtime.observe_input(b"ssh\x1bOD router\r");
        assert_eq!(
            runtime.pending_remote,
            Some(super::RemoteAttempt {
                policy: super::ClosePolicy::SshLike,
                target: None,
            })
        );
    }

    // The shell completes a TAB-finished word on screen, so the typed text
    // before the TAB is not the host that the close message will name.
    #[test]
    fn tab_completed_ssh_target_unwinds_on_the_completed_host_close() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh rou\t\r");
        assert_eq!(
            runtime.pending_remote,
            Some(super::RemoteAttempt {
                policy: super::ClosePolicy::SshLike,
                target: None,
            })
        );
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // OpenSSH reports the HostName an ssh_config alias resolves to, not the
    // alias that was typed.
    #[test]
    fn ssh_alias_unwinds_on_its_hostname_close() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh rtr1\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(
            runtime.observe_output(b"Connection to 192.0.2.1 closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // An alias session whose device no profile recognises closes under its
    // HostName while its attempt is still pending. That close ends the
    // attempt, or the next prompt records a connection that never closes.
    #[test]
    fn untracked_alias_close_ends_its_pending_attempt() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh web\r");
        assert_eq!(
            runtime.observe_output(b"ssh web\r\n[admin@web01 ~]$ ", &store),
            None
        );
        runtime.observe_input(b"uptime\r");
        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(
                b"exit\r\nConnection to 192.0.2.10 closed.\r\nuser@laptop:~$ ",
                &store
            ),
            None
        );
        assert_eq!(runtime.pending_remote, None);
        assert_eq!(runtime.observe_output(b"user@laptop:~$ ", &store), None);
        assert_eq!(runtime.stack_len(), 0);
        runtime.observe_input(b"fw\r");
        assert_eq!(
            runtime.observe_output(b"fw\r\nFW-EDGE # ", &store),
            Some(names(&["generic", "fortinet"]))
        );

        // Nested in a tracked connection, the parent stays open.
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@mx1> ", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh web\r");
        assert_eq!(
            runtime.observe_output(b"ssh web\r\n[admin@web01 ~]$ ", &store),
            None
        );
        runtime.observe_input(b"exit\r");
        assert_eq!(
            runtime.observe_output(
                b"exit\r\nConnection to 192.0.2.10 closed.\r\nlab@mx1> ",
                &store
            ),
            None
        );
        assert_eq!(runtime.pending_remote, None);
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"exit\r\nConnection to router-a closed.\r\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn nested_ssh_alias_unwinds_only_its_own_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh rtr2\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 2);

        // A close naming the parent's target is not the child's alias close.
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            None
        );
        assert_eq!(runtime.stack_len(), 2);

        assert_eq!(
            runtime.observe_output(b"Connection to 192.0.2.2 closed.\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 1);
        // The parent saw a nested attempt, so only its own target closes it.
        assert_eq!(
            runtime.observe_output(b"Connection to 192.0.2.1 closed.\n", &store),
            None
        );
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    // Once a nested attempt was typed, a close naming another host may belong
    // to that attempt, so it must not unwind the parent connection.
    #[test]
    fn unmatched_close_after_a_nested_attempt_keeps_the_parent_connection() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh hostb\r");
        assert_eq!(runtime.observe_output(b"hello\n", &store), None);
        for line in [
            &b"show version\r"[..],
            b"show route\r",
            b"show arp\r",
            b"show log\r",
            b"show chassis\r",
        ] {
            runtime.observe_input(line);
        }
        assert_eq!(runtime.pending_remote, None);

        assert_eq!(
            runtime.observe_output(b"Connection to hostb closed.\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn edited_nested_ssh_command_preserves_unknown_target_frame() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));

        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();

        runtime.observe_input(b"ssh hot\x1b[Ds\r");
        assert_eq!(
            runtime.observe_output(b"Version: FortiGate-VM64 v7.4.0\n", &store),
            Some(names(&["generic", "fortinet"]))
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 2);

        assert_eq!(
            runtime.observe_output(b"Connection closed.\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn edited_ssh_from_generic_does_not_learn_remote_linux_as_baseline() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic"]));

        runtime.observe_input(b"ssh hot\x1b[Ds\r");
        assert!(runtime.baseline_locked);
        assert_eq!(
            runtime.observe_output(
                b"OS: Ubuntu 24.04.4 LTS\nKernel: Linux 6.8.0\nTerminal: /dev/pts/1\n",
                &store,
            ),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.stack_len(), 1);

        assert_eq!(
            runtime.observe_output(b"Connection to host closed.\n", &store),
            Some(names(&["generic"]))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn protocol_specific_open_failures_do_not_create_phantom_frames() {
        let store = ProfileStore::builtin();
        for (command, failure) in [
            (
                "telnet missing",
                "telnet: Unable to connect to remote host: Connection refused\nuser@local$ ",
            ),
            (
                "screen missing",
                "Cannot open your terminal '/dev/ttyUSB9' - please check.\nuser@local$ ",
            ),
            (
                "picocom /dev/ttyUSB9",
                "FATAL: cannot open /dev/ttyUSB9: No such file or directory\nuser@local$ ",
            ),
        ] {
            let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
            runtime.observe_input(format!("{command}\r").as_bytes());
            assert_eq!(runtime.observe_output(failure.as_bytes(), &store), None);
            assert_eq!(runtime.stack_len(), 0, "{command} created a phantom frame");
            assert!(runtime.at_local_baseline(&store));
        }
    }

    #[test]
    fn parent_close_during_nested_attempt_unwinds_parent_by_target() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store);
        runtime.observe_input(b"ssh router-b\r");

        assert_eq!(
            runtime.observe_output(b"Disconnected.\nConnection to router-a closed.\n", &store,),
            Some(names(&["generic", "linux-unix"]))
        );
        assert_eq!(runtime.pending_remote, None);
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn prompt_only_detection_requires_repetition_without_input_hint() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic"]));

        assert_eq!(runtime.observe_output(b"labuser@mx480>\n", &store), None);
        assert_eq!(
            runtime.observe_output(b"labuser@mx480>\n", &store),
            Some(names(&["generic", "juniper"]))
        );
    }

    // Overflowing the profile stack must evict the OLDEST entry so the
    // remaining history stays contiguous and pops restore the right profiles.
    // The eviction used to always remove index 1, stranding the oldest entry
    // forever and corrupting the restore order for deeply nested sessions.
    #[test]
    fn profile_stack_overflow_preserves_a_route_to_the_baseline() {
        let mut runtime = ProfileRuntime::new(names(&["generic"]));

        for index in 0..(super::PROFILE_STACK_LIMIT + 2) {
            let switched = runtime.switch_to(
                vec![format!("vendor-{index}")],
                Some(super::RemoteAttempt {
                    policy: super::ClosePolicy::Generic,
                    target: None,
                }),
                false,
            );
            assert!(switched.is_some(), "switch {index} must take effect");
        }

        assert_eq!(runtime.stack_len(), super::PROFILE_STACK_LIMIT);
        assert_eq!(
            runtime.stack.first().map(|frame| frame.profiles.clone()),
            Some(names(&["generic"])),
            "the baseline frame must survive overflow"
        );
        assert_eq!(
            runtime.stack.last().map(|frame| frame.profiles.clone()),
            Some(vec!["vendor-8".to_string()]),
            "newest entry must be the previously active vendor-8"
        );
        while !runtime.stack.is_empty() {
            let _ = runtime.pop_profile();
        }
        assert_eq!(runtime.active_profiles(), names(&["generic"]));
    }

    #[test]
    fn rejected_profile_transition_restores_runtime_state() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(runtime.stack_len(), 1);

        runtime.reject_transition();

        assert_eq!(runtime.active_profiles(), names(&["generic", "linux-unix"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.pending_remote, None);
    }

    #[test]
    fn accepted_profile_transition_discards_rollback_state() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert!(
            runtime
                .observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store)
                .is_some()
        );

        runtime.accept_transition();
        runtime.reject_transition();

        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn rejected_nested_transition_keeps_parent_close_accounting() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert!(
            runtime
                .observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store)
                .is_some()
        );
        runtime.accept_transition();

        runtime.observe_input(b"ssh router-b\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.reject_transition();
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 2);
        assert_eq!(runtime.pending_remote, None);

        assert_eq!(
            runtime.observe_output(b"Connection closed.\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.pending_remote, None);
    }

    #[test]
    fn rejected_nested_transition_survives_additional_nesting() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert!(
            runtime
                .observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store)
                .is_some()
        );
        runtime.accept_transition();

        runtime.observe_input(b"ssh router-b\r");
        assert!(
            runtime
                .observe_output(b"Cisco IOS Software\n", &store)
                .is_some()
        );
        runtime.reject_transition();
        assert_eq!(runtime.stack_len(), 2);

        runtime.observe_input(b"ssh router-c\r");
        assert!(
            runtime
                .observe_output(b"Version: FortiGate-VM64 v7.4.0\n", &store)
                .is_some()
        );
        runtime.accept_transition();
        assert_eq!(runtime.stack_len(), 3);
        assert_eq!(runtime.active_profiles(), names(&["generic", "fortinet"]));

        assert_eq!(
            runtime.observe_output(b"Connection to router-c closed.\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        assert_eq!(runtime.stack_len(), 2);
        assert_eq!(
            runtime.observe_output(b"Connection closed.\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn rejected_prompt_transition_retries_after_reload() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert!(
            runtime
                .observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store)
                .is_some()
        );
        runtime.accept_transition();

        runtime.observe_input(b"ssh firewall\r");
        assert_eq!(
            runtime.observe_output(b"FW-EDGE # ", &store),
            Some(names(&["generic", "fortinet"]))
        );
        runtime.reject_transition();
        assert!(
            runtime
                .stack
                .last()
                .is_some_and(|frame| frame.unresolved_detection)
        );

        runtime.observe_input(b"ssh router-c\r");
        assert_eq!(
            runtime.observe_output(b"Cisco IOS Software\n", &store),
            Some(names(&["generic", "cisco"]))
        );
        runtime.accept_transition();
        assert_eq!(
            runtime.observe_output(b"Connection to router-c closed.\n", &store),
            Some(names(&["generic", "juniper"]))
        );
        runtime.accept_transition();
        assert!(
            runtime
                .stack
                .last()
                .is_some_and(|frame| frame.unresolved_detection),
            "accepting the child close must not resolve its rejected parent"
        );

        runtime.accept_reload_generation();
        assert_eq!(
            runtime.observe_output(b"FW-EDGE # ", &store),
            Some(names(&["generic", "fortinet"]))
        );
        runtime.accept_transition();
        assert!(
            runtime
                .stack
                .last()
                .is_some_and(|frame| !frame.unresolved_detection)
        );
    }

    #[test]
    fn reload_validation_exposes_and_preserves_hidden_profile_frames() {
        let mut store = ProfileStore::builtin();
        store.insert_profile("custom".to_string(), Vec::new(), Vec::new(), Vec::new());
        let mut runtime = ProfileRuntime::new(names(&["generic", "custom"]));
        assert!(
            runtime
                .switch_to(
                    names(&["generic", "juniper"]),
                    Some(super::RemoteAttempt {
                        policy: super::ClosePolicy::SshLike,
                        target: Some("router-a".to_string()),
                    }),
                    false,
                )
                .is_some()
        );
        assert_eq!(runtime.stack_len(), 1);
        assert!(
            runtime
                .profile_sets_for_reload()
                .contains(&names(&["generic", "custom"]))
        );

        runtime.accept_reload_generation();

        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.stack.first().map(|frame| frame.profiles.clone()),
            Some(names(&["generic", "custom"]))
        );
        assert_eq!(runtime.baseline_profiles, names(&["generic", "custom"]));
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "custom"]))
        );
    }

    #[test]
    fn reload_preserves_same_profile_nesting() {
        let store = ProfileStore::builtin();
        let mut runtime = ProfileRuntime::new(names(&["generic", "linux-unix"]));
        runtime.observe_input(b"ssh router-a\r");
        assert!(
            runtime
                .observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store)
                .is_some()
        );
        runtime.accept_transition();
        runtime.observe_input(b"ssh router-b\r");
        assert_eq!(
            runtime.observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &store),
            None
        );
        assert_eq!(runtime.stack_len(), 2);

        runtime.accept_reload_generation();

        assert_eq!(runtime.stack_len(), 2);
        assert_eq!(
            runtime.observe_output(b"Connection to router-b closed.\n", &store),
            None
        );
        assert_eq!(runtime.active_profiles(), names(&["generic", "juniper"]));
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(
            runtime.observe_output(b"Connection to router-a closed.\n", &store),
            Some(names(&["generic", "linux-unix"]))
        );
    }

    #[test]
    fn reload_preserves_pending_remote_detection_hint() {
        let mut runtime = ProfileRuntime::new(names(&["generic", "juniper"]));
        runtime.observe_input(b"ssh router-b\r");

        runtime.accept_reload_generation();

        assert_eq!(
            runtime
                .pending_remote
                .as_ref()
                .and_then(|attempt| attempt.target.as_deref()),
            Some("router-b")
        );
        assert!(runtime.baseline_locked);
    }
}

/// Leaving a nested device: C-2b (`exit`, a device's own bracketed close and
/// the parent's waiting prompt) and C-2c (Ctrl-], `quit`, telnet's own echo
/// and close line). Witnesses from design reviews 44, 54 and 68, replayed at
/// the runtime's seam the way a PTY delivers them.
#[cfg(test)]
mod leave_tests {
    use super::ProfileRuntime;
    use crate::profiles::ProfileStore;

    const LOCAL: &[&str] = &["generic", "linux-unix"];
    const CISCO: &[&str] = &["generic", "cisco"];
    const JUNIPER: &[&str] = &["generic", "juniper"];
    const ARISTA: &[&str] = &["generic", "arista"];
    const BRACKET: &str = "[Connection to sw2 closed by foreign host]";

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    /// Output as a PTY passes it on: `\n` becomes `\r\n`.
    fn crlf(text: &str) -> String {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    }

    /// How a terminal in canonical mode echoes typed bytes: control bytes as
    /// `^X`.
    fn echo(typed: &str) -> String {
        typed
            .chars()
            .map(|ch| match ch {
                ch if (ch as u32) < 0x20 => format!("^{}", ((ch as u8) + 0x40) as char),
                ch => ch.to_string(),
            })
            .collect()
    }

    /// A local shell waiting at `user@laptop:~$ `.
    fn local(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = ProfileRuntime::new(names(LOCAL));
        runtime.observe_output(b"user@laptop:~$ ", store);
        runtime
    }

    /// Types `typed` and Enter, the way a person does: the keys are read
    /// with their echo, Enter with its line end. Then each chunk of the reply
    /// arrives in its own read. Returns the last profile change.
    fn step(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        typed: &str,
        reply: &[&str],
    ) -> Option<Vec<String>> {
        let mut last = None;
        runtime.observe_input(typed.as_bytes());
        last = runtime
            .observe_output(echo(typed).as_bytes(), store)
            .or(last);
        runtime.observe_input(b"\r");
        last = runtime.observe_output(b"\r\n", store).or(last);
        for chunk in reply {
            last = runtime
                .observe_output(crlf(chunk).as_bytes(), store)
                .or(last);
        }
        last
    }

    /// A raw-mode program: it echoes nothing itself.
    fn step_raw(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        keys: &[u8],
        reply: &[&str],
    ) -> Option<Vec<String>> {
        let mut last = None;
        runtime.observe_input(keys);
        for chunk in reply {
            last = runtime.observe_output(chunk.as_bytes(), store).or(last);
        }
        last
    }

    /// `ssh sw1` (Cisco, `sw1#`), then `ssh -l admin sw2` (Junos).
    fn cisco_then_juniper(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = local(store);
        assert_eq!(
            step(
                &mut runtime,
                store,
                "ssh sw1",
                &["Cisco IOS Software\nsw1#"]
            ),
            Some(names(CISCO))
        );
        assert_eq!(
            step(
                &mut runtime,
                store,
                "ssh -l admin sw2",
                &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw2> "]
            ),
            Some(names(JUNIPER))
        );
        runtime
    }

    fn cisco_juniper_arista(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = cisco_then_juniper(store);
        assert_eq!(
            step(
                &mut runtime,
                store,
                "ssh leaf3",
                &["Arista Networks EOS version 4.31\nleaf3#"]
            ),
            Some(names(ARISTA))
        );
        assert_eq!(runtime.stack_len(), 3);
        runtime
    }

    fn juniper_with_local_parent(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = local(store);
        step(
            &mut runtime,
            store,
            "ssh sw1",
            &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw1> "],
        );
        runtime.accept_transition();
        runtime
    }

    fn assert_local_after_parent_proof(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        before_proof: &str,
        after_proof: &str,
    ) {
        runtime.observe_input(b"exit\r");
        let confirming = format!(
            "{before_proof}[Connection to sw1 closed by foreign host]\r\nuser@laptop:~$ \r\n{after_proof}"
        );
        for read in [confirming.as_bytes(), b"test\r\n", b"user@laptop:~$ \r\n"] {
            if runtime.observe_output(read, store).is_some() {
                runtime.accept_transition();
            }
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (0, names(LOCAL)),
                "after {read:?}, child output {before_proof:?}"
            );
        }
    }

    #[test]
    fn parent_proof_child_close_is_not_parent_evidence() {
        let store = ProfileStore::builtin();
        let initial = juniper_with_local_parent(&store);
        // 1.6.6 and 1.6.7 stay local with the child line absent or Xisco
        // in its target. With Cisco there both releases open a false frame.
        for prefix in [
            "\r\n",
            "\r\nConnection to Xisco IOS Software closed.\r\n",
            "\r\nConnection to Cisco IOS Software closed.\r\n",
        ] {
            assert_local_after_parent_proof(&mut initial.clone(), &store, prefix, "");
        }
    }

    #[test]
    fn parent_proof_child_banner_is_not_parent_evidence() {
        let store = ProfileStore::builtin();
        let initial = juniper_with_local_parent(&store);
        // The deleted and Xisco banner controls stay local on both releases.
        for prefix in [
            "\r\n",
            "\r\nXisco IOS Software\r\n",
            "\r\nCisco IOS Software\r\n",
        ] {
            assert_local_after_parent_proof(&mut initial.clone(), &store, prefix, "");
        }
    }

    #[test]
    fn parent_proof_held_close_and_parent_banner_share_the_confirming_read() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_with_local_parent(&store);
        step(
            &mut runtime,
            &store,
            "ssh sw2",
            &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw2> "],
        );
        runtime.accept_transition();
        runtime.observe_output(b"\r\nlogout\r\nC", &store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (1, names(JUNIPER))
        );
        // Both release controls stay local when both vendor signals in the
        // proof read are deleted or replaced. With the Aruba banner present
        // they open Aruba on the next read. Its later reprint remains usable.
        assert_local_after_parent_proof(
            &mut runtime,
            &store,
            "onnection to Cisco IOS Software closed.\r\n",
            "report ready\r\nArubaOS-CX Version 10.07\r\n",
        );
        runtime.observe_output(b"ArubaOS-CX Version 10.07\r\n", &store);
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (1, names(&["generic", "arubacx"]))
        );
    }

    #[test]
    fn parent_proof_does_not_seed_either_window_with_the_prompt() {
        let store = ProfileStore::builtin();
        let mut runtime = juniper_with_local_parent(&store);
        runtime.observe_input(b"exit\r");
        runtime.observe_output(
            b"\r\n[Connection to sw1 closed by foreign host]\r\nuser@laptop:~$ \r\n",
            &store,
        );
        assert_eq!(
            (runtime.stack_len(), runtime.active_profiles()),
            (0, names(LOCAL))
        );
        // The prompt proves the pop. The next read starts parent detection.
        assert_eq!(
            (&*runtime.output_window, &*runtime.output_window_lower),
            ("", "")
        );
    }

    #[test]
    fn marker_evidence_parent_confirmation_excludes_the_held_keyword() {
        let store = ProfileStore::builtin();
        // The tail-absent control and the 1.6.6 split trace both stay local
        // on the read after confirmation, when the saved window is scanned.
        for first in [&b"logout\r\n"[..], b"logout\r\nConnection to Arista"] {
            let mut runtime = cisco_then_juniper(&store);
            runtime.observe_output(first, &store);
            assert_eq!(runtime.stack_len(), 1);
            assert_eq!(runtime.active_profiles(), names(CISCO));
            runtime.observe_input(b"exit\r");
            runtime.observe_output(
                b" Networks EOS closed.\r\n[Connection to sw1 closed by foreign host]\r\nuser@laptop:~$ \r\n",
                &store,
            );
            assert_eq!(runtime.stack_len(), 0);
            assert_eq!(runtime.active_profiles(), names(LOCAL));
            runtime.observe_output(b"test\r\n", &store);
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (0, names(LOCAL))
            );
        }
    }

    #[test]
    fn marker_evidence_second_pop_after_a_confirming_echo_starts_a_new_marker() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_juniper_arista(&store);
        runtime.observe_input(b"exit\r");
        runtime.observe_output(
            b"\r\n[Connection to leaf3 closed by foreign host]\r\nlab@sw2> ",
            &store,
        );
        assert_eq!(runtime.stack_len(), 3);
        runtime.observe_input(b"v\r");
        runtime.observe_output(b"v\r\nConnection to sw2 closed.\r\nC", &store);
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(CISCO));
        runtime.observe_output(b"onnection to sw1 closed.\r\n", &store);
        // A whole sw1 close after the same two pops returns to local on 1.6.6.
        assert_eq!(runtime.stack_len(), 0);
        assert_eq!(runtime.active_profiles(), names(LOCAL));
    }

    #[test]
    fn marker_evidence_a_completed_line_after_the_parent_proof_is_exit_output() {
        let store = ProfileStore::builtin();
        let mut initial = local(&store);
        step(
            &mut initial,
            &store,
            "ssh sw1",
            &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw1> "],
        );
        initial.observe_input(b"exit\r");
        let proof = b"\r\n[Connection to sw1 closed by foreign host]\r\nuser@laptop:~$ \r\n";
        for tail in [&b""[..], b"Connection to Cisco IOS Software closed.\r"] {
            let mut runtime = initial.clone();
            runtime.observe_output(&[&proof[..], tail].concat(), &store);
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (0, names(LOCAL))
            );
            // Relational guard: LF has the same result with or without the
            // previous read's post-proof tail. Local is the tail-absent
            // control. Both releases open Cisco at this cut with the tail.
            runtime.observe_output(b"\n", &store);
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (0, names(LOCAL))
            );
        }
    }

    #[test]
    fn marker_evidence_a_held_middle_read_is_not_replayed_after_a_typed_return() {
        let store = ProfileStore::builtin();
        for first in [&b"\r\nlogout\r\n"[..], b"\r\nlogout\r\nC"] {
            let mut runtime = cisco_then_juniper(&store);
            runtime.observe_output(first, &store);
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (1, names(CISCO))
            );
            runtime.observe_input(b"exit\r");
            runtime.observe_output(b"onnection to C", &store);
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (1, names(CISCO))
            );
            runtime.observe_output(
                b"isco IOS Software closed.\r\n[Connection to sw1 closed by foreign host]\r\nuser@laptop:~$ \r\n",
                &store,
            );
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (0, names(LOCAL))
            );
            // Relational guard: dropping the initial C preserves every
            // later read and the local result of the tail-absent control.
            // This comparison alone cannot detect evidence both paths keep.
            runtime.observe_output(b"test\r\n", &store);
            assert_eq!(
                (runtime.stack_len(), runtime.active_profiles()),
                (0, names(LOCAL))
            );
        }
    }

    #[test]
    fn marker_tail_a_typed_return_keeps_the_sliced_evidence() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        runtime.observe_output(b"logout\r\nC", &store);
        runtime.observe_input(b"exit\r");
        runtime.observe_output(
            b"isco IOS Software\r\n[Connection to sw1 closed by foreign host]\r\nuser@laptop:~$ \r\n",
            &store,
        );
        runtime.observe_output(b"test\r\n", &store);
        // The expected local state is the exact 1.6.6 local-owed trace; 1.6.7
        // keeps a Cisco frame because it appends the unsliced held evidence.
        assert_eq!(runtime.stack_len(), 0);
        assert_eq!(runtime.active_profiles(), names(LOCAL));
    }

    #[test]
    fn marker_tail_output_after_a_confirmed_command_echo_is_parent_evidence() {
        let store = ProfileStore::builtin();
        let mut runtime = local(&store);
        step(
            &mut runtime,
            &store,
            "ssh sw1",
            &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw1> "],
        );
        step(
            &mut runtime,
            &store,
            "ssh sw2",
            &["Cisco IOS Software\nsw2#"],
        );
        runtime.observe_input(b"exit\r");
        runtime.observe_output(
            b"\r\n[Connection to sw2 closed by foreign host]\r\nlab@sw1> ",
            &store,
        );
        runtime.observe_input(b"v\r");
        runtime.observe_output(b"v\r\n[screen is terminating]\r\nC", &store);
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
        runtime.observe_output(b"isco IOS Software\r\n", &store);
        // Green guard on 1.6.7, sourced from the 1.6.6
        // echo-rest-marker-two-pass trace.
        assert_eq!(runtime.stack_len(), 1);
        assert_eq!(runtime.active_profiles(), names(CISCO));
    }

    #[test]
    fn marker_tail_marker_length_limit_matches_whole_later_controls() {
        let store = ProfileStore::builtin();

        // The expected values come from the marker arriving whole in a later
        // read (cut 0), which 1.6.7 already does. The other cuts put the
        // start of the marker line in the read of the exit: one blank, and
        // everything up to the middle of the close text.
        for (length, expected) in [(255, "1:cisco"), (256, "1:cisco"), (257, "2:juniper")] {
            let body = "Connection to sw2 closed.";
            let marker = format!("{}{body}\r\n", " ".repeat(length - body.len() - 2));
            assert_eq!(marker.len(), length);
            for cut in [0, 1, length - 12] {
                let mut runtime = cisco_juniper_arista(&store);
                let exit_read = format!("Connection to leaf3 closed.\r\n{}", &marker[..cut]);
                runtime.observe_output(exit_read.as_bytes(), &store);
                runtime.observe_output(&marker.as_bytes()[cut..], &store);
                let active = runtime.active_profiles();
                let state = format!(
                    "{}:{}",
                    runtime.stack_len(),
                    active.last().map_or("", String::as_str)
                );
                assert_eq!(state, expected, "{length}-byte marker, cut at byte {cut}");
            }
        }
    }

    #[test]
    fn marker_tail_mixed_host_guard_keeps_the_current_frame() {
        let store = ProfileStore::builtin();
        let marker = "Connection to sw1 closed.\r\n";
        // The expected value comes from the marker arriving whole in a later
        // read (cut 0), which 1.6.7 already does; the other cuts put its
        // start in the read of the exit.
        for cut in [0, 1, 14] {
            let mut runtime = cisco_juniper_arista(&store);
            let exit_read = format!("Connection to leaf3 closed.\r\n{}", &marker[..cut]);
            runtime.observe_output(exit_read.as_bytes(), &store);
            runtime.observe_output(&marker.as_bytes()[cut..], &store);
            let active = runtime.active_profiles();
            let state = format!(
                "{}:{}",
                runtime.stack_len(),
                active.last().map_or("", String::as_str)
            );
            assert_eq!(state, "2:juniper", "cut at byte {cut}");
        }
    }

    #[test]
    fn marker_tail_logout_control_pops_the_current_frame() {
        let store = ProfileStore::builtin();
        let marker = "logout\r\n";
        // The expected value comes from the logout arriving whole in a later
        // read (cut 0), which 1.6.7 already does; the other cuts put its
        // start in the read of the exit.
        for cut in [0, 1, 4] {
            let mut runtime = cisco_juniper_arista(&store);
            let exit_read = format!("Connection to leaf3 closed.\r\n{}", &marker[..cut]);
            runtime.observe_output(exit_read.as_bytes(), &store);
            runtime.observe_output(&marker.as_bytes()[cut..], &store);
            let active = runtime.active_profiles();
            let state = format!(
                "{}:{}",
                runtime.stack_len(),
                active.last().map_or("", String::as_str)
            );
            assert_eq!(state, "1:cisco", "cut at byte {cut}");
        }
    }

    /// The same, with a nested shell entered on sw2 first.
    fn cisco_then_juniper_shell(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = cisco_then_juniper(store);
        step(&mut runtime, store, "start shell", &["[admin@sw2 ~]$ "]);
        runtime
    }

    /// Types `exit` and feeds `reply` (already in PTY form) split into reads
    /// at `splits`.
    fn exit_with(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        reply: &str,
        splits: &[usize],
    ) -> Option<Vec<String>> {
        let mut last = None;
        runtime.observe_input(b"exit");
        runtime.observe_output(b"exit", store);
        runtime.observe_input(b"\r");
        let bytes = reply.as_bytes();
        let mut start = 0;
        for &end in splits.iter().chain(std::iter::once(&bytes.len())) {
            last = runtime.observe_output(&bytes[start..end], store).or(last);
            start = end;
        }
        last
    }

    /// The first command typed at the waiting prompt: `s` read with its
    /// echo, then Enter with its line end. The colors may change only at the
    /// echo of the Enter (review 81).
    fn key(runtime: &mut ProfileRuntime, store: &ProfileStore) -> Option<Vec<String>> {
        runtime.observe_input(b"s");
        assert_eq!(
            runtime.observe_output(b"s", store),
            None,
            "the echo of a key alone does not confirm"
        );
        runtime.observe_input(b"\r");
        runtime.observe_output(b"\r\n", store)
    }

    /// Asserts the child is still the active connection and answers a
    /// command in its own colors.
    fn assert_child_kept(runtime: &mut ProfileRuntime, store: &ProfileStore, child: &[&str]) {
        step(
            runtime,
            store,
            "show version",
            &["Hostname: sw2\nlab@sw2> "],
        );
        assert_eq!(runtime.active_profiles(), names(child));
    }

    fn genuine_reply() -> String {
        format!("\r\n{BRACKET}\r\nsw1#")
    }

    // C-2b, genuine closes.

    #[test]
    fn c2b_parent_prompt_waiting_after_the_bracket_returns_at_the_first_command_s_enter() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        assert_eq!(exit_with(&mut runtime, &store, &genuine_reply(), &[]), None);
        // The parent prompt waits; the echo of the whole line typed at it,
        // up to its Enter, proves it.
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
        assert_eq!(runtime.stack_len(), 1);
        step(
            &mut runtime,
            &store,
            "show version",
            &["Hostname: sw1\nsw1#"],
        );
        assert_eq!(runtime.active_profiles(), names(CISCO));
    }

    #[test]
    fn c2b_genuine_close_bytes_split_at_every_position_return_alike() {
        let store = ProfileStore::builtin();
        let reply = genuine_reply();
        for split in 1..reply.len() {
            let mut runtime = cisco_then_juniper(&store);
            assert_eq!(
                exit_with(&mut runtime, &store, &reply, &[split]),
                None,
                "split at {split}"
            );
            assert_eq!(
                key(&mut runtime, &store),
                Some(names(CISCO)),
                "split at {split}"
            );
            assert_eq!(runtime.stack_len(), 1, "split at {split}");
        }
    }

    #[test]
    fn c2b_nested_exits_return_one_level_each() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        assert_eq!(
            step(
                &mut runtime,
                &store,
                "ssh leaf3",
                &["Arista Networks EOS version 4.31\nleaf3#"]
            ),
            Some(names(ARISTA))
        );
        exit_with(
            &mut runtime,
            &store,
            "\r\n[Connection to leaf3 closed by foreign host]\r\nlab@sw2> ",
            &[],
        );
        assert_eq!(key(&mut runtime, &store), Some(names(JUNIPER)));
        runtime.observe_input(b"\x7f");
        runtime.observe_output(b"\x08 \x08", &store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn c2b_parent_prompt_split_across_reads_is_the_parent_prompt() {
        // The read loop passes visible bytes, so a colored prompt arrives
        // here as its text; the scenario runs cover the colors.
        let store = ProfileStore::builtin();
        // The prompt itself split across reads.
        let mut runtime = cisco_then_juniper(&store);
        exit_with(
            &mut runtime,
            &store,
            &format!("\r\n{BRACKET}\r\nsw1#"),
            &[47],
        );
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
    }

    #[test]
    fn c2b_complete_parent_prompt_line_followed_by_output_returns_at_once() {
        let store = ProfileStore::builtin();
        let filler = format!("{}\r\n", "x".repeat(380));
        for splits in [&[][..], &[50][..]] {
            let mut runtime = cisco_then_juniper(&store);
            assert_eq!(
                exit_with(
                    &mut runtime,
                    &store,
                    &format!("\r\n{BRACKET}\r\nsw1#\r\n{filler}"),
                    splits
                ),
                Some(names(CISCO)),
                "{splits:?}"
            );
        }
    }

    // C-2b, the unfinished line (review 68, must-change 1).

    #[test]
    fn c2b_unfinished_line_that_starts_like_the_parent_prompt_is_not_it() {
        let store = ProfileStore::builtin();
        let reply = format!("\r\n{BRACKET}\r\nsw1#backup\r\nlab@sw2> ");
        let prefix_end = reply.find("backup").expect("prefix");
        let mut splits: Vec<Vec<usize>> = vec![vec![], vec![prefix_end]];
        splits.extend((1..reply.len()).map(|split| vec![split]));
        for split in splits {
            let mut runtime = cisco_then_juniper_shell(&store);
            assert_eq!(
                exit_with(&mut runtime, &store, &reply, &split),
                None,
                "split at {split:?}"
            );
            assert_child_kept(&mut runtime, &store, JUNIPER);
            assert_eq!(runtime.stack_len(), 2, "split at {split:?}");
        }
    }

    #[test]
    fn c2b_key_typed_while_the_line_still_goes_on_is_not_a_waiting_prompt() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper_shell(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        // A key typed while `sw1#` is the last output, but the next output
        // is the rest of a line still in flight, not the key's echo.
        runtime.observe_input(b"s");
        assert_eq!(
            runtime.observe_output(b"backup\r\nlab@sw2> s", &store),
            None
        );
        assert_child_kept(&mut runtime, &store, JUNIPER);
        assert_eq!(runtime.stack_len(), 2);
    }

    #[test]
    fn c2b_pasted_exit_returns_like_a_typed_one() {
        // The paste-end marker comes after the Enter inside the paste; it is
        // not a key typed ahead of the output.
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        runtime.observe_input(b"\x1b[200~exit\r\x1b[201~");
        runtime.observe_output(format!("exit{}", genuine_reply()).as_bytes(), &store);
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
    }

    // C-2b, the whole typed line (review 81, must-fix 1).

    /// After the genuine reply: `input` and `output` chunks in the order
    /// listed. Returns the last profile change, and the index of the chunk
    /// that made it.
    fn at_parent_prompt(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        exchange: &[(&[u8], &[u8])],
    ) -> Option<(usize, Vec<String>)> {
        let mut last = None;
        for (index, (input, output)) in exchange.iter().enumerate() {
            runtime.observe_input(input);
            if let Some(profiles) = runtime.observe_output(output, store) {
                last = Some((index, profiles));
            }
        }
        last
    }

    /// `bytes` split into reads at `split` (0: one read).
    fn reads(bytes: &[u8], split: usize) -> Vec<&[u8]> {
        if split == 0 || split >= bytes.len() {
            vec![bytes]
        } else {
            vec![&bytes[..split], &bytes[split..]]
        }
    }

    #[test]
    fn c2b_the_whole_line_and_its_enter_confirm_in_any_read_grouping() {
        let store = ProfileStore::builtin();
        let typed = b"show version\r";
        let echo = b"show version\r\nHostname: sw1\r\nsw1#";
        let enter_echo = echo.iter().position(|byte| *byte == b'\r').expect("cr");
        // Each key read with its echo.
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        let mut exchange: Vec<(&[u8], &[u8])> = (0..enter_echo)
            .map(|at| (&typed[at..=at], &echo[at..=at]))
            .collect();
        exchange.push((&typed[enter_echo..], &echo[enter_echo..]));
        assert_eq!(
            at_parent_prompt(&mut runtime, &store, &exchange),
            Some((enter_echo, names(CISCO))),
            "the colors change at the Enter's echo, not before"
        );
        // Typed fast or pasted: every key and the Enter read before any
        // echo, which then comes split at every position.
        for split in 0..echo.len() {
            let mut runtime = cisco_then_juniper(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            let chunks = reads(echo, split);
            let mut exchange: Vec<(&[u8], &[u8])> = vec![(typed, chunks[0])];
            exchange.extend(chunks[1..].iter().map(|chunk| (&b""[..], *chunk)));
            let expected_chunk = usize::from(split != 0 && split <= enter_echo);
            assert_eq!(
                at_parent_prompt(&mut runtime, &store, &exchange),
                Some((expected_chunk, names(CISCO))),
                "split at {split}"
            );
            assert_eq!(runtime.stack_len(), 1, "split at {split}");
        }
    }

    #[test]
    fn c2b_a_line_that_goes_on_with_the_typed_key_is_not_its_echo() {
        // Review 81's witness: still connected, echo off. The key is `b`
        // and the line goes on with `backup`, with or without the Enter read
        // first, the continuation split at every position.
        let store = ProfileStore::builtin();
        let continuation = b"backup\r\nlab@sw2> ";
        for typed in [&b"b"[..], b"b\r"] {
            for split in 0..continuation.len() {
                let mut runtime = cisco_then_juniper_shell(&store);
                exit_with(&mut runtime, &store, &genuine_reply(), &[]);
                let chunks = reads(continuation, split);
                let mut exchange: Vec<(&[u8], &[u8])> = vec![(typed, chunks[0])];
                exchange.extend(chunks[1..].iter().map(|chunk| (&b""[..], *chunk)));
                assert_eq!(
                    at_parent_prompt(&mut runtime, &store, &exchange),
                    None,
                    "typed {typed:?}, split at {split}"
                );
                assert_child_kept(&mut runtime, &store, JUNIPER);
                assert_eq!(runtime.stack_len(), 2, "typed {typed:?}, split at {split}");
            }
        }
    }

    #[test]
    fn c2b_a_line_that_goes_on_with_part_of_the_typed_line_is_not_its_echo() {
        let store = ProfileStore::builtin();
        for (name, typed, continuation) in [
            (
                "the first two bytes",
                &b"ba\r"[..],
                &b"backup\r\nlab@sw2> "[..],
            ),
            ("all bytes but the last", b"backup\r", b"backu\r\nlab@sw2> "),
            (
                "all bytes, then not the Enter",
                b"backup\r",
                b"backupx\r\nlab@sw2> ",
            ),
        ] {
            for split in 0..continuation.len() {
                let mut runtime = cisco_then_juniper_shell(&store);
                exit_with(&mut runtime, &store, &genuine_reply(), &[]);
                let chunks = reads(continuation, split);
                let mut exchange: Vec<(&[u8], &[u8])> = vec![(typed, chunks[0])];
                exchange.extend(chunks[1..].iter().map(|chunk| (&b""[..], *chunk)));
                assert_eq!(
                    at_parent_prompt(&mut runtime, &store, &exchange),
                    None,
                    "{name}, split at {split}"
                );
                assert_child_kept(&mut runtime, &store, JUNIPER);
            }
        }
    }

    #[test]
    fn c2b_output_between_two_echoes_keeps_the_child() {
        let store = ProfileStore::builtin();
        for exchange in [
            // A log line between the echo of `s` and the echo of `h`.
            vec![
                (&b"s"[..], &b"s"[..]),
                (b"", b"\r\n%SYS-5-CONFIG_I: Configured\r\n"),
                (b"h\r", b"h\r\n"),
            ],
            // Both keys read first; a byte that is neither echo in between.
            vec![(&b"sh\r"[..], &b"s"[..]), (b"", b"x"), (b"", b"h\r\n")],
            // More output than was typed, before the Enter.
            vec![(&b"s"[..], &b"sh"[..]), (b"\r", b"\r\n")],
        ] {
            let mut runtime = cisco_then_juniper_shell(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            assert_eq!(
                at_parent_prompt(&mut runtime, &store, &exchange),
                None,
                "{exchange:?}"
            );
            assert_eq!(runtime.stack_len(), 2, "{exchange:?}");
        }
    }

    #[test]
    fn c2b_keys_whose_echo_cannot_be_matched_keep_the_child() {
        // Backspace, Ctrl-U and Tab are echoed or completed in ways the
        // rule does not try to model.
        let store = ProfileStore::builtin();
        for (typed, echo) in [
            (&b"sx\x7fh\r"[..], &b"sx\x08 \x08h\r\n"[..]),
            (b"x\x15sh\r", b"x\r\x1b[Ksh\r\n"),
            (b"sh\t\r", b"show \r\n"),
            // A control key the device shows nothing for still ends it.
            (b"s\x01h\r", b"sh\r\n"),
        ] {
            let mut runtime = cisco_then_juniper_shell(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            assert_eq!(
                at_parent_prompt(&mut runtime, &store, &[(typed, echo)]),
                None,
                "{typed:?}"
            );
            assert_eq!(runtime.stack_len(), 2, "{typed:?}");
        }
    }

    #[test]
    fn c2b_a_pasted_command_at_the_parent_prompt_confirms() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        assert_eq!(
            at_parent_prompt(
                &mut runtime,
                &store,
                &[(
                    b"\x1b[200~show version\r\x1b[201~",
                    b"show version\r\nHostname: sw1\r\nsw1#"
                )]
            ),
            Some((0, names(CISCO)))
        );
    }

    #[test]
    fn c2b_keys_typed_before_the_parent_prompt_keep_the_child() {
        // The next command typed ahead, before the close arrives.
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        runtime.observe_input(b"exit\r");
        runtime.observe_input(b"show version\r");
        assert_eq!(
            runtime.observe_output(
                format!(
                    "exit{}show version\r\nHostname: sw1\r\nsw1#",
                    genuine_reply()
                )
                .as_bytes(),
                &store
            ),
            None
        );
        assert_eq!(runtime.stack_len(), 2);
    }

    #[test]
    fn c2b_a_remote_command_typed_first_at_the_parent_prompt_opens_from_it() {
        // The first command at the parent prompt is read before its echo
        // confirms the return; it still opens a connection from the parent.
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        assert_eq!(
            step(
                &mut runtime,
                &store,
                "ssh sw3",
                &["Arista Networks EOS version 4.31\nleaf3#"]
            ),
            Some(names(ARISTA))
        );
        assert_eq!(runtime.stack_len(), 2);
        exit_with(
            &mut runtime,
            &store,
            "\r\n[Connection to sw3 closed by foreign host]\r\nsw1#",
            &[],
        );
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
        assert_eq!(runtime.stack_len(), 1);
    }

    // C-2b, after the confirming line end (review 86).

    #[test]
    fn c2b_output_after_the_confirming_line_end_is_read_in_the_parent() {
        // `ssh sw3` typed first at the parent prompt; the parent writes the
        // echo, the banner and the new prompt together, in one read or split
        // anywhere. Each split ends as the same output does when `ssh sw3`
        // is typed at sw1 with no return before it: a banner split inside
        // its words is missed there too, which is older behaviour.
        let store = ProfileStore::builtin();
        let output = b"ssh sw3\r\nArista Networks EOS version 4.31\r\nleaf3#";
        let enter = output.iter().position(|byte| *byte == b'\r').expect("cr");
        for split in 0..output.len() {
            let chunks = reads(output, split);
            let mut plain = local(&store);
            step(&mut plain, &store, "ssh sw1", &["Cisco IOS Software\nsw1#"]);
            plain.observe_input(b"ssh sw3\r");
            for chunk in &chunks {
                plain.observe_output(chunk, &store);
            }
            if !(enter + 8..enter + 21).contains(&split) {
                assert_eq!(plain.active_profiles(), names(ARISTA), "split at {split}");
            }
            for keys_first in [true, false] {
                let mut runtime = cisco_then_juniper(&store);
                exit_with(&mut runtime, &store, &genuine_reply(), &[]);
                if keys_first {
                    runtime.observe_input(b"ssh sw3\r");
                } else {
                    runtime.observe_input(&output[..enter]);
                }
                let mut fed = 0;
                for chunk in &chunks {
                    if !keys_first && fed <= enter && fed + chunk.len() > enter {
                        // The Enter is read with the read holding its line end.
                        runtime.observe_input(b"\r");
                    }
                    fed += chunk.len();
                    runtime.observe_output(chunk, &store);
                }
                let case = format!("keys first {keys_first}, split at {split}");
                assert_eq!(runtime.active_profiles(), plain.active_profiles(), "{case}");
                assert_eq!(runtime.stack_len(), plain.stack_len(), "{case}");
            }
        }
        // In one read, the switch reported for it is the new device's.
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        runtime.observe_input(b"ssh sw3\r");
        assert_eq!(runtime.observe_output(output, &store), Some(names(ARISTA)));
        assert_eq!(runtime.stack_len(), 2);
    }

    #[test]
    fn c2b_the_line_match_holds_across_utf8_splits_the_cap_and_a_second_line() {
        let store = ProfileStore::builtin();
        // A UTF-8 character typed byte by byte, its echo split between its
        // bytes.
        let typed = "sh \u{e9}\r".as_bytes();
        let echo = "sh \u{e9}\r\nsw1#".as_bytes();
        for split in 0..echo.len() {
            let mut runtime = cisco_then_juniper(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            for byte in typed {
                runtime.observe_input(&[*byte]);
            }
            let mut last = None;
            for chunk in reads(echo, split) {
                last = runtime.observe_output(chunk, &store).or(last);
            }
            assert_eq!(last, Some(names(CISCO)), "split at {split}");
        }
        // A line of 511 bytes and its Enter confirms; at 512 bytes there is
        // no room left for the Enter.
        for (length, returns) in [(511, true), (512, false)] {
            let mut runtime = cisco_then_juniper(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            let line = "s".repeat(length);
            runtime.observe_input(format!("{line}\r").as_bytes());
            let last = runtime.observe_output(format!("{line}\r\nsw1#").as_bytes(), &store);
            assert_eq!(last, returns.then(|| names(CISCO)), "{length} bytes");
        }
        // A second line typed before the first one's echo: the first one
        // decides, and the second is the parent's next command.
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        runtime.observe_input(b"show clock\rshow version\r");
        assert_eq!(
            runtime.observe_output(
                b"show clock\r\n12:00\r\nsw1#show version\r\nHostname: sw1\r\nsw1#",
                &store
            ),
            Some(names(CISCO))
        );
        assert_eq!(runtime.stack_len(), 1);
    }

    // C-2b, an empty line at the waiting prompt (review 86).

    #[test]
    fn c2b_an_empty_line_at_the_waiting_prompt_never_confirms() {
        // Review 86's witness: still connected, echo off; only Enter is
        // typed, and the child prints a line end and its own prompt.
        let store = ProfileStore::builtin();
        let reply = b"\r\nlab@sw2> ";
        for split in 0..reply.len() {
            let mut runtime = cisco_then_juniper_shell(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            runtime.observe_input(b"\r");
            let mut last = None;
            for chunk in reads(reply, split) {
                last = runtime.observe_output(chunk, &store).or(last);
            }
            assert_eq!(last, None, "split at {split}");
            assert_child_kept(&mut runtime, &store, JUNIPER);
            assert_eq!(runtime.stack_len(), 2, "split at {split}");
        }
    }

    #[test]
    fn c2b_after_an_empty_line_the_parent_s_next_prompt_is_the_candidate() {
        // Enter pressed to see the prompt again: the parent prints a line
        // end and its prompt. That prompt waits like the first one did; the
        // next real line confirms it.
        let store = ProfileStore::builtin();
        for presses in 1..=3 {
            let mut runtime = cisco_then_juniper(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            for _ in 0..presses {
                runtime.observe_input(b"\r");
                assert_eq!(
                    runtime.observe_output(b"\r\nsw1#", &store),
                    None,
                    "{presses}"
                );
            }
            assert_eq!(key(&mut runtime, &store), Some(names(CISCO)), "{presses}");
            assert_eq!(runtime.stack_len(), 1, "{presses}");
        }
        // Keys typed after the empty line but before the next prompt are
        // typed ahead of it.
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        runtime.observe_input(b"\rshow version\r");
        runtime.observe_output(b"\r\nsw1#show version\r\nHostname: sw1\r\nsw1#", &store);
        assert_eq!(runtime.stack_len(), 2);
    }

    // C-2b, a candidate prompt that fails its echo (review 86).

    #[test]
    fn c2b_a_line_that_fails_the_echo_leaves_no_parent_prompt_for_what_it_opened() {
        // Still connected: the child prints the bracket and `sw1#`, then
        // `ssh sw3` is typed with echo off and the child's output is not its
        // echo. sw3 is opened from the child; `sw1#` was not its parent's
        // prompt, so leaving sw3 is not judged against it.
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        runtime.observe_input(b"ssh sw3\r");
        assert_eq!(
            runtime.observe_output(
                b"Trying sw3...\r\nArista Networks EOS version 4.31\r\nleaf3#",
                &store
            ),
            Some(names(ARISTA))
        );
        assert_eq!(runtime.stack_len(), 3);
        exit_with(
            &mut runtime,
            &store,
            "\r\n[Connection to sw3 closed by foreign host]\r\nsw1#",
            &[],
        );
        assert_eq!(key(&mut runtime, &store), None);
        assert_eq!(runtime.stack_len(), 3);
        // The close messages used before still end it.
        assert_eq!(
            runtime.observe_output(b"\r\nConnection to sw3 closed.\r\nlab@sw2> ", &store),
            Some(names(JUNIPER))
        );
        assert_eq!(runtime.stack_len(), 2);
    }

    // C-2b, a switch rejected in the confirming read (review 87, must-fix 1).

    /// Feeds one read the way the stream does when Arista's rules cannot be
    /// built: that switch is rejected, any other one accepted.
    fn observe_rejecting_arista(runtime: &mut ProfileRuntime, store: &ProfileStore, chunk: &[u8]) {
        match runtime.observe_output(chunk, store) {
            Some(profiles) if profiles == names(ARISTA) => runtime.reject_transition(),
            Some(_) => runtime.accept_transition(),
            None => {}
        }
    }

    #[test]
    fn c2b_a_rejected_switch_after_the_return_keeps_the_return() {
        // `ssh sw3` typed first at the parent prompt; its echo, the banner
        // and the prompt come in one read or split anywhere, and Arista's
        // rules cannot be built. Rolling back that switch keeps the return:
        // each split ends as the same output does after a plain `ssh sw3`
        // typed at sw1, with sw3 open and unresolved on sw1.
        let store = ProfileStore::builtin();
        let output = b"ssh sw3\r\nArista Networks EOS version 4.31\r\nleaf3#";
        let enter = output.iter().position(|byte| *byte == b'\r').expect("cr");
        for split in 0..output.len() {
            let chunks = reads(output, split);
            let mut plain = local(&store);
            step(&mut plain, &store, "ssh sw1", &["Cisco IOS Software\nsw1#"]);
            plain.observe_input(b"ssh sw3\r");
            for chunk in &chunks {
                observe_rejecting_arista(&mut plain, &store, chunk);
            }
            assert_eq!(plain.active_profiles(), names(CISCO), "split at {split}");
            for keys_first in [true, false] {
                let mut runtime = cisco_then_juniper(&store);
                exit_with(&mut runtime, &store, &genuine_reply(), &[]);
                if keys_first {
                    runtime.observe_input(b"ssh sw3\r");
                } else {
                    runtime.observe_input(&output[..enter]);
                }
                let mut fed = 0;
                for chunk in &chunks {
                    if !keys_first && fed <= enter && fed + chunk.len() > enter {
                        runtime.observe_input(b"\r");
                    }
                    fed += chunk.len();
                    observe_rejecting_arista(&mut runtime, &store, chunk);
                }
                let case = format!("keys first {keys_first}, split at {split}");
                assert_eq!(runtime.active_profiles(), names(CISCO), "{case}");
                assert_eq!(runtime.stack_len(), plain.stack_len(), "{case}");
            }
        }
        // sw2 is gone and sw3 is open on sw1 in sw1's colors, as after a
        // plain `ssh sw3` at sw1. Every later read goes through the same
        // rejection, as in the stream. Leaving sw3 either way returns to
        // sw1, at once or after a command, with the banner and the prompt
        // in one read or two; leaving sw1 then returns to the laptop.
        let prompt = output.len() - b"leaf3#".len();
        for case in 0..16 {
            let [from_return, prompt_apart, command_first, bracket] =
                [1, 2, 4, 8].map(|bit| case & bit != 0);
            let case = format!(
                "from the return {from_return}, prompt apart {prompt_apart}, \
                 command first {command_first}, bracket {bracket}"
            );
            let mut runtime = if from_return {
                let mut runtime = cisco_then_juniper(&store);
                exit_with(&mut runtime, &store, &genuine_reply(), &[]);
                runtime
            } else {
                let mut runtime = local(&store);
                step(
                    &mut runtime,
                    &store,
                    "ssh sw1",
                    &["Cisco IOS Software\nsw1#"],
                );
                runtime
            };
            let mut exchange = |input: &[u8], output: &[u8]| {
                runtime.observe_input(input);
                observe_rejecting_arista(&mut runtime, &store, output);
                (runtime.active_profiles(), runtime.stack_len())
            };
            let opened = if prompt_apart {
                exchange(b"ssh sw3\r", &output[..prompt]);
                exchange(b"", &output[prompt..])
            } else {
                exchange(b"ssh sw3\r", output)
            };
            assert_eq!(opened, (names(CISCO), 2), "{case}");
            if command_first {
                exchange(b"show clock\r", b"show clock\r\n12:00\r\nleaf3#");
            }
            exchange(b"exit", b"exit");
            let left = if bracket {
                exchange(
                    b"\r",
                    b"\r\n[Connection to sw3 closed by foreign host]\r\nsw1#",
                );
                exchange(b"s", b"s");
                exchange(b"\r", b"\r\n")
            } else {
                exchange(b"\r", b"\r\nConnection to sw3 closed.\r\nsw1#")
            };
            assert_eq!(left, (names(CISCO), 1), "{case}");
            assert_eq!(
                exchange(
                    b"exit\r",
                    b"exit\r\nConnection to sw1 closed.\r\nuser@laptop:~$ "
                ),
                (names(LOCAL), 0),
                "{case}"
            );
        }
    }

    // C-2b, how long a failed candidate is distrusted (review 87, must-fix 2).

    /// After the genuine reply, `prefix` (input and output in turn), then
    /// `ssh sw3` opens Arista and is left with the bracket and `sw1#`.
    /// Returns the profiles and the stack length at the end.
    fn open_and_leave_sw3(prefix: &[(&[u8], &[u8])]) -> (Vec<String>, usize) {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        at_parent_prompt(&mut runtime, &store, prefix);
        step(
            &mut runtime,
            &store,
            "ssh sw3",
            &["Arista Networks EOS version 4.31\nleaf3#"],
        );
        assert_eq!(runtime.active_profiles(), names(ARISTA));
        exit_with(
            &mut runtime,
            &store,
            "\r\n[Connection to sw3 closed by foreign host]\r\nsw1#",
            &[],
        );
        key(&mut runtime, &store);
        (runtime.active_profiles(), runtime.stack_len())
    }

    #[test]
    fn c2b_a_failed_candidate_is_distrusted_until_its_line_or_its_connection_ends() {
        // Review 87's sequence: `s` echoed at the waiting prompt, Ctrl-C and
        // the parent's new prompt, then an ordinary close of sw2. sw3 is
        // opened from sw1, and its bracket return is read.
        let close = &b"\r\nConnection to sw2 closed.\r\nsw1#"[..];
        assert_eq!(
            open_and_leave_sw3(&[(b"s", b"s"), (b"\x03", b"^C\r\nsw1#"), (b"", close)]),
            (names(CISCO), 1)
        );
        // Each way a line can fail and end ends as the same keys and output
        // without the failed line do.
        type Exchange<'a> = &'a [(&'a [u8], &'a [u8])];
        let cases: [(&str, Exchange, Exchange); 3] = [
            (
                "Ctrl-C and a new prompt",
                &[(b"s", b"s"), (b"\x03", b"^C\r\nsw1#")],
                &[(b"\x03", b"^C\r\nsw1#")],
            ),
            (
                "Backspace, then Ctrl-D and a new prompt",
                &[
                    (b"s", b"s"),
                    (b"\x7f", b"\x08 \x08"),
                    (b"\x04", b"\r\nsw1#"),
                ],
                &[(b"\x04", b"\r\nsw1#")],
            ),
            (
                "Ctrl-U, then an ordinary close of sw2",
                &[(b"s", b"s"), (b"\x15", b"\x08 \x08"), (b"", close)],
                &[(b"", close)],
            ),
        ];
        for (name, failed, without) in cases {
            assert_eq!(
                open_and_leave_sw3(failed),
                open_and_leave_sw3(without),
                "{name}"
            );
        }
        // Still connected: a key not echoed, Ctrl-C, and nothing shown
        // before `ssh sw3` is typed. That line starts at the same failed
        // candidate, so sw3, opened from sw2, gets no parent prompt, and
        // the bracket and `sw1#` from it do not end it.
        assert_eq!(
            open_and_leave_sw3(&[(b"s", b""), (b"\x03", b"")]),
            (names(ARISTA), 3)
        );
    }

    // C-2b, input sequences that are not keys (review 81, must-fix 2).

    #[test]
    fn c2b_input_sequences_that_are_not_keys_keep_the_waiting_parent_prompt() {
        let store = ProfileStore::builtin();
        for (name, sequence) in [
            ("arrow", &b"\x1b[A"[..]),
            ("application arrow", b"\x1bOA"),
            ("focus report", b"\x1b[I"),
            ("paste begin", b"\x1b[200~"),
            ("paste end", b"\x1b[201~"),
        ] {
            let mut runtime = cisco_then_juniper(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            runtime.observe_input(sequence);
            assert_eq!(key(&mut runtime, &store), Some(names(CISCO)), "{name}");
            assert_eq!(runtime.stack_len(), 1, "{name}");
        }
        // A history recall redraws the line: not the echo of a typed key.
        let mut runtime = cisco_then_juniper(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        assert_eq!(
            at_parent_prompt(
                &mut runtime,
                &store,
                &[(b"\x1b[A", b"show clock"), (b"\r", b"\r\nCLOCK\r\nsw1#")]
            ),
            None
        );
        assert_eq!(runtime.stack_len(), 2);
    }

    #[test]
    fn c2b_an_input_sequence_the_device_shows_keeps_the_child() {
        // A line discipline in canonical mode shows the bytes of an arrow or
        // a paste marker as `^[[A` or `^[[200~`: output that is not the echo
        // of a typed key, so the prompt is not confirmed (review 81's fake
        // device does this).
        let store = ProfileStore::builtin();
        for (sequence, shown) in [(&b"\x1b[A"[..], &b"^[[A"[..]), (b"\x1b[200~", b"^[[200~")] {
            let mut runtime = cisco_then_juniper(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            runtime.observe_input(sequence);
            runtime.observe_output(shown, &store);
            assert_eq!(key(&mut runtime, &store), None, "{shown:?}");
            assert_eq!(runtime.stack_len(), 2, "{shown:?}");
        }
    }

    // C-2b, Ctrl-D at the child's empty prompt (review 81, item 3).

    #[test]
    fn c2b_ctrl_d_at_the_child_s_empty_prompt_returns_like_exit() {
        let store = ProfileStore::builtin();
        // Nothing shown for the Ctrl-D, or the shell's word for it. A
        // `logout` line is also an existing close marker, which returns at
        // once.
        for (shown, at_once) in [("", false), ("exit", false), ("logout", true)] {
            let mut runtime = cisco_then_juniper(&store);
            runtime.observe_input(b"\x04");
            let reply =
                runtime.observe_output(format!("{shown}{}", genuine_reply()).as_bytes(), &store);
            assert_eq!(reply.is_some(), at_once, "{shown:?}");
            let returned = reply.or_else(|| key(&mut runtime, &store));
            assert_eq!(returned, Some(names(CISCO)), "{shown:?}");
            assert_eq!(runtime.stack_len(), 1, "{shown:?}");
        }
    }

    #[test]
    fn c2b_ctrl_d_on_a_typed_line_or_without_the_evidence_keeps_the_child() {
        let store = ProfileStore::builtin();
        // Not an empty line.
        let mut runtime = cisco_then_juniper(&store);
        runtime.observe_input(b"sh");
        runtime.observe_output(b"sh", &store);
        runtime.observe_input(b"\x04");
        runtime.observe_output(genuine_reply().as_bytes(), &store);
        assert_eq!(key(&mut runtime, &store), None);
        assert_eq!(runtime.stack_len(), 2);
        // An empty line, but the child's own prompt comes back.
        let mut runtime = cisco_then_juniper(&store);
        runtime.observe_input(b"\x04");
        runtime.observe_output(b"\r\nlab@sw2> ", &store);
        assert_eq!(key(&mut runtime, &store), None);
        assert_child_kept(&mut runtime, &store, JUNIPER);
    }

    #[test]
    fn c2b_after_ctrl_d_the_first_line_starts_at_the_parent_prompt() {
        // `ssh sw3` typed first at the parent prompt after a Ctrl-D: sw3's
        // parent prompt is `sw1#`, so leaving sw3 returns to sw1.
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        runtime.observe_input(b"\x04");
        runtime.observe_output(genuine_reply().as_bytes(), &store);
        assert_eq!(
            step(
                &mut runtime,
                &store,
                "ssh sw3",
                &["Arista Networks EOS version 4.31\nleaf3#"]
            ),
            Some(names(ARISTA))
        );
        exit_with(
            &mut runtime,
            &store,
            "\r\n[Connection to sw3 closed by foreign host]\r\nsw1#",
            &[],
        );
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
        assert_eq!(runtime.stack_len(), 1);
    }

    // C-2b, the 512-byte bound (review 68, must-change 2).

    /// The reply whose parent prompt ends at byte `end` after the echo of
    /// the exit line, with `filler` repeated on a line between.
    fn reply_ending_at(end: usize, filler: &str) -> String {
        let head = format!("{BRACKET}\r\n");
        let tail = "\r\nsw1#";
        let room = end - head.len() - tail.len();
        let mut line = filler.repeat(room / filler.len());
        line.push_str(&"x".repeat(room - line.len()));
        let body = format!("{head}{line}{tail}");
        assert_eq!(body.len(), end);
        format!("\r\n{body}")
    }

    #[test]
    fn c2b_parent_prompt_must_end_within_512_bytes_in_any_read_grouping() {
        let store = ProfileStore::builtin();
        for filler in ["x", "\u{e9}", "\u{2500}"] {
            for (end, returns) in [(511, true), (512, true), (513, false)] {
                let reply = reply_ending_at(end, filler);
                let last = reply.len();
                for splits in [
                    &[][..],
                    &[3][..],
                    &[last - 4][..],
                    &[last - 1][..],
                    &[100, 300][..],
                ] {
                    let mut runtime = cisco_then_juniper(&store);
                    exit_with(&mut runtime, &store, &reply, splits);
                    let expected = returns.then(|| names(CISCO));
                    assert_eq!(
                        key(&mut runtime, &store),
                        expected,
                        "prompt ends at byte {end}, filler {filler:?}, splits {splits:?}"
                    );
                }
                // Typed fast or pasted: the Enter is read before the echo
                // of the word, which then arrives with the reply.
                let mut runtime = cisco_then_juniper(&store);
                runtime.observe_input(b"exit\r");
                runtime.observe_output(format!("exit{reply}").as_bytes(), &store);
                assert_eq!(
                    key(&mut runtime, &store),
                    returns.then(|| names(CISCO)),
                    "typed fast, prompt ends at byte {end}, filler {filler:?}"
                );
            }
        }
    }

    // C-2b, time (review 54, must-change 7). The clock is set by the test,
    // so the bound is checked exactly and nothing sleeps (review 81).

    fn close_shown_after(delay: std::time::Duration) -> Option<Vec<String>> {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        let start = std::time::Instant::now();
        runtime.set_clock(start);
        runtime.observe_input(b"exit");
        runtime.observe_output(b"exit", &store);
        runtime.observe_input(b"\r");
        runtime.observe_output(b"\r\n", &store);
        runtime.set_clock(start + delay);
        runtime.observe_output(format!("{BRACKET}\r\nsw1#").as_bytes(), &store);
        key(&mut runtime, &store)
    }

    #[test]
    fn c2b_close_shown_at_three_seconds_returns() {
        assert_eq!(
            close_shown_after(std::time::Duration::from_secs(3)),
            Some(names(CISCO))
        );
    }

    #[test]
    fn c2b_close_shown_after_three_seconds_does_not_return() {
        assert_eq!(
            close_shown_after(
                std::time::Duration::from_secs(3) + std::time::Duration::from_nanos(1)
            ),
            None
        );
    }

    #[test]
    fn c2b_bracket_in_time_but_parent_prompt_after_three_seconds_does_not_return() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        let start = std::time::Instant::now();
        runtime.set_clock(start);
        runtime.observe_input(b"exit");
        runtime.observe_output(b"exit", &store);
        runtime.observe_input(b"\r");
        runtime.set_clock(start + std::time::Duration::from_secs(3));
        runtime.observe_output(format!("\r\n{BRACKET}\r\n").as_bytes(), &store);
        runtime.set_clock(
            start + std::time::Duration::from_secs(3) + std::time::Duration::from_nanos(1),
        );
        runtime.observe_output(b"sw1#", &store);
        assert_eq!(key(&mut runtime, &store), None);
        assert_eq!(runtime.stack_len(), 2);
    }

    // C-2b, what must not return (pinned to 1.4.1: the child stays).

    #[test]
    fn c2b_child_output_without_the_whole_evidence_keeps_the_child() {
        let store = ProfileStore::builtin();
        for (name, shell, reply) in [
            // Review 44: a nested shell's logout text, then the child's prompt.
            (
                "subshell_logout",
                true,
                vec![format!("{BRACKET}\nlab@sw2> ")],
            ),
            (
                "delayed_log",
                true,
                vec!["lab@sw2> ".to_string(), format!("\n{BRACKET}\nlab@sw2> ")],
            ),
            // Review 54: the child's prompt before or after the bracket.
            (
                "child_prompt_before_bracket",
                true,
                vec![format!("lab@sw2> \n{BRACKET}\nsw1#")],
            ),
            (
                "child_prompt_after_bracket",
                true,
                vec![format!("{BRACKET}\nlab@sw2> \nsw1#")],
            ),
            (
                "child_prompt_split",
                false,
                vec![format!("{BRACKET}\nlab@sw2> "), "\nsw1#".to_string()],
            ),
            (
                "parent_prompt_changed",
                false,
                vec![format!("{BRACKET}\nsw1(config)#")],
            ),
            (
                "renamed_hostname",
                false,
                vec![format!("{BRACKET}\ncore1#")],
            ),
            (
                "show_run_hostname_only",
                true,
                vec![format!(
                    "{BRACKET}\nCurrent configuration:\nhostname sw1\nlab@sw2> "
                )],
            ),
            (
                "long_logout_banner",
                false,
                vec![format!("Goodbye\n{}\n{BRACKET}\nsw1#", "x".repeat(500))],
            ),
            // Review 68: the natural declines.
            (
                "natural_hostname_only",
                false,
                vec![format!("{BRACKET}\nhostname sw1\nlab@sw2> ")],
            ),
            ("natural_parent_only", false, vec!["sw1#".to_string()]),
            (
                "natural_wrong_bracket",
                false,
                vec!["[Connection to sw3 closed by foreign host]\nsw1#".to_string()],
            ),
        ] {
            let mut runtime = if shell {
                cisco_then_juniper_shell(&store)
            } else {
                cisco_then_juniper(&store)
            };
            let chunks: Vec<&str> = reply.iter().map(String::as_str).collect();
            assert_eq!(step(&mut runtime, &store, "exit", &chunks), None, "{name}");
            assert_child_kept(&mut runtime, &store, JUNIPER);
            assert_eq!(runtime.stack_len(), 2, "{name}");
        }
    }

    #[test]
    fn c2b_changed_parent_prompts_keep_the_child() {
        let store = ProfileStore::builtin();
        // clock_prompt: the parent's prompt shows the time.
        let mut runtime = local(&store);
        step(
            &mut runtime,
            &store,
            "ssh sw1",
            &["Cisco IOS Software\n[09:00] sw1#"],
        );
        step(
            &mut runtime,
            &store,
            "ssh sw2",
            &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw2> "],
        );
        step(
            &mut runtime,
            &store,
            "exit",
            &[&format!("{BRACKET}\n[09:05] sw1#")],
        );
        step(
            &mut runtime,
            &store,
            "show version",
            &["Hostname: sw1\n[09:05] sw1#"],
        );
        assert_eq!(runtime.active_profiles(), names(JUNIPER), "clock_prompt");
        assert_eq!(runtime.stack_len(), 2, "clock_prompt");
        // changed_directory_prompt: the local shell's prompt changed.
        let mut runtime = local(&store);
        step(
            &mut runtime,
            &store,
            "ssh sw2",
            &["--- JUNOS 22.4R3 Kernel 64-bit\nlab@sw2> "],
        );
        step(
            &mut runtime,
            &store,
            "exit",
            &[&format!("{BRACKET}\nuser@laptop:~/new$")],
        );
        step(
            &mut runtime,
            &store,
            "pwd",
            &["/home/user/new\nuser@laptop:~/new$"],
        );
        assert_eq!(
            runtime.active_profiles(),
            names(JUNIPER),
            "changed_directory_prompt"
        );
        assert_eq!(runtime.stack_len(), 1, "changed_directory_prompt");
    }

    #[test]
    fn c2b_bracket_before_the_exit_is_stale() {
        let store = ProfileStore::builtin();
        let mut runtime = cisco_then_juniper(&store);
        step(
            &mut runtime,
            &store,
            "show run",
            &[&format!("{BRACKET}\nlab@sw2> ")],
        );
        assert_eq!(step(&mut runtime, &store, "exit", &["sw1#"]), None);
        assert_child_kept(&mut runtime, &store, JUNIPER);
    }

    #[test]
    fn c2b_typeahead_and_same_hostname_children_keep_the_child() {
        let store = ProfileStore::builtin();
        for (name, leaf_banner) in [
            // A line typed into the child before any prompt of it.
            ("residual_typeahead", "Arista Networks EOS version 4.31\n"),
            // A child showing its parent's exact prompt.
            (
                "same_hostname_live",
                "Arista Networks EOS version 4.31\nRouter#",
            ),
        ] {
            let mut runtime = local(&store);
            step(
                &mut runtime,
                &store,
                "ssh core",
                &["Cisco IOS Software\nRouter#"],
            );
            assert_eq!(
                step(&mut runtime, &store, "ssh leaf", &[leaf_banner]),
                Some(names(ARISTA)),
                "{name}"
            );
            step(&mut runtime, &store, "bash", &["[admin@Router ~]$ "]);
            step(
                &mut runtime,
                &store,
                "exit",
                &["[Connection to leaf closed by foreign host]\nRouter#"],
            );
            step(
                &mut runtime,
                &store,
                "show version",
                &["Arista DCS-7050\nRouter#"],
            );
            assert_eq!(runtime.active_profiles(), names(ARISTA), "{name}");
            assert_eq!(runtime.stack_len(), 2, "{name}");
        }
    }

    #[test]
    fn c2b_compares_the_exact_parent_prompt_not_the_vendor() {
        let store = ProfileStore::builtin();
        let cisco_pair = |store: &ProfileStore| {
            let mut runtime = local(store);
            step(
                &mut runtime,
                store,
                "ssh sw1",
                &["Cisco IOS Software\nsw1#"],
            );
            step(
                &mut runtime,
                store,
                "ssh sw2",
                &["Cisco IOS Software\nsw2#"],
            );
            assert_eq!(runtime.stack_len(), 2);
            runtime
        };
        let mut runtime = cisco_pair(&store);
        exit_with(&mut runtime, &store, &format!("\r\n{BRACKET}\r\nsw2#"), &[]);
        key(&mut runtime, &store);
        assert_eq!(runtime.stack_len(), 2, "the child's own prompt came back");
        let mut runtime = cisco_pair(&store);
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        key(&mut runtime, &store);
        assert_eq!(runtime.stack_len(), 1, "the parent's prompt came back");
    }

    #[test]
    fn c2b_parent_prompt_survives_an_edited_command_line() {
        let store = ProfileStore::builtin();
        let mut runtime = local(&store);
        step(
            &mut runtime,
            &store,
            "ssh sw1",
            &["Cisco IOS Software\nsw1#"],
        );
        runtime.observe_input(b"s");
        runtime.observe_output(b"s", &store);
        runtime.observe_input(b"sh sw3\x7f");
        runtime.observe_output(b"sh sw3\x08 \x08", &store);
        runtime.observe_input(b"2\r");
        assert_eq!(
            runtime.observe_output(b"2\r\n--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@sw2> ", &store),
            Some(names(JUNIPER))
        );
        exit_with(&mut runtime, &store, &genuine_reply(), &[]);
        assert_eq!(key(&mut runtime, &store), Some(names(CISCO)));
    }

    // C-2b, the accepted limit: a still-connected child that prints the
    // whole evidence. These pin the early switch, so it cannot drift
    // silently.

    #[test]
    fn c2b_accepted_limit_child_printing_bracket_and_parent_prompt_line() {
        let store = ProfileStore::builtin();
        for (name, reply) in [
            (
                "saved_log_split_read",
                [format!("{BRACKET}\nsw1#"), "\nlab@sw2> ".to_string()],
            ),
            (
                "show_run_parent_line",
                [
                    format!("{BRACKET}\nCurrent configuration:\nhostname sw1\nbanner motd ^\nsw1#"),
                    "\n^\nlab@sw2> ".to_string(),
                ],
            ),
        ] {
            let mut runtime = cisco_then_juniper_shell(&store);
            let chunks: Vec<&str> = reply.iter().map(String::as_str).collect();
            assert_eq!(
                step(&mut runtime, &store, "exit", &chunks),
                Some(names(CISCO)),
                "{name}: the complete parent prompt line after the bracket"
            );
            assert_eq!(runtime.stack_len(), 1, "{name}");
        }
    }

    #[test]
    fn c2b_accepted_limit_child_echoing_the_whole_line_at_the_parent_prompt() {
        // A still-connected child that prints the bracket and the exact
        // parent prompt, then shows exactly the bytes typed and a line end:
        // its own echo (review 81's `lookalike`), or, with echo off, output
        // that happens to be the typed line. Nothing tells it from the
        // parent, so it switches at the Enter's echo.
        let store = ProfileStore::builtin();
        for (name, typed, output) in [
            (
                "echoing_child",
                &b"show version\r"[..],
                &b"show version\r\nlab@sw2> "[..],
            ),
            (
                "continuation_equal_to_the_line",
                b"backup\r",
                b"backup\r\nlab@sw2> ",
            ),
        ] {
            let mut runtime = cisco_then_juniper_shell(&store);
            exit_with(&mut runtime, &store, &genuine_reply(), &[]);
            assert_eq!(
                at_parent_prompt(&mut runtime, &store, &[(typed, output)]),
                Some((0, names(CISCO))),
                "{name}"
            );
        }
    }

    // C-2c, genuine closes.

    fn telnet_to_juniper(store: &ProfileStore, command: &str) -> ProfileRuntime {
        let mut runtime = local(store);
        assert_eq!(
            step(
                &mut runtime,
                store,
                command,
                &[
                    "Connected to r1.\nEscape character is '^]'.\n--- JUNOS 22.4R3 Kernel 64-bit\nlab@r1> "
                ]
            ),
            Some(names(JUNIPER)),
            "{command}"
        );
        runtime
    }

    #[test]
    fn c2c_ctrl_bracket_quit_returns_to_the_profile_before_telnet() {
        let store = ProfileStore::builtin();
        for command in ["telnet r1", "telnet r1 2323", "telnet -l admin r1"] {
            let mut runtime = telnet_to_juniper(&store, command);
            assert_eq!(
                step(
                    &mut runtime,
                    &store,
                    "\x1dq",
                    &["\ntelnet> q\nConnection closed.\nuser@laptop:~$ "]
                ),
                Some(names(LOCAL)),
                "{command}"
            );
            assert_eq!(runtime.stack_len(), 0, "{command}");
        }
    }

    #[test]
    fn c2c_quit_pops_the_telnet_and_what_was_opened_inside_it() {
        let store = ProfileStore::builtin();
        let mut runtime = telnet_to_juniper(&store, "telnet a1");
        assert_eq!(
            step(&mut runtime, &store, "ssh b1", &["Cisco IOS Software\nb1#"]),
            Some(names(CISCO))
        );
        assert_eq!(
            step(
                &mut runtime,
                &store,
                "\x1dq",
                &["\ntelnet> q\nConnection closed.\nuser@laptop:~$ "]
            ),
            Some(names(LOCAL))
        );
        assert_eq!(runtime.stack_len(), 0);
    }

    #[test]
    fn c2c_escape_announcement_split_at_every_position_is_still_read() {
        let store = ProfileStore::builtin();
        let banner = crlf(
            "Trying 192.0.2.1...\nConnected to r1.\nEscape character is '^]'.\n--- JUNOS 22.4R3 Kernel 64-bit\nlab@r1> ",
        );
        let announcement = banner.find("Escape").expect("announcement");
        let announcement_end = banner.find("--- JUNOS").expect("banner");
        for split in announcement..announcement_end {
            let mut runtime = local(&store);
            runtime.observe_input(b"telnet r1\r");
            runtime.observe_output(b"telnet r1\r\n", &store);
            runtime.observe_output(&banner.as_bytes()[..split], &store);
            runtime.observe_output(&banner.as_bytes()[split..], &store);
            assert_eq!(
                runtime.active_profiles(),
                names(JUNIPER),
                "split at {split}"
            );
            assert_eq!(
                step(
                    &mut runtime,
                    &store,
                    "\x1dq",
                    &["\ntelnet> q\nConnection closed.\nuser@laptop:~$ "]
                ),
                Some(names(LOCAL)),
                "split at {split}"
            );
        }
    }

    #[test]
    fn c2c_echo_and_close_line_bounds_are_counted_in_bytes() {
        let store = ProfileStore::builtin();
        // From the Ctrl-]: `^]` echo, then output in flight, then telnet's
        // `telnet> q` line, whose line end must come within 4,096 bytes.
        for (echo_end, returns) in [(4_095, true), (4_096, true), (4_097, false)] {
            let head = "^]";
            let echo_line = "\r\ntelnet> q\r";
            let room = echo_end - head.len() - echo_line.len();
            let flight = format!("{}\r\n", "y".repeat(room - 2));
            let output =
                format!("{head}{flight}{echo_line}\nConnection closed.\r\nuser@laptop:~$ ");
            assert_eq!(
                output.find("telnet> q\r").expect("echo") + "telnet> q\r".len(),
                echo_end
            );
            for splits in [&[][..], &[1_000][..], &[echo_end - 1][..]] {
                let mut runtime = telnet_to_juniper(&store, "telnet r1");
                runtime.observe_input(b"\x1dq\r");
                let expected = returns.then(|| names(LOCAL));
                assert_eq!(
                    step_split(&mut runtime, &store, &output, splits),
                    expected,
                    "echo ends at byte {echo_end}, splits {splits:?}"
                );
            }
        }
        // After the echo's line end, the close line must start within 256
        // bytes; blank lines may come between.
        for (start, returns) in [(255, true), (256, true), (257, false)] {
            let head = "^]\r\ntelnet> q\r";
            let blanks = format!("\n{}\n", " ".repeat(start - 2));
            assert_eq!(blanks.len(), start);
            let output = format!("{head}{blanks}Connection closed.\r\nuser@laptop:~$ ");
            for splits in [&[][..], &[head.len() + 10][..], &[head.len() + start][..]] {
                let mut runtime = telnet_to_juniper(&store, "telnet r1");
                runtime.observe_input(b"\x1dq\r");
                let expected = returns.then(|| names(LOCAL));
                assert_eq!(
                    step_split(&mut runtime, &store, &output, splits),
                    expected,
                    "close line starts {start} bytes after the echo, splits {splits:?}"
                );
            }
        }
    }

    fn step_split(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        output: &str,
        splits: &[usize],
    ) -> Option<Vec<String>> {
        let bytes = output.as_bytes();
        let mut last = None;
        let mut start = 0;
        for &end in splits.iter().chain(std::iter::once(&bytes.len())) {
            last = runtime.observe_output(&bytes[start..end], store).or(last);
            start = end;
        }
        last
    }

    // C-2c, what must not return (pinned to 1.4.1).

    #[test]
    fn c2c_without_telnet_s_own_exchange_the_telnet_stays() {
        let store = ProfileStore::builtin();
        for (name, command, steps) in [
            (
                "no_telnet_command_prompt",
                "telnet r1",
                vec![("\x1dq", "Connection closed.\nlab@r1> ")],
            ),
            (
                "rlogin_escape",
                "telnet -r r1",
                vec![("\x1dq", "Connection closed.\nlab@r1> ")],
            ),
            (
                "other_escape",
                "telnet -e ^X r1",
                vec![("\x1dq", "\ntelnet> q\nConnection closed.\nlab@r1> ")],
            ),
            (
                "over_budget_same_read",
                "telnet r1",
                vec![("\x1dq", "\ntelnet> q\n<300>\nConnection closed.\nlab@r1> ")],
            ),
            (
                "telnet_subshell",
                "telnet r1",
                vec![
                    ("\x1d!", "\ntelnet> !\nuser@laptop:~$ "),
                    ("\x1dq", "\ntelnet> q\nConnection closed.\nuser@laptop:~$ "),
                ],
            ),
            (
                "suspended",
                "telnet r1",
                vec![
                    (
                        "\x1dz",
                        "\ntelnet> z\n[1]+  Stopped telnet r1\nuser@laptop:~$ ",
                    ),
                    ("\x1dq", "Connection closed.\nuser@laptop:~$ "),
                ],
            ),
            (
                "stale_close",
                "telnet r1",
                vec![
                    ("cat notes", "Connection closed.\nlab@r1> "),
                    ("\x1dq", "\ntelnet> q\nlab@r1> "),
                ],
            ),
            (
                "stale_partial",
                "telnet r1",
                vec![("cat notes", "Connection closed."), ("\x1dq", "\nlab@r1> ")],
            ),
            (
                "unsolicited_after_armed",
                "telnet r1",
                vec![
                    ("\x1dq", "\ntelnet> q\nNo connection to close.\nlab@r1> "),
                    ("cat notes", "Connection closed.\nlab@r1> "),
                ],
            ),
            (
                "close_command",
                "telnet r1",
                vec![("\x1dclose", "\ntelnet> close\nConnection closed.\ntelnet> ")],
            ),
        ] {
            let mut runtime = telnet_to_juniper(&store, command);
            for (typed, reply) in steps {
                let reply = reply.replace("<300>", &"x".repeat(300));
                step(&mut runtime, &store, typed, &[&reply]);
            }
            assert_eq!(runtime.active_profiles(), names(JUNIPER), "{name}");
            assert_eq!(runtime.stack_len(), 1, "{name}");
        }
    }

    #[test]
    fn c2c_telnet_started_with_another_escape_is_not_closed_by_ctrl_bracket() {
        let store = ProfileStore::builtin();
        for command in [
            "telnet -r r1",
            "telnet -E r1",
            "telnet -e ^X r1",
            "telnet -8e^X r1",
        ] {
            let mut runtime = telnet_to_juniper(&store, command);
            step(
                &mut runtime,
                &store,
                "\x1dq",
                &["\ntelnet> q\nConnection closed.\nuser@laptop:~$ "],
            );
            assert_eq!(runtime.active_profiles(), names(JUNIPER), "{command}");
        }
    }

    #[test]
    fn c2c_telnet_option_values_keep_the_target() {
        for (command, policy) in [
            ("telnet -e ^X r1", super::ClosePolicy::TelnetOtherEscape),
            ("telnet -l admin r1 2323", super::ClosePolicy::Telnet),
            ("telnet -r r1", super::ClosePolicy::TelnetOtherEscape),
            ("telnet -n trace.log r1", super::ClosePolicy::Telnet),
        ] {
            assert_eq!(
                super::remote_attempt(command, false),
                Some(super::RemoteAttempt {
                    policy,
                    target: Some("r1".to_string()),
                }),
                "{command}"
            );
        }
    }

    #[test]
    fn c2c_echo_and_close_line_split_across_reads() {
        let store = ProfileStore::builtin();
        let mut runtime = telnet_to_juniper(&store, "telnet r1");
        runtime.observe_input(b"\x1d");
        assert_eq!(runtime.observe_output(b"\r\ntel", &store), None);
        assert_eq!(runtime.observe_output(b"net> qu", &store), None);
        runtime.observe_input(b"qu\r");
        assert_eq!(runtime.observe_output(b"\r\nConnection clo", &store), None);
        assert_eq!(
            runtime.observe_output(b"sed.\r\n", &store),
            Some(names(LOCAL))
        );
    }

    #[test]
    fn c2c_nested_telnets_need_every_escape_announced() {
        let store = ProfileStore::builtin();
        for (inner_announcement, returns) in [("Escape character is '^X'.\n", true), ("", false)] {
            let mut runtime = telnet_to_juniper(&store, "telnet a1");
            step(
                &mut runtime,
                &store,
                "telnet b1",
                &[&format!(
                    "Connected to b1.\n{inner_announcement}Cisco IOS Software\nb1#"
                )],
            );
            assert_eq!(runtime.active_profiles(), names(CISCO));
            let quit = step(
                &mut runtime,
                &store,
                "\x1dq",
                &["\ntelnet> q\nConnection closed.\nuser@laptop:~$ "],
            );
            // The local client's Ctrl-] closes a1 and b1 inside it, when
            // every telnet said which escape it uses.
            assert_eq!(
                quit,
                returns.then(|| names(LOCAL)),
                "{inner_announcement:?}"
            );
        }
    }

    #[test]
    fn c2c_announced_other_escape_keeps_the_telnet_in_any_read_grouping() {
        let store = ProfileStore::builtin();
        for reply in [
            &["\ntelnet> q\nConnection closed.\nlab@r1> "][..],
            &["\ntel", "net> q\nConnec", "tion closed.\nlab@r1> "][..],
        ] {
            let mut runtime = local(&store);
            step(
                &mut runtime,
                &store,
                "telnet r1",
                &[
                    "Trying 192.0.2.1...\nConnected to r1.\nEscape character is '^X'.\n--- JUNOS 22.4R3 Kernel 64-bit\nlab@r1> ",
                ],
            );
            step(&mut runtime, &store, "\x1dq", reply);
            assert_eq!(runtime.active_profiles(), names(JUNIPER));
        }
    }

    #[test]
    fn c2c_telnet_echo_before_the_enter_is_not_the_echo() {
        // audit-echo-before-enter: a raw-mode program prints `telnet> q` at
        // the Ctrl-], before `q` and Enter are typed.
        let store = ProfileStore::builtin();
        let mut runtime = local(&store);
        runtime.observe_input(b"telnet r1\r");
        runtime.observe_output(
            b"\r\nConnected to r1.\r\nEscape character is '^]'.\r\n--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@r1> ",
            &store,
        );
        step_raw(&mut runtime, &store, b"\x1d", &["\r\ntelnet> q\r\n"]);
        step_raw(
            &mut runtime,
            &store,
            b"q\r",
            &["\r\nConnection closed.\r\nlab@r1> "],
        );
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
    }

    #[test]
    fn c2c_a_stack_change_earlier_in_the_exchange_cancels_it() {
        let store = ProfileStore::builtin();
        let two_telnets = |store: &ProfileStore| {
            let mut runtime = local(store);
            step(
                &mut runtime,
                store,
                "telnet a1",
                &[
                    "Connected to a1.\nEscape character is '^]'.\n--- JUNOS 22.4R3 Kernel 64-bit\nlab@a1> ",
                ],
            );
            assert_eq!(
                step(
                    &mut runtime,
                    store,
                    "telnet b1",
                    &["Connected to b1.\nEscape character is '^]'.\nCisco IOS Software\nb1#"]
                ),
                Some(names(CISCO))
            );
            runtime
        };
        // audit-wrong-frame: b1's close in its own read, then the exchange.
        let mut runtime = two_telnets(&store);
        step_raw(
            &mut runtime,
            &store,
            b"\x1d",
            &["\r\nConnection closed by foreign host.\r\n"],
        );
        step_raw(
            &mut runtime,
            &store,
            b"q\r",
            &["\r\ntelnet> q\r\nConnection closed.\r\nlab@a1> "],
        );
        assert_eq!(runtime.active_profiles(), names(JUNIPER), "separate reads");
        assert_eq!(runtime.stack_len(), 1, "separate reads");
        // same_read_transition: all of it in one read, and split anywhere.
        let output = "^]q\r\nConnection closed by foreign host.\r\ntelnet> q\r\nConnection closed.\r\nlab@a1> ";
        for split in 0..output.len() {
            let mut runtime = two_telnets(&store);
            runtime.observe_input(b"\x1dq\r");
            let splits: &[usize] = if split == 0 { &[] } else { &[split] };
            step_split(&mut runtime, &store, output, splits);
            assert_eq!(
                runtime.active_profiles(),
                names(JUNIPER),
                "split at {split}"
            );
            assert_eq!(runtime.stack_len(), 1, "split at {split}");
        }
    }

    #[test]
    fn c2c_budget_after_an_ordinary_pop_is_spent() {
        let store = ProfileStore::builtin();
        let mut runtime = local(&store);
        step(
            &mut runtime,
            &store,
            "telnet a1",
            &[
                "Connected to a1.\nEscape character is '^]'.\n--- JUNOS 22.4R3 Kernel 64-bit\nlab@a1> ",
            ],
        );
        step(
            &mut runtime,
            &store,
            "telnet b1",
            &["Connected to b1.\nEscape character is '^]'.\nCisco IOS Software\nb1#"],
        );
        step(
            &mut runtime,
            &store,
            "\x1dq",
            &["\ntelnet> q\nConnection closed by foreign host.\nlab@a1> "],
        );
        step(
            &mut runtime,
            &store,
            "cat notes",
            &["Connection closed.\nlab@a1> "],
        );
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn c2c_outermost_telnet_behind_a_subshell_is_not_closed() {
        let store = ProfileStore::builtin();
        let mut runtime = local(&store);
        step(
            &mut runtime,
            &store,
            "telnet a1",
            &[
                "Connected to a1.\nEscape character is '^]'.\n--- JUNOS 22.4R3 Kernel 64-bit\nlab@a1> ",
            ],
        );
        step(
            &mut runtime,
            &store,
            "\x1d!",
            &["\ntelnet> !\nuser@laptop:~$ "],
        );
        step(
            &mut runtime,
            &store,
            "telnet b1",
            &["Connected to b1.\nEscape character is '^]'.\nCisco IOS Software\nb1#"],
        );
        step(
            &mut runtime,
            &store,
            "\x1dq",
            &["\ntelnet> q\nConnection closed.\nuser@laptop:~$ "],
        );
        assert!(runtime.stack_len() >= 1, "a1's frame must survive");
    }

    #[test]
    fn c2c_an_exchange_armed_across_a_rejected_switch_does_not_close() {
        let store = ProfileStore::builtin();
        let mut runtime = telnet_to_juniper(&store, "telnet r1");
        runtime.observe_input(b"\x1d");
        // The telnet's close is shown while the exchange is armed, and the
        // session rejects the switch back (its rules failed to build).
        assert_eq!(
            runtime.observe_output(b"^]\r\nConnection closed by foreign host.\r\n", &store),
            Some(names(LOCAL))
        );
        runtime.reject_transition();
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
        assert_eq!(runtime.stack_len(), 1);
        runtime.observe_input(b"q\r");
        runtime.observe_output(
            b"\r\ntelnet> q\r\nConnection closed.\r\nuser@laptop:~$ ",
            &store,
        );
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
    }
}

/// The local command watch: a profile a command typed at the local prompt
/// switched to ends only when that command's own foreground job is proven
/// gone. Witnesses from design review 78.
#[cfg(test)]
mod command_watch_tests {
    use super::{Foreground, GroupState, ProfileRuntime, TerminalProbe};
    use crate::profiles::ProfileStore;
    use std::cell::Cell;

    const LOCAL: &[&str] = &["generic", "linux-unix"];
    const CISCO: &[&str] = &["generic", "cisco"];
    const JUNIPER: &[&str] = &["generic", "juniper"];
    const LOG: &[u8] = b"Router#show clock\r\n12:00 UTC\r\nRouter#show version\r\nVersion 1\r\n";
    const JOB: i32 = 4242;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    /// The terminal as a test sets it: every group answers `group` unless
    /// `live` names it.
    struct Probe {
        foreground: Cell<Foreground>,
        group: Cell<GroupState>,
        live: Cell<Option<i32>>,
        program_unchanged: Cell<bool>,
        shell_alone: Cell<bool>,
        /// How many times the check asked for the child listing.
        alone_asked: Cell<usize>,
    }

    impl Probe {
        fn new() -> Self {
            Self {
                foreground: Cell::new(Foreground::Shell),
                group: Cell::new(GroupState::Gone),
                live: Cell::new(None),
                program_unchanged: Cell::new(true),
                shell_alone: Cell::new(true),
                alone_asked: Cell::new(0),
            }
        }
    }

    impl TerminalProbe for Probe {
        fn foreground(&self) -> Foreground {
            self.foreground.get()
        }

        fn group_state(&self, group: i32) -> GroupState {
            if self.live.get() == Some(group) {
                GroupState::Live
            } else {
                self.group.get()
            }
        }

        fn program_unchanged(&self) -> bool {
            self.program_unchanged.get()
        }

        fn shell_alone(&self) -> bool {
            self.alone_asked.set(self.alone_asked.get() + 1);
            self.shell_alone.get()
        }
    }

    /// One read as the read loop hands it over: the sample first, then the
    /// keys typed since the last read, then the output.
    fn read(
        runtime: &mut ProfileRuntime,
        store: &ProfileStore,
        sample: Foreground,
        keys: &[u8],
        output: &[u8],
    ) -> Option<Vec<String>> {
        let sample = if runtime.wants_foreground_sample() {
            sample
        } else {
            Foreground::Unknown
        };
        runtime.note_foreground(sample);
        runtime.observe_input(keys);
        runtime.observe_output(output, store)
    }

    fn at_prompt(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = ProfileRuntime::new(names(LOCAL));
        runtime.observe_output(b"laptop% ", store);
        runtime
    }

    /// `cat long.log` running as job `JOB`, switching to Cisco.
    fn cat_long_log(store: &ProfileStore) -> ProfileRuntime {
        let mut runtime = at_prompt(store);
        read(
            &mut runtime,
            store,
            Foreground::Shell,
            b"cat long.log",
            b"cat long.log",
        );
        read(&mut runtime, store, Foreground::Shell, b"\r", b"\r\n");
        let mut switched = None;
        for _ in 0..4 {
            switched = switched.or(read(&mut runtime, store, Foreground::Group(JOB), b"", LOG));
        }
        assert_eq!(switched, Some(names(CISCO)));
        runtime
    }

    #[test]
    fn a_local_command_s_colors_end_once_its_job_is_gone() {
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert!(runtime.waiting_prompt_pending());
        let probe = Probe::new();
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
        assert_eq!(runtime.stack_len(), 0);
        assert!(!runtime.wants_foreground_sample(), "the watch ended");
    }

    #[test]
    fn the_child_listing_runs_only_once_the_other_rules_hold() {
        // The listing reads every process: it runs at a check only after
        // the cheap rules, once per check.
        let store = ProfileStore::builtin();
        let probe = Probe::new();
        // A live group seen for the command declines first.
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        probe.live.set(Some(JOB));
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(probe.alone_asked.get(), 0, "a live group needs no listing");
        // Nothing to restore needs none either.
        let mut runtime = at_prompt(&store);
        read(&mut runtime, &store, Foreground::Shell, b"ls\r", b"ls\r\n");
        read(
            &mut runtime,
            &store,
            Foreground::Group(JOB),
            b"",
            b"a b\r\n",
        );
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(probe.alone_asked.get(), 0, "nothing to restore");
        // Every other rule holds: one listing decides.
        probe.live.set(None);
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
        assert_eq!(probe.alone_asked.get(), 1);
    }

    #[test]
    fn a_child_alive_at_the_check_declines_and_the_first_key_checks_again() {
        // A job of the shell still runs when the prompt has been quiet for
        // the holdback, then ends before the next key: that key checks
        // again, as it would have without the quiet check.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        let probe = Probe::new();
        probe.shell_alone.set(false);
        assert_eq!(runtime.confirm_completion(&probe), None);
        probe.shell_alone.set(true);
        assert_eq!(
            read(&mut runtime, &store, Foreground::Shell, b"e", b"e"),
            None
        );
        assert!(runtime.completion_due(), "the first key checks again");
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
        // A live group, not a child, is not checked again at the key.
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        probe.live.set(Some(JOB));
        assert_eq!(runtime.confirm_completion(&probe), None);
        read(&mut runtime, &store, Foreground::Shell, b"e", b"e");
        assert!(!runtime.completion_due());
    }

    #[test]
    fn a_group_seen_with_a_command_s_own_enter_is_that_command_s() {
        // A busy terminal hands over a line's Enter, its echo and the first
        // output of the job it starts in one read. The group sampled for
        // that read runs the new command, not the one before it.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        let probe = Probe::new();
        probe.shell_alone.set(false);
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(
            read(
                &mut runtime,
                &store,
                Foreground::Group(JOB + 1),
                b"sh -c 'echo TWO; read x'\r",
                b"sh -c 'echo TWO; read x'\r\nTWO\r\n",
            ),
            None
        );
        // The key that ends it was typed into its job.
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"\r",
            b"\r\nlaptop% ",
        );
        probe.shell_alone.set(true);
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
    }

    #[test]
    fn more_than_eight_groups_decline_also_before_the_first_output() {
        // Review 88: eight groups each give a read with no visible output
        // while the command waits for its first output, and the ninth
        // prints a banner and stays live. Past the limit nothing is known.
        let store = ProfileStore::builtin();
        let mut runtime = at_prompt(&store);
        read(&mut runtime, &store, Foreground::Shell, b"silent\r", b"");
        for group in 2001..=2008 {
            read(&mut runtime, &store, Foreground::Group(group), b"", b"");
        }
        assert_eq!(
            read(
                &mut runtime,
                &store,
                Foreground::Group(2009),
                b"",
                b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlaptop% "
            ),
            Some(names(JUNIPER))
        );
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"\r\nlaptop% ",
        );
        let probe = Probe::new();
        probe.live.set(Some(2009));
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
    }

    #[test]
    fn a_job_that_is_stopped_or_in_the_background_keeps_the_colors() {
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"\r\nzsh: suspended  cat long.log\r\nlaptop% ",
        );
        let probe = Probe::new();
        probe.group.set(GroupState::Live);
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(CISCO));
        // Once the job is gone, the prompt that follows ends it.
        probe.group.set(GroupState::Gone);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
    }

    #[test]
    fn unknown_never_authorizes() {
        let store = ProfileStore::builtin();
        for (foreground, group) in [
            (Foreground::Unknown, GroupState::Gone),
            (Foreground::Group(7), GroupState::Gone),
            (Foreground::Shell, GroupState::Unknown),
        ] {
            let mut runtime = cat_long_log(&store);
            read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
            let probe = Probe::new();
            probe.foreground.set(foreground);
            probe.group.set(group);
            assert_eq!(
                runtime.confirm_completion(&probe),
                None,
                "{foreground:?} {group:?}"
            );
            assert_eq!(runtime.active_profiles(), names(CISCO));
        }
        // The read's own sample is unknown: no candidate at all.
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Unknown, b"", b"laptop% ");
        assert!(!runtime.waiting_prompt_pending());
    }

    /// An alias or function reaching a device whose live prompt is exactly
    /// the local prompt.
    fn device_with_the_local_prompt(
        store: &ProfileStore,
        typed: &[u8],
        sample: Foreground,
    ) -> ProfileRuntime {
        let mut runtime = cat_long_log(store);
        read(&mut runtime, store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(
            runtime.confirm_completion(&Probe::new()),
            Some(names(LOCAL))
        );
        read(&mut runtime, store, Foreground::Shell, typed, typed);
        read(&mut runtime, store, Foreground::Shell, b"\r", b"\r\n");
        assert_eq!(
            read(
                &mut runtime,
                store,
                sample,
                b"",
                b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlaptop% "
            ),
            Some(names(JUNIPER))
        );
        runtime
    }

    #[test]
    fn a_command_seen_only_with_the_shell_s_group_keeps_the_device() {
        // Job control turned off after an earlier job: the client runs in the
        // shell's own group, so nothing shows it ended.
        let store = ProfileStore::builtin();
        let mut runtime = device_with_the_local_prompt(&store, b"sw", Foreground::Shell);
        let probe = Probe::new();
        runtime.confirm_completion(&probe);
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
        assert_eq!(
            read(
                &mut runtime,
                &store,
                Foreground::Shell,
                b"show version\r",
                b"show version\r\nHostname: sw1\r\nlaptop% "
            ),
            None
        );
        runtime.confirm_completion(&probe);
        assert_eq!(
            runtime.active_profiles(),
            names(JUNIPER),
            "the device answers in its colors"
        );
    }

    #[test]
    fn exec_replaces_the_shell_and_nothing_is_watched_across_it() {
        let store = ProfileStore::builtin();
        let mut runtime =
            device_with_the_local_prompt(&store, b"exec ssh match", Foreground::Shell);
        assert!(!runtime.waiting_prompt_pending());
        assert_eq!(runtime.confirm_completion(&Probe::new()), None);
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
    }

    #[test]
    fn a_live_device_job_printing_the_local_prompt_keeps_the_device() {
        let store = ProfileStore::builtin();
        let mut runtime = device_with_the_local_prompt(&store, b"sw", Foreground::Group(JOB));
        assert!(
            !runtime.waiting_prompt_pending(),
            "the job owns the terminal"
        );
        // Even if the read loop checked, the job is still there.
        let probe = Probe::new();
        probe.group.set(GroupState::Live);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
    }

    #[test]
    fn a_key_typed_at_the_waiting_prompt_asks_for_the_check() {
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert!(runtime.waiting_prompt_pending());
        read(&mut runtime, &store, Foreground::Shell, b"p", b"p");
        assert!(runtime.completion_due());
        assert_eq!(
            runtime.confirm_completion(&Probe::new()),
            Some(names(LOCAL))
        );
    }

    #[test]
    fn lines_typed_into_a_job_stay_the_job_s_and_remote_commands_are_not_watched() {
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        // A line typed while the job owns the terminal goes to the job: `cat`
        // is still the current command, and its end is still proven.
        read(
            &mut runtime,
            &store,
            Foreground::Group(JOB),
            b"pwd\r",
            b"pwd\r\n",
        );
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(
            runtime.confirm_completion(&Probe::new()),
            Some(names(LOCAL))
        );
        // A remote command leaves its prompts to the frames.
        let mut runtime = at_prompt(&store);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"ssh sw1\r",
            b"ssh sw1\r\n",
        );
        assert!(!runtime.wants_foreground_sample());
    }

    #[test]
    fn a_job_stopped_before_the_baseline_does_not_veto() {
        // No frame is left that a job stopped at the baseline could own;
        // `fg` would make it a command of its own again.
        const VIM: i32 = 7171;
        let store = ProfileStore::builtin();
        let mut runtime = at_prompt(&store);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"vim\r",
            b"vim\r\n",
        );
        read(
            &mut runtime,
            &store,
            Foreground::Group(VIM),
            b"",
            b"~\r\n~\r\n",
        );
        // Ctrl-Z; the prompt shows a job count, so no check runs.
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"\r\nzsh: suspended  vim\r\nlaptop [1]% ",
        );
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"cat long.log\r",
            b"cat long.log\r\n",
        );
        let mut switched = None;
        for _ in 0..4 {
            switched = switched.or(read(&mut runtime, &store, Foreground::Group(JOB), b"", LOG));
        }
        assert_eq!(switched, Some(names(CISCO)));
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"laptop [1]% ",
        );
        let probe = Probe::new();
        probe.live.set(Some(VIM));
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
    }

    #[test]
    fn the_restore_ends_leave_state_for_the_frames_it_clears_and_rolls_back() {
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        runtime.exit_intent = Some(super::ExitIntent {
            depth: 1,
            armed_at: std::time::Instant::now(),
            word: "exit".to_string(),
            seen: Vec::new(),
            origin: None,
            scanned: 0,
            bracket_seen: false,
            parent_waiting: false,
            line_echo: None,
            ctrl_d: false,
            after_empty_line: false,
        });
        runtime.telnet_exchange = Some(super::TelnetExchange {
            command: String::new(),
            enter_at: None,
            seen: Vec::new(),
            stack_generation: runtime.stack_generation,
        });
        let generation = runtime.stack_generation;
        let frames = runtime.stack_len();
        assert_eq!(
            runtime.confirm_completion(&Probe::new()),
            Some(names(LOCAL))
        );
        assert!(runtime.exit_intent.is_none() && runtime.telnet_exchange.is_none());
        assert_eq!(runtime.stack_generation, generation + 1);
        // The session rejects the switch: the frames and colors come back,
        // the cancelled leave state does not.
        runtime.reject_transition();
        assert_eq!(runtime.active_profiles(), names(CISCO));
        assert_eq!(runtime.stack_len(), frames);
        assert!(runtime.exit_intent.is_none() && runtime.telnet_exchange.is_none());
    }

    #[test]
    fn a_later_command_must_show_a_group_of_its_own() {
        // review 78's `nojob` witness after an earlier job: the earlier
        // job's group is gone, and the client that follows runs in the
        // shell's own group. Here it switches nothing, so only the missing
        // group of its own declines.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        // The shell's prompt changed, so no check ran for `cat`.
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop2% ");
        assert!(!runtime.waiting_prompt_pending());
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"set +m; sw",
            b"set +m; sw",
        );
        read(&mut runtime, &store, Foreground::Shell, b"\r", b"\r\n");
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"Welcome\r\nlaptop2% ",
        );
        assert!(runtime.waiting_prompt_pending());
        assert_eq!(runtime.confirm_completion(&Probe::new()), None);
        assert_eq!(runtime.active_profiles(), names(CISCO));
    }

    #[test]
    fn a_stopped_job_vetoes_the_commands_after_it() {
        const DEVICE: i32 = 5151;
        const LS: i32 = 6161;
        let store = ProfileStore::builtin();
        let mut runtime = at_prompt(&store);
        read(&mut runtime, &store, Foreground::Shell, b"sw\r", b"sw\r\n");
        assert_eq!(
            read(
                &mut runtime,
                &store,
                Foreground::Group(DEVICE),
                b"",
                b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@sw1> "
            ),
            Some(names(JUNIPER))
        );
        let probe = Probe::new();
        probe.live.set(Some(DEVICE));
        // The device stops (Ctrl-Z or by itself): the shell's prompt is back.
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"\r\nzsh: suspended  sw\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), None);
        // A local command with a job of its own ends; the device is still there.
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"cat long.log\r",
            b"cat long.log\r\n",
        );
        read(&mut runtime, &store, Foreground::Group(JOB), b"", LOG);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(runtime.confirm_completion(&probe), None);
        // `kill %1` ends the device, but a builtin shows no group of its own.
        probe.live.set(None);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"kill %1\r",
            b"kill %1\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_ne!(runtime.active_profiles(), names(LOCAL));
        // The next command with a job of its own does.
        read(&mut runtime, &store, Foreground::Shell, b"ls\r", b"ls\r\n");
        read(
            &mut runtime,
            &store,
            Foreground::Group(LS),
            b"",
            b"a b c\r\n",
        );
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
    }

    #[test]
    fn an_empty_line_keeps_the_current_command() {
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        let probe = Probe::new();
        probe.foreground.set(Foreground::Unknown);
        assert_eq!(runtime.confirm_completion(&probe), None);
        probe.foreground.set(Foreground::Shell);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"\r",
            b"\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
    }

    #[test]
    fn at_the_baseline_the_watch_ends_at_the_prompt() {
        let store = ProfileStore::builtin();
        let mut runtime = at_prompt(&store);
        read(&mut runtime, &store, Foreground::Shell, b"ls\r", b"ls\r\n");
        assert!(runtime.wants_foreground_sample());
        read(
            &mut runtime,
            &store,
            Foreground::Group(JOB),
            b"",
            b"a b c\r\n",
        );
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(runtime.confirm_completion(&Probe::new()), None);
        assert!(
            !runtime.wants_foreground_sample(),
            "typing at the next prompt asks nothing"
        );
    }

    #[test]
    fn an_edited_line_is_ended_by_its_own_group() {
        let store = ProfileStore::builtin();
        let mut runtime = at_prompt(&store);
        // Up arrow recalls `cat long.log`: the line's text is unknown.
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"\x1b[A",
            b"cat long.log",
        );
        read(&mut runtime, &store, Foreground::Shell, b"\r", b"\r\n");
        let mut switched = None;
        for _ in 0..4 {
            switched = switched.or(read(&mut runtime, &store, Foreground::Group(JOB), b"", LOG));
        }
        assert_eq!(switched, Some(names(CISCO)));
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(
            runtime.confirm_completion(&Probe::new()),
            Some(names(LOCAL))
        );
    }

    #[test]
    fn a_pager_s_q_does_not_make_the_next_line_the_pager_s() {
        const LESS: i32 = 8181;
        let store = ProfileStore::builtin();
        // `q` goes to less with no Enter after it, and the shell's prompt
        // comes in a later read, or in the same read once less is gone.
        for same_read in [false, true] {
            let mut runtime = at_prompt(&store);
            read(
                &mut runtime,
                &store,
                Foreground::Shell,
                b"less long.log\r",
                b"less long.log\r\n",
            );
            read(
                &mut runtime,
                &store,
                Foreground::Group(LESS),
                b"",
                b"Gi0/1 up\r\n:",
            );
            if same_read {
                read(&mut runtime, &store, Foreground::Shell, b"q", b"\rlaptop% ");
            } else {
                read(&mut runtime, &store, Foreground::Group(LESS), b"q", b"\r");
                read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
            }
            assert!(runtime.waiting_prompt_pending(), "same read: {same_read}");
            assert_eq!(runtime.confirm_completion(&Probe::new()), None);
            read(
                &mut runtime,
                &store,
                Foreground::Shell,
                b"cat long.log\r",
                b"cat long.log\r\n",
            );
            let mut switched = None;
            for _ in 0..4 {
                switched =
                    switched.or(read(&mut runtime, &store, Foreground::Group(JOB), b"", LOG));
            }
            assert_eq!(switched, Some(names(CISCO)), "same read: {same_read}");
            read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
            assert_eq!(
                runtime.confirm_completion(&Probe::new()),
                Some(names(LOCAL)),
                "same read: {same_read}"
            );
        }
    }

    #[test]
    fn a_switch_no_job_was_seen_making_never_restores() {
        // `cat long.log; exec ssh match`, or `cat long.log; set +m; ssh
        // match`: `cat`'s group was seen and is gone, then the client writes
        // from the shell's own pid or group.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        assert_eq!(
            read(
                &mut runtime,
                &store,
                Foreground::Shell,
                b"",
                b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlaptop% "
            ),
            Some(names(JUNIPER))
        );
        assert!(!runtime.waiting_prompt_pending());
        assert_eq!(runtime.confirm_completion(&Probe::new()), None);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"show version\r",
            b"show version\r\nHostname: sw1\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&Probe::new()), None);
        assert_eq!(runtime.active_profiles(), names(JUNIPER));
    }

    #[test]
    fn a_replaced_program_never_restores() {
        // The same, with a client that switches nothing: only the program
        // running in the shell's pid tells.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"Welcome\r\nlaptop% ",
        );
        let probe = Probe::new();
        probe.program_unchanged.set(false);
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(CISCO));
        // Nothing is watched again in this session.
        probe.program_unchanged.set(true);
        read(&mut runtime, &store, Foreground::Shell, b"ls\r", b"ls\r\n");
        read(
            &mut runtime,
            &store,
            Foreground::Group(JOB),
            b"",
            b"a b c\r\n",
        );
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert!(!runtime.wants_foreground_sample());
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(CISCO));
    }

    #[test]
    fn an_exec_line_ends_the_watch_and_its_sampling() {
        // The other checks would decline too; this one also stops asking
        // the terminal for the rest of what `exec` runs.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop2% ");
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"exec plainhost\r",
            b"exec plainhost\r\n",
        );
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"",
            b"Welcome\r\nlaptop2% ",
        );
        assert!(!runtime.wants_foreground_sample());
        assert!(!runtime.waiting_prompt_pending());
        assert_eq!(runtime.active_profiles(), names(CISCO));
    }

    #[test]
    fn a_program_in_the_shell_s_own_group_keeps_the_colors_until_it_ends() {
        // `cat long.log; set +m; ciscohost`: the client's banner matches the
        // profile already active, so no switch shows it, and its prompt is
        // the local prompt. Only the shell's group, not alone, tells.
        let store = ProfileStore::builtin();
        let mut runtime = cat_long_log(&store);
        assert_eq!(
            read(
                &mut runtime,
                &store,
                Foreground::Shell,
                b"",
                b"Cisco IOS Software, C2960 Software\r\nlaptop% "
            ),
            None
        );
        let probe = Probe::new();
        probe.shell_alone.set(false);
        assert_eq!(runtime.confirm_completion(&probe), None);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"show version\r",
            b"show version\r\nHostname: sw1\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(CISCO));
        // The client ends. Lines typed to it looked like the shell's, so
        // the next command with a group of its own ends the colors.
        probe.shell_alone.set(true);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"exit\r",
            b"exit\r\nbye\r\nlaptop% ",
        );
        assert_eq!(runtime.confirm_completion(&probe), None);
        assert_eq!(runtime.active_profiles(), names(CISCO));
        read(&mut runtime, &store, Foreground::Shell, b"ls\r", b"ls\r\n");
        read(
            &mut runtime,
            &store,
            Foreground::Group(JOB + 1),
            b"",
            b"a b c\r\n",
        );
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop% ");
        assert_eq!(runtime.confirm_completion(&probe), Some(names(LOCAL)));
    }

    #[test]
    fn a_ctrl_d_ends_the_watched_line_too() {
        // zsh with IGNORE_EOF answers Ctrl-D at its prompt with a note and
        // a new prompt; the next command is typed at that new prompt.
        let store = ProfileStore::builtin();
        let mut runtime = at_prompt(&store);
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"\x04",
            b"zsh: use 'exit' to exit.\r\nlaptop2% ",
        );
        read(
            &mut runtime,
            &store,
            Foreground::Shell,
            b"cat long.log",
            b"cat long.log",
        );
        read(&mut runtime, &store, Foreground::Shell, b"\r", b"\r\n");
        let mut switched = None;
        for _ in 0..4 {
            switched = switched.or(read(&mut runtime, &store, Foreground::Group(JOB), b"", LOG));
        }
        assert_eq!(switched, Some(names(CISCO)));
        read(&mut runtime, &store, Foreground::Shell, b"", b"laptop2% ");
        assert!(runtime.waiting_prompt_pending(), "typed at the new prompt");
        assert_eq!(
            runtime.confirm_completion(&Probe::new()),
            Some(names(LOCAL))
        );
    }
}
