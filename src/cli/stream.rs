use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
#[cfg(any(target_os = "linux", test))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::libc;

use crate::highlight::{
    AnsiChunk, BenchmarkReport, FilteredReads, Highlighter, MAX_INCOMPLETE_ESCAPE_BYTES,
    OversizedStringControlFilter, RuleIdentityRegistry, StreamingHighlighter,
    incomplete_sanitize_start, is_incomplete_utf8_prefix, open_control_start,
    read_screen_titles_as_apc, strip_ansi, strip_ansi_after, strip_string_escapes,
    strip_string_escapes_after, terminal_reads_utf8,
};
use crate::profile_runtime::{Foreground, GroupState, ProfileRuntime, TerminalProbe};
use crate::profiles::ProfileStore;
use crate::terminal_text::{cut_untrusted, escape_untrusted};

use super::CliError;
use super::args::Options;
use super::profile_selection::{
    ProfileReporter, auto_detect_enabled, build_highlighter_for_profiles_with_store,
    dynamic_profile_enabled, load_overlay_config, profile_store, select_profile_names,
    select_profile_names_with_store, should_continue_auto_detect,
};
use super::runtime::ReloadWatcher;
use super::trace::IoTrace;
use super::well_formed::WellFormedUtf8;

const AUTO_DETECT_SAMPLE_LIMIT: usize = 64 * 1024;
/// New output after which startup detection reruns even without a line end or
/// prompt, the interval the dynamic runtime uses.
const AUTO_DETECT_BYTE_INTERVAL: usize = 4096;
/// Sample bytes startup detection may be handed, summed over its passes,
/// before a line end stops asking for a pass and a prompt asks for one only
/// every [`AUTO_DETECT_PROMPT_INTERVAL`] bytes. Each pass scans the whole
/// sample, so a pass per read costs the square of the output. 64 KiB in
/// 80-byte lines, one line per read, is 27 MB and stays below the budget; one
/// line end per read spends it within 8 KiB, where it scanned 2 GiB.
const AUTO_DETECT_SCAN_BUDGET: usize = 32 * 1024 * 1024;
/// New output after which a prompt-like ending still asks startup detection
/// for a pass once [`AUTO_DETECT_SCAN_BUDGET`] is spent. Passes that far apart
/// are handed little more than (64 KiB)^2 / (2 * 512) = 4 MiB of sample in
/// total: 128 passes at most, on 512, 1024 and so on up to 65,536 bytes.
const AUTO_DETECT_PROMPT_INTERVAL: usize = 512;

#[derive(Default)]
struct ChunkFilterState {
    carry: Vec<u8>,
    oversized_string_controls: OversizedStringControlFilter,
    filtered_reads: FilteredReads,
    written_letter: WrittenLetter,
}

/// Where the letter is that the stream wrote ahead of the read after it (see
/// [`ChunkFilterState::held_letter`]). It stays in front of the bytes that
/// read brings, so they are read as if it had not been written, and the
/// session takes it out of what it writes for them, where it is still there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WrittenLetter {
    #[default]
    None,
    /// It is the first byte of the carry.
    Carried,
    /// It, or a byte the same as it, is the first byte of the chunk the
    /// last read made.
    InChunk(u8),
}

impl ChunkFilterState {
    /// The byte to write once the source is quiet, or at once when it is the
    /// echo of a key: outside a UTF-8 locale, a carry that is one byte from
    /// C3 to F4 and nothing else. It is held as the start of a character the
    /// next read may complete; in Latin-1 it is a letter, which would
    /// otherwise wait for that read. A lone `C2` waits: the filters read it
    /// with a byte from 80 to 9F after it as a C1 control in every locale, so
    /// the next read can still make it part of a control to remove. A carry
    /// of more bytes holds one from 80 to BF after it, which is a C1 control
    /// on an 8-bit terminal that the next read can still make part of a
    /// control to remove, so it waits. So does a letter while a string is
    /// being dropped.
    fn held_letter(&self) -> Option<u8> {
        match self.carry.as_slice() {
            [letter @ 0xc3..=0xf4]
                if self.written_letter == WrittenLetter::None
                    && !terminal_reads_utf8()
                    && !self.oversized_string_controls.takes_next_read() =>
            {
                Some(*letter)
            }
            _ => None,
        }
    }
}

/// Cumulative per-rule matching time after which the session warns once that a
/// rule is pathologically slow. Healthy rules stay orders of magnitude below
/// this; an imported config with a catastrophic pattern blows past it within
/// the first few megabytes and would otherwise read as a silent hang.
const SLOW_RULE_WARN_THRESHOLD: Duration = Duration::from_secs(5);

/// How long a stream holds back a trailing token of program
/// output, waiting for the read that may complete it, before drawing it
/// anyway. Long enough that a token split across writes a few tens of
/// milliseconds apart still highlights as one span; short enough that output
/// the program has already sent never waits on its next byte, which can be
/// seconds away (Cisco `ping` prints one dot per two-second probe).
///
/// The hold ends once the source has been quiet for this long (see
/// `flush_held_after_quiet`) and, while output keeps coming from a source
/// that is not a regular file, with the first read that comes this long or
/// more after the tail was held (see `flush_tail_held_through_reads`).
pub(super) const PROGRAM_OUTPUT_HOLDBACK: Duration = Duration::from_millis(250);

/// A macOS PTY reader uses this private error to give the stream an idle turn
/// after repeated provisional EOF reads. It is not the end of the stream and
/// carries no I/O failure: the loop flushes only held display state, then asks
/// the same reader for more bytes.
#[derive(Debug)]
pub(super) struct ProvisionalEofIdle;

impl std::fmt::Display for ProvisionalEofIdle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PTY output stayed at a provisional EOF")
    }
}

impl std::error::Error for ProvisionalEofIdle {}

#[cfg(any(target_os = "macos", test))]
pub(super) fn provisional_eof_idle() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, ProvisionalEofIdle)
}

fn is_provisional_eof_idle(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.downcast_ref::<ProvisionalEofIdle>().is_some())
}

/// Describes the stream's input source for interactive echo handling. It groups
/// the facts the read loop needs to surface buffered echo promptly without
/// disturbing program-output highlighting:
/// - `interactive`: whether this is an interactive terminal session (echo present),
/// - `pty_fd`: the PTY master to poll so an echo burst's buffered trailing token
///   is flushed once the child goes idle (a paste echoes back in one large read),
/// - `idle_fd`: the descriptor the stream reads from, polled so a trailing
///   token held back from quiet program output is drawn after
///   [`PROGRAM_OUTPUT_HOLDBACK`]: the PTY master, or stdin in stdin mode. Its
///   reads must not be buffered ahead of the poll,
/// - `recent_input`: the bytes the stdin forwarder recently sent to the child.
///   The loop flushes a buffered trailing token only when it is a byte-for-byte
///   suffix of this (a heuristic for genuine input echo). The match is byte
///   equality, not provenance: in the rare case bulk program output coincides
///   with the user's exact type-ahead a program token may surface, but only the
///   child's own output bytes are ever emitted (under `--sanitize` or
///   `--strip-ansi` in a UTF-8 locale, U+FFFD in place of those that are not
///   UTF-8), never `recent_input`.
pub(super) struct InputSource {
    pub(super) interactive: bool,
    pub(super) pty_fd: Option<RawFd>,
    pub(super) idle_fd: Option<RawFd>,
    pub(super) recent_input: Option<Arc<Mutex<Vec<u8>>>>,
    /// The wrapped command's terminal, asked which job owns it and whether
    /// a job is gone, while a typed command is watched.
    pub(super) terminal: Option<Arc<dyn TerminalProbe + Send + Sync>>,
    /// Answers whether the source stayed quiet for the holdback, in place
    /// of polling `idle_fd`. `None` in the product; tests set it so the
    /// holdback ends exactly where they say.
    pub(super) holdback: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl InputSource {
    /// Whether no output arrived for `timeout`.
    fn quiet_for(&self, timeout: Duration) -> bool {
        match &self.holdback {
            Some(quiet) => quiet(),
            None => wait_idle(self.idle_fd, timeout),
        }
    }
}

/// The PTY master of the wrapped command and that command's pid.
pub(super) struct PtyProbe {
    pub(super) master_fd: RawFd,
    pub(super) shell_pid: libc::pid_t,
    /// The program the wrapped pid ran at the session's first output.
    pub(super) program: std::sync::OnceLock<Option<ProgramIdentity>>,
}

/// An executable and the arguments it was started with.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProgramIdentity {
    path: std::path::PathBuf,
    args: Vec<u8>,
}

fn program_identity(pid: libc::pid_t) -> Option<ProgramIdentity> {
    Some(ProgramIdentity {
        path: program_path(pid)?,
        args: program_args(pid)?,
    })
}

impl PtyProbe {
    pub(super) fn new(master_fd: RawFd, shell_pid: libc::pid_t) -> Self {
        Self {
            master_fd,
            shell_pid,
            program: std::sync::OnceLock::new(),
        }
    }
}

/// The executable a process runs.
#[cfg(target_os = "macos")]
fn program_path(pid: libc::pid_t) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is writable for the length passed.
    let length = unsafe {
        libc::proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            libc::PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    buffer.truncate(length);
    Some(std::ffi::OsString::from_vec(buffer).into())
}

#[cfg(target_os = "linux")]
fn program_path(pid: libc::pid_t) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn program_path(_pid: libc::pid_t) -> Option<std::path::PathBuf> {
    None
}

/// The arguments a process was started with, each ending in a NUL.
#[cfg(target_os = "macos")]
fn program_args(pid: libc::pid_t) -> Option<Vec<u8>> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query writes only `size`.
    let queried = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if queried != 0 || size < 4 {
        return None;
    }
    let mut buffer = vec![0_u8; size];
    // SAFETY: the buffer is writable for `size` bytes, which is passed.
    let read = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    buffer.truncate(size);
    // argc, the executable path and its padding, then argc arguments.
    let argc = usize::try_from(i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?)).ok()?;
    let mut rest = buffer.get(4..)?;
    rest = &rest[rest.iter().position(|byte| *byte == 0)?..];
    rest = &rest[rest.iter().position(|byte| *byte != 0)?..];
    let mut args = Vec::new();
    for _ in 0..argc {
        let end = rest.iter().position(|byte| *byte == 0)?;
        args.extend_from_slice(&rest[..=end]);
        rest = &rest[end + 1..];
    }
    Some(args)
}

#[cfg(target_os = "linux")]
fn program_args(pid: libc::pid_t) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/cmdline")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn program_args(_pid: libc::pid_t) -> Option<Vec<u8>> {
    None
}

/// Whether `shell` has a job it could bring forward: a living child in its
/// session (in the background, stopped, disowned, under nohup, any process
/// of a pipeline), or another process in its own group (a program run with
/// job control off, or one left there). A zombie can no longer write and
/// does not count; nor does a child in a session of its own (a zpty
/// worker), or a process whose parent has exited, in a group of its own,
/// as a prompt's helper is. `None` when the listing cannot be complete.
#[cfg(target_os = "macos")]
fn shell_has_jobs(shell: libc::pid_t) -> Option<bool> {
    // SAFETY: getsid and getpgid have no memory-safety preconditions.
    let (session, own_group) = unsafe { (libc::getsid(shell), libc::getpgid(shell)) };
    if session <= 0 || own_group <= 0 {
        return None;
    }
    let children = listed_pids(Listing::Children(shell))?;
    let members = listed_pids(Listing::Group(own_group))?;
    if !members.contains(&shell) {
        // A listing of the shell's group without the shell says nothing.
        return None;
    }
    let shell = u32::try_from(shell).ok()?;
    let group = u32::try_from(own_group).ok()?;
    for pid in children
        .into_iter()
        .chain(members)
        .filter(|pid| *pid > 0 && u32::try_from(*pid).ok() != Some(shell))
    {
        // SAFETY: proc_bsdinfo is plain data; zeroes are a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: the buffer is `info`, writable for the size passed.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                std::ptr::from_mut(&mut info).cast(),
                size,
            )
        };
        if read != size {
            // Gone since the listing, or a zombie: no longer a process that
            // can write. Any other failure is unknown.
            if read <= 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return None;
        }
        if info.pbi_status == libc::SZOMB {
            continue;
        }
        // Asked again: the pid may name another process since the listing.
        if info.pbi_pgid == group {
            return Some(true);
        }
        if info.pbi_ppid == shell {
            // SAFETY: getsid has no memory-safety preconditions.
            let child_session = unsafe { libc::getsid(pid) };
            if child_session == session {
                return Some(true);
            }
            if child_session < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                return None;
            }
        }
    }
    Some(false)
}

#[cfg(target_os = "macos")]
enum Listing {
    Children(libc::pid_t),
    Group(libc::pid_t),
}

/// The pids a libproc listing fills in: asked first how many there may be,
/// then into a buffer with room to spare. `None` on an error, or a full
/// buffer, which may have cut the listing short.
#[cfg(target_os = "macos")]
fn listed_pids(listing: Listing) -> Option<Vec<libc::pid_t>> {
    let list = |buffer: *mut libc::c_void, size: libc::c_int| match listing {
        // SAFETY: `buffer` is null with a size of 0, or writable for `size`
        // bytes; the calls write no more.
        Listing::Children(parent) => unsafe { libc::proc_listchildpids(parent, buffer, size) },
        // SAFETY: as above.
        Listing::Group(group) => unsafe { libc::proc_listpgrppids(group, buffer, size) },
    };
    let count = list(std::ptr::null_mut(), 0);
    let capacity = usize::try_from(count).ok()?.checked_add(64)?;
    let mut pids = vec![0 as libc::pid_t; capacity];
    let size = libc::c_int::try_from(capacity * std::mem::size_of::<libc::pid_t>()).ok()?;
    let listed = usize::try_from(list(pids.as_mut_ptr().cast(), size)).ok()?;
    if listed >= capacity {
        return None;
    }
    pids.truncate(listed);
    Some(pids)
}

#[cfg(target_os = "linux")]
fn shell_has_jobs(shell: libc::pid_t) -> Option<bool> {
    // SAFETY: getsid and getpgid have no memory-safety preconditions.
    let (session, own_group) = unsafe { (libc::getsid(shell), libc::getpgid(shell)) };
    if session <= 0 || own_group <= 0 {
        return None;
    }
    let mounts = std::fs::read_to_string("/proc/self/mounts").ok()?;
    if proc_mount_hides_processes(&mounts) {
        return None;
    }
    let mut shell_listed = false;
    // Any error listing /proc is unknown.
    for entry in std::fs::read_dir("/proc").ok()? {
        let Some(pid) = entry
            .ok()?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        let Some((parent, group, sid)) = proc_relations(stat)? else {
            continue;
        };
        if pid == shell {
            shell_listed = true;
        } else if group == own_group || (parent == shell && sid == session) {
            return Some(true);
        }
    }
    // A listing without the shell itself says nothing.
    shell_listed.then_some(false)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn shell_has_jobs(_shell: libc::pid_t) -> Option<bool> {
    None
}

/// One `/proc/<pid>/stat` read: the parent, the group and the session of
/// a living process; `Some(None)` if it has ended or is a zombie, which
/// can no longer write; `None` if it cannot be read.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_relations(
    stat: std::io::Result<String>,
) -> Option<Option<(libc::pid_t, libc::pid_t, libc::pid_t)>> {
    match stat {
        // pid (comm) state ppid pgrp session ...
        Ok(stat) => {
            let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
            let state = fields.next()?;
            let mut number = || fields.next()?.parse::<libc::pid_t>().ok();
            let (parent, group, session) = (number()?, number()?, number()?);
            Some((!matches!(state, "Z" | "X")).then_some((parent, group, session)))
        }
        // Gone since the listing, or ending while it is read (ESRCH).
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Some(None)
        }
        // Unreadable: the listing is not complete.
        Err(_) => None,
    }
}

/// Whether `/proc` is mounted with `hidepid`, which hides other users'
/// processes from the listing.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_mount_hides_processes(mounts: &str) -> bool {
    let Some(options) = mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (_device, point, kind, options) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        (point == "/proc" && kind == "proc").then_some(options)
    }) else {
        // No /proc mount listed: nothing says the listing is complete.
        return true;
    };
    options
        .split(',')
        .filter_map(|option| option.strip_prefix("hidepid="))
        .any(|value| !matches!(value, "0" | "off"))
}

impl TerminalProbe for PtyProbe {
    fn foreground(&self) -> Foreground {
        // SAFETY: tcgetpgrp has no memory-safety preconditions; a stale or
        // foreign descriptor only makes it fail.
        let group = unsafe { libc::tcgetpgrp(self.master_fd) };
        if group <= 0 {
            Foreground::Unknown
        } else if group == self.shell_pid {
            Foreground::Shell
        } else {
            Foreground::Group(group)
        }
    }

    fn group_state(&self, group: i32) -> GroupState {
        // kill(-1, ...) would mean every process this user may signal.
        if group <= 1 {
            return GroupState::Unknown;
        }
        // SAFETY: signal 0 delivers nothing; kill only checks that the
        // group exists and may be signalled.
        if unsafe { libc::kill(-group, 0) } == 0 {
            return GroupState::Live;
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => GroupState::Gone,
            // A group that exists but may not be signalled is still there.
            Some(libc::EPERM) => GroupState::Live,
            _ => GroupState::Unknown,
        }
    }

    fn program_unchanged(&self) -> bool {
        match self.program.get() {
            Some(Some(program)) => program_identity(self.shell_pid).as_ref() == Some(program),
            _ => false,
        }
    }

    fn shell_alone(&self) -> bool {
        shell_has_jobs(self.shell_pid) == Some(false)
    }

    /// Records the wrapped pid's program once: its first output means it
    /// has started.
    fn note_output(&self) {
        self.program
            .get_or_init(|| program_identity(self.shell_pid));
    }
}

/// No terminal to ask: nothing is ever proven.
struct NoTerminal;

impl TerminalProbe for NoTerminal {
    fn foreground(&self) -> Foreground {
        Foreground::Unknown
    }

    fn group_state(&self, _group: i32) -> GroupState {
        GroupState::Unknown
    }

    fn program_unchanged(&self) -> bool {
        false
    }

    fn shell_alone(&self) -> bool {
        false
    }
}

/// The profile store, overlay config and initial highlighter, loaded and
/// compiled before the stream has any side effect: before `run_command`
/// spawns the child and before `run_stdin` reads its input. An unknown
/// `--profile`, a broken config or a malformed profiles.d file then fails the
/// run up front, instead of killing a command that already started or passing
/// silently when the command prints nothing.
pub(super) struct PreparedSession<'a> {
    session: HighlightSession<'a>,
}

impl PreparedSession<'_> {
    /// Hands the session the flag the PTY reader sets once it has seen the
    /// wrapped command exit. From then on the reader passes on only output
    /// already queued in the PTY, so a held-back tail cannot be completed by
    /// the command any more and is drawn when the stream ends, not after
    /// another holdback wait.
    #[cfg(any(target_os = "linux", test))]
    pub(super) fn end_holdback_at_child_exit(&mut self, child_exit_seen: Arc<AtomicBool>) {
        self.session.child_exit_seen = Some(child_exit_seen);
    }
}

pub(super) fn prepare_session(
    options: &Options,
    interactive: bool,
) -> Result<PreparedSession<'_>, CliError> {
    let store = profile_store()?;
    // No output has been seen yet, so this is the forced `--profile` list or
    // the generic set that first-chunk auto-detection starts from.
    let profile_names = select_profile_names_with_store(options, &store, b"")?;
    let session = HighlightSession::new(options, store, interactive, profile_names)?;
    Ok(PreparedSession { session })
}

pub(super) fn highlight_stream<R: Read, W: Write>(
    mut reader: R,
    writer: &mut W,
    prepared: PreparedSession<'_>,
    input: InputSource,
    mut reload_watcher: Option<ReloadWatcher>,
    trace: IoTrace,
    profile_input_rx: Option<mpsc::Receiver<Vec<u8>>>,
) -> Result<(), CliError> {
    let mut session = prepared.session;
    let options = session.options;
    let mut well_formed = WellFormedUtf8::new(writer, options.sanitize || options.strip_ansi);
    let writer = &mut well_formed;
    let terminal: &dyn TerminalProbe = match input.terminal.as_deref() {
        Some(terminal) => terminal,
        None => &NoTerminal,
    };
    let started = Instant::now();
    let mut input_bytes = 0usize;
    let mut buffer = [0_u8; 8192];
    let mut chunk_filter = ChunkFilterState::default();
    // A regular file always reads as waiting, so its reads are not asked:
    // its output does not depend on where its reads end any more than before.
    let waiting_fd = input.idle_fd.filter(|fd| !is_regular_file(*fd));
    let read = read_retrying_eintr(&mut reader, &mut buffer)?;
    if read == 0 {
        // An input that ends before its first byte is still a run: the
        // reports that were asked for are written.
        session.report_current();
        if options.benchmark {
            print_benchmark_report(
                session.benchmark_report(),
                input_bytes,
                started.elapsed().as_secs_f64(),
            );
        }
        return Ok(());
    }

    trace.log("OUT", &buffer[..read]);
    let first_chunk = prepare_chunk(
        &buffer[..read],
        options.strip_ansi,
        options.sanitize,
        &mut chunk_filter,
    );
    let mut detection_sample = first_chunk.bytes().to_vec();
    let mut bytes_since_auto_detect = 0usize;
    // The sample bytes handed to detection so far, summed over its passes.
    let mut auto_detect_bytes_scanned = detection_sample.len();
    input_bytes += read;
    let profile_names =
        select_profile_names_with_store(options, session.profile_store(), &detection_sample)?;
    // A set detected from the first chunk is a switch away from the prepared
    // one like any later detection, so a profiles.d profile that fails to
    // compile keeps the last good rules instead of ending the run.
    let first_switch_accepted = profile_names.as_slice() == session.profile_names()
        || apply_automatic_profile_switch(&mut session, writer, &trace, None, profile_names);
    session.report_current();
    let dynamic_profiles =
        dynamic_profile_enabled(options, input.interactive) && profile_input_rx.is_some();
    let mut profile_runtime = if dynamic_profiles {
        Some(ProfileRuntime::new(session.profile_names().to_vec()))
    } else {
        None
    };
    let mut auto_detect_pending =
        first_switch_accepted && should_continue_auto_detect(options, session.profile_names());
    // Where the profiles follow the session, startup detection goes on over
    // later reads only as the start of the session: until the first typed
    // key or the first profile either rule selects. After that the session
    // rule judges alone. In those later reads the weak `detection` hints do
    // not count: a hint word there, such as the name of a directory in the
    // local prompt, gives the session no vendor to start from.
    let later_hints_count = !dynamic_profiles;
    if observe_typed_input(&mut profile_runtime, profile_input_rx.as_ref(), terminal) {
        auto_detect_pending = false;
    }
    if let Some(next_profile_names) = observe_dynamic_profile(
        &mut profile_runtime,
        dynamic_profiles.then_some(session.profile_store()),
        &first_chunk,
        terminal,
    ) {
        apply_automatic_profile_switch(
            &mut session,
            writer,
            &trace,
            profile_runtime.as_mut(),
            next_profile_names,
        );
        // The two rules are not handed the same text of a read: a control
        // that holds a line feed is taken out for the session rule only.
        // So it can select a profile here that startup detection did not.
        auto_detect_pending =
            auto_detect_pending && should_continue_auto_detect(options, session.profile_names());
    }
    prepare_layout_state(&mut session, &chunk_filter, &first_chunk);
    session
        .streaming
        .set_output_waits(output_waits_after(waiting_fd, read));
    session.push(writer, &trace, &first_chunk)?;
    if let Some(reason) = should_flush_input_echo(
        input.interactive,
        input.pty_fd,
        session.buffered_echo(),
        session.buffered_prompt_echo(),
        session.buffered_line_edit_redraw(),
        input.recent_input.as_deref(),
    ) {
        trace.log("FLUSH", reason.as_bytes());
        session.flush_input_echo(writer, &trace)?;
    }
    flush_echoed_letter(&mut session, &mut chunk_filter, writer, &trace, &input)?;
    let mut held_tail = HeldTail {
        since: None,
        reads_a_file: input.idle_fd.is_some() && waiting_fd.is_none(),
    };
    flush_tail_held_through_reads(&mut held_tail, &mut session, writer, &trace, &input)?;
    report_rule_messages(&mut session, writer, &trace, &input)?;
    flush_before_wait(&mut session, writer, &trace, &input)?;

    let read_error = loop {
        // No echo trigger drew the held-back tail, so it is most likely
        // program output whose next byte may complete it. Wait for that byte
        // only so long; a program that has gone quiet still gets its output
        // drawn. Once the command has exited nothing can complete it, so the
        // end of the stream draws it instead.
        // The watched command's prompt is the waiting line: once the
        // terminal stays quiet for the same holdback, check that the
        // command ended.
        if held_output_pending(&session, &profile_runtime, &input, &chunk_filter)
            && !session.child_exit_seen()
            && input.quiet_for(PROGRAM_OUTPUT_HOLDBACK)
        {
            flush_held_after_quiet(
                &mut session,
                &mut profile_runtime,
                &mut chunk_filter,
                terminal,
                writer,
                &trace,
                &input,
            )?;
            // What it left held is held from the next read on.
            held_tail.since = None;
        }
        let read = match read_retrying_eintr(&mut reader, &mut buffer) {
            Err(error) if is_provisional_eof_idle(&error) => {
                flush_held_after_quiet(
                    &mut session,
                    &mut profile_runtime,
                    &mut chunk_filter,
                    terminal,
                    writer,
                    &trace,
                    &input,
                )?;
                held_tail.since = None;
                continue;
            }
            // What was read before the error is still written, as the end of
            // input writes it: the last word of the output, or a character
            // or a control the last read cut, is held back until then.
            Err(error) => break Some(error),
            Ok(0) => break None,
            Ok(read) => read,
        };
        trace.log("OUT", &buffer[..read]);
        let chunk = prepare_chunk(
            &buffer[..read],
            options.strip_ansi,
            options.sanitize,
            &mut chunk_filter,
        );
        if let WrittenLetter::InChunk(letter) = chunk_filter.written_letter {
            chunk_filter.written_letter = WrittenLetter::None;
            session.letter_written_ahead = Some(letter);
        }
        input_bytes += read;
        if observe_typed_input(&mut profile_runtime, profile_input_rx.as_ref(), terminal) {
            auto_detect_pending = false;
        }
        if auto_detect_pending && detection_sample.len() < AUTO_DETECT_SAMPLE_LIMIT {
            detection_sample.extend_from_slice(chunk.bytes());
            bytes_since_auto_detect += chunk.bytes().len();
            if auto_detect_pass_due(
                chunk.visible_bytes(),
                bytes_since_auto_detect,
                detection_sample.len(),
                auto_detect_bytes_scanned,
            ) {
                bytes_since_auto_detect = 0;
                auto_detect_bytes_scanned += detection_sample.len();
                let next_profile_names = select_profile_names(
                    options,
                    session.profile_store(),
                    &detection_sample,
                    later_hints_count,
                )?;
                if next_profile_names.as_slice() != session.profile_names() {
                    if apply_automatic_profile_switch(
                        &mut session,
                        writer,
                        &trace,
                        None,
                        next_profile_names,
                    ) {
                        auto_detect_pending =
                            should_continue_auto_detect(options, session.profile_names());
                        // The session rule starts from them, as it does
                        // from the profiles of the first read.
                        if let Some(runtime) = profile_runtime.as_mut() {
                            runtime.start_from(session.profile_names().to_vec());
                        }
                    } else {
                        auto_detect_pending = false;
                        session.report_current();
                    }
                } else if detection_sample.len() >= AUTO_DETECT_SAMPLE_LIMIT {
                    auto_detect_pending = false;
                    session.report_current();
                }
            }
        }
        // The session rule sees the read after startup detection, as it
        // sees the first read.
        if let Some(next_profile_names) = observe_dynamic_profile(
            &mut profile_runtime,
            dynamic_profiles.then_some(session.profile_store()),
            &chunk,
            terminal,
        ) {
            apply_automatic_profile_switch(
                &mut session,
                writer,
                &trace,
                profile_runtime.as_mut(),
                next_profile_names,
            );
            auto_detect_pending = auto_detect_pending
                && should_continue_auto_detect(options, session.profile_names());
        }
        if reload_watcher
            .as_mut()
            .is_some_and(ReloadWatcher::reload_requested)
        {
            let retained_profile_sets = profile_runtime
                .as_ref()
                .map(ProfileRuntime::profile_sets_for_reload)
                .unwrap_or_default();
            match session.reload(writer, &trace, &retained_profile_sets) {
                Ok(()) => {
                    if let Some(runtime) = profile_runtime.as_mut() {
                        runtime.accept_reload_generation();
                    }
                }
                Err(error) => {
                    super::diagnostic(format_args!(
                        "prismtty: reload ignored; keeping last known good configuration: {}",
                        escape_untrusted(&error.to_string())
                    ));
                }
            }
        }
        prepare_layout_state(&mut session, &chunk_filter, &chunk);
        session
            .streaming
            .set_output_waits(output_waits_after(waiting_fd, read));
        session.push(writer, &trace, &chunk)?;
        if let Some(reason) = should_flush_input_echo(
            input.interactive,
            input.pty_fd,
            session.buffered_echo(),
            session.buffered_prompt_echo(),
            session.buffered_line_edit_redraw(),
            input.recent_input.as_deref(),
        ) {
            trace.log("FLUSH", reason.as_bytes());
            session.flush_input_echo(writer, &trace)?;
        }
        flush_echoed_letter(&mut session, &mut chunk_filter, writer, &trace, &input)?;
        flush_tail_held_through_reads(&mut held_tail, &mut session, writer, &trace, &input)?;
        report_rule_messages(&mut session, writer, &trace, &input)?;
        flush_before_wait(&mut session, writer, &trace, &input)?;
    };

    let finished = finish_stream(
        &mut session,
        &mut chunk_filter,
        (auto_detect_pending && bytes_since_auto_detect > 0).then_some(&detection_sample[..]),
        later_hints_count,
        writer,
        &trace,
        &input,
    );
    // A stream that a read error ended has still written what it had read.
    // The read error is the one it reports, also when a step after it failed.
    if let Some(error) = read_error {
        return Err(error.into());
    }
    finished?;

    if options.benchmark {
        print_benchmark_report(
            session.benchmark_report(),
            input_bytes,
            started.elapsed().as_secs_f64(),
        );
    }

    Ok(())
}

/// The steps of the end of input: writes what the stream has read and still
/// holds, closes what it left open on the terminal, and makes the reports of
/// the end. `detection_sample` is the sample of startup detection when it
/// has bytes that no pass has seen, and `hints_count` whether the weak
/// hints count in the pass over it.
fn finish_stream<W: Write>(
    session: &mut HighlightSession<'_>,
    chunk_filter: &mut ChunkFilterState,
    detection_sample: Option<&[u8]>,
    hints_count: bool,
    writer: &mut WellFormedUtf8<&mut W>,
    trace: &IoTrace,
    input: &InputSource,
) -> Result<(), CliError> {
    let options = session.options;
    // Output that ended mid-line has had no pass since, and no later read will
    // bring the line end that triggers one. Make it now, so a signal on an
    // unterminated last line still selects its profile and the tail held back
    // until `finish` is drawn with it.
    if let Some(detection_sample) = detection_sample {
        let next_profile_names = select_profile_names(
            options,
            session.profile_store(),
            detection_sample,
            hints_count,
        )?;
        if next_profile_names.as_slice() != session.profile_names() {
            apply_automatic_profile_switch(session, writer, trace, None, next_profile_names);
        }
    }

    if !chunk_filter.carry.is_empty() {
        // A letter written ahead is still the first byte of the carry. The
        // filters below take out no control in front of it.
        if chunk_filter.written_letter == WrittenLetter::Carried {
            session.letter_written_ahead = Some(chunk_filter.carry[0]);
        }
        let trailing = if is_incomplete_utf8_prefix(&chunk_filter.carry) {
            std::mem::take(&mut chunk_filter.carry)
        } else if options.strip_ansi {
            strip_ansi(&chunk_filter.carry)
        } else if options.sanitize {
            strip_string_escapes(&chunk_filter.carry)
        } else {
            std::mem::take(&mut chunk_filter.carry)
        };
        session.push(writer, trace, &AnsiChunk::new(trailing))?;
    }
    session.finish(writer, trace)?;
    writer.end_of_input()?;
    // A last line with no newline is matched only now.
    report_rule_messages(session, writer, trace, input)?;
    writer.flush()?;
    session.report_current();
    Ok(())
}

fn held_output_pending(
    session: &HighlightSession<'_>,
    profile_runtime: &Option<ProfileRuntime>,
    input: &InputSource,
    chunk_filter: &ChunkFilterState,
) -> bool {
    (input.interactive && !session.buffered_echo().is_empty())
        || session.holds_tail()
        || profile_runtime
            .as_ref()
            .is_some_and(ProfileRuntime::waiting_prompt_pending)
        || chunk_filter.held_letter().is_some()
}

/// Draws only state held for a quiet-source decision. The stream itself stays
/// open: detector samples, incomplete controls, the overlay and the highlighter
/// all remain available to the next real read.
fn flush_held_after_quiet<W: Write>(
    session: &mut HighlightSession<'_>,
    profile_runtime: &mut Option<ProfileRuntime>,
    chunk_filter: &mut ChunkFilterState,
    terminal: &dyn TerminalProbe,
    writer: &mut W,
    trace: &IoTrace,
    input: &InputSource,
) -> Result<(), CliError> {
    let echo_held = input.interactive && !session.buffered_echo().is_empty();
    let prompt_held = profile_runtime
        .as_ref()
        .is_some_and(ProfileRuntime::waiting_prompt_pending);
    if let Some(runtime) = profile_runtime.as_mut().filter(|_| prompt_held) {
        if let Some(next_profile_names) = runtime.confirm_completion(terminal) {
            apply_automatic_profile_switch(
                session,
                writer,
                trace,
                Some(runtime),
                next_profile_names,
            );
        }
    }
    if echo_held {
        trace.log("FLUSH", b"holdback");
        session.flush_input_echo(writer, trace)?;
        report_rule_messages(session, writer, trace, input)?;
        flush_before_wait(session, writer, trace, input)?;
    }
    if session.holds_tail() {
        trace.log("FLUSH", b"holdback");
        session.flush_held_tail(writer, trace)?;
        report_rule_messages(session, writer, trace, input)?;
        flush_before_wait(session, writer, trace, input)?;
    }
    write_held_letter(session, chunk_filter, writer, trace, b"holdback")
}

/// Whether a tail that has been held back for `held_for` has waited out
/// [`PROGRAM_OUTPUT_HOLDBACK`].
fn hold_is_over(held_for: Duration) -> bool {
    held_for >= PROGRAM_OUTPUT_HOLDBACK
}

/// Since when the stream has held back the tail it holds.
#[derive(Default)]
struct HeldTail {
    since: Option<Instant>,
    /// The stream reads a regular file. The rest of a file is already
    /// there: its next read comes at once, and the end of the input draws
    /// the tail. So the age of its tail is not asked, and a file is drawn
    /// the same however long the time between two of its reads is.
    reads_a_file: bool,
}

impl HeldTail {
    /// After a read that leaves a tail held, at `now`: whether it is drawn
    /// now. `kept` says whether bytes of it were held before that read. A
    /// tail that is all of this read starts its wait here, and the wait of
    /// one that is older does not start again.
    fn due(&mut self, kept: bool, now: Instant) -> bool {
        match self.since {
            Some(since) if kept => hold_is_over(now.saturating_duration_since(since)),
            _ => {
                self.since = Some(now);
                false
            }
        }
    }
}

/// After a read: draws the tail the stream still holds back when bytes of it
/// were held before that read and have been held for
/// [`PROGRAM_OUTPUT_HOLDBACK`]. Output that keeps coming in reads less than
/// the holdback apart never gives the loop the quiet turn of
/// [`flush_held_after_quiet`]: a word that each read makes longer, or one in
/// front of a control whose end does not come, waited for the end of that
/// output. A tail the read drew and replaced with a new one starts its wait
/// again, so a word that two reads less than the holdback apart cut is still
/// matched whole.
///
/// Only a read asks, never the clock alone, so the loop does not wake up for
/// it: a read costs one check while nothing is held and one reading of the
/// clock while something is. What it draws is what the quiet turn draws.
/// Once the wrapped command has exited the end of the stream draws the tail,
/// as it does in front of a quiet source. A regular file is not asked at
/// all (see [`HeldTail::reads_a_file`]).
fn flush_tail_held_through_reads<W: Write>(
    held_tail: &mut HeldTail,
    session: &mut HighlightSession<'_>,
    writer: &mut W,
    trace: &IoTrace,
    input: &InputSource,
) -> Result<(), CliError> {
    if held_tail.reads_a_file {
        return Ok(());
    }
    if !session.streaming.holds_output() {
        held_tail.since = None;
        return Ok(());
    }
    if !held_tail.due(session.streaming.kept_held_bytes(), held_clock())
        || session.child_exit_seen()
    {
        return Ok(());
    }
    // What is held is looked at only now. A control or a character that a
    // read cut is not drawn without its rest: when that is all there is,
    // nothing is written, and the next read asks again.
    let echo_held = input.interactive && !session.buffered_echo().is_empty();
    if !echo_held && !session.holds_tail() {
        return Ok(());
    }
    held_tail.since = None;
    trace.log("FLUSH", b"holdback");
    if echo_held {
        session.flush_input_echo(writer, trace)?;
    }
    if session.holds_tail() {
        session.flush_held_tail(writer, trace)?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Test hook: time added to [`held_clock`] on this thread, so a test
    /// lets the holdback pass between two reads without a sleep.
    static HELD_CLOCK_AHEAD: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

/// The time on the clock that the hold of a tail is measured with.
fn held_clock() -> Instant {
    #[cfg(test)]
    return Instant::now() + HELD_CLOCK_AHEAD.with(std::cell::Cell::get);
    #[cfg(not(test))]
    Instant::now()
}

/// Writes the letter of [`ChunkFilterState::held_letter`] when the
/// highlighter holds nothing back, so that it comes after every byte before
/// it. A character it holds as cut off at the end of what it was given is
/// written first: the stream reads a character whole or carries it, and the
/// letter, which comes after that one, does not continue it. A color the
/// highlighter left open is closed in front of the letter, which would
/// otherwise show in it: on a terminal read from stdin while the loop waits,
/// and in a wrapped session where one read closes it in front of the letter.
/// The letter stays in the carry, marked as written: the next read is read
/// with it in front, as if it had not been written, and the session leaves
/// it out of what it writes for that read (see
/// `HighlightSession::write_output`).
fn write_held_letter<W: Write>(
    session: &mut HighlightSession<'_>,
    chunk_filter: &mut ChunkFilterState,
    writer: &mut W,
    trace: &IoTrace,
    reason: &[u8],
) -> Result<(), CliError> {
    let Some(letter) = chunk_filter.held_letter() else {
        return Ok(());
    };
    session.flush_whole_character(writer, trace)?;
    if session.streaming.holds_output() {
        return Ok(());
    }
    trace.log("FLUSH", reason);
    session.close_interactive_overlay(writer, trace)?;
    write_rendered(writer, trace, vec![letter])?;
    writer.flush()?;
    chunk_filter.written_letter = WrittenLetter::Carried;
    Ok(())
}

/// Writes the letter of [`ChunkFilterState::held_letter`] at once when it is
/// the echo of a key just typed: the buffered tail, a character held as cut
/// off after it and the letter pass the echo-suffix trigger of
/// [`should_flush_input_echo`], the same idle gate and the same match against
/// the recent input, which a match consumes. That character is drawn with
/// the letter, so the keys must match it too, unless it is all that is held
/// and is the letter written ahead of this read, which is on the screen
/// already and is not drawn again. The tail is written first, then the
/// character and the letter.
fn flush_echoed_letter<W: Write>(
    session: &mut HighlightSession<'_>,
    chunk_filter: &mut ChunkFilterState,
    writer: &mut W,
    trace: &IoTrace,
    input: &InputSource,
) -> Result<(), CliError> {
    let Some(letter) = chunk_filter.held_letter() else {
        return Ok(());
    };
    let held = session.streaming.held_character();
    let held = match session.letter_written_ahead {
        Some(ahead) if session.buffered_echo().is_empty() && held == [ahead] => &[],
        _ => held,
    };
    let echo = [session.buffered_echo(), held, &[letter]].concat();
    let Some(reason) = should_flush_input_echo(
        input.interactive,
        input.pty_fd,
        &echo,
        false,
        false,
        input.recent_input.as_deref(),
    ) else {
        return Ok(());
    };
    if !session.buffered_echo().is_empty() {
        trace.log("FLUSH", reason.as_bytes());
        session.flush_input_echo(writer, trace)?;
    }
    write_held_letter(session, chunk_filter, writer, trace, reason.as_bytes())
}

/// A signal handler that returns may interrupt a plain `Read::read`. The
/// stream has transferred no bytes then, so retry without turning a transient
/// signal delivery into an I/O failure.
fn read_retrying_eintr(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Gives every pending rule message after output that caused it is visible.
fn report_rule_messages<W: Write>(
    session: &mut HighlightSession<'_>,
    writer: &mut W,
    trace: &IoTrace,
    input: &InputSource,
) -> Result<(), CliError> {
    let Some(first) = session.slow_rule_warning() else {
        return Ok(());
    };
    flush_before_wait(session, writer, trace, input)?;
    super::diagnostic(format_args!("{first}"));
    while let Some(warning) = session.slow_rule_warning() {
        super::diagnostic(format_args!("{warning}"));
    }
    Ok(())
}

/// Hands one read's output to the terminal before the loop waits for more.
///
/// In stdin mode (no PTY master), nothing that reaches the terminal while
/// prismtty waits passes through the highlighter: the terminal echoes typing
/// on its own, and Ctrl-C, Ctrl-Z or a closed window end or stop prismtty
/// with no chance to reset. So an open highlight color is closed first. An
/// interactive PTY session keeps it: the child's echo comes back through the
/// highlighter, and its signal handling resets the terminal. Noninteractive
/// streams never hold a color open, so closing is a no-op for them.
fn flush_before_wait<W: Write>(
    session: &mut HighlightSession<'_>,
    writer: &mut W,
    trace: &IoTrace,
    input: &InputSource,
) -> Result<(), CliError> {
    if input.pty_fd.is_none() {
        session.close_interactive_overlay(writer, trace)?;
    }
    writer.flush()?;
    Ok(())
}

/// Bounds the number of distinct compiled-highlighter sets retained so that
/// adversarial profile flapping cannot grow memory without limit.
const HIGHLIGHTER_CACHE_LIMIT: usize = 32;

/// Caches compiled highlighters by profile-name set. Recompiling (and
/// JIT-compiling) every regex on each dynamic profile switch lets untrusted
/// device output force unbounded recompilation; cloning a cached highlighter
/// shares the already-compiled `pcre2` code via `Arc` instead.
#[derive(Default)]
struct HighlighterCache {
    entries: HashMap<Vec<String>, Highlighter>,
    least_to_most_recent: VecDeque<Vec<String>>,
}

impl HighlighterCache {
    fn get_or_build<E>(
        &mut self,
        profile_names: &[String],
        build: impl FnOnce() -> Result<Highlighter, E>,
    ) -> Result<Highlighter, E> {
        if let Some(cached) = self.entries.get(profile_names).cloned() {
            self.touch(profile_names);
            return Ok(cached);
        }
        let highlighter = build()?;
        if self.entries.len() >= HIGHLIGHTER_CACHE_LIMIT {
            if let Some(evicted) = self.least_to_most_recent.pop_front() {
                self.entries.remove(&evicted);
            }
        }
        let key = profile_names.to_vec();
        self.entries.insert(key.clone(), highlighter.clone());
        self.least_to_most_recent.push_back(key);
        Ok(highlighter)
    }

    fn touch(&mut self, profile_names: &[String]) {
        if let Some(index) = self
            .least_to_most_recent
            .iter()
            .position(|entry| entry == profile_names)
        {
            self.least_to_most_recent.remove(index);
        }
        self.least_to_most_recent.push_back(profile_names.to_vec());
    }

    fn replace_generation(&mut self, profile_names: &[String], highlighter: &Highlighter) {
        self.entries.clear();
        self.least_to_most_recent.clear();
        let key = profile_names.to_vec();
        self.entries.insert(key.clone(), highlighter.clone());
        self.least_to_most_recent.push_back(key);
    }

    fn insert_prebuilt(&mut self, profile_names: &[String], highlighter: &Highlighter) {
        if self.entries.contains_key(profile_names) {
            self.touch(profile_names);
            return;
        }
        if self.entries.len() >= HIGHLIGHTER_CACHE_LIMIT {
            if let Some(evicted) = self.least_to_most_recent.pop_front() {
                self.entries.remove(&evicted);
            }
        }
        let key = profile_names.to_vec();
        self.entries.insert(key.clone(), highlighter.clone());
        self.least_to_most_recent.push_back(key);
    }
}

struct HighlightSession<'a> {
    options: &'a Options,
    store: ProfileStore,
    overlay_config: crate::config::PrismConfig,
    interactive: bool,
    profile_names: Vec<String>,
    streaming: StreamingHighlighter,
    reporter: ProfileReporter,
    highlighter_cache: HighlighterCache,
    rule_identities: RuleIdentityRegistry,
    rejected_profile_sets: VecDeque<Vec<String>>,
    slow_rule_warned: bool,
    /// The places (`StreamingHighlighter::rule_errors`) of the rules whose
    /// match error has been reported.
    reported_rule_errors: HashSet<usize>,
    /// A letter that the stream wrote ahead of its read (`WrittenLetter`),
    /// given to the highlighter as the first byte of what it writes next.
    letter_written_ahead: Option<u8>,
    #[cfg(any(target_os = "linux", test))]
    child_exit_seen: Option<Arc<AtomicBool>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProfileSwitchOutcome {
    Unchanged,
    Switched,
    Rejected,
}

impl<'a> HighlightSession<'a> {
    fn new(
        options: &'a Options,
        store: ProfileStore,
        interactive: bool,
        profile_names: Vec<String>,
    ) -> Result<Self, CliError> {
        let overlay_config = load_overlay_config(options)?;
        let mut rule_identities = RuleIdentityRegistry::default();
        let highlighter = build_highlighter_for_profiles_with_store(
            options,
            &store,
            &profile_names,
            interactive,
            &overlay_config,
            &mut rule_identities,
        )?;
        let mut streaming = new_streaming_highlighter(
            highlighter.clone(),
            interactive,
            options.benchmark,
            options.no_minimal_reset,
        );
        if options.local_echo {
            // Typed bytes reach the terminal from the input thread, outside
            // the highlighter, where the guard on earlier output cannot see
            // them.
            streaming.note_output_outside_the_highlighter();
        }
        let mut highlighter_cache = HighlighterCache::default();
        highlighter_cache.replace_generation(&profile_names, &highlighter);
        let reporter = ProfileReporter::new(options.show_profile, auto_detect_enabled(options));
        Ok(Self {
            options,
            store,
            overlay_config,
            interactive,
            profile_names,
            streaming,
            reporter,
            highlighter_cache,
            rule_identities,
            rejected_profile_sets: VecDeque::new(),
            slow_rule_warned: false,
            reported_rule_errors: HashSet::new(),
            letter_written_ahead: None,
            #[cfg(any(target_os = "linux", test))]
            child_exit_seen: None,
        })
    }

    fn profile_names(&self) -> &[String] {
        &self.profile_names
    }

    /// Whether the PTY reader has seen the wrapped command exit. Only the
    /// Linux PTY reader reports it; elsewhere, and in stdin mode, it is
    /// always false.
    fn child_exit_seen(&self) -> bool {
        #[cfg(any(target_os = "linux", test))]
        {
            self.child_exit_seen
                .as_ref()
                .is_some_and(|seen| seen.load(Ordering::Acquire))
        }
        #[cfg(not(any(target_os = "linux", test)))]
        {
            false
        }
    }

    fn profile_store(&self) -> &ProfileStore {
        &self.store
    }

    fn report_current(&mut self) {
        self.reporter.report(&self.profile_names);
    }

    fn switch_profiles<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
        profile_names: Vec<String>,
    ) -> Result<ProfileSwitchOutcome, CliError> {
        if profile_names == self.profile_names {
            return Ok(ProfileSwitchOutcome::Unchanged);
        }
        if self.rejected_profile_sets.contains(&profile_names) {
            return Ok(ProfileSwitchOutcome::Rejected);
        }
        match self.rebuild(writer, trace, profile_names.clone(), true) {
            Ok(()) => Ok(ProfileSwitchOutcome::Switched),
            Err(error) => {
                // Profile and overlay configuration are immutable snapshots for
                // this reload generation, so a failed set is deterministic
                // until the next successful reload clears this bounded cache.
                self.remember_rejected_profile_set(profile_names);
                Err(error)
            }
        }
    }

    fn reload<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
        retained_profile_sets: &[Vec<String>],
    ) -> Result<(), CliError> {
        let next_store = profile_store()?;
        self.reload_with_store(writer, trace, next_store, retained_profile_sets)
    }

    fn reload_with_store<W: Write>(
        &mut self,
        _writer: &mut W,
        _trace: &IoTrace,
        next_store: ProfileStore,
        retained_profile_sets: &[Vec<String>],
    ) -> Result<(), CliError> {
        let next_overlay_config = load_overlay_config(self.options)?;
        let mut next_rule_identities = RuleIdentityRegistry::default();
        let highlighter = build_highlighter_for_profiles_with_store(
            self.options,
            &next_store,
            &self.profile_names,
            self.interactive,
            &next_overlay_config,
            &mut next_rule_identities,
        )?;
        let mut retained_highlighters = Vec::new();
        for profile_names in retained_profile_sets {
            if profile_names == &self.profile_names
                || retained_highlighters
                    .iter()
                    .any(|(retained, _)| retained == profile_names)
            {
                continue;
            }
            let retained = build_highlighter_for_profiles_with_store(
                self.options,
                &next_store,
                profile_names,
                self.interactive,
                &next_overlay_config,
                &mut next_rule_identities,
            )?;
            retained_highlighters.push((profile_names.clone(), retained));
        }
        self.store = next_store;
        self.overlay_config = next_overlay_config;
        self.rule_identities = next_rule_identities;
        self.highlighter_cache
            .replace_generation(&self.profile_names, &highlighter);
        for (profile_names, retained) in retained_highlighters {
            self.highlighter_cache
                .insert_prebuilt(&profile_names, &retained);
        }
        self.rejected_profile_sets.clear();
        self.streaming.replace_highlighter_generation(highlighter);
        self.slow_rule_warned = false;
        self.reported_rule_errors.clear();
        Ok(())
    }

    fn push<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
        chunk: &AnsiChunk,
    ) -> Result<(), CliError> {
        let rendered = self.streaming.push_chunk(chunk);
        self.write_output(writer, trace, rendered)?;
        Ok(())
    }

    /// Writes what the highlighter returned, without a letter written ahead
    /// of its read (`letter_written_ahead`). The highlighter writes the
    /// program's bytes in their order, it held nothing when the letter was
    /// written, and the letter is the first byte it was given since, so the
    /// first byte it writes past the colors it puts in front is that letter.
    /// Should it write another byte there, the letter stays, and so does all
    /// that comes after it.
    fn write_output<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
        mut rendered: Vec<u8>,
    ) -> io::Result<()> {
        if let Some(letter) = self.letter_written_ahead {
            let mut front = 0;
            while rendered[front..].starts_with(b"\x1b[") {
                let Some(end) = rendered[front + 2..]
                    .iter()
                    .position(|byte| (0x40..=0x7e).contains(byte))
                else {
                    break;
                };
                front += end + 3;
            }
            if let Some(byte) = rendered.get(front) {
                if *byte == letter {
                    rendered.remove(front);
                    // The bytes after it that make it a UTF-8 character go
                    // in front of those colors, which would otherwise come
                    // inside that character on a terminal that reads UTF-8.
                    // Bytes that make no character of it stay: a byte from
                    // 80 to 9F among them is a C1 control, which the colors
                    // must not come inside.
                    let rest = match letter {
                        0xc2..=0xdf => 1,
                        0xe0..=0xef => 2,
                        _ => 3,
                    };
                    let completes = rendered.get(front..front + rest).is_some_and(|after| {
                        std::str::from_utf8(&[&[letter][..], after].concat()).is_ok()
                    });
                    if completes {
                        rendered[..front + rest].rotate_right(rest);
                    }
                }
                self.letter_written_ahead = None;
            }
        }
        write_rendered(writer, trace, rendered)
    }

    fn flush_input_echo<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
    ) -> Result<(), CliError> {
        let rendered = self.streaming.flush_buffered_echo();
        self.write_output(writer, trace, rendered)?;
        Ok(())
    }

    fn close_interactive_overlay<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
    ) -> Result<(), CliError> {
        let reset = self.streaming.close_interactive_overlay();
        if !reset.is_empty() {
            write_rendered(writer, trace, reset)?;
        }
        Ok(())
    }

    /// The next rule warning not given yet. Each rule that a match error
    /// switched off is named once, and then comes the one-time warning naming
    /// the slowest rule once its cumulative matching time crosses
    /// [`SLOW_RULE_WARN_THRESHOLD`]. A pathological (usually imported) regex
    /// degrades throughput so badly it reads as a hang; naming the rule points
    /// the user at `--benchmark` instead of stalling silently. One read can
    /// call for several warnings, so call this until it returns `None`.
    fn slow_rule_warning(&mut self) -> Option<String> {
        self.slow_rule_warning_at(SLOW_RULE_WARN_THRESHOLD)
    }

    fn slow_rule_warning_at(&mut self, threshold: Duration) -> Option<String> {
        let unreported = self
            .streaming
            .rule_errors()
            .find(|(index, _rule)| !self.reported_rule_errors.contains(index));
        if let Some((index, rule)) = unreported {
            self.reported_rule_errors.insert(index);
            let description = escape_untrusted(&cut_untrusted(rule.description));
            let error = escape_untrusted(rule.last.unwrap_or("PCRE2 match error"));
            return Some(format!(
                "prismtty: rule '{description}' stopped after a bounded regex match error: {error} (inspect with --benchmark)"
            ));
        }
        if self.slow_rule_warned {
            return None;
        }
        let rule = self.streaming.slowest_rule()?;
        if rule.duration < threshold {
            return None;
        }
        self.slow_rule_warned = true;
        let description = escape_untrusted(&cut_untrusted(&rule.description));
        Some(format!(
            "prismtty: rule '{}' has spent {:.1}s matching; a slow regex is degrading throughput (profile with --benchmark)",
            description,
            rule.duration.as_secs_f64(),
        ))
    }

    /// The buffered trailing token the next echo flush would surface, for the
    /// read loop to match against recent input before deciding to flush it.
    fn buffered_echo(&self) -> &[u8] {
        self.streaming.buffered_echo()
    }

    /// Whether the buffered tail was split off a prompt-echo redraw remainder and
    /// the visible line is a `prompt# command` line, a redraw the read loop
    /// surfaces on idle even without a recent-input byte match. See
    /// `StreamingHighlighter::buffered_echo_completes_prompt_line`.
    fn buffered_prompt_echo(&self) -> bool {
        self.streaming.buffered_echo_completes_prompt_line()
    }

    /// Whether the buffered tail is stranded on a line that was rewritten in
    /// place (a shell redrawing the command line after a history recall or an
    /// in-place edit), the other redraw the read loop surfaces on idle without a
    /// recent-input byte match. See
    /// `StreamingHighlighter::buffered_echo_completes_line_edit_redraw`.
    fn buffered_line_edit_redraw(&self) -> bool {
        self.streaming.buffered_echo_completes_line_edit_redraw()
    }

    /// Whether a noninteractive stream holds back a tail for the next read.
    fn holds_tail(&self) -> bool {
        self.streaming.holds_tail()
    }

    fn flush_held_tail<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
    ) -> Result<(), CliError> {
        let rendered = self.streaming.flush_held_tail();
        self.write_output(writer, trace, rendered)?;
        Ok(())
    }

    /// Writes a character the highlighter holds as cut off, when it is all
    /// it holds and the stream has read it whole (see `write_held_letter`).
    fn flush_whole_character<W: Write>(
        &mut self,
        writer: &mut W,
        trace: &IoTrace,
    ) -> Result<(), CliError> {
        let rendered = self.streaming.flush_whole_character();
        self.write_output(writer, trace, rendered)?;
        Ok(())
    }

    fn finish<W: Write>(&mut self, writer: &mut W, trace: &IoTrace) -> Result<(), CliError> {
        let rendered = self.streaming.finish();
        self.write_output(writer, trace, rendered)?;
        Ok(())
    }

    fn benchmark_report(&self) -> Option<&BenchmarkReport> {
        self.streaming.benchmark_report()
    }

    fn rebuild<W: Write>(
        &mut self,
        _writer: &mut W,
        _trace: &IoTrace,
        profile_names: Vec<String>,
        report: bool,
    ) -> Result<(), CliError> {
        let options = self.options;
        let store = &self.store;
        let overlay_config = &self.overlay_config;
        let interactive = self.interactive;
        let rule_identities = &mut self.rule_identities;
        let highlighter_cache = &mut self.highlighter_cache;
        let highlighter = highlighter_cache.get_or_build(&profile_names, || {
            build_highlighter_for_profiles_with_store(
                options,
                store,
                &profile_names,
                interactive,
                overlay_config,
                rule_identities,
            )
        })?;
        self.profile_names = profile_names;
        self.streaming.replace_highlighter(highlighter);
        if report {
            self.report_current();
        }
        Ok(())
    }

    fn remember_rejected_profile_set(&mut self, profile_names: Vec<String>) {
        if self.rejected_profile_sets.contains(&profile_names) {
            return;
        }
        if self.rejected_profile_sets.len() >= HIGHLIGHTER_CACHE_LIMIT {
            self.rejected_profile_sets.pop_front();
        }
        self.rejected_profile_sets.push_back(profile_names);
    }
}

/// Hands the session rule what came as typed input since the last read.
/// Returns whether a key was typed: whether one of those input reads holds
/// more than reports of the terminal.
fn observe_typed_input(
    runtime: &mut Option<ProfileRuntime>,
    profile_input_rx: Option<&mpsc::Receiver<Vec<u8>>>,
    terminal: &dyn TerminalProbe,
) -> bool {
    let Some(runtime) = runtime.as_mut() else {
        return false;
    };
    terminal.note_output();
    // The ioctl runs only while a typed command is watched. The sample
    // describes who owns the terminal now, not who wrote this read.
    let sample = if runtime.wants_foreground_sample() {
        terminal.foreground()
    } else {
        Foreground::Unknown
    };
    runtime.note_foreground(sample);
    let mut key_typed = false;
    if let Some(receiver) = profile_input_rx {
        while let Ok(input) = receiver.try_recv() {
            key_typed |= !holds_only_terminal_reports(&input);
            runtime.observe_input(&input);
        }
    }
    key_typed
}

/// Whether an input read holds only whole reports of the terminal: what it
/// answers a program that asked (a cursor position, its attributes, a mode,
/// a color) and its focus changes. They come the way typed keys come and
/// are not typed. A report that the read cut is not one, and a key next to
/// a report makes the read a typed one. F3 with a modifier has the bytes of
/// a cursor position report in row 1 and is read as that report.
fn holds_only_terminal_reports(input: &[u8]) -> bool {
    let mut rest = input;
    while let [0x1b, introducer, body @ ..] = rest {
        let end = match introducer {
            // CSI: parameter bytes, intermediate bytes, one final byte.
            b'[' => {
                let parameters = body
                    .iter()
                    .take_while(|byte| (0x30..=0x3f).contains(*byte))
                    .count();
                let final_at = parameters
                    + body[parameters..]
                        .iter()
                        .take_while(|byte| (0x20..=0x2f).contains(*byte))
                        .count();
                let report = match body.get(final_at) {
                    // Focus in and out.
                    Some(b'I' | b'O') => parameters == 0,
                    // A cursor position, a status, a window size.
                    Some(b'R' | b'n' | b't') => parameters > 0,
                    // No key starts its parameters with `?` or `>`: device
                    // attributes, a mode, the keyboard flags.
                    Some(0x40..=0x7e) => matches!(body[0], b'?' | b'>'),
                    _ => false,
                };
                if !report {
                    return false;
                }
                final_at + 1
            }
            // OSC, DCS, PM, APC: a string, as a color is answered in, up to
            // BEL or ST.
            b']' | b'P' | b'^' | b'_' => {
                let Some(end) = body.iter().position(|byte| matches!(byte, 0x07 | 0x1b)) else {
                    return false;
                };
                match body[end..] {
                    [0x07, ..] => end + 1,
                    [0x1b, b'\\', ..] => end + 2,
                    _ => return false,
                }
            }
            _ => return false,
        };
        rest = &body[end..];
    }
    rest.is_empty()
}

fn observe_dynamic_profile(
    runtime: &mut Option<ProfileRuntime>,
    store: Option<&ProfileStore>,
    chunk: &AnsiChunk,
    terminal: &dyn TerminalProbe,
) -> Option<Vec<String>> {
    let runtime = runtime.as_mut()?;
    let store = store?;
    let transition = runtime.observe_output(chunk.visible_bytes(), store);
    if transition.is_none() && runtime.completion_due() {
        // A key typed at the watched command's prompt came with this read.
        return runtime.confirm_completion(terminal);
    }
    transition
}

/// Whether startup detection should rescan its sample after a chunk whose
/// visible bytes are `visible`. Each pass strips and scans the whole sample,
/// so passing on every read cost milliseconds per byte of keystroke echo or
/// serial output; like `ProfileRuntime`, it waits for a line end, a
/// prompt-like ending, [`AUTO_DETECT_BYTE_INTERVAL`] bytes of new output, or a
/// full sample, which gets the final pass.
fn should_rerun_auto_detect(
    visible: &[u8],
    bytes_since_detection: usize,
    sample_len: usize,
) -> bool {
    bytes_since_detection >= AUTO_DETECT_BYTE_INTERVAL
        || sample_len >= AUTO_DETECT_SAMPLE_LIMIT
        || visible.iter().any(|byte| matches!(byte, b'\r' | b'\n'))
        || ends_like_prompt(visible)
}

/// Whether the visible bytes of a chunk end like a prompt: in `#`, `>`, `$`
/// or `%`, with at most ASCII white space after it.
fn ends_like_prompt(visible: &[u8]) -> bool {
    matches!(
        visible.trim_ascii_end().last(),
        Some(b'#' | b'>' | b'$' | b'%')
    )
}

/// Whether startup detection passes over its sample after a chunk, when its
/// passes so far were handed `bytes_scanned` sample bytes in total. Below
/// [`AUTO_DETECT_SCAN_BUDGET`] that is [`should_rerun_auto_detect`]. Once the
/// budget is spent, a line end no longer asks for a pass, so output paced at
/// one line end per read stops costing a scan of the whole sample per read.
/// [`AUTO_DETECT_BYTE_INTERVAL`] bytes of new output or a full sample still
/// do, and so does a prompt-like ending when
/// [`AUTO_DETECT_PROMPT_INTERVAL`] bytes came since the last pass: some
/// hosts are known by their prompt alone, a Unix shell only while its prompt
/// ends the line, so a pass after the command typed there no longer finds it.
/// A prompt that comes sooner after a pass waits for the next prompt-like
/// read that far from it, the next [`AUTO_DETECT_BYTE_INTERVAL`] bytes or the
/// end of the input.
fn auto_detect_pass_due(
    visible: &[u8],
    bytes_since_detection: usize,
    sample_len: usize,
    bytes_scanned: usize,
) -> bool {
    if bytes_scanned < AUTO_DETECT_SCAN_BUDGET {
        return should_rerun_auto_detect(visible, bytes_since_detection, sample_len);
    }
    // No visible bytes: what asks for a pass whatever the chunk holds.
    should_rerun_auto_detect(&[], bytes_since_detection, sample_len)
        || (bytes_since_detection >= AUTO_DETECT_PROMPT_INTERVAL && ends_like_prompt(visible))
}

fn apply_automatic_profile_switch<W: Write>(
    session: &mut HighlightSession<'_>,
    writer: &mut W,
    trace: &IoTrace,
    runtime: Option<&mut ProfileRuntime>,
    profile_names: Vec<String>,
) -> bool {
    let accepted = match session.switch_profiles(writer, trace, profile_names) {
        Ok(ProfileSwitchOutcome::Unchanged | ProfileSwitchOutcome::Switched) => true,
        Ok(ProfileSwitchOutcome::Rejected) => false,
        Err(error) => {
            super::diagnostic(format_args!(
                "prismtty: automatic profile switch ignored; keeping last known good rules: {}",
                escape_untrusted(&error.to_string())
            ));
            false
        }
    };

    if accepted {
        trace.log("PROFILE", session.profile_names().join(", ").as_bytes());
    }
    if let Some(runtime) = runtime {
        if accepted {
            runtime.accept_transition();
        } else {
            runtime.reject_transition();
            // A return confirmed earlier in the same read stands when only
            // the next switch fails: draw the profiles the runtime kept.
            let kept = runtime.active_profiles();
            if kept.as_slice() != session.profile_names() {
                apply_automatic_profile_switch(session, writer, trace, None, kept);
            }
        }
    }
    accepted
}

fn write_rendered<W: Write>(writer: &mut W, trace: &IoTrace, rendered: Vec<u8>) -> io::Result<()> {
    trace.log("RENDER", &rendered);
    writer.write_all(&rendered)
}

fn new_streaming_highlighter(
    highlighter: Highlighter,
    interactive: bool,
    benchmark: bool,
    no_minimal_reset: bool,
) -> StreamingHighlighter {
    let mut streaming = if interactive && benchmark {
        StreamingHighlighter::new_interactive_with_benchmark(highlighter)
    } else if interactive {
        StreamingHighlighter::new_interactive(highlighter)
    } else if benchmark {
        StreamingHighlighter::new_with_benchmark(highlighter)
    } else {
        StreamingHighlighter::new(highlighter)
    };
    if no_minimal_reset {
        streaming.set_no_minimal_resets(true);
    }
    streaming
}

fn print_benchmark_report(report: Option<&BenchmarkReport>, input_bytes: usize, elapsed_secs: f64) {
    // Best effort, like every diagnostic: a closed stderr is not worth failing
    // a run whose output was already written.
    let mut text = Vec::new();
    if write_benchmark_report(&mut text, report, input_bytes, elapsed_secs).is_ok() {
        super::write_diagnostic_lines(String::from_utf8_lossy(&text).into_owned());
    }
}

fn write_benchmark_report(
    out: &mut impl Write,
    report: Option<&BenchmarkReport>,
    input_bytes: usize,
    elapsed_secs: f64,
) -> io::Result<()> {
    writeln!(out, "Benchmark results (time spent, match count):")?;
    if let Some(report) = report {
        let total = report.total_duration().as_secs_f64();
        let mut rules = report.rules_with_errors().collect::<Vec<_>>();
        rules.sort_by_key(|(rule, _error_count, _last_error)| Reverse(rule.duration));
        for (rule, error_count, last_error) in rules {
            let percent = if total > 0.0 {
                rule.duration.as_secs_f64() / total * 100.0
            } else {
                0.0
            };
            let description = escape_untrusted(&cut_untrusted(&rule.description));
            writeln!(
                out,
                "{percent:>6.2}% {:>8.3}s  {:<7}  {}",
                rule.duration.as_secs_f64(),
                rule.match_count,
                description
            )?;
            if error_count > 0 {
                let error = escape_untrusted(last_error.unwrap_or("PCRE2 match error"));
                writeln!(
                    out,
                    "         match errors: {} (last: {})",
                    error_count, error
                )?;
            }
        }
    }
    writeln!(out, "Processed {input_bytes} bytes in {elapsed_secs:.3}s")
}

/// Before a chunk is pushed: whether the read loop carries bytes cut off at
/// its end into the next read, and, for a chunk that holds a cursor move, the
/// terminal's size. The cursor-move bypass colors the output lines of a read
/// that ends with a prompt redraw only when it knows both.
fn prepare_layout_state(
    session: &mut HighlightSession<'_>,
    chunk_filter: &ChunkFilterState,
    chunk: &AnsiChunk,
) {
    session
        .streaming
        .set_read_ends_mid_sequence(!chunk_filter.carry.is_empty());
    if session.streaming.wants_terminal_size(chunk) {
        let (rows, columns) = super::pty::output_terminal_size();
        session.streaming.set_terminal_size(rows, columns);
    }
}

fn prepare_chunk(
    input: &[u8],
    strip_existing_ansi: bool,
    sanitize: bool,
    state: &mut ChunkFilterState,
) -> AnsiChunk {
    // Reassemble any escape that was split across the previous read before
    // filtering or profile observation. Preserve mode returns the completed
    // control byte-for-byte, but it must not expose a later payload fragment as
    // visible banner text to dynamic profile detection.
    let incoming = if state.oversized_string_controls.takes_next_read() {
        let Some(suffix) = state.oversized_string_controls.consume_discarded(input) else {
            return AnsiChunk::new(Vec::new());
        };
        suffix
    } else {
        input.to_vec()
    };
    let mut combined = std::mem::take(&mut state.carry);
    combined.extend_from_slice(&incoming);
    // A letter written ahead of this read is the first byte of the carry,
    // so this read is read with it in front, as if it had not been written.
    let written_letter =
        (std::mem::take(&mut state.written_letter) == WrittenLetter::Carried).then(|| combined[0]);
    if sanitize {
        // Before the split below: an unfinished title string has to be
        // carried to the next read like any other string, not let through.
        read_screen_titles_as_apc(&mut combined);
    }
    let combined = state
        .oversized_string_controls
        .filter_reassembled(&combined);
    let split = incomplete_sanitize_start(&combined).unwrap_or(combined.len());
    state.carry.extend_from_slice(&combined[split..]);
    if state.carry.len() > MAX_INCOMPLETE_ESCAPE_BYTES {
        // A string still open at the end of the carry can be under its own
        // limit when other controls are carried in front of it. Its start is
        // gone now, so the rest of it must not be read as new output.
        state.oversized_string_controls.discard_tracked_string();
        // Any other control still open at the end is kept: the next read
        // may finish it, and would otherwise start in the middle of it and
        // write its rest as text. Only the run in front of it is dropped.
        // With none open, as when the run ends in a character a read cut
        // off, all of it is dropped. The next read then starts right after
        // what was written before the run, so in a UTF-8 locale a byte from
        // 80 to BF there gets a `?` in front, as after a dropped string.
        let keep = if state.oversized_string_controls.is_discarding() {
            None
        } else {
            let keep = open_control_start(&state.carry);
            if keep.is_none() {
                state.oversized_string_controls.dropped_whole_carry();
            }
            keep
        };
        state.carry.drain(..keep.unwrap_or(state.carry.len()));
    }
    let chunk = if strip_existing_ansi {
        AnsiChunk::new(strip_ansi_after(
            &mut state.filtered_reads,
            &combined[..split],
        ))
    } else if sanitize {
        AnsiChunk::new(strip_string_escapes_after(
            &mut state.filtered_reads,
            &combined[..split],
        ))
    } else {
        AnsiChunk::from_slice(&combined[..split])
    };
    // The letter leaves the carry with a chunk, as its first byte, unless it
    // is dropped with a run past the carry limit. Then it stays. A byte the
    // same as it at the front of the chunk or the carry takes its place:
    // written ahead or not, it is the same byte between the same bytes.
    state.written_letter = match written_letter {
        Some(letter) if split == 0 && state.carry.first() == Some(&letter) => {
            WrittenLetter::Carried
        }
        Some(letter) if chunk.bytes().first() == Some(&letter) => WrittenLetter::InChunk(letter),
        _ => WrittenLetter::None,
    };
    chunk
}

/// Decides whether to surface the buffered interactive input echo now.
///
/// prismtty speculatively buffers a trailing partial token so a token split
/// across reads still highlights as one unit. For interactive echo that
/// buffering must not strand the last token: a keystroke or pasted line echoes
/// back and then the child goes idle, so the token would otherwise stay hidden
/// until the next byte. Three independent triggers surface it; the flush only
/// ever emits the child's own buffered output bytes (under `--sanitize` or
/// `--strip-ansi` in a UTF-8 locale, U+FFFD in place of those that are not
/// UTF-8), never `recent_input`:
///
/// 1. Echo-suffix: the buffered token is a byte-for-byte suffix of recently
///    forwarded input ([`consume_echo_suffix`], after ignoring a trailing
///    completion-trigger byte the device consumed), gated on the lenient
///    [`input_source_idle`] (a poll error counts as idle so raw-mode/ssh echo
///    still surfaces). Consumes the matched `recent_input`. Outside a UTF-8
///    locale the read loop also asks it about the token, a character held as
///    cut off after it and the letter the carry holds after that
///    ([`flush_echoed_letter`]), so a typed Latin-1 letter is drawn with its
///    echo.
/// 2. Prompt-echo: the buffered token was split off a prompt-echo redraw
///    remainder (`buffered_prompt_echo`), a device redrawing `prompt# command`
///    after a Tab/`?` completion, where a device-completed word breaks the byte
///    match. Gated on a strict clean idle ([`input_source_idle_strict`]; a poll
///    error is NOT idle here, since a continuation may still arrive) and does
///    NOT touch `recent_input`, so typed-ahead input is preserved.
/// 3. Line-edit redraw: the buffered token is stranded on a visible line that
///    has been rewritten in place, with a backspace or a CSI cursor-back or
///    in-line delete (`buffered_line_edit_redraw`), the shape a readline-style
///    editor emits when the user recalls history with an arrow key. The
///    keystroke never matches the recalled text, so trigger 1 cannot fire, and
///    the redraw carries no prompt, so trigger 2 cannot either. The signal is a
///    flag on the line rather than a property of one chunk, so a redraw split
///    across reads still qualifies. Column-one repaints are excluded: that is
///    what a progress bar emits. Same strict-idle gate and same hands-off
///    treatment of `recent_input` as trigger 2.
///
/// Screen safety does not rely on any of these heuristics: the session only emits
/// the child's own output bytes (or U+FFFD in their place, as above), never
/// `recent_input`, so a non-echoed secret is never drawn (it produces no
/// buffered token).
///
/// A tail none of these match is program output and stays buffered, as does
/// such a letter, but only for [`PROGRAM_OUTPUT_HOLDBACK`]: the read loop
/// draws it once the source has been quiet that long, and the tail also with
/// the first read that comes that long or more after it was held.
fn should_flush_input_echo(
    interactive: bool,
    pty_fd: Option<RawFd>,
    buffered_echo: &[u8],
    buffered_prompt_echo: bool,
    buffered_line_edit_redraw: bool,
    recent_input: Option<&Mutex<Vec<u8>>>,
) -> Option<&'static str> {
    if !interactive || buffered_echo.is_empty() {
        return None;
    }
    if let Some(recent_input) = recent_input {
        if input_source_idle(pty_fd) {
            let mut recent_input = recent_input
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if consume_echo_suffix(&mut recent_input, buffered_echo) {
                return Some("echo-suffix");
            }
        }
    }
    if buffered_prompt_echo && input_source_idle_strict(pty_fd) {
        return Some("prompt-echo");
    }
    if buffered_line_edit_redraw && input_source_idle_strict(pty_fd) {
        return Some("line-edit-redraw");
    }
    None
}

/// Bytes a device consumes from the command line as a completion/help trigger
/// without echoing them back (Tab) or without re-emitting them in the redraw
/// (`?`). A buffered echo token is built only from token-continuation bytes,
/// colons and `%` (see `streaming_split_at` in `highlight.rs`), so it never
/// ends in one of these; ignoring a trailing run of them on `recent_input`
/// therefore cannot drop a byte a genuine echo match needs.
fn is_completion_trigger_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b'?')
}

/// If `recent_input` ends with `echo` after ignoring any trailing
/// completion-trigger bytes the device consumed without echoing, the buffered
/// token is genuine input echo: consume `recent_input` (so it cannot be matched
/// again by a later program token) and return true. Otherwise the token is
/// program output: leave `recent_input` untouched and return false.
fn consume_echo_suffix(recent_input: &mut Vec<u8>, echo: &[u8]) -> bool {
    let match_end = recent_input
        .iter()
        .rposition(|byte| !is_completion_trigger_byte(*byte))
        .map_or(0, |idx| idx + 1);
    if recent_input[..match_end].ends_with(echo) {
        recent_input.clear();
        true
    } else {
        false
    }
}

/// Reports whether the PTY master has no output readable at this instant, the
/// cue that an interactive echo burst has drained, so buffered echo can surface
/// without waiting for the next byte. A failed/interrupted poll is treated as
/// idle so echo still surfaces promptly; the recent-input suffix match in
/// [`should_flush_input_echo`] keeps that from disturbing program-output
/// buffering. Returns false when no descriptor is available (stdin mode).
fn input_source_idle(pty_fd: Option<RawFd>) -> bool {
    poll_idle(pty_fd, true)
}

/// Like [`input_source_idle`] but treats only a clean `poll == 0` as idle: a
/// poll error is NOT idle. Used by the prompt-echo flush trigger, where flushing
/// on a spurious idle could split a redraw whose continuation has not arrived.
fn input_source_idle_strict(pty_fd: Option<RawFd>) -> bool {
    poll_idle(pty_fd, false)
}

/// Nonblocking `poll(POLLIN)` on the PTY master. `error_is_idle` selects the
/// policy for a failed/interrupted poll (`ready < 0`): lenient callers treat it
/// as idle (echo still surfaces), strict callers do not (a continuation may be
/// arriving). Returns false when no descriptor is available (stdin mode).
fn poll_idle(pty_fd: Option<RawFd>, error_is_idle: bool) -> bool {
    let Some(fd) = pty_fd else {
        return false;
    };
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll_fd` is one valid, initialized entry; `poll` only reads
    // `fd`/`events` and writes `revents`. The zero timeout makes it nonblocking.
    let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
    if error_is_idle {
        ready <= 0
    } else {
        ready == 0
    }
}

/// Whether more of the source can be read at once: the read before ended
/// where a read had to end (its size, or a write still on its way), not
/// where the program stopped writing. A closed source can read as waiting
/// (macOS reports its end that way); the read that follows then ends the
/// stream at once. False with no descriptor.
fn output_waits(fd: Option<RawFd>) -> bool {
    let Some(fd) = fd else {
        return false;
    };
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll_fd` is one valid, initialized entry; `poll` only reads
    // `fd`/`events` and writes `revents`. The zero timeout makes it nonblocking.
    let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
    ready > 0 && poll_fd.revents & libc::POLLIN != 0
}

/// A read from a terminal on macOS returns at most this many bytes.
#[cfg(any(target_os = "macos", test))]
const FULL_TERMINAL_READ: usize = 1024;

/// How long the check after a full read from a terminal waits for the rest
/// of a burst, which macOS has often not queued yet when that read returns.
#[cfg(any(target_os = "macos", test))]
const FULL_READ_WAIT: Duration = Duration::from_millis(2);

/// [`output_waits`] after a read of `read` bytes. On macOS a read from a
/// terminal that is full has often come before the rest of a burst is
/// queued, so the check waits [`wait_after_read`] for it: a line the read
/// cut is then not drawn as if the program had stopped there. Any other
/// read is asked without waiting.
#[cfg(target_os = "macos")]
fn output_waits_after(fd: Option<RawFd>, read: usize) -> bool {
    match fd.map(|fd| wait_after_read(fd, read)) {
        Some(wait) if !wait.is_zero() => output_waits_within(fd, wait),
        _ => output_waits(fd),
    }
}

// Always inlined, so the read loop compiles as with a direct `output_waits`.
#[cfg(not(target_os = "macos"))]
#[inline(always)]
fn output_waits_after(fd: Option<RawFd>, _read: usize) -> bool {
    output_waits(fd)
}

/// How long the check after a read of `read` bytes from `fd` waits for more
/// output: [`FULL_READ_WAIT`] after a full read from a terminal, no time
/// after any other read or a read from a pipe.
#[cfg(any(target_os = "macos", test))]
fn wait_after_read(fd: RawFd, read: usize) -> Duration {
    // SAFETY: `isatty` only inspects the descriptor it is given.
    if read == FULL_TERMINAL_READ && unsafe { libc::isatty(fd) } == 1 {
        FULL_READ_WAIT
    } else {
        Duration::ZERO
    }
}

/// [`output_waits`], waiting up to `timeout` for output to arrive. The wait
/// is [`wait_idle`]'s, so a signal does not end it; a wait that ends early
/// (output, a hangup or an error) is answered by [`output_waits`].
#[cfg(any(target_os = "macos", test))]
fn output_waits_within(fd: Option<RawFd>, timeout: Duration) -> bool {
    !wait_idle(fd, timeout) && output_waits(fd)
}

fn is_regular_file(fd: RawFd) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` writes a whole `stat` to the pointer it is given, which
    // points at room for one, and reads it only when the call succeeded.
    unsafe {
        libc::fstat(fd, stat.as_mut_ptr()) == 0
            && stat.assume_init().st_mode & libc::S_IFMT == libc::S_IFREG
    }
}

/// Waits up to `timeout` for input on `fd` and reports whether none arrived (a
/// clean `poll == 0`). Readable data, a hangup and errors all return false at
/// once so the next read handles them; with no descriptor there is nothing to
/// wait on and it returns false. A poll interrupted by a signal (a SIGWINCH)
/// resumes with the time left, so the wait stays bounded either way.
fn wait_idle(fd: Option<RawFd>, timeout: Duration) -> bool {
    let Some(fd) = fd else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Rounded up, so the wait never reports idle before the timeout.
        let timeout_ms =
            libc::c_int::try_from(remaining.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX);
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll_fd` is one valid, initialized entry; `poll` only reads
        // `fd`/`events` and writes `revents`, and the timeout bounds the wait.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return ready == 0;
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};
    use std::sync::Mutex;

    fn run_interrupted_stream_call_site(interrupt_call: usize) {
        struct InterruptedReader {
            calls: usize,
            interrupt_call: usize,
            delivered: usize,
        }

        impl Read for InterruptedReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.calls == self.interrupt_call {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                let chunk: &[u8] = match self.delivered {
                    0 => b"first\n",
                    1 => b"second\n",
                    _ => return Ok(0),
                };
                buffer[..chunk.len()].copy_from_slice(chunk);
                self.delivered += 1;
                Ok(chunk.len())
            }
        }

        // An empty config of its own: without one the session reads the
        // config files of whoever runs the tests.
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let input = super::InputSource {
            interactive: false,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: None,
        };
        let session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let prepared = super::PreparedSession { session };
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut output = Vec::new();
        let reader = InterruptedReader {
            calls: 0,
            interrupt_call,
            delivered: 0,
        };

        let result =
            super::highlight_stream(reader, &mut output, prepared, input, None, trace, None);

        assert!(
            result.is_ok(),
            "stream failed on read {interrupt_call}: {result:?}"
        );
        assert_eq!(output, b"first\nsecond\n");
    }

    #[test]
    fn initial_stream_read_retries_eintr() {
        run_interrupted_stream_call_site(1);
    }

    #[test]
    fn later_stream_read_retries_eintr() {
        run_interrupted_stream_call_site(2);
    }

    fn sample_highlighter() -> crate::highlight::Highlighter {
        let config =
            crate::config::PrismConfig::from_chromaterm_yaml("rules: []\n").expect("config loads");
        crate::highlight::Highlighter::from_config(config).expect("highlighter compiles")
    }

    #[test]
    fn stream_read_retries_an_interrupted_call() {
        struct InterruptedOnce {
            interrupted: bool,
            bytes: Cursor<&'static [u8]>,
        }

        impl Read for InterruptedOnce {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                }
                self.bytes.read(buffer)
            }
        }

        let mut reader = InterruptedOnce {
            interrupted: false,
            bytes: Cursor::new(b"continued"),
        };
        let mut buffer = [0_u8; 16];
        let read = super::read_retrying_eintr(&mut reader, &mut buffer).expect("read retries");

        assert_eq!(&buffer[..read], b"continued");
    }

    // Switching back to a previously-seen profile set must reuse the cached
    // compiled highlighter instead of recompiling, so untrusted output that
    // flaps the detected profile cannot force unbounded recompilation.
    #[test]
    fn highlighter_cache_reuses_compiled_highlighters_for_seen_profile_sets() {
        let mut cache = super::HighlighterCache::default();
        let set_a = vec!["generic".to_string(), "cisco".to_string()];
        let set_b = vec!["generic".to_string(), "juniper".to_string()];
        let mut builds = 0usize;

        cache
            .get_or_build(&set_a, || {
                builds += 1;
                Ok::<_, ()>(sample_highlighter())
            })
            .unwrap();
        cache
            .get_or_build(&set_b, || {
                builds += 1;
                Ok::<_, ()>(sample_highlighter())
            })
            .unwrap();
        cache
            .get_or_build(&set_a, || {
                builds += 1;
                Ok::<_, ()>(sample_highlighter())
            })
            .unwrap();

        assert_eq!(
            builds, 2,
            "switching back to a seen profile set must not recompile"
        );
    }

    #[test]
    fn highlighter_cache_evicts_only_the_least_recently_used_entry() {
        let mut cache = super::HighlighterCache::default();
        let mut builds = 0usize;
        let sets = (0..super::HIGHLIGHTER_CACHE_LIMIT)
            .map(|index| vec![format!("profile-{index}")])
            .collect::<Vec<_>>();

        for set in &sets {
            cache
                .get_or_build(set, || {
                    builds += 1;
                    Ok::<_, ()>(sample_highlighter())
                })
                .unwrap();
        }
        cache
            .get_or_build(&sets[0], || {
                builds += 1;
                Ok::<_, ()>(sample_highlighter())
            })
            .unwrap();
        cache
            .get_or_build(&[String::from("overflow")], || {
                builds += 1;
                Ok::<_, ()>(sample_highlighter())
            })
            .unwrap();
        cache
            .get_or_build(&sets[0], || {
                builds += 1;
                Ok::<_, ()>(sample_highlighter())
            })
            .unwrap();

        assert_eq!(
            builds,
            super::HIGHLIGHTER_CACHE_LIMIT + 1,
            "the recently used entry must survive one capacity eviction"
        );
    }

    #[test]
    fn failed_profile_switch_keeps_the_last_good_session() {
        let mut store = crate::profiles::ProfileStore::builtin();
        let rule = crate::config::PrismConfig::from_chromaterm_yaml(
            "rules:\n  - description: bounded\n    regex: bounded\n    color: f#ffffff\n",
        )
        .expect("test rule parses")
        .rules
        .pop()
        .expect("test rule exists");
        store.insert_profile(
            "oversized".to_string(),
            Vec::new(),
            vec!["OversizedOS".to_string()],
            vec![rule; 513],
        );

        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session =
            super::HighlightSession::new(&options, store, false, vec!["generic".to_string()])
                .expect("last-good session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();

        assert!(
            session
                .switch_profiles(
                    &mut writer,
                    &trace,
                    vec!["generic".to_string(), "oversized".to_string()],
                )
                .is_err(),
            "an aggregate-over-limit profile must be rejected"
        );
        assert_eq!(
            session.profile_names(),
            ["generic".to_string()],
            "a failed compile must not change the selected profile set"
        );
        assert_eq!(session.rejected_profile_sets.len(), 1);
        assert_eq!(
            session
                .switch_profiles(
                    &mut writer,
                    &trace,
                    vec!["generic".to_string(), "oversized".to_string()],
                )
                .expect("a deterministic rejected set is skipped without recompiling"),
            super::ProfileSwitchOutcome::Rejected
        );
        assert_eq!(session.rejected_profile_sets.len(), 1);

        session
            .push(
                &mut writer,
                &trace,
                &crate::highlight::AnsiChunk::from_slice(b"still usable\n"),
            )
            .expect("last-good highlighter remains usable");
    }

    #[test]
    fn failed_dynamic_profile_switch_rolls_back_runtime_transition() {
        let runtime_store = crate::profiles::ProfileStore::builtin();
        let mut session_store = runtime_store.clone();
        let rule = crate::config::PrismConfig::from_chromaterm_yaml(
            "rules:\n  - description: bounded\n    regex: bounded\n    color: f#ffffff\n",
        )
        .expect("test rule parses")
        .rules
        .pop()
        .expect("test rule exists");
        session_store.insert_profile(
            "juniper".to_string(),
            Vec::new(),
            vec!["JUNOS".to_string()],
            vec![rule; 513],
        );

        let initial = vec!["generic".to_string(), "linux-unix".to_string()];
        let mut runtime = crate::profile_runtime::ProfileRuntime::new(initial.clone());
        runtime.observe_input(b"ssh router-a\r");
        let proposed = runtime
            .observe_output(b"--- JUNOS 22.4R3 Kernel 64-bit\n", &runtime_store)
            .expect("runtime proposes Juniper");

        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session =
            super::HighlightSession::new(&options, session_store, true, initial.clone())
                .expect("last-good session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();

        assert!(
            !super::apply_automatic_profile_switch(
                &mut session,
                &mut writer,
                &trace,
                Some(&mut runtime),
                proposed,
            ),
            "an invalid detected profile must be ignored"
        );
        assert_eq!(session.profile_names(), initial);
        assert_eq!(runtime.active_profiles(), initial);
        assert_eq!(runtime.stack_len(), 1);
    }

    #[test]
    fn a_return_confirmed_before_a_rejected_switch_is_drawn_in_the_parent_s_colors() {
        // Review 87: sw1 (Cisco) opened sw2 (Junos); sw2's exit printed the
        // bracket and sw1's prompt; `ssh sw3` typed there is echoed with
        // Arista's banner in one read, and Arista's rules cannot be built.
        // The return to sw1 stands, so sw1's colors are drawn, and sw3
        // stays open on sw1 until it closes with its close message or with
        // the bracket and sw1's prompt.
        let runtime_store = crate::profiles::ProfileStore::builtin();
        let mut session_store = runtime_store.clone();
        let rule = crate::config::PrismConfig::from_chromaterm_yaml(
            "rules:\n  - description: bounded\n    regex: bounded\n    color: f#ffffff\n",
        )
        .expect("test rule parses")
        .rules
        .pop()
        .expect("test rule exists");
        session_store.insert_profile(
            "arista".to_string(),
            Vec::new(),
            vec!["Arista Networks EOS".to_string()],
            vec![rule; 513],
        );
        let names = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_string()).collect()
        };
        let local = names(&["generic", "linux-unix"]);
        let cisco = names(&["generic", "cisco"]);
        let config = tempfile::NamedTempFile::new().expect("config file");
        for bracket in [false, true] {
            let mut runtime = crate::profile_runtime::ProfileRuntime::new(local.clone());
            let options = crate::cli::args::Options {
                config: Some(config.path().to_path_buf()),
                ..crate::cli::args::Options::default()
            };
            let mut session =
                super::HighlightSession::new(&options, session_store.clone(), true, local.clone())
                    .expect("last-good session builds");
            let trace = super::IoTrace::open(None).expect("no-op trace");
            let mut writer = Vec::new();
            let mut exchange = |input: &[u8], output: &[u8]| {
                runtime.observe_input(input);
                if let Some(proposed) = runtime.observe_output(output, &runtime_store) {
                    super::apply_automatic_profile_switch(
                        &mut session,
                        &mut writer,
                        &trace,
                        Some(&mut runtime),
                        proposed,
                    );
                }
                (session.profile_names().to_vec(), runtime.stack_len())
            };

            exchange(b"", b"user@laptop:~$ ");
            exchange(b"ssh sw1\r", b"ssh sw1\r\nCisco IOS Software\r\nsw1#");
            assert_eq!(
                exchange(
                    b"ssh -l admin sw2\r",
                    b"ssh -l admin sw2\r\n--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@sw2> "
                ),
                (names(&["generic", "juniper"]), 2)
            );
            exchange(
                b"exit\r",
                b"exit\r\n\r\n[Connection to sw2 closed by foreign host]\r\nsw1#",
            );
            assert_eq!(
                exchange(
                    b"ssh sw3\r",
                    b"ssh sw3\r\nArista Networks EOS version 4.31\r\nleaf3#"
                ),
                (cisco.clone(), 2),
                "sw2 has ended; sw3 is open on sw1"
            );
            let left = if bracket {
                exchange(
                    b"exit\r",
                    b"exit\r\n\r\n[Connection to sw3 closed by foreign host]\r\nsw1#",
                );
                exchange(b"show clock\r", b"show clock\r\n12:00\r\nsw1#")
            } else {
                exchange(b"exit\r", b"exit\r\nConnection to sw3 closed.\r\nsw1#")
            };
            assert_eq!(left, (cisco.clone(), 1), "bracket {bracket}");
            assert_eq!(
                exchange(
                    b"exit\r",
                    b"exit\r\nConnection to sw1 closed.\r\nuser@laptop:~$ "
                ),
                (local.clone(), 0),
                "bracket {bracket}"
            );
        }
    }

    /// Options that read `config` as the overlay and draw in 24-bit color.
    fn address_options(config: &tempfile::NamedTempFile) -> crate::cli::args::Options {
        crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            force_rgb: true,
            ..crate::cli::args::Options::default()
        }
    }

    // A profile switch keeps an address held back at the end of a read: the
    // next read matches it with the new profile's rules, and no byte is lost.
    // The first profile has no rules, so only the switch colors the address.
    #[test]
    fn a_profile_switch_draws_a_held_address_with_the_new_rules() {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("config writes");
        let options = address_options(&config);
        let mut store = crate::profiles::ProfileStore::builtin();
        store.insert_profile("bare".to_string(), Vec::new(), Vec::new(), Vec::new());
        let mut session =
            super::HighlightSession::new(&options, store, false, vec!["bare".to_string()])
                .expect("session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut rendered = Vec::new();
        let read = |bytes: &[u8]| crate::highlight::AnsiChunk::from_slice(bytes);

        session
            .push(&mut rendered, &trace, &read(b"nh 2001:db8:"))
            .expect("first read renders");
        assert_eq!(rendered, b"nh ");
        assert_eq!(
            session
                .switch_profiles(&mut rendered, &trace, vec!["generic".to_string()])
                .expect("switch succeeds"),
            super::ProfileSwitchOutcome::Switched
        );
        session
            .push(&mut rendered, &trace, &read(b":1 x\n"))
            .expect("second read renders");
        session.finish(&mut rendered, &trace).expect("end renders");
        assert_eq!(
            String::from_utf8(rendered).expect("output is UTF-8"),
            concat!("nh \x1b[38;2;0;255;255m", "2001:db8::1", "\x1b[0m x\n")
        );
    }

    // A reload keeps an address held back at the end of a read: the next read
    // matches it with the reloaded rules, and no byte is lost.
    #[test]
    fn a_reload_draws_a_held_address_with_the_reloaded_rules() {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        let write_config = |color: &str| {
            std::fs::write(
                config.path(),
                format!(
                    "rules:\n  - description: address\n    regex: '2001:db8::1'\n    color: {color}\n"
                ),
            )
            .expect("config writes");
        };
        write_config("f#ff0000");
        let options = address_options(&config);
        let mut session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            vec!["cisco".to_string()],
        )
        .expect("session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut rendered = Vec::new();
        let read = |bytes: &[u8]| crate::highlight::AnsiChunk::from_slice(bytes);

        session
            .push(&mut rendered, &trace, &read(b"nh 2001:db8:"))
            .expect("first read renders");
        assert_eq!(rendered, b"nh ");
        write_config("f#00ff00");
        session
            .reload_with_store(
                &mut rendered,
                &trace,
                crate::profiles::ProfileStore::builtin(),
                &[],
            )
            .expect("reload succeeds");
        session
            .push(&mut rendered, &trace, &read(b":1 x\n"))
            .expect("second read renders");
        session.finish(&mut rendered, &trace).expect("end renders");
        assert_eq!(
            String::from_utf8(rendered).expect("output is UTF-8"),
            concat!("nh \x1b[38;2;0;255;0m", "2001:db8::1", "\x1b[0m x\n")
        );
    }

    #[test]
    fn profile_switches_use_one_overlay_snapshot_until_reload() {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        let yaml = "rules:\n  - description: local\n    regex: local\n    color: f#ffffff\n";
        std::fs::write(config.path(), yaml).expect("config writes");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            vec!["generic".to_string()],
        )
        .expect("initial config builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();
        let cisco = vec!["generic".to_string(), "cisco".to_string()];

        std::fs::remove_file(config.path()).expect("config is temporarily removed");
        assert_eq!(
            session
                .switch_profiles(&mut writer, &trace, cisco.clone())
                .expect("profile switch uses the loaded overlay snapshot"),
            super::ProfileSwitchOutcome::Switched
        );

        std::fs::write(
            config.path(),
            "rules:\n  - description: invalid\n    regex: '('\n    color: f#ffffff\n",
        )
        .expect("temporarily invalid regex writes");
        let juniper = vec!["generic".to_string(), "juniper".to_string()];
        assert_eq!(
            session
                .switch_profiles(&mut writer, &trace, juniper.clone())
                .expect("on-disk edits wait for reload"),
            super::ProfileSwitchOutcome::Switched
        );
        assert!(
            session
                .reload_with_store(
                    &mut writer,
                    &trace,
                    crate::profiles::ProfileStore::builtin(),
                    &[],
                )
                .is_err(),
            "an invalid new overlay generation is rejected transactionally"
        );
        std::fs::write(config.path(), yaml).expect("valid regex is restored");
        session
            .reload_with_store(
                &mut writer,
                &trace,
                crate::profiles::ProfileStore::builtin(),
                &[],
            )
            .expect("restored overlay starts a new generation");
        assert_eq!(session.profile_names(), juniper);
    }

    #[test]
    fn initial_highlighter_is_cached_for_safe_unwind() {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("config writes");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let initial = vec!["generic".to_string()];
        let mut session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            initial.clone(),
        )
        .expect("initial session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();
        assert_eq!(
            session
                .switch_profiles(
                    &mut writer,
                    &trace,
                    vec!["generic".to_string(), "cisco".to_string()],
                )
                .expect("remote profile builds"),
            super::ProfileSwitchOutcome::Switched
        );

        std::fs::remove_file(config.path()).expect("config becomes unavailable");
        assert_eq!(
            session
                .switch_profiles(&mut writer, &trace, initial.clone())
                .expect("known-good initial highlighter is reused"),
            super::ProfileSwitchOutcome::Switched
        );
        assert_eq!(session.profile_names(), initial);
    }

    #[test]
    fn rejected_profile_set_is_bounded_until_overlay_reload() {
        let store = crate::profiles::ProfileStore::builtin();
        let generic_count = crate::config::PrismConfig::from_profiles(&store, &["generic"])
            .expect("generic resolves")
            .rules
            .len();
        let juniper_count =
            crate::config::PrismConfig::from_profiles(&store, &["generic", "juniper"])
                .expect("Juniper resolves")
                .rules
                .len();
        assert!(juniper_count > generic_count);
        let overlay_rule_count = 512 - generic_count;
        let mut yaml = String::from("rules:\n");
        for index in 0..overlay_rule_count {
            yaml.push_str(&format!(
                "  - description: overlay-{index}\n    regex: token-{index}\n    color: f#ffffff\n"
            ));
        }

        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), &yaml).expect("near-limit config writes");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let initial = vec!["generic".to_string()];
        let target = vec!["generic".to_string(), "juniper".to_string()];
        let mut session = super::HighlightSession::new(&options, store.clone(), false, initial)
            .expect("near-limit generic set builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();

        assert!(
            session
                .switch_profiles(&mut writer, &trace, target.clone())
                .is_err(),
            "the larger profile set crosses the aggregate limit"
        );
        assert_eq!(session.rejected_profile_sets.len(), 1);
        std::fs::write(config.path(), "rules: []\n").expect("config is simplified");
        assert_eq!(
            session
                .switch_profiles(&mut writer, &trace, target.clone())
                .expect("same generation uses the negative cache"),
            super::ProfileSwitchOutcome::Rejected
        );

        session
            .reload_with_store(&mut writer, &trace, store, &[])
            .expect("reload accepts the simplified overlay");
        assert_eq!(
            session
                .switch_profiles(&mut writer, &trace, target)
                .expect("new generation retries the profile set"),
            super::ProfileSwitchOutcome::Switched
        );
    }

    // The limits count the rules of the selected profiles together with the
    // user's own, so a longer stock profile takes room from every user. These
    // are the largest overlays that started and switched in 1.3.11: one that
    // fills the limit beside the generic profile, and the ones that leave
    // just enough room for the Junos or the Cisco profile to be selected.
    #[test]
    fn overlay_sizes_that_fit_beside_the_stock_profiles_still_fit() {
        let overlay = |rules: usize| {
            let mut yaml = String::from("rules:\n");
            for index in 0..rules {
                yaml.push_str(&format!(
                    "  - description: overlay-{index}\n    regex: token-{index}\n    color: f#ffffff\n"
                ));
            }
            let config = tempfile::NamedTempFile::new().expect("temp config");
            std::fs::write(config.path(), &yaml).expect("overlay writes");
            config
        };
        let store = crate::profiles::ProfileStore::builtin();
        let generic = vec!["generic".to_string()];
        let trace = super::IoTrace::open(None).expect("no-op trace");

        let config = overlay(503);
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        assert!(
            super::HighlightSession::new(&options, store.clone(), false, generic.clone()).is_ok(),
            "503 overlay rules start with the generic profile"
        );

        for (rules, profile) in [(499, "juniper"), (497, "cisco")] {
            let config = overlay(rules);
            let options = crate::cli::args::Options {
                config: Some(config.path().to_path_buf()),
                ..crate::cli::args::Options::default()
            };
            let target = vec!["generic".to_string(), profile.to_string()];
            let mut session =
                super::HighlightSession::new(&options, store.clone(), false, generic.clone())
                    .expect("the generic set builds");
            assert_eq!(
                session
                    .switch_profiles(&mut Vec::new(), &trace, target.clone())
                    .expect("the device profile is selected"),
                super::ProfileSwitchOutcome::Switched,
                "{rules} overlay rules leave room for {profile}"
            );
            assert_eq!(session.profile_names(), target);
        }
    }

    /// What the stream writes with the generic profile, in true color: entry
    /// `n` is what it wrote after read `n` arrived and before the next one,
    /// and the last entry is what it wrote at the end of input. An
    /// interactive stream is given a PTY, as a wrapped command has one.
    fn generic_stream_writes(reads: &[&[u8]], interactive: bool) -> Vec<Vec<u8>> {
        generic_stream_writes_with_quiet(reads, interactive, None)
    }

    /// The same, with the source quiet for the holdback before every read
    /// when `quiet` is `Some(true)`, never when it is `Some(false)`.
    fn generic_stream_writes_with_quiet(
        reads: &[&[u8]],
        interactive: bool,
        quiet: Option<bool>,
    ) -> Vec<Vec<u8>> {
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::rc::Rc;

        struct Reads(VecDeque<Vec<u8>>, Rc<Cell<usize>>);
        impl Read for Reads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1.set(self.1.get() + 1);
                match self.0.pop_front() {
                    Some(read) => {
                        buf[..read.len()].copy_from_slice(&read);
                        Ok(read.len())
                    }
                    None => Ok(0),
                }
            }
        }
        struct Writes(Rc<RefCell<Vec<Vec<u8>>>>, Rc<Cell<usize>>);
        impl Write for Writes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut()[self.1.get() - 1].extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            force_rgb: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let input = super::InputSource {
            interactive,
            pty_fd: interactive.then(|| pty.master.as_raw_fd()),
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: quiet.map(|quiet| {
                std::sync::Arc::new(move || quiet) as std::sync::Arc<dyn Fn() -> bool + Send + Sync>
            }),
        };
        let reads_made = Rc::new(Cell::new(0));
        let writes = Rc::new(RefCell::new(vec![Vec::new(); reads.len() + 1]));
        let reader = Reads(
            reads.iter().map(|read| read.to_vec()).collect(),
            reads_made.clone(),
        );
        let mut writer = Writes(writes.clone(), reads_made);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let prepared = super::prepare_session(&options, interactive).expect("session prepares");
        super::highlight_stream(reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");
        writes.take()
    }

    // Output to a file or a pipe holds back a last word or address for the
    // read that may complete it, as output to a terminal does, and draws it
    // once the source has been quiet for the holdback. A program that reads
    // the output and waits for a prompt that ends in a word gets it.
    #[test]
    fn noninteractive_stream_draws_a_held_tail_once_the_source_is_quiet() {
        for prompt in [
            b"login as".as_slice(),
            b"Username",
            b"Choice 1:2:",
            b"12:34:",
            b"---- More ----",
            b"peer 192.0.",
        ] {
            let writes = generic_stream_writes_with_quiet(&[prompt, b"\n"], false, Some(true));
            assert_eq!(
                super::strip_ansi(&writes[0]),
                prompt,
                "drawn before the next read: {:?}",
                String::from_utf8_lossy(&writes[0])
            );
        }
    }

    // While output keeps coming, a word or an address that a read cuts is
    // still held and colored as in one read.
    #[test]
    fn noninteractive_stream_colors_a_cut_address_whole_while_output_flows() {
        let line = b"peer 192.0.2.1 is up\n";
        let whole = generic_stream_writes_with_quiet(&[line], false, Some(false)).concat();
        assert!(whole.contains(&0x1b), "the address is colored: {whole:?}");
        for cut in 1..line.len() {
            let (first, second) = line.split_at(cut);
            assert_eq!(
                generic_stream_writes_with_quiet(&[first, second], false, Some(false)).concat(),
                whole,
                "cut after {:?}",
                String::from_utf8_lossy(first)
            );
        }
    }

    // A quiet source at any cut adds, drops and reorders no byte: text that
    // no rule colors, with its own escapes and a UTF-8 character, comes out
    // as it went in, and colored text keeps its characters.
    #[test]
    fn noninteractive_holdback_flush_keeps_every_byte_at_every_cut() {
        let plain = b"\x1b[1mlogin\x1b[0m as caf\xc3\xa9 Username\nnext";
        let colored = b"peer 192.0.2.1 and 2001:db8::1 Choice 1:2: up\n";
        for (input, exact) in [(plain.as_slice(), true), (colored.as_slice(), false)] {
            for cut in 1..input.len() {
                let (first, second) = input.split_at(cut);
                let output =
                    generic_stream_writes_with_quiet(&[first, second], false, Some(true)).concat();
                if exact {
                    assert_eq!(output, input, "cut at {cut}");
                } else {
                    assert_eq!(super::strip_ansi(&output), input, "cut at {cut}");
                }
            }
        }
    }

    /// What the stream writes for each of `reads` with the generic profile
    /// and the flags of `mode` (strip, sanitize): entry `n` after read `n`,
    /// the last at the end of input. The source is never quiet for the
    /// holdback, and before each read after the first, `apart` passes on the
    /// clock that a hold is measured with, without a sleep. `pty_fd` is the
    /// wrapped command's terminal, for an interactive stream that has one.
    fn stream_writes_with_reads_apart(
        reads: &[&[u8]],
        interactive: bool,
        pty_fd: Option<std::os::fd::RawFd>,
        mode: (bool, bool),
        apart: std::time::Duration,
    ) -> Vec<Vec<u8>> {
        stream_writes_with_reads_apart_in(reads, interactive, pty_fd, mode, apart, |_| {})
    }

    /// As [`stream_writes_with_reads_apart`], with the session passed to
    /// `prepare` before the stream starts.
    fn stream_writes_with_reads_apart_in(
        reads: &[&[u8]],
        interactive: bool,
        pty_fd: Option<std::os::fd::RawFd>,
        mode: (bool, bool),
        apart: std::time::Duration,
        prepare: impl FnOnce(&mut super::PreparedSession<'_>),
    ) -> Vec<Vec<u8>> {
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;
        use std::io::{Read, Write};
        use std::rc::Rc;
        use std::time::Duration;

        struct Reads(VecDeque<Vec<u8>>, Rc<Cell<usize>>, Duration);
        impl Read for Reads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.1.get() > 0 {
                    super::HELD_CLOCK_AHEAD.with(|ahead| ahead.set(ahead.get() + self.2));
                }
                self.1.set(self.1.get() + 1);
                match self.0.pop_front() {
                    Some(read) => {
                        buf[..read.len()].copy_from_slice(&read);
                        Ok(read.len())
                    }
                    None => Ok(0),
                }
            }
        }
        struct Writes(Rc<RefCell<Vec<Vec<u8>>>>, Rc<Cell<usize>>);
        impl Write for Writes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut()[self.1.get() - 1].extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            force_rgb: true,
            strip_ansi: mode.0,
            sanitize: mode.1,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let input = super::InputSource {
            interactive,
            pty_fd,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let reads_made = Rc::new(Cell::new(0));
        let writes = Rc::new(RefCell::new(vec![Vec::new(); reads.len() + 1]));
        let reader = Reads(
            reads.iter().map(|read| read.to_vec()).collect(),
            reads_made.clone(),
            apart,
        );
        let mut writer = Writes(writes.clone(), reads_made);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut prepared = generic_session(&options, interactive);
        prepare(&mut prepared);
        super::highlight_stream(reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");
        writes.take()
    }

    /// A session with the built-in generic profile, whatever profiles the
    /// host of the tests has.
    fn generic_session(
        options: &crate::cli::args::Options,
        interactive: bool,
    ) -> super::PreparedSession<'_> {
        let session = super::HighlightSession::new(
            options,
            crate::profiles::ProfileStore::builtin(),
            interactive,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        super::PreparedSession { session }
    }

    // The hold is over once it has lasted the holdback, and no sooner.
    #[test]
    fn a_hold_is_over_once_it_has_lasted_the_holdback() {
        use std::time::Duration;

        let holdback = super::PROGRAM_OUTPUT_HOLDBACK;
        assert!(!super::hold_is_over(Duration::ZERO));
        assert!(!super::hold_is_over(holdback - Duration::from_millis(1)));
        assert!(super::hold_is_over(holdback));
        assert!(super::hold_is_over(holdback * 400));
    }

    // The clock of a held tail starts at the read that first leaves it
    // held and does not start over at the reads after it, however close
    // together they come: the first of them that comes the holdback or more
    // after that start draws the tail. A read that drew what was held and
    // holds a tail of its own starts the clock again.
    #[test]
    fn a_held_tail_is_due_the_holdback_after_the_read_that_first_held_it() {
        let holdback = super::PROGRAM_OUTPUT_HOLDBACK;
        let step = holdback / 5;
        let start = std::time::Instant::now();
        let mut tail = super::HeldTail::default();
        assert!(!tail.due(false, start), "first held");
        for reads in 1..5 {
            assert!(!tail.due(true, start + step * reads), "read {reads}");
        }
        assert!(tail.due(true, start + step * 5), "the holdback after");
        assert!(tail.due(true, start + step * 6), "and still, until drawn");

        // A tail of the read's own, also long after the first one was held.
        assert!(!tail.due(false, start + holdback * 8));
        assert!(!tail.due(true, start + holdback * 8 + step * 4));
        assert!(tail.due(true, start + holdback * 9));

        // Nothing was held before: the clock starts, whatever the read kept.
        let mut tail = super::HeldTail::default();
        assert!(!tail.due(true, start));
        assert!(tail.due(true, start + holdback));
    }

    // A word that never stops growing and never pauses for the holdback:
    // `Copying` and a dot every 100 ms. It was held until 512 bytes of it had
    // come. Now the read that leaves it held the holdback after it was first
    // held draws what has come, and the dots after it are held anew.
    #[test]
    fn output_that_keeps_coming_draws_a_held_word_once_it_has_waited_out_the_holdback() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let mut reads = vec![b"Copying".as_slice()];
        reads.extend([b".".as_slice(); 10]);
        let mut expected = vec![Vec::new(); reads.len() + 1];
        expected[3] = b"Copying...".to_vec();
        expected[7] = b"....".to_vec();
        expected[11] = b"...".to_vec();
        for (interactive, pty_fd) in [
            (false, None),
            (true, None),
            (true, Some(pty.master.as_raw_fd())),
        ] {
            let writes = stream_writes_with_reads_apart(
                &reads,
                interactive,
                pty_fd,
                (false, false),
                Duration::from_millis(100),
            );
            let drawn: Vec<Vec<u8>> = writes
                .iter()
                .map(|write| super::strip_ansi(write))
                .collect();
            assert_eq!(
                drawn, expected,
                "interactive {interactive}, terminal {pty_fd:?}"
            );
        }
    }

    // A word in front of a string that does not end: the bytes of the string
    // add nothing to the word, so its 512 bytes never ended the hold, and it
    // stayed off the screen for as long as the string went on. It is drawn
    // by the read that comes the holdback after it was held, once, and the
    // reads after that draw nothing: the unfinished string is no held word.
    #[test]
    fn a_word_in_front_of_an_unfinished_string_is_drawn_while_the_string_goes_on() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let mut reads = vec![b"Username\x1b]0;".as_slice()];
        reads.extend([b"a".as_slice(); 9]);
        let mut expected = vec![Vec::new(); reads.len() + 1];
        expected[3] = b"Username".to_vec();
        for mode in MODES {
            for (interactive, pty_fd) in [
                (false, None),
                (true, None),
                (true, Some(pty.master.as_raw_fd())),
            ] {
                let writes = stream_writes_with_reads_apart(
                    &reads,
                    interactive,
                    pty_fd,
                    mode,
                    Duration::from_millis(100),
                );
                assert_eq!(
                    writes, expected,
                    "{mode:?}, interactive {interactive}, terminal {pty_fd:?}"
                );
            }
        }
    }

    // A word or an address that reads cut in three or four, with all of it
    // there before the holdback is over, is still held and colored as in one
    // read.
    #[test]
    fn a_word_cut_by_reads_that_come_inside_the_holdback_is_colored_whole() {
        use std::time::Duration;

        let line = b"peer 192.0.2.1 is up, no error\n";
        let whole = generic_stream_writes_with_quiet(&[line], false, Some(false)).concat();
        assert!(whole.contains(&0x1b), "the line is colored: {whole:?}");
        for first in 1..line.len() - 1 {
            for second in first + 1..line.len() {
                let reads = [&line[..first], &line[first..second], &line[second..]];
                let writes = stream_writes_with_reads_apart(
                    &reads,
                    false,
                    None,
                    (false, false),
                    Duration::from_millis(50),
                );
                assert_eq!(writes.concat(), whole, "cut at {first} and {second}");
            }
        }
        let reads: [&[u8]; 4] = [b"peer 192.", b"0.", b"2.", b"1 is up, no error\n"];
        let writes = stream_writes_with_reads_apart(
            &reads,
            false,
            None,
            (false, false),
            Duration::from_millis(60),
        );
        assert_eq!(writes.concat(), whole);
    }

    // A busy stream: every read ends inside a word or an address, or right
    // after one, and the holdback passes on the clock between any two reads.
    // Each read completes the tail of the read before it and holds one of
    // its own, whose wait starts with that read. So no tail is ever as old
    // as the holdback, and each word is colored whole: the output is that of
    // the same reads with no time between them.
    #[test]
    fn a_stream_whose_every_read_cuts_a_word_is_colored_as_with_no_time_between_its_reads() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let line = b"interface down error 192.0.2.1 up\n";
        // Inside `down`, inside `error`, inside the address, after it.
        let cuts = [12, 18, 25, 31];
        let mut reads: Vec<Vec<u8>> = Vec::new();
        let mut carried: Vec<u8> = Vec::new();
        for round in 0..12 {
            let cut = cuts[round % cuts.len()];
            let mut read = std::mem::take(&mut carried);
            read.extend_from_slice(&line[..cut]);
            carried = line[cut..].to_vec();
            reads.push(read);
        }
        reads.push(carried);
        let reads: Vec<&[u8]> = reads.iter().map(Vec::as_slice).collect();
        let whole = generic_stream_writes_with_quiet(&[line], false, Some(false)).concat();
        for (interactive, pty_fd) in [
            (false, None),
            (true, None),
            (true, Some(pty.master.as_raw_fd())),
        ] {
            for mode in MODES {
                let at_once = stream_writes_with_reads_apart(
                    &reads,
                    interactive,
                    pty_fd,
                    mode,
                    Duration::ZERO,
                )
                .concat();
                if !interactive && mode == (false, false) {
                    assert_eq!(at_once, whole.repeat(12), "each line as in one read");
                }
                for apart in [300, 1000] {
                    let timed = stream_writes_with_reads_apart(
                        &reads,
                        interactive,
                        pty_fd,
                        mode,
                        Duration::from_millis(apart),
                    )
                    .concat();
                    assert_eq!(
                        String::from_utf8_lossy(&timed),
                        String::from_utf8_lossy(&at_once),
                        "interactive {interactive}, terminal {pty_fd:?}, {mode:?}, {apart} ms between the reads"
                    );
                }
            }
        }
    }

    // What a quiet release leaves held starts its wait again with the next
    // read. A character at the end of a read, in front of a control that the
    // read cut (`\xc3`, then `ESC [ 3`), is held as cut off, and no release
    // draws it alone. The read after it is held too, for the output that
    // waits after it, and comes later than the holdback after the character.
    // With no release between the two it is drawn at once, by what the
    // character has waited, as the text typed at a prompt, without the
    // color the program gave it. After a release, at the provisional end of
    // input or on a quiet source, it is drawn with the output it waits for.
    // The quiet-source case is staged: the stand-in says "quiet" although
    // output waited behind the read before it. One descriptor answers so
    // only when that output is gone by then: a command that flushes the
    // output queue of its terminal (TCOFLUSH) takes it away, and it has to
    // do so in the moment between the two questions. The provisional end is
    // reached.
    #[test]
    fn a_quiet_release_starts_the_wait_of_what_it_leaves_held_again() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        for (reads, waiting, release) in [
            (
                [&b"% "[..], b"\xc3\x1b[3", b"2mab", b"cd\x1b[39m\n"],
                [false, false, true, false],
                Turn::ProvisionalEnd,
            ),
            (
                [&b"x\n"[..], b"% ab\xc3\x1b[3", b"2mcd", b"ef\x1b[39m\n"],
                [false, true, true, false],
                Turn::QuietSource,
            ),
        ] {
            let [late, released] = [Turn::LateRead, release].map(|turn| {
                stream_writes_over_one_pipe(
                    "generic",
                    &reads,
                    &waiting,
                    true,
                    false,
                    Some((turn, 2)),
                )
                .expect("the pipe stays open for the last read")
            });
            assert!(
                !late[2].is_empty() && !late.concat().windows(5).any(|at| at == b"\x1b[32m"),
                "{release:?}, no release: {late:?}"
            );
            assert_eq!(
                released[2..4],
                [Vec::new(), [b"\xc3\x1b[3", reads[2], reads[3]].concat()],
                "{release:?}"
            );
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A command line of a wrapped session that ends in an unfinished CSI in
    // front of its line feed: `ESC [ 3`, the line feed, and the `z` of the
    // next line, which ends the control. The stream carries the control to
    // the read that completes it, with the line feed inside. The terminal
    // runs that line feed, so the line after it is output: it has the colors
    // of one read wherever the reads fall and however long the time between
    // them. The reads are those of a session that drew that line without
    // colors: under `--sanitize` the lone `C2` in front is dropped, so the
    // line starts with `$ `, which is a prompt when no output waits after it.
    #[test]
    fn the_line_after_a_command_line_that_ends_in_an_unfinished_csi_is_colored_as_in_one_read() {
        use std::time::Duration;

        let lines = b"$ [2001:db8::2]:443t> interface\xc3denied\x82198.51.100.20/24/=\x1b[3\n\
            zzfinal peer 192.0.2.1 is down, 2001:db8::1 error\n";
        let sizes = [
            2, 2, 1, 4, 4, 1, 1, 3, 4, 1, 2, 2, 3, 3, 4, 2, 1, 2, 2, 4, 4, 3, 1, 1, 2, 1, 1, 50,
        ];
        let next_line = |output: &[u8]| {
            let start = output
                .windows(5)
                .position(|window| window == b"final")
                .expect("the next line is written");
            String::from_utf8_lossy(&output[start..]).into_owned()
        };
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        for (lone_c2, mode) in [
            (true, (false, true)),
            (false, (false, true)),
            (false, (false, false)),
        ] {
            let content = [&b"\xc2"[..usize::from(lone_c2)], lines].concat();
            let mut reads = Vec::new();
            let mut at = 0;
            for size in [1].iter().take(usize::from(lone_c2)).chain(&sizes) {
                reads.push(&content[at..at + size]);
                at += size;
            }
            assert_eq!(at, content.len());
            let prompt_end = content.len() - lines.len() + 2;
            let one_read = next_line(
                &stream_writes_with_reads_apart(&[&content], true, None, mode, Duration::ZERO)
                    .concat(),
            );
            assert!(one_read.contains("\u{1b}[38;2;0;255;255m192.0.2.1"));
            for apart in [0, 100, 300] {
                let apart = Duration::from_millis(apart);
                for reads in [
                    &reads[..],
                    &[&content[..prompt_end], &content[prompt_end..]],
                ] {
                    assert_eq!(
                        next_line(
                            &stream_writes_with_reads_apart(reads, true, None, mode, apart)
                                .concat()
                        ),
                        one_read,
                        "lone C2 {lone_c2}, {mode:?}, {} reads {apart:?} apart",
                        reads.len()
                    );
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // The same for a command that was edited while it was typed. The mark of
    // a line rewritten in place goes with the command line: a word of the
    // next line that a read cuts waits for its rest, as on every line of
    // output, and is not written at once as the redraw of an edit.
    #[test]
    fn an_edit_of_the_command_line_leaves_no_mark_on_the_line_after_its_unfinished_csi() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let next_line = |reads: &[&[u8]]| {
            let output = stream_writes_with_reads_apart(
                reads,
                true,
                Some(pty.master.as_raw_fd()),
                (false, false),
                Duration::ZERO,
            )
            .concat();
            let start = output
                .windows(4)
                .position(|window| window == b"peer")
                .expect("the next line is written");
            String::from_utf8_lossy(&output[start..]).into_owned()
        };
        let one_read = next_line(&[b"$ ls=\x1b[3\nzpeer 192.0.2.1 is down\n"]);
        assert!(one_read.contains("\u{1b}[38;2;0;255;255m192.0.2.1"));
        for command in [b"ls".as_slice(), b"lx\x08 \x08s"] {
            assert_eq!(
                next_line(&[
                    b"$ ",
                    command,
                    b"=\x1b[3\nzpeer 192.0",
                    b".2.1 is do",
                    b"wn\n"
                ]),
                one_read,
                "{command:02x?}"
            );
        }
    }

    // When the input ends before anything ends that control, the stream
    // writes it as it writes every unfinished control, without its ESC, with
    // and without `--sanitize`.
    #[test]
    fn an_unfinished_csi_in_front_of_a_line_feed_at_the_end_of_input_is_written_without_its_esc() {
        for mode in [(false, false), (false, true)] {
            for reads in [
                [b"$ ".as_slice(), b"ls=\x1b[3\n"].as_slice(),
                &[b"$ ", b"ls", b"=\x1b[3", b"\n"],
                &[b"$ ls=\x1b[3\n"],
            ] {
                assert_eq!(
                    String::from_utf8_lossy(
                        &stream_writes_with_reads_apart(
                            reads,
                            true,
                            None,
                            mode,
                            std::time::Duration::ZERO
                        )
                        .concat()
                    ),
                    "$ ls=^[3\n",
                    "{mode:?}, {} reads",
                    reads.len()
                );
            }
        }
    }

    /// What the stream writes for `content` read from a file, 8192 bytes a
    /// read, with the generic profile and the flags of `mode` (strip,
    /// sanitize), when `apart` passes on the clock that a hold is measured
    /// with before each read.
    fn file_stream_output(
        content: &[u8],
        interactive: bool,
        mode: (bool, bool),
        apart: std::time::Duration,
    ) -> Vec<u8> {
        use std::io::{Read, Seek, Write};
        use std::os::fd::AsRawFd;

        struct FileReads(std::fs::File, std::time::Duration);
        impl Read for FileReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                super::HELD_CLOCK_AHEAD.with(|ahead| ahead.set(ahead.get() + self.1));
                self.0.read(buf)
            }
        }

        let mut file = tempfile::tempfile().expect("temp file");
        file.write_all(content).expect("file writes");
        file.rewind().expect("file rewinds");
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            force_rgb: true,
            strip_ansi: mode.0,
            sanitize: mode.1,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let input = super::InputSource {
            interactive,
            pty_fd: None,
            idle_fd: Some(file.as_raw_fd()),
            recent_input: None,
            terminal: None,
            holdback: None,
        };
        let mut output = Vec::new();
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let prepared = generic_session(&options, interactive);
        super::highlight_stream(
            FileReads(file, apart),
            &mut output,
            prepared,
            input,
            None,
            trace,
            None,
        )
        .expect("highlight_stream succeeds");
        output
    }

    // Input read from a file never pauses, so its colors do not depend on
    // timing: a word that the end of a read cuts is completed by the next
    // read, which draws it whole, however long after. Here every read ends
    // inside a word or an address, and a second passes between two reads.
    // Each read completes the word of the read before it, so no tail is
    // kept through a read and the age of a tail is never asked: this test
    // passes without the rule for files. The test that holds that rule is
    // `a_file_keeps_a_cut_word_for_its_rest_through_a_read_that_brings_no_text`.
    #[test]
    fn a_file_is_drawn_the_same_however_far_apart_its_reads_are() {
        use std::time::Duration;

        let line = b"interface down error 192.0.2.1 up\n";
        let content: Vec<u8> = line.iter().copied().cycle().take(10 * 8192 + 100).collect();
        assert_eq!(&content[8191..8193], b"up", "read 1 ends inside a word");
        assert_eq!(&content[3 * 8192 - 7..3 * 8192 + 2], b"192.0.2.1");
        assert_eq!(&content[8 * 8192 - 3..8 * 8192 + 2], b"error");
        for interactive in [false, true] {
            for mode in MODES {
                let at_once = file_stream_output(&content, interactive, mode, Duration::ZERO);
                assert_eq!(super::strip_ansi(&at_once), content);
                if !interactive {
                    let whole = line.len() * (content.len() / line.len());
                    let colored = generic_stream_writes_with_quiet(&[line], false, Some(false))
                        .concat()
                        .repeat(content.len() / line.len());
                    assert_eq!(
                        at_once[..colored.len()],
                        colored,
                        "{mode:?}: each of the {whole} bytes in whole lines is colored as in one read"
                    );
                }
                assert_eq!(
                    file_stream_output(&content, interactive, mode, Duration::from_secs(1)),
                    at_once,
                    "interactive {interactive}, {mode:?}"
                );
            }
        }
    }

    // Once the wrapped command has exited, the tail waits for the end of
    // the stream, which comes at once, as it does in front of a quiet
    // source: reads that come long after it was held do not draw it.
    #[test]
    fn a_tail_held_past_the_holdback_waits_for_the_end_once_the_command_has_exited() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let reads: [&[u8]; 4] = [b"lastword", b"ab", b"cd", b"ef"];
        let mut expected = vec![Vec::new(); reads.len() + 1];
        expected[4] = b"lastwordabcdef".to_vec();
        for interactive in [false, true] {
            let writes = stream_writes_with_reads_apart_in(
                &reads,
                interactive,
                None,
                (false, false),
                Duration::from_millis(300),
                |prepared| prepared.end_holdback_at_child_exit(Arc::new(AtomicBool::new(true))),
            );
            assert_eq!(writes, expected, "interactive {interactive}");
        }
    }

    /// `output` without its SGR sequences (`ESC [`, parameters, `m`).
    fn without_colors(output: &[u8]) -> Vec<u8> {
        let mut plain = Vec::new();
        let mut at = 0;
        while at < output.len() {
            if output[at..].starts_with(b"\x1b[") {
                let parameters = output[at + 2..]
                    .iter()
                    .take_while(|byte| matches!(byte, b'0'..=b'9' | b';' | b':'))
                    .count();
                if output.get(at + 2 + parameters) == Some(&b'm') {
                    at += parameters + 3;
                    continue;
                }
            }
            plain.push(output[at]);
            at += 1;
        }
        plain
    }

    // What the holdback draws between two reads is drawn by the same step
    // that draws it in front of a quiet source, so it can write nothing that
    // `--sanitize` or `--strip-ansi` take out. Each input here comes a byte
    // a read with the holdback over at every read, so every tail that stays
    // held through a read is drawn early. But for the colors, the output is
    // byte for byte that of the same reads with no time between them. The
    // colors taken out are those of the program as well as those of
    // PrismTTY: whether a color sequence of the program is written can
    // depend on how the reads fall, as it could before.
    #[test]
    fn a_tail_drawn_between_reads_changes_no_byte_but_colors() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        let inputs: [&[u8]; 28] = [
            b"A \x1b]52;c;QUJD\x07 error B\n",
            b"A \x1b]52;c;QUJD\x1b\\ error B\n",
            b"A \x1b]0;T error 192.0.2.1 B\n",
            b"A \x1bP1$q m\x1b\\B\n",
            b"A \x1b_Gi=1\x1b\\B\n",
            b"A \x1bktitle\x1b\\B\n",
            b"A \xc2\x9d0;T\xc2\x9cB\n",
            b"A \x9d0;T\x9cB\n",
            b"A \x9b31mB\x9b0m\n",
            b"A \x1b]0;T\xe2\x80\x9cx\x07B\n",
            b"word\x1b]0;T\x07s next\n",
            b"log \x1b[1;",
            b"log \x1b]0;T",
            b"log \xe2\x80",
            b"A\xe2\x80\x1b]0;T\x07\xaeB\n",
            b"A\xc3\x1b_x\x1b\\\xa9B\n",
            b"caf\xe9 na\xefve \xfcber\n",
            b"caf\xe9",
            b"x \x1b[34merror\x1b[0m y failed\n",
            b"interface down error failed 192.0.2.1 up\n",
            b"r1# \x1b[31mshow\x1b[0m ip\r\nout error\r\nr1# ",
            b"user@host:~$ \x1b]0;T\x07ls error\r\n",
            b"r1# ab\x08\x08\x1b[31mshow\x1b[0m\r\n",
            b"a \x1b[?1049h error \x1b]0;T\x07\x1b[?1049l error\n",
            b"addr 2001:db8::1 [2001:db8::2]:443 \x1b]0;T\x07x\n",
            b"A \x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\B\n",
            b"50% done\r\nhost% \x1b[1mls\x1b[0m\r\n",
            b"\xe2\x9d\xaf \x1b[35mgit\x1b[0m st\r\n",
        ];
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let mut drawn_early = 0;
        for reads_utf8 in [true, false] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            for input in inputs {
                let reads: Vec<&[u8]> = input.chunks(1).collect();
                for mode in MODES {
                    for (interactive, pty_fd) in
                        [(false, None), (true, Some(pty.master.as_raw_fd()))]
                    {
                        let [at_once, apart] =
                            [Duration::ZERO, Duration::from_millis(300)].map(|apart| {
                                stream_writes_with_reads_apart(
                                    &reads,
                                    interactive,
                                    pty_fd,
                                    mode,
                                    apart,
                                )
                            });
                        if at_once != apart {
                            drawn_early += 1;
                        }
                        assert_eq!(
                            String::from_utf8_lossy(&without_colors(&apart.concat())),
                            String::from_utf8_lossy(&without_colors(&at_once.concat())),
                            "{:?}, UTF-8 {reads_utf8}, {mode:?}, interactive {interactive}",
                            String::from_utf8_lossy(input)
                        );
                        assert_eq!(
                            without_colors(&apart.concat()),
                            without_colors(&at_once.concat()),
                            "{input:02x?}, UTF-8 {reads_utf8}, {mode:?}, interactive {interactive}"
                        );
                    }
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        assert!(
            drawn_early > 200,
            "only {drawn_early} runs drew a tail between two reads"
        );
    }

    type HeldAtAReadError = ((bool, bool), bool, &'static [&'static [u8]]);

    /// The inputs of the read-error tests: the flags (strip, sanitize),
    /// whether the terminal reads UTF-8, and the reads, which leave bytes
    /// held: a word, a character or a control that the end of the read cut,
    /// an open highlight, a string that has not ended.
    const HELD_AT_A_READ_ERROR: [HeldAtAReadError; 12] = [
        (
            (false, false),
            true,
            &[b"first error line\nheld tail 192.0."],
        ),
        ((false, false), true, &[b"first line\ncaf\xc3"]),
        ((false, true), true, &[b"first line\ncaf\xc3"]),
        ((true, false), true, &[b"first line\ncaf\xc3"]),
        ((false, false), true, &[b"first line\ntext \x1b[3"]),
        ((false, true), true, &[b"first line\ntext \x1b[3"]),
        ((true, false), true, &[b"first line\ntext \x1b[3"]),
        ((false, false), true, &[b"first line\nfatal error"]),
        ((false, false), true, &[b"first line\nstate down 192.0.2.1"]),
        ((false, true), true, &[b"first line\ntitle \x1b]0;T"]),
        ((false, false), false, &[b"first line\ncaf\xe9"]),
        (
            (false, false),
            true,
            &[b"first error line\n", b"a second re", b"ad 192.0."],
        ),
    ];

    /// What the stream wrote and returned for `reads` with the generic
    /// profile and the flags of `mode`, when the read after them is the end
    /// of input or, with `fails`, an error.
    fn stream_output_until(
        reads: &[&[u8]],
        interactive: bool,
        mode: (bool, bool),
        fails: bool,
    ) -> (Vec<u8>, Result<(), String>) {
        struct ReadsThenEnd<'a>(std::slice::Iter<'a, &'a [u8]>, bool);
        impl std::io::Read for ReadsThenEnd<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.next() {
                    Some(read) => {
                        buf[..read.len()].copy_from_slice(read);
                        Ok(read.len())
                    }
                    None if self.1 => Err(std::io::Error::other("the read failed")),
                    None => Ok(0),
                }
            }
        }

        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            force_rgb: true,
            strip_ansi: mode.0,
            sanitize: mode.1,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let input = super::InputSource {
            interactive,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let mut output = Vec::new();
        let result = super::highlight_stream(
            ReadsThenEnd(reads.iter(), fails),
            &mut output,
            generic_session(&options, interactive),
            input,
            None,
            super::IoTrace::open(None).expect("no-op trace"),
            None,
        );
        (output, result.map_err(|error| error.to_string()))
    }

    // A read error ended the stream where it stood: what the stream had read
    // and was holding was never written, the last word of the output, a
    // character or a control cut at the end of a read. It is written as the
    // end of input writes it, with no color left on, and the read error is
    // still what the stream returns.
    #[test]
    fn a_read_error_writes_what_the_end_of_input_writes() {
        for (mode, reads_utf8, reads) in HELD_AT_A_READ_ERROR {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            for interactive in [false, true] {
                let (at_the_end, ended) = stream_output_until(reads, interactive, mode, false);
                let (at_the_error, failed) = stream_output_until(reads, interactive, mode, true);
                let case = format!(
                    "{:?}, {mode:?}, interactive {interactive}",
                    String::from_utf8_lossy(&reads.concat())
                );
                assert_eq!(ended, Ok(()), "{case}");
                assert_eq!(
                    failed,
                    Err("I/O error: the read failed".to_string()),
                    "{case}"
                );
                assert_eq!(
                    String::from_utf8_lossy(&at_the_error),
                    String::from_utf8_lossy(&at_the_end),
                    "{case}"
                );
                assert_eq!(at_the_error, at_the_end, "{case}");
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        // The cases do hold bytes back: the end of input writes more than
        // the reads had drawn.
        let (output, _) =
            stream_output_until(&[b"first line\ntext \x1b[3"], false, MODES[0], false);
        assert_eq!(output, b"first line\ntext ^[3");
        let (output, _) = stream_output_until(&[b"first line\nfatal error"], true, MODES[0], false);
        assert!(output.ends_with(b"error\x1b[39m"), "{output:?}");
    }

    // The last pass of startup detection belongs to the end of input: it
    // selects the profile that the held tail is drawn with. A read error
    // runs it too, so what it writes is still what the end of input writes.
    #[test]
    fn a_read_error_runs_the_detection_pass_of_the_end_of_input() {
        use crate::cli::profile_selection::DETECTION_PASSES;

        struct ReadsThenEnd(std::collections::VecDeque<&'static [u8]>, bool);
        impl std::io::Read for ReadsThenEnd {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front() {
                    Some(read) => {
                        buf[..read.len()].copy_from_slice(read);
                        Ok(read.len())
                    }
                    None if self.1 => Err(std::io::Error::other("the read failed")),
                    None => Ok(0),
                }
            }
        }

        let config = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            force_rgb: true,
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let run = |fails: bool| {
            let input = super::InputSource {
                interactive: false,
                pty_fd: None,
                idle_fd: None,
                recent_input: None,
                terminal: None,
                holdback: Some(std::sync::Arc::new(|| false)),
            };
            let reads: [&[u8]; 2] = [b"hello\n", b"Cisco IOS XE Software GigabitEthernet0/1"];
            let mut output = Vec::new();
            DETECTION_PASSES.with(|passes| passes.set(0));
            let result = super::highlight_stream(
                ReadsThenEnd(reads.into(), fails),
                &mut output,
                generic_session(&options, false),
                input,
                None,
                super::IoTrace::open(None).expect("no-op trace"),
                None,
            );
            (
                output,
                result.map_err(|error| error.to_string()),
                DETECTION_PASSES.with(std::cell::Cell::get),
            )
        };

        let (at_the_end, ended, passes_at_the_end) = run(false);
        let (at_the_error, failed, passes_at_the_error) = run(true);
        assert_eq!(ended, Ok(()));
        assert_eq!(failed, Err("I/O error: the read failed".to_string()));
        assert_eq!(
            passes_at_the_end, 2,
            "one for the first read and one at the end"
        );
        assert_eq!(passes_at_the_error, passes_at_the_end);
        assert_eq!(
            String::from_utf8_lossy(&at_the_error),
            String::from_utf8_lossy(&at_the_end)
        );
        // The pass matters: the interface name is drawn in the color of the
        // profile it selected.
        assert!(
            at_the_end.ends_with(b"mGigabitEthernet0/1\x1b[0m"),
            "{:?}",
            String::from_utf8_lossy(&at_the_end)
        );
    }

    // When writing what was held fails after a read error, the read error
    // is still the one the stream returns.
    #[test]
    fn a_read_error_is_returned_when_the_writes_after_it_fail_too() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct FailingRead(Option<&'static [u8]>, Rc<Cell<bool>>);
        impl std::io::Read for FailingRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.take() {
                    Some(read) => {
                        buf[..read.len()].copy_from_slice(read);
                        Ok(read.len())
                    }
                    None => {
                        self.1.set(true);
                        Err(std::io::Error::other("the read failed"))
                    }
                }
            }
        }
        /// Takes every write until the read has failed, and none after.
        struct FailsAfterTheRead(Vec<u8>, Rc<Cell<bool>>, usize);
        impl std::io::Write for FailsAfterTheRead {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.1.get() {
                    self.2 += 1;
                    return Err(std::io::Error::other("the write failed"));
                }
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let input = super::InputSource {
            interactive: false,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let read_failed = Rc::new(Cell::new(false));
        let mut writer = FailsAfterTheRead(Vec::new(), read_failed.clone(), 0);
        let result = super::highlight_stream(
            FailingRead(Some(b"first line\nheld tail 192.0."), read_failed),
            &mut writer,
            generic_session(&options, false),
            input,
            None,
            super::IoTrace::open(None).expect("no-op trace"),
            None,
        );
        assert_eq!(writer.0, b"first line\nheld tail ");
        assert!(
            writer.2 > 0,
            "the held tail was not written after the error"
        );
        assert_eq!(
            result.map_err(|error| error.to_string()),
            Err("I/O error: the read failed".to_string())
        );
    }

    /// Two inputs of three reads of 8192 bytes: the first ends inside the
    /// word `error`, the second brings no text, and the third starts with
    /// the rest of the word. The second is all colors, which are no text
    /// where `--strip-ansi` takes them out, or all of it is the start of a
    /// window title, which is no text under any flags.
    fn inputs_with_a_read_that_brings_no_text() -> [Vec<u8>; 2] {
        let mut cut_by_colors = b"x ".repeat(4094);
        cut_by_colors.extend_from_slice(b"erro");
        assert_eq!(cut_by_colors.len(), 8192);
        cut_by_colors.extend(b"\x1b[0m".repeat(2048));
        cut_by_colors.extend_from_slice(b"r 192.0.2.1\n");
        let mut cut_by_a_title = b"x ".repeat(4094);
        cut_by_a_title.extend_from_slice(b"erro\x1b]0;");
        cut_by_a_title.extend(b"t".repeat(8188));
        cut_by_a_title.extend_from_slice(b"\x07r 192.0.2.1\n");
        [cut_by_colors, cut_by_a_title]
    }

    // A read of a file can bring nothing that is drawn: 8192 bytes of colors
    // that `--strip-ansi` takes out, or of a window title. A word that the
    // read before it cut is then still held after it, as old as the time
    // between the reads. It still waits for its rest, which a file always
    // has by then: how a file is drawn does not depend on timing.
    #[test]
    fn a_file_keeps_a_cut_word_for_its_rest_through_a_read_that_brings_no_text() {
        use std::time::Duration;

        for content in inputs_with_a_read_that_brings_no_text() {
            for interactive in [false, true] {
                for mode in MODES {
                    let at_once = file_stream_output(&content, interactive, mode, Duration::ZERO);
                    let apart =
                        file_stream_output(&content, interactive, mode, Duration::from_secs(1));
                    assert_eq!(
                        String::from_utf8_lossy(&apart[apart.len() - 80..]),
                        String::from_utf8_lossy(&at_once[at_once.len() - 80..]),
                        "interactive {interactive}, {mode:?}"
                    );
                    assert_eq!(apart, at_once, "interactive {interactive}, {mode:?}");
                }
            }
        }
    }

    /// What the stream writes for `content` read from a pipe, 8192 bytes a
    /// read, with the generic profile and the flags of `mode` (strip,
    /// sanitize): entry `n` after read `n`, the last at the end of input.
    /// The bytes of the next read are in the pipe when a read returns, and
    /// the source is never quiet for the holdback: the output keeps coming.
    /// `apart` passes on the clock that a hold is measured with before each
    /// read.
    fn pipe_stream_writes(
        content: &[u8],
        interactive: bool,
        mode: (bool, bool),
        apart: std::time::Duration,
    ) -> Vec<Vec<u8>> {
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::rc::Rc;

        struct PipeReads {
            source: std::fs::File,
            pipe: std::fs::File,
            reads: VecDeque<Vec<u8>>,
            in_pipe: usize,
            made: Rc<Cell<usize>>,
            apart: std::time::Duration,
        }
        impl Read for PipeReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                super::HELD_CLOCK_AHEAD.with(|ahead| ahead.set(ahead.get() + self.apart));
                self.made.set(self.made.get() + 1);
                let read = self.in_pipe;
                self.source.read_exact(&mut buf[..read])?;
                self.in_pipe = match self.reads.pop_front() {
                    Some(next) => {
                        self.pipe.write_all(&next)?;
                        next.len()
                    }
                    None => 0,
                };
                Ok(read)
            }
        }
        struct Writes(Rc<RefCell<Vec<Vec<u8>>>>, Rc<Cell<usize>>);
        impl Write for Writes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut()[self.1.get() - 1].extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (source, pipe) = nix::unistd::pipe().expect("pipe");
        for fd in [source.as_raw_fd(), pipe.as_raw_fd()] {
            // SAFETY: `fd` is an open descriptor this test owns.
            let flagged =
                unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) };
            assert_eq!(flagged, 0, "FD_CLOEXEC");
        }
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            force_rgb: true,
            strip_ansi: mode.0,
            sanitize: mode.1,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let input = super::InputSource {
            interactive,
            pty_fd: None,
            idle_fd: Some(source.as_raw_fd()),
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let mut reads: VecDeque<Vec<u8>> = content.chunks(8192).map(<[u8]>::to_vec).collect();
        let mut pipe = std::fs::File::from(pipe);
        let first = reads.pop_front().expect("content");
        pipe.write_all(&first).expect("pipe writes");
        let made = Rc::new(Cell::new(0));
        let writes = Rc::new(RefCell::new(vec![Vec::new(); reads.len() + 2]));
        let reader = PipeReads {
            source: std::fs::File::from(source),
            pipe,
            reads,
            in_pipe: first.len(),
            made: made.clone(),
            apart,
        };
        let mut writer = Writes(writes.clone(), made);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let prepared = generic_session(&options, interactive);
        super::highlight_stream(reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");
        writes.take()
    }

    // The other side of the rule for files: the same two inputs through a
    // pipe, where the output arrives live. The read that brings no text
    // comes a second after the word was held, by the clock of the hold, so
    // the word is drawn with that read and not with its rest. With no time
    // between the reads it waits for its rest, as it does in a file.
    #[test]
    fn a_pipe_draws_a_cut_word_at_a_read_that_brings_no_text_once_the_holdback_is_over() {
        use std::time::Duration;

        let [cut_by_colors, cut_by_a_title] = inputs_with_a_read_that_brings_no_text();
        let stripped: Vec<_> = MODES.into_iter().filter(|mode| mode.0).collect();
        for (content, modes) in [(cut_by_colors, stripped), (cut_by_a_title, MODES.to_vec())] {
            for interactive in [false, true] {
                for &mode in &modes {
                    let [at_once, apart] = [Duration::ZERO, Duration::from_secs(1)]
                        .map(|apart| pipe_stream_writes(&content, interactive, mode, apart));
                    let case = format!("interactive {interactive}, {mode:?}");
                    assert_eq!(at_once.len(), 4, "three reads and the end: {case}");
                    assert_eq!(
                        String::from_utf8_lossy(&at_once[1]),
                        "",
                        "the word waits for its rest: {case}"
                    );
                    assert_eq!(
                        String::from_utf8_lossy(&without_colors(&apart[1])),
                        "erro",
                        "the word is drawn once it has waited out the holdback: {case}"
                    );
                    assert_eq!(apart[0], at_once[0], "{case}");
                    assert_eq!(
                        String::from_utf8_lossy(&without_colors(&apart.concat())),
                        String::from_utf8_lossy(&without_colors(&at_once.concat())),
                        "{case}"
                    );
                }
            }
        }
    }

    /// What the stream writes with `profile`, in true color, when it reads
    /// from a pipe, as a wrapped command's output is read from its terminal:
    /// read `n` returns exactly `reads[n]`. When `waiting[n]` is true, the
    /// bytes of read `n + 1` are already in the pipe when read `n` returns;
    /// otherwise they are written only when the stream asks for that read.
    /// When it is true for the last read, the pipe is closed by then.
    /// Entry `n` is what the stream wrote after read `n` and before the next
    /// one, and the last entry is what it wrote at the end of input. The
    /// source is never quiet for the holdback.
    fn stream_writes_over_a_pipe(
        profile: &str,
        reads: &[&[u8]],
        waiting: &[bool],
        interactive: bool,
    ) -> Vec<Vec<u8>> {
        stream_writes_over_a_pipe_quiet(profile, reads, waiting, interactive, false)
    }

    /// As [`stream_writes_over_a_pipe`]; with `quiet`, the source is quiet
    /// for the holdback whenever the read loop asks.
    ///
    /// A command that another test starts while the pipe is open can hold a
    /// copy of its write end: until its exec, or, when it starts between
    /// `pipe()` and the close-on-exec flag, for its whole life and that of
    /// the commands it starts. The pipe that this test closes then does not
    /// read as closed, so the run is made again on a new pipe.
    fn stream_writes_over_a_pipe_quiet(
        profile: &str,
        reads: &[&[u8]],
        waiting: &[bool],
        interactive: bool,
        quiet: bool,
    ) -> Vec<Vec<u8>> {
        for _ in 0..100 {
            if let Some(writes) =
                stream_writes_over_one_pipe(profile, reads, waiting, interactive, quiet, None)
            {
                return writes;
            }
        }
        panic!("the write end of every pipe read as held elsewhere, or the poll failed");
    }

    /// What a test lets happen in front of one read of
    /// [`stream_writes_over_one_pipe`], which then comes twice the holdback
    /// after the read before it, by the clock of the hold.
    #[derive(Clone, Copy, Debug)]
    enum Turn {
        /// Nothing but the time.
        LateRead,
        /// The source reads as quiet for the holdback.
        QuietSource,
        /// The reader reports the provisional end of input, as the reader
        /// of a wrapped command does on macOS.
        ProvisionalEnd,
    }

    /// One run of [`stream_writes_over_a_pipe_quiet`], or `None` when the
    /// pipe was closed for the last read and another process still held its
    /// write end once that read was read, or the poll that checks it failed.
    /// `turn` names what happens in front of one read, and that read.
    fn stream_writes_over_one_pipe(
        profile: &str,
        reads: &[&[u8]],
        waiting: &[bool],
        interactive: bool,
        quiet: bool,
        turn: Option<(Turn, usize)>,
    ) -> Option<Vec<Vec<u8>>> {
        use std::cell::{Cell, RefCell};
        use std::io::{Read, Write};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::rc::Rc;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct PipeReads {
            reads: Vec<Vec<u8>>,
            waiting: Vec<bool>,
            written: usize,
            pipe: Option<std::fs::File>,
            source: std::fs::File,
            made: Arc<AtomicUsize>,
            held_elsewhere: Rc<Cell<bool>>,
            turn: Option<(Turn, usize)>,
        }
        impl Read for PipeReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let index = self.made.load(Ordering::Relaxed);
                if let Some((turn, _)) = self.turn.take_if(|(_, read)| *read == index) {
                    super::HELD_CLOCK_AHEAD
                        .with(|ahead| ahead.set(ahead.get() + 2 * super::PROGRAM_OUTPUT_HOLDBACK));
                    if matches!(turn, Turn::ProvisionalEnd) {
                        return Err(super::provisional_eof_idle());
                    }
                }
                self.made.store(index + 1, Ordering::Relaxed);
                let Some(len) = self.reads.get(index).map(Vec::len) else {
                    return Ok(0);
                };
                let ahead = if self.waiting.get(index) == Some(&true) {
                    index + 1
                } else {
                    index
                };
                while self.written <= ahead.min(self.reads.len() - 1) {
                    let pipe = self.pipe.as_mut().expect("pipe open");
                    pipe.write_all(&self.reads[self.written])?;
                    self.written += 1;
                }
                if ahead == self.reads.len() {
                    self.pipe = None;
                }
                self.source.read_exact(&mut buf[..len])?;
                if ahead == self.reads.len() {
                    // Every byte is read and the write end is closed here, so
                    // the pipe reads as ready, at its end, unless another
                    // process still holds a write end. Once it reads so, no
                    // write end is left anywhere to copy, so it reads so for
                    // the stream too.
                    let mut end = nix::libc::pollfd {
                        fd: self.source.as_raw_fd(),
                        events: nix::libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `end` is one valid, initialized entry; `poll`
                    // only reads `fd`/`events` and writes `revents`. The zero
                    // timeout makes it nonblocking.
                    let ready = unsafe { nix::libc::poll(&mut end, 1, 0) };
                    self.held_elsewhere.set(ready <= 0);
                }
                Ok(len)
            }
        }
        struct Writes(Rc<RefCell<Vec<Vec<u8>>>>, Arc<AtomicUsize>);
        impl Write for Writes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut()[self.1.load(Ordering::Relaxed) - 1].extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes, and
        // each of them is owned by exactly one `OwnedFd` from here on. They
        // are closed on exec, but a command that another test starts can
        // still hold a copy (see `stream_writes_over_a_pipe_quiet`).
        let (source, pipe) = unsafe {
            assert_eq!(nix::libc::pipe(fds.as_mut_ptr()), 0, "pipe");
            for fd in fds {
                assert_eq!(
                    nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC),
                    0,
                    "FD_CLOEXEC"
                );
            }
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            profiles: vec![profile.to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            force_rgb: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let source_fd = source.as_raw_fd();
        let made = Arc::new(AtomicUsize::new(0));
        let input = super::InputSource {
            interactive,
            pty_fd: interactive.then_some(source_fd),
            idle_fd: Some(source_fd),
            recent_input: None,
            terminal: None,
            holdback: Some({
                let made = made.clone();
                Arc::new(move || {
                    quiet
                        || matches!(turn, Some((Turn::QuietSource, read))
                            if read == made.load(Ordering::Relaxed))
                })
            }),
        };
        let held_elsewhere = Rc::new(Cell::new(false));
        let writes = Rc::new(RefCell::new(vec![Vec::new(); reads.len() + 1]));
        let reader = PipeReads {
            reads: reads.iter().map(|read| read.to_vec()).collect(),
            waiting: waiting.to_vec(),
            written: 0,
            pipe: Some(std::fs::File::from(pipe)),
            source: std::fs::File::from(source),
            made: made.clone(),
            held_elsewhere: held_elsewhere.clone(),
            turn,
        };
        let mut writer = Writes(writes.clone(), made);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let prepared = super::prepare_session(&options, interactive).expect("session prepares");
        super::highlight_stream(reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");
        (!held_elsewhere.get()).then(|| writes.take())
    }

    /// The cuts of `line` into two reads, with the second already waiting
    /// when the first returns, at which the stream draws the line otherwise
    /// than in one read.
    fn cuts_unlike_one_read_while_output_waits(
        profile: &str,
        line: &[u8],
        interactive: bool,
        waiting: bool,
    ) -> Vec<usize> {
        let whole = stream_writes_over_a_pipe(profile, &[line], &[], interactive).concat();
        (1..line.len())
            .filter(|&cut| {
                let (first, second) = line.split_at(cut);
                stream_writes_over_a_pipe(profile, &[first, second], &[waiting], interactive)
                    .concat()
                    != whole
            })
            .collect()
    }

    const ADDRESS: &[u8] = b"\x1b[38;2;0;255;255m";
    const MAC: &[u8] = b"\x1b[38;2;255;154;255m";
    const PORT: &[u8] = b"\x1b[38;2;0;255;192m";

    // On a terminal, a read can end after text that only looks like a prompt:
    // `up #`, `a >` or `cost $` inside a line, a line that starts with `% `,
    // or a name and a `%` (`cpu%idle`, `/caf%c3%a9`). When the rest of the
    // line is already waiting to be read, that text is not taken for a
    // prompt nor the rest for a typed command, and the line is drawn as in
    // one read.
    #[test]
    fn a_line_cut_after_text_shaped_like_a_prompt_is_drawn_as_in_one_read_while_output_waits() {
        let mut unlike = Vec::new();
        for line in [
            "eth0 is up # peer 192.0.2.1 down\n",
            "a > b via 192.0.2.1 down\n",
            "cost $ 5 to 192.0.2.1 down\n",
            "% Invalid input detected at '^' marker on 192.0.2.1 down\n",
            "cpu%idle 3 on 192.0.2.1 down\n",
            "GET /caf%c3%a9/menu from 192.0.2.1 down\n",
            "GET /caf%C3%A9/menu from 192.0.2.1 down\n",
        ] {
            let whole =
                stream_writes_over_a_pipe("generic", &[line.as_bytes()], &[], true).concat();
            assert!(
                contains_bytes(&whole, &[ADDRESS, b"192.0.2.1"].concat()),
                "one read colors the address: {:?}",
                String::from_utf8_lossy(&whole)
            );
            let cuts =
                cuts_unlike_one_read_while_output_waits("generic", line.as_bytes(), true, true);
            if !cuts.is_empty() {
                unlike.push((line, cuts));
            }
        }
        assert_eq!(unlike, []);
    }

    // A prompt is drawn with its own read when no more output waits, and so
    // is each key typed at it: nothing is held for output that has not come.
    // (Keys typed at a prompt that is not taken for one, such as `2024% `,
    // are drawn by the read loop's echo flush, which needs what was typed.)
    #[test]
    fn a_prompt_and_the_keys_typed_at_it_are_drawn_with_their_own_read_when_no_output_waits() {
        for prompt in [
            b"router#".as_slice(),
            b"router> ",
            b"user@host:~$ ",
            b"% ",
            b"host%",
        ] {
            let reads = [b"ok\r\n".as_slice(), prompt, b"s", b"h", b" 2001:"];
            let writes = stream_writes_over_a_pipe("generic", &reads, &[false; 4], true);
            for (index, read) in reads.iter().enumerate().skip(1) {
                assert_eq!(
                    super::strip_ansi(&writes[index]),
                    *read,
                    "read {index} after {:?}",
                    String::from_utf8_lossy(prompt)
                );
            }
        }
        for interactive in [true, false] {
            for prompt in [
                b"Password:".as_slice(),
                b"Username: ",
                b"2024% ",
                b" --More-- ",
                b"Select 1:",
                b"[2001:db8::1]:",
            ] {
                let writes = stream_writes_over_a_pipe(
                    "generic",
                    &[b"ok\r\n", prompt],
                    &[false],
                    interactive,
                );
                assert_eq!(
                    super::strip_ansi(&writes[1]),
                    prompt,
                    "interactive {interactive}"
                );
            }
        }
    }

    // A prompt read while the keys typed at it already wait to be read is
    // drawn with them, by the read of the first key, as when nothing waits,
    // and the next key is drawn with its own read.
    #[test]
    fn a_prompt_read_while_its_typed_keys_wait_is_drawn_by_the_first_key() {
        for reads in [
            [b"ok\r\n".as_slice(), b"router#", b"s", b"h"],
            [b"ok\r\n", b"user@host:~$ ", b"l", b"s"],
            [b"ok\r\n", b"FGT-LAB-01 ", b"# get system", b" "],
        ] {
            let calm = stream_writes_over_a_pipe("generic", &reads, &[false; 3], true);
            let busy = stream_writes_over_a_pipe("generic", &reads, &[false, true, false], true);
            assert_eq!(busy.concat(), calm.concat());
            assert_eq!(
                super::strip_ansi(&busy[1..=2].concat()),
                [reads[1], reads[2]].concat()
            );
            assert_eq!(busy[3], calm[3]);
            assert_eq!(super::strip_ansi(&busy[3]), reads[3]);
        }
    }

    // Wherever a read cuts these lines, or none does, and whether or not the
    // rest waits (for the last read: whether the closed source reads as
    // waiting), the text written is the text read.
    #[test]
    fn the_text_of_a_line_cut_in_two_reads_never_changes() {
        for (profile, line) in [
            ("generic", b"eth0 is up # peer 192.0.2.1 down\n".as_slice()),
            (
                "generic",
                b"% Invalid input detected at '^' marker on 192.0.2.1 down\n",
            ),
            ("generic", b"GET /caf%C3%A9/menu from 192.0.2.1 down\n"),
            (
                "generic",
                b"nd 2001:db8::1 lladdr 00:00:5e:00:53:01 REACHABLE\n",
            ),
            ("linux-unix", b"listen [2001:db8::1]:443 up\n"),
            (
                "generic",
                b"\x1b[44mR1#\x1b[0m show \x1b[1mint\r\r\nnext output here\r\r\nR1#",
            ),
        ] {
            for interactive in [false, true] {
                for waiting in [false, true] {
                    for cut in 1..=line.len() {
                        let (first, second) = line.split_at(cut);
                        let reads = [first, second];
                        let reads = if second.is_empty() {
                            &reads[..1]
                        } else {
                            &reads[..]
                        };
                        let writes = stream_writes_over_a_pipe(
                            profile,
                            reads,
                            &[waiting, waiting],
                            interactive,
                        );
                        assert_eq!(
                            super::strip_ansi(&writes.concat()),
                            super::strip_ansi(line),
                            "cut {cut}, interactive {interactive}, waiting {waiting}"
                        );
                    }
                }
            }
        }
    }

    // A redraw that comes in two writes, the second already waiting when the
    // first is read (an ambiguous Tab completion's candidates and prompt
    // line, a history recall's backspaces and recalled line): wherever the
    // reads cut it, the text is the same as when nothing waits, and all that
    // is drawn by the end of the last read when nothing waits, the idle
    // flushes included, is drawn by then too.
    #[test]
    fn a_redraw_cut_in_two_reads_is_drawn_by_its_last_read_while_output_waits() {
        for (before, redraw) in [
            (
                b"N9K-LAB-01# show version\r\nok\r\nN9K-LAB-01# sh lo".as_slice(),
                b"\x1b[22D\x1b[J\rN9K-LAB-01# sh lo\r\nlocator-led   logging       login\r\n\x1b[J\rN9K-LAB-01# sh lo"
                    .as_slice(),
            ),
            (
                b"$ vault ",
                b"\x08\x08\x08\x08\x08\x08vault login -method=userpass username=operator",
            ),
        ] {
            for cut in 1..redraw.len() {
                let (first, second) = redraw.split_at(cut);
                let reads = [before, first, second];
                let calm = stream_writes_over_a_pipe("generic", &reads, &[false, false], true);
                let busy = stream_writes_over_a_pipe("generic", &reads, &[false, true], true);
                let drawn = |writes: &[Vec<u8>]| super::strip_ansi(&writes[..reads.len()].concat());
                assert_eq!(
                    super::strip_ansi(&busy.concat()),
                    super::strip_ansi(&calm.concat()),
                    "cut {cut}"
                );
                assert!(
                    drawn(&busy).len() >= drawn(&calm).len(),
                    "cut {cut}: {:?} against {:?}",
                    String::from_utf8_lossy(&drawn(&busy)),
                    String::from_utf8_lossy(&drawn(&calm))
                );
            }
        }
    }

    // A wrapped command's output is read from a terminal, and the wait check
    // must see what waits there. A count of readable bytes does not: on the
    // master side of a macOS terminal it counts the keys on their way to the
    // command, so it reads 0 while output waits.
    #[test]
    fn output_that_waits_on_a_terminal_is_seen_and_typed_keys_are_not() {
        use std::os::fd::AsRawFd;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
            // SAFETY: `fd` is an open descriptor this test owns.
            let flagged =
                unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) };
            assert_eq!(flagged, 0, "FD_CLOEXEC");
        }
        let master = Some(pty.master.as_raw_fd());
        assert!(!super::output_waits(master), "nothing was written yet");

        nix::unistd::write(&pty.slave, b"output").expect("write to the slave");
        assert!(super::output_waits(master), "output waits on the master");
        let mut drained = [0; 64];
        nix::unistd::read(&pty.master, &mut drained).expect("read the output");
        assert!(!super::output_waits(master), "the output was read");

        // Keys on their way to the command are not output that waits. The
        // terminal is raw, so it does not echo them back as output.
        let mut modes = nix::sys::termios::tcgetattr(&pty.slave).expect("tcgetattr");
        nix::sys::termios::cfmakeraw(&mut modes);
        nix::sys::termios::tcsetattr(&pty.slave, nix::sys::termios::SetArg::TCSANOW, &modes)
            .expect("tcsetattr");
        nix::unistd::write(&pty.master, b"key").expect("write to the master");
        assert!(!super::output_waits(master), "typed keys are not output");
    }

    // On macOS a read from a terminal returns at most 1024 bytes, and right
    // after such a full read the rest of a burst is often not queued yet.
    // Only that read waits for more; a shorter or longer read, or a read
    // from a pipe, is asked without waiting.
    #[test]
    fn only_a_full_read_from_a_terminal_waits_for_more_output() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let (pipe_read, pipe_write) = nix::unistd::pipe().expect("pipe");
        for fd in [
            pty.master.as_raw_fd(),
            pty.slave.as_raw_fd(),
            pipe_read.as_raw_fd(),
            pipe_write.as_raw_fd(),
        ] {
            // SAFETY: `fd` is an open descriptor this test owns.
            let flagged =
                unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) };
            assert_eq!(flagged, 0, "FD_CLOEXEC");
        }
        let master = pty.master.as_raw_fd();
        assert_eq!(
            super::wait_after_read(master, 1024),
            Duration::from_millis(2),
            "a full read from a terminal"
        );
        for read in [1, 1023, 1025, 8192] {
            assert_eq!(
                super::wait_after_read(master, read),
                Duration::ZERO,
                "a read of {read} bytes from a terminal"
            );
        }
        assert_eq!(
            super::wait_after_read(pipe_read.as_raw_fd(), 1024),
            Duration::ZERO,
            "a full read from a pipe"
        );

        // The check the stream makes waits after a full read on macOS only,
        // and answers as before.
        let waits = if cfg!(target_os = "macos") {
            Duration::from_millis(2)
        } else {
            Duration::ZERO
        };
        let started = Instant::now();
        assert!(
            !super::output_waits_after(Some(master), 1024),
            "nothing was written yet"
        );
        let waited = started.elapsed();
        assert!(waited >= waits, "a full read waited {waited:?}");
        nix::unistd::write(&pty.slave, b"output").expect("write to the slave");
        assert!(
            super::output_waits_after(Some(master), 1024),
            "after a full read"
        );
        assert!(
            super::output_waits_after(Some(master), 6),
            "after a short read"
        );
        let mut drained = [0; 64];
        nix::unistd::read(&pty.master, &mut drained).expect("read the output");
        let mut modes = nix::sys::termios::tcgetattr(&pty.slave).expect("tcgetattr");
        nix::sys::termios::cfmakeraw(&mut modes);
        nix::sys::termios::tcsetattr(&pty.slave, nix::sys::termios::SetArg::TCSANOW, &modes)
            .expect("tcsetattr");
        nix::unistd::write(&pty.master, b"key").expect("write to the master");
        assert!(
            !super::output_waits_after(Some(master), 1024),
            "typed keys are not output"
        );
    }

    // Output written while the check waits is seen as waiting, a wait with
    // nothing written ends at its bound, and typed keys are not output.
    #[test]
    fn output_written_during_the_wait_is_seen_and_typed_keys_are_not() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};

        let pty = nix::pty::openpty(None, None).expect("openpty");
        for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
            // SAFETY: `fd` is an open descriptor this test owns.
            let flagged =
                unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) };
            assert_eq!(flagged, 0, "FD_CLOEXEC");
        }
        let mut modes = nix::sys::termios::tcgetattr(&pty.slave).expect("tcgetattr");
        nix::sys::termios::cfmakeraw(&mut modes);
        nix::sys::termios::tcsetattr(&pty.slave, nix::sys::termios::SetArg::TCSANOW, &modes)
            .expect("tcsetattr");
        let master = Some(pty.master.as_raw_fd());

        let started = Instant::now();
        assert!(
            !super::output_waits_within(master, Duration::from_millis(50)),
            "nothing was written"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "the wait ended after {:?}",
            started.elapsed()
        );

        std::thread::scope(|scope| {
            let started = Instant::now();
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                nix::unistd::write(&pty.slave, b"output").expect("write to the slave");
            });
            assert!(
                super::output_waits_within(master, Duration::from_secs(30)),
                "output written during the wait"
            );
            assert!(
                started.elapsed() >= Duration::from_millis(100),
                "seen after {:?}, before it was written",
                started.elapsed()
            );
        });
        let mut drained = [0; 64];
        nix::unistd::read(&pty.master, &mut drained).expect("read the output");

        nix::unistd::write(&pty.master, b"key").expect("write to the master");
        assert!(
            !super::output_waits_within(master, Duration::from_millis(50)),
            "typed keys are not output"
        );
        assert!(
            !super::output_waits_within(None, Duration::from_secs(30)),
            "no descriptor"
        );
    }

    // A signal that interrupts the wait does not end it: the check answers
    // as if no signal had come, within the same bound.
    #[test]
    fn a_signal_during_the_wait_changes_neither_the_answer_nor_the_bound() {
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
        use std::os::fd::AsRawFd;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        static DELIVERED: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn count(_: nix::libc::c_int) {
            DELIVERED.fetch_add(1, Ordering::SeqCst);
        }
        // No other test uses SIGURG, and the handler stays: it is never set
        // back while a signal may be on its way. Without SA_RESTART an
        // interrupted poll fails with EINTR.
        let action = SigAction::new(
            SigHandler::Handler(count),
            SaFlags::empty(),
            SigSet::empty(),
        );
        // SAFETY: the handler only adds to an atomic counter.
        unsafe { sigaction(Signal::SIGURG, &action) }.expect("sigaction");

        let pty = nix::pty::openpty(None, None).expect("openpty");
        for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
            // SAFETY: `fd` is an open descriptor this test owns.
            let flagged =
                unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) };
            assert_eq!(flagged, 0, "FD_CLOEXEC");
        }
        let master = Some(pty.master.as_raw_fd());
        let interrupt = |waiter: nix::libc::pthread_t| {
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(10));
                // SAFETY: `waiter` is a thread of this scope, not yet joined.
                unsafe { nix::libc::pthread_kill(waiter, nix::libc::SIGURG) };
            }
        };

        std::thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            let waiter = scope.spawn(move || {
                // SAFETY: `pthread_self` has no preconditions.
                sender
                    .send(unsafe { nix::libc::pthread_self() })
                    .expect("send");
                let started = Instant::now();
                let waits = super::output_waits_within(master, Duration::from_millis(300));
                (waits, started.elapsed())
            });
            interrupt(receiver.recv().expect("waiting thread"));
            let (waits, waited) = waiter.join().expect("join");
            assert!(!waits, "nothing was written");
            assert!(
                waited >= Duration::from_millis(300),
                "the wait ended after {waited:?}"
            );
        });
        assert!(DELIVERED.load(Ordering::SeqCst) > 0, "no signal came");

        std::thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            let waiter = scope.spawn(move || {
                // SAFETY: `pthread_self` has no preconditions.
                sender
                    .send(unsafe { nix::libc::pthread_self() })
                    .expect("send");
                super::output_waits_within(master, Duration::from_secs(30))
            });
            interrupt(receiver.recv().expect("waiting thread"));
            nix::unistd::write(&pty.slave, b"output").expect("write to the slave");
            assert!(
                waiter.join().expect("join"),
                "output written after the signals"
            );
        });
    }

    // The read loop makes that check after its first read and after each
    // later one, with the size of that read: on macOS a full read from a
    // terminal waits before the next read is asked for. Only a lower bound
    // is checked, so a busy machine cannot fail it.
    #[test]
    fn the_read_loop_waits_after_a_full_read_from_a_terminal() {
        use std::cell::RefCell;
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::rc::Rc;
        use std::time::{Duration, Instant};

        struct TimedReads(Vec<Vec<u8>>, Rc<RefCell<Vec<Instant>>>);
        impl Read for TimedReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1.borrow_mut().push(Instant::now());
                if self.0.is_empty() {
                    return Ok(0);
                }
                let read = self.0.remove(0);
                buf[..read.len()].copy_from_slice(&read);
                Ok(read.len())
            }
        }
        struct Discard;
        impl Write for Discard {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // The time from read call `at` to the next one, over a terminal that
        // nothing writes to, for reads of `sizes` bytes.
        let gap_after = |sizes: &[usize], at: usize| {
            let config = tempfile::NamedTempFile::new().expect("temp config");
            std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
            let options = crate::cli::args::Options {
                profiles: vec!["generic".to_string()],
                no_auto_detect: true,
                no_dynamic_profile: true,
                force_rgb: true,
                config: Some(config.path().to_path_buf()),
                ..Default::default()
            };
            let pty = nix::pty::openpty(None, None).expect("openpty");
            for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
                // SAFETY: `fd` is an open descriptor this test owns.
                let flagged =
                    unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) };
                assert_eq!(flagged, 0, "FD_CLOEXEC");
            }
            let input = super::InputSource {
                interactive: false,
                pty_fd: None,
                idle_fd: Some(pty.master.as_raw_fd()),
                recent_input: None,
                terminal: None,
                holdback: Some(std::sync::Arc::new(|| false)),
            };
            let text = b"eth0 is up # peer 192.0.2.1 down\r\n".repeat(64);
            let mut reads = Vec::new();
            let mut start = 0;
            for size in sizes {
                reads.push(text[start..start + size].to_vec());
                start += size;
            }
            let calls = Rc::new(RefCell::new(Vec::new()));
            let trace = super::IoTrace::open(None).expect("no-op trace");
            let prepared = super::prepare_session(&options, false).expect("session prepares");
            super::highlight_stream(
                TimedReads(reads, calls.clone()),
                &mut Discard,
                prepared,
                input,
                None,
                trace,
                None,
            )
            .expect("highlight_stream succeeds");
            let calls = calls.borrow();
            calls[at + 1] - calls[at]
        };
        let waits = if cfg!(target_os = "macos") {
            Duration::from_millis(2)
        } else {
            Duration::ZERO
        };
        let first = gap_after(&[1024, 100], 0);
        assert!(first >= waits, "after a full first read: {first:?}");
        let later = gap_after(&[100, 1024, 100], 1);
        assert!(later >= waits, "after a full later read: {later:?}");
    }

    // A source that reads as waiting when it is only closed (a pipe on macOS)
    // holds a line that looks like a prompt and a command for a read that
    // ends the input, and the line is drawn at the end of input as it is
    // drawn when nothing waits. The command holds an address, drawn plain in
    // a typed command and colored in output, so the line drawn there as
    // output would differ; the same line ended as output shows that the
    // address is colored there at all. On macOS the test sees the hold:
    // nothing is written once the line is read, and the end of input draws
    // it. On Linux a closed empty pipe reports a hangup without POLLIN, so
    // it does not read as waiting and nothing is held: both runs draw the
    // line at once, and the test sees only that they agree, that the text
    // is kept, and how the address is drawn. A defect in the hold or in its
    // release at the end of input cannot fail it there.
    #[test]
    fn a_line_held_for_a_closed_source_is_drawn_at_the_end_of_input() {
        let reads = [b"ok\r\n".as_slice(), b"router# ping 192.0.2.1"];
        let as_output = stream_writes_over_a_pipe(
            "generic",
            &[b"ok\r\n", b"router# ping 192.0.2.1\r\n"],
            &[false, false],
            true,
        );
        assert!(
            contains_bytes(&as_output.concat(), ADDRESS),
            "the address is colored in an output line: {:?}",
            String::from_utf8_lossy(&as_output.concat())
        );
        let not_waiting = stream_writes_over_a_pipe("generic", &reads, &[false, false], true);
        assert!(
            !contains_bytes(&not_waiting.concat(), ADDRESS),
            "the typed address is drawn plain: {:?}",
            String::from_utf8_lossy(&not_waiting.concat())
        );
        let writes = stream_writes_over_a_pipe("generic", &reads, &[false, true], true);
        assert_eq!(writes.concat(), not_waiting.concat());
        assert_eq!(super::strip_ansi(&writes.concat()), reads.concat());
        #[cfg(target_os = "macos")]
        assert_eq!(
            (writes[1].as_slice(), writes[2].as_slice()),
            (b"".as_slice(), not_waiting[1].as_slice())
        );
    }

    // What is held for output that waits is bounded: a line that still looks
    // like a prompt and a typed command after 512 bytes is drawn as before,
    // and what is held is drawn at the end of input.
    #[test]
    fn a_line_held_while_output_waits_is_bounded_and_drawn_at_the_end() {
        let long = [b"a # ".as_slice(), &[b'b'; 600]].concat();
        let writes = stream_writes_over_a_pipe("generic", &[&long, b"c"], &[true], true);
        assert_eq!(super::strip_ansi(&writes[0]), long);
        let writes = stream_writes_over_a_pipe("generic", &[b"a # b", b"c"], &[true], true);
        assert_eq!(super::strip_ansi(&writes.concat()), b"a # bc");
    }

    // A read can end inside the first write after a prompt, before the write
    // moves back over the line (zsh drawing a recalled command, then going
    // back to its start). When the rest already waits, the read is held for
    // it and the two are drawn as one read, which keeps the program's colors.
    #[test]
    fn a_redraw_cut_after_a_prompt_is_drawn_as_in_one_read_while_output_waits() {
        for (cut, rest) in [
            (
                b"\x1b[32ms".as_slice(),
                b"sh\x1b[39m user@host.example.net\x1b[24D".as_slice(),
            ),
            (b"\x1b[90mb", b"b\x1b[2D"),
        ] {
            let whole = [cut, rest].concat();
            let one_read =
                stream_writes_over_a_pipe("generic", &[b"% ", &whole], &[false], true).concat();
            let writes =
                stream_writes_over_a_pipe("generic", &[b"% ", cut, rest], &[false, true], true);
            assert_eq!(
                (writes[1].as_slice(), writes.concat()),
                (b"".as_slice(), one_read),
                "{:?}",
                String::from_utf8_lossy(&whole)
            );
        }
    }

    // The read loop carries a control cut off at the end of a read into the
    // next read, so a read cut inside a color control reaches the hold
    // without it. Whether the control starts the write after the prompt or
    // comes after gray text the color removal would act on, the read up to
    // any cut inside it writes nothing while the rest waits, and the reads
    // are drawn as the write in one read.
    #[test]
    fn a_read_cut_inside_a_color_control_is_held_while_output_waits() {
        for control in [
            b"\x1b[32m".as_slice(),
            b"\x1b[38;5;196m",
            b"\x1b[38;2;1;2;3m",
        ] {
            for before in [b"".as_slice(), b"\x1b[90mab"] {
                let write = [before, control, b"cd\x1b[39m\x1b[4D"].concat();
                let one_read =
                    stream_writes_over_a_pipe("generic", &[b"% ", &write], &[false], true).concat();
                for cut in before.len() + 1..before.len() + control.len() {
                    let (first, rest) = write.split_at(cut);
                    let writes = stream_writes_over_a_pipe(
                        "generic",
                        &[b"% ", first, rest],
                        &[false, true],
                        true,
                    );
                    assert_eq!(
                        (writes[1].as_slice(), writes.concat()),
                        (b"".as_slice(), one_read.clone()),
                        "cut after {:?}",
                        String::from_utf8_lossy(first)
                    );
                }
            }
        }
    }

    // A read held for the output after it, when that output is only the end
    // of input (a closed pipe reads as waiting on macOS), is drawn at the end
    // of input as it is drawn when nothing waits.
    #[test]
    fn a_read_held_for_the_output_after_it_is_drawn_at_the_end_of_input() {
        let reads = [b"% ".as_slice(), b"\x1b[32ms"];
        let not_waiting = stream_writes_over_a_pipe("generic", &reads, &[false, false], true);
        let writes = stream_writes_over_a_pipe("generic", &reads, &[false, true], true);
        assert_eq!(writes.concat(), not_waiting.concat());
        assert_eq!(super::strip_ansi(&writes.concat()), b"% s");
        #[cfg(target_os = "macos")]
        assert_eq!(
            (writes[1].as_slice(), writes[2].as_slice()),
            (b"".as_slice(), b"\x1b[39ms".as_slice())
        );
    }

    // A read held for the output after it is drawn by the holdback when the
    // source reads as quiet before the read loop reads that output, as it is
    // drawn when nothing waits.
    #[test]
    fn a_read_held_for_the_output_after_it_is_drawn_by_the_holdback() {
        let reads = [
            b"% ".as_slice(),
            b"\x1b[32ms",
            b"sh\x1b[39m user@host.example.net\x1b[24D",
        ];
        let held = stream_writes_over_a_pipe_quiet("generic", &reads, &[false, true], true, false);
        assert_eq!(held[1], b"");
        let not_waiting =
            stream_writes_over_a_pipe_quiet("generic", &reads, &[false, false], true, true);
        let drained =
            stream_writes_over_a_pipe_quiet("generic", &reads, &[false, true], true, true);
        assert_eq!(drained, not_waiting);
        assert_eq!(super::strip_ansi(&drained[1]), b"s");
    }

    // A prompt and a typed command in one read, held for the output after
    // them (the hold of at most 512 bytes) when that output is only the end
    // of input (a closed pipe reads as waiting on macOS), are drawn at the
    // end of input as they are drawn when nothing waits.
    #[test]
    fn a_prompt_and_command_held_for_the_output_after_them_are_drawn_at_the_end_of_input() {
        let reads = [b"router# \x1b[31mshow".as_slice()];
        let not_waiting = stream_writes_over_a_pipe("generic", &reads, &[false], true);
        assert_eq!(not_waiting.concat(), b"router# \x1b[39mshow");
        let writes = stream_writes_over_a_pipe("generic", &reads, &[true], true);
        assert_eq!(writes.concat(), not_waiting.concat());
        #[cfg(target_os = "macos")]
        assert_eq!(
            (writes[0].as_slice(), writes[1].as_slice()),
            (b"".as_slice(), b"router# \x1b[39mshow".as_slice())
        );
    }

    // A prompt and a typed command in one read, held for the output after
    // them, are drawn by the holdback when the source reads as quiet before
    // the read loop reads that output, as they are drawn when nothing waits.
    #[test]
    fn a_prompt_and_command_held_for_the_output_after_them_are_drawn_by_the_holdback() {
        let reads = [b"router# \x1b[31mshow".as_slice(), b"\x08 \x08\x1b[31mx"];
        let held = stream_writes_over_a_pipe_quiet("generic", &reads, &[true], true, false);
        assert_eq!(held[0], b"");
        let not_waiting = stream_writes_over_a_pipe_quiet("generic", &reads, &[false], true, true);
        let drained = stream_writes_over_a_pipe_quiet("generic", &reads, &[true], true, true);
        assert_eq!(drained, not_waiting);
        assert_eq!(drained[0], b"router# \x1b[39mshow");
    }

    // A read can end right after the first colon of an address. When the
    // rest is already waiting to be read, the address is held for it and
    // colored whole, to a file as on a terminal.
    #[test]
    fn an_address_cut_after_its_first_colon_is_colored_whole_while_output_waits() {
        let line = b"nd 2001:db8::1 lladdr 00:00:5e:00:53:01 REACHABLE\n";
        let mut unlike = Vec::new();
        for interactive in [false, true] {
            let whole = stream_writes_over_a_pipe("generic", &[line], &[], interactive).concat();
            assert!(
                contains_bytes(&whole, &[ADDRESS, b"2001:db8::1"].concat())
                    && contains_bytes(&whole, &[MAC, b"00:00:5e:00:53:01"].concat()),
                "one read colors both addresses: {:?}",
                String::from_utf8_lossy(&whole)
            );
            unlike.push((
                interactive,
                cuts_unlike_one_read_while_output_waits("generic", line, interactive, true),
            ));
        }
        assert_eq!(unlike, [(false, vec![]), (true, vec![])]);
    }

    // A port after a bracketed address is matched with the brackets and the
    // address, so while more output waits they are held with it: a read that
    // ends anywhere from the `[` to the port, such as after `[2001:db8::1]:4`,
    // draws the port in its color with the next read. When no output waits,
    // what arrived is drawn as before (from `[` up to the end of the port,
    // the port stays plain), so a file reads as before.
    #[test]
    fn a_bracketed_address_and_its_port_are_colored_as_in_one_read() {
        let line = b"listen [2001:db8::1]:443 up\n";
        let mut unlike = Vec::new();
        for interactive in [false, true] {
            let whole = stream_writes_over_a_pipe("linux-unix", &[line], &[], interactive).concat();
            assert!(
                contains_bytes(&whole, &[PORT, b":443"].concat()),
                "one read colors the port: {:?}",
                String::from_utf8_lossy(&whole)
            );
            for waiting in [true, false] {
                unlike.push((
                    interactive,
                    waiting,
                    cuts_unlike_one_read_while_output_waits(
                        "linux-unix",
                        line,
                        interactive,
                        waiting,
                    ),
                ));
            }
        }
        let drawn_at_once: Vec<usize> =
            (b"listen [".len()..=b"listen [2001:db8::1]:443".len()).collect();
        assert_eq!(
            unlike,
            [
                (false, true, vec![]),
                (false, false, drawn_at_once.clone()),
                (true, true, vec![]),
                (true, false, drawn_at_once),
            ]
        );

        // A `[` glued to a word is not held: the port rule looks at what
        // stands before the `[`, and one read leaves these ports plain.
        for glued in [
            &b"Dec  7 10:00:01 mx postfix/smtpd[4242]: connect from unknown[192.0.2.9]:51000 up\n"
                [..],
            b"x[2001:db8::1]:443 up\n",
        ] {
            for interactive in [false, true] {
                let whole =
                    stream_writes_over_a_pipe("linux-unix", &[glued], &[], interactive).concat();
                assert!(
                    !contains_bytes(&whole, PORT),
                    "one read leaves the port plain: {:?}",
                    String::from_utf8_lossy(&whole)
                );
                assert_eq!(
                    cuts_unlike_one_read_while_output_waits("linux-unix", glued, interactive, true),
                    Vec::<usize>::new(),
                    "{:?}, interactive {interactive}",
                    String::from_utf8_lossy(glued)
                );
            }
        }
    }

    const BAD: &[u8] = b"\x1b[1;38;2;255;0;0m";
    const BAD_INTERACTIVE: &[u8] = b"\x1b[38;2;255;0;0m";
    const GOOD: &[u8] = b"\x1b[38;2;0;255;0m";

    // A `not` that is matched without the word after it is drawn in the
    // bad-state color in the write that draws it, not later: the color is
    // part of the read's own output, and nothing is held back for it.
    #[test]
    fn negation_without_its_next_word_is_drawn_red_with_its_own_read() {
        for (reads, expected) in [
            (
                [b"status not ".as_slice(), b"connected\n"].as_slice(),
                vec![
                    [b"status ", BAD, b"not \x1b[0m"].concat(),
                    [GOOD, b"connected\x1b[0m\n"].concat(),
                    Vec::new(),
                ],
            ),
            // The next word reaches the end of the read and is held back.
            (
                &[b"file not found", b"\n"],
                vec![
                    [b"file ", BAD, b"not \x1b[0m"].concat(),
                    b"found\n".to_vec(),
                    Vec::new(),
                ],
            ),
            (
                &[b"file not found"],
                vec![[b"file ", BAD, b"not \x1b[0m"].concat(), b"found".to_vec()],
            ),
            (
                &[b"file not found\n"],
                vec![b"file not found\n".to_vec(), Vec::new()],
            ),
        ] {
            assert_eq!(
                generic_stream_writes(reads, false),
                expected,
                "filter stream, {reads:02x?}"
            );
        }

        for (reads, expected) in [
            (
                [b"status not ".as_slice(), b"connected\n"].as_slice(),
                vec![
                    [b"status ", BAD_INTERACTIVE, b"not "].concat(),
                    [GOOD, b"connected\n"].concat(),
                    b"\x1b[39m".to_vec(),
                ],
            ),
            (
                &[b"file not ", b"found\n"],
                vec![
                    [b"file ", BAD_INTERACTIVE, b"not "].concat(),
                    b"\x1b[39mfound\n".to_vec(),
                    Vec::new(),
                ],
            ),
        ] {
            assert_eq!(
                generic_stream_writes(reads, true),
                expected,
                "interactive stream, {reads:02x?}"
            );
        }
    }

    // A read that ends inside a control ends the matched text before the
    // control, so a `not` right in front of it is matched without the word
    // that follows the control.
    #[test]
    fn negation_before_a_control_cut_by_the_read_is_drawn_red() {
        assert_eq!(
            generic_stream_writes(&[b"x not \x1b[3", b"4mfound.\x1b[0m\n"], false),
            [
                [b"x ".as_slice(), BAD, b"not \x1b[0m"].concat(),
                b"\x1b[34mfound.\x1b[0m\n".to_vec(),
                Vec::new(),
            ]
        );
        assert_eq!(
            generic_stream_writes(&[b"x not \x1b[34mfound.\x1b[0m\n"], false),
            [b"x not \x1b[34mfound.\x1b[0m\n".to_vec(), Vec::new()]
        );
    }

    // A word at the end of a read is held back for the rest of it while it
    // is at most 512 bytes long. `not` and its hyphens are such a word: at
    // 512 bytes they wait and are matched with the word that follows, and at
    // 513 they are drawn at once, matched alone.
    #[test]
    fn negation_longer_than_the_held_word_limit_is_matched_alone() {
        let held = [b"x not".as_slice(), &[b'-'; 509]].concat();
        assert_eq!(
            generic_stream_writes(&[&held, b"connected\n"], false),
            [
                b"x ".to_vec(),
                [BAD, &held[2..], b"connected\x1b[0m\n"].concat(),
                Vec::new(),
            ]
        );

        let drawn = [b"x not".as_slice(), &[b'-'; 510]].concat();
        assert_eq!(
            generic_stream_writes(&[&drawn, b"connected\n"], false),
            [
                [b"x ".as_slice(), BAD, &drawn[2..], b"\x1b[0m"].concat(),
                [GOOD, b"connected\x1b[0m\n"].concat(),
                Vec::new(),
            ]
        );
    }

    // zsh redraws a pasted command of several lines one row at a time, each
    // in inverse and each followed by an erase and a line end. A row is
    // matched on its own like any line on a terminal, so a row that ends in
    // `not-` is drawn in the bad-state color, as a row that ends in `down`
    // is. The rows are written the way zsh was seen to write a three-line
    // paste; only the word that ends the middle row varies.
    #[test]
    fn negation_at_the_end_of_a_row_of_a_pasted_command_is_drawn_red() {
        let prompt = b"\r\x1b[0m\x1b[27m\x1b[24m\x1b[Jdesk% \x1b[K\x1b[?2004h".as_slice();
        for word in [b"not-".as_slice(), b"not ", b"down"] {
            let redraw = [
                b"\x1b[7m: x\x1b[27m\r\r\n\x1b[7m: ".as_slice(),
                word,
                b"\x1b[27m\x1b[K\r\r\n\x1b[7m: z\x1b[27m\x1b[K",
            ]
            .concat();
            assert_eq!(
                generic_stream_writes(&[prompt, &redraw], true),
                [
                    prompt.to_vec(),
                    [
                        b"\x1b[7m: x\x1b[27m\r\r\n\x1b[7m: ".as_slice(),
                        BAD_INTERACTIVE,
                        word,
                        b"\x1b[27m",
                        BAD_INTERACTIVE,
                        b"\x1b[K",
                        BAD_INTERACTIVE,
                        b"\r\r\n\x1b[7m",
                        BAD_INTERACTIVE,
                        b"\x1b[39m: z\x1b[27m\x1b[K",
                    ]
                    .concat(),
                    Vec::new(),
                ],
                "{word:02x?}"
            );
        }
    }

    #[test]
    fn dynamic_reload_requires_buildable_retained_profiles() {
        let mut current_store = crate::profiles::ProfileStore::builtin();
        current_store.insert_profile("custom".to_string(), Vec::new(), Vec::new(), Vec::new());
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session =
            super::HighlightSession::new(&options, current_store, true, vec!["custom".to_string()])
                .expect("current custom profile builds");

        let rule = crate::config::PrismConfig::from_chromaterm_yaml(
            "rules:\n  - description: bounded\n    regex: bounded\n    color: f#ffffff\n",
        )
        .expect("test rule parses")
        .rules
        .pop()
        .expect("test rule exists");
        let mut next_store = crate::profiles::ProfileStore::builtin();
        next_store.insert_profile("custom".to_string(), Vec::new(), Vec::new(), Vec::new());
        next_store.insert_profile(
            "generic".to_string(),
            Vec::new(),
            Vec::new(),
            vec![rule; 513],
        );
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();

        assert!(
            session
                .reload_with_store(
                    &mut writer,
                    &trace,
                    next_store,
                    &[vec!["generic".to_string()]],
                )
                .is_err(),
            "a dynamic reload must reject an unusable retained frame"
        );
        assert_eq!(session.profile_names(), ["custom".to_string()]);
        assert!(
            session
                .profile_store()
                .profile("generic")
                .is_some_and(|profile| profile.rules.len() < 513),
            "the previous store remains installed after rejection"
        );
    }

    #[test]
    fn reload_rebuilds_from_disk_and_keeps_last_good_rules_on_failure() {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        let write_config = |color: &str| {
            std::fs::write(
                config.path(),
                format!(
                    "rules:\n  - description: reload token\n    regex: reload-token\n    color: {color}\n"
                ),
            )
            .expect("config writes");
        };
        write_config("f#ff0000");

        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            force_rgb: true,
            ..crate::cli::args::Options::default()
        };
        let mut session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let chunk = crate::highlight::AnsiChunk::from_slice(b"reload-token\n");
        let mut rendered = Vec::new();
        session
            .push(&mut rendered, &trace, &chunk)
            .expect("initial render succeeds");
        assert!(
            rendered
                .windows(b"\x1b[38;2;255;0;0mreload-token".len())
                .any(|window| window == b"\x1b[38;2;255;0;0mreload-token")
        );

        write_config("f#0000ff");
        session.slow_rule_warned = true;
        session.reported_rule_errors.insert(0);
        session
            .reload_with_store(
                &mut rendered,
                &trace,
                crate::profiles::ProfileStore::builtin(),
                &[],
            )
            .expect("valid reload succeeds");
        assert!(
            !session.slow_rule_warned && session.reported_rule_errors.is_empty(),
            "new generation may emit a fresh warning"
        );
        rendered.clear();
        session
            .push(&mut rendered, &trace, &chunk)
            .expect("reloaded render succeeds");
        assert!(
            rendered
                .windows(b"\x1b[38;2;0;0;255mreload-token".len())
                .any(|window| window == b"\x1b[38;2;0;0;255mreload-token")
        );

        std::fs::write(config.path(), "rules: [").expect("invalid config writes");
        assert!(
            session
                .reload_with_store(
                    &mut rendered,
                    &trace,
                    crate::profiles::ProfileStore::builtin(),
                    &[],
                )
                .is_err()
        );
        rendered.clear();
        session
            .push(&mut rendered, &trace, &chunk)
            .expect("last good rules remain usable");
        assert!(
            rendered
                .windows(b"\x1b[38;2;0;0;255mreload-token".len())
                .any(|window| window == b"\x1b[38;2;0;0;255mreload-token")
        );
    }

    // In --strip-ansi mode an escape split across reads must be reassembled
    // before stripping, so its parameter/final bytes do not leak into the
    // visible output as literal text.
    #[test]
    fn strip_mode_carries_split_escape_across_reads() {
        let mut carry = super::ChunkFilterState::default();
        let first = super::prepare_chunk(b"hello\x1b[3", true, false, &mut carry);
        let second = super::prepare_chunk(b"1m world", true, false, &mut carry);
        let mut visible = first.bytes().to_vec();
        visible.extend_from_slice(second.bytes());
        assert_eq!(
            visible,
            b"hello world",
            "split escape tail leaked into stripped output: {:?}",
            String::from_utf8_lossy(&visible)
        );
    }

    #[test]
    fn strip_mode_drops_oversized_incomplete_escape_carry() {
        let mut carry = super::ChunkFilterState::default();
        let mut input = b"\x1b[".to_vec();
        input.extend(std::iter::repeat_n(
            b'1',
            crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES + 1,
        ));

        let chunk = super::prepare_chunk(&input, true, false, &mut carry);

        assert!(
            chunk.bytes().is_empty(),
            "oversized incomplete escape should be stripped as control data"
        );
        assert!(
            carry.carry.is_empty(),
            "oversized incomplete escape carry must not grow without bound"
        );
    }

    // --sanitize: a string escape split across reads must be reassembled and
    // dropped whole, so neither its payload nor its tail leaks to the terminal.
    #[test]
    fn sanitize_mode_drops_split_string_escape_across_reads() {
        let mut carry = super::ChunkFilterState::default();
        let first = super::prepare_chunk(b"safe\x1b]52;c;", false, true, &mut carry);
        let second = super::prepare_chunk(b"aGVsbG8=\x07 after", false, true, &mut carry);
        let mut visible = first.bytes().to_vec();
        visible.extend_from_slice(second.bytes());
        assert_eq!(
            visible,
            b"safe after",
            "split OSC 52 leaked into sanitized output: {:?}",
            String::from_utf8_lossy(&visible)
        );
    }

    // A terminal executes the NUL and stays in the escape state, so the `]`
    // in the next read still opens an OSC.
    #[test]
    fn sanitize_mode_drops_string_escape_split_after_escape_state_controls() {
        let mut carry = super::ChunkFilterState::default();
        let first = super::prepare_chunk(b"ok\x1b\x00", false, true, &mut carry);
        let second = super::prepare_chunk(b"]52;c;U0VDUkVU\x07done", false, true, &mut carry);
        let mut visible = first.bytes().to_vec();
        visible.extend_from_slice(second.bytes());
        assert_eq!(visible, b"okdone");

        let mut carry = super::ChunkFilterState::default();
        let mut first = b"ok\x1b".to_vec();
        first.extend(std::iter::repeat_n(0, 2000));
        let mut visible = super::prepare_chunk(&first, false, true, &mut carry)
            .bytes()
            .to_vec();
        visible.extend_from_slice(
            super::prepare_chunk(b"]52;c;U0VDUkVU\x07done", false, true, &mut carry).bytes(),
        );
        assert!(!visible.contains(&0x1b), "open ESC reached the output");
    }

    #[test]
    fn filtered_modes_do_not_carry_a_line_ending_after_a_single_shift() {
        for (strip_existing_ansi, sanitize, input, expected) in [
            (
                false,
                false,
                b"last\x1bN\r\n".as_slice(),
                b"last\x1bN\r\n".as_slice(),
            ),
            (
                false,
                true,
                b"last\x1bN\r\n".as_slice(),
                b"last\x1bN\r\n".as_slice(),
            ),
            (
                false,
                true,
                b"last\x8e\n".as_slice(),
                b"last\x8e\n".as_slice(),
            ),
            (
                true,
                false,
                b"last\x1bO\r\n".as_slice(),
                b"last\r\n".as_slice(),
            ),
        ] {
            let mut state = super::ChunkFilterState::default();
            let prepared = super::prepare_chunk(input, strip_existing_ansi, sanitize, &mut state);
            assert_eq!(prepared.bytes(), expected);
            assert!(state.carry.is_empty(), "carried {:02x?}", state.carry);
        }
    }

    // The terminal ends a string control at an ESC that does not start ST, so
    // a split OSC must not swallow the control or the text after it.
    #[test]
    fn filtered_modes_end_split_string_escapes_at_the_next_escape() {
        for (strip_existing_ansi, sanitize, expected) in [
            (false, false, b"x\x1b]0;t\x1b[0m hello".as_slice()),
            (false, true, b"x\x1b[0m hello".as_slice()),
            (true, false, b"x hello".as_slice()),
        ] {
            let mut state = super::ChunkFilterState::default();
            let mut output =
                super::prepare_chunk(b"x\x1b]0;t", strip_existing_ansi, sanitize, &mut state)
                    .bytes()
                    .to_vec();
            output.extend_from_slice(
                super::prepare_chunk(b"\x1b[0m hello", strip_existing_ansi, sanitize, &mut state)
                    .bytes(),
            );
            assert_eq!(output, expected);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum ChunkPipeline {
        Library,
        Preserve,
        Sanitize,
        Strip,
    }

    /// Runs `chunks` through the library highlighter alone, or through the
    /// per-read filter and highlighter the way `highlight_stream` does.
    fn run_chunk_pipeline(chunks: &[&[u8]], pipeline: ChunkPipeline) -> Vec<u8> {
        let mut streaming = crate::highlight::StreamingHighlighter::new(sample_highlighter());
        let mut output = Vec::new();
        let (strip_existing_ansi, sanitize) = match pipeline {
            ChunkPipeline::Library => {
                for chunk in chunks {
                    output.extend(streaming.push(chunk));
                }
                output.extend(streaming.finish());
                return output;
            }
            ChunkPipeline::Preserve => (false, false),
            ChunkPipeline::Sanitize => (false, true),
            ChunkPipeline::Strip => (true, false),
        };
        let mut state = super::ChunkFilterState::default();
        for chunk in chunks {
            let prepared = super::prepare_chunk(chunk, strip_existing_ansi, sanitize, &mut state);
            output.extend(streaming.push_chunk(&prepared));
        }
        // Mirrors the end of `highlight_stream`.
        if !state.carry.is_empty() {
            let trailing = if super::is_incomplete_utf8_prefix(&state.carry) {
                std::mem::take(&mut state.carry)
            } else if strip_existing_ansi {
                super::strip_ansi(&state.carry)
            } else if sanitize {
                super::strip_string_escapes(&state.carry)
            } else {
                std::mem::take(&mut state.carry)
            };
            output.extend(streaming.push_chunk(&super::AnsiChunk::new(trailing)));
        }
        output.extend(streaming.finish());
        output
    }

    /// What the read loop of `highlight_stream` does next in the pass oracle.
    #[derive(Clone, Debug)]
    enum OracleStep {
        /// A read, and whether the source has more output waiting after it.
        Read(Vec<u8>, bool),
        EchoFlush,
        OverlayClose,
        HeldTailFlush,
        HighlighterSwitch,
    }

    /// Runs `steps` through the per-read filter and the highlighter the way
    /// `highlight_stream` does, and returns each write the highlighter makes,
    /// the end of input included, with the step that made it.
    fn oracle_writes(
        (strip_existing_ansi, sanitize): (bool, bool),
        interactive: bool,
        highlighters: [&crate::highlight::Highlighter; 2],
        steps: &[OracleStep],
    ) -> Vec<(&'static str, Vec<u8>)> {
        let highlighter = highlighters[0].clone();
        let mut streaming = if interactive {
            crate::highlight::StreamingHighlighter::new_interactive(highlighter)
        } else {
            crate::highlight::StreamingHighlighter::new(highlighter)
        };
        let mut state = super::ChunkFilterState::default();
        let mut writes = Vec::new();
        let mut switched = false;
        for step in steps {
            match step {
                OracleStep::Read(read, waits) => {
                    let chunk =
                        super::prepare_chunk(read, strip_existing_ansi, sanitize, &mut state);
                    streaming.set_read_ends_mid_sequence(!state.carry.is_empty());
                    if streaming.wants_terminal_size(&chunk) {
                        streaming.set_terminal_size(24, 80);
                    }
                    streaming.set_output_waits(*waits);
                    writes.push(("read", streaming.push_chunk(&chunk)));
                }
                OracleStep::EchoFlush => {
                    writes.push(("echo flush", streaming.flush_buffered_echo()))
                }
                OracleStep::OverlayClose => {
                    writes.push(("overlay close", streaming.close_interactive_overlay()));
                }
                OracleStep::HeldTailFlush => {
                    if streaming.holds_tail() {
                        writes.push(("held-tail flush", streaming.flush_held_tail()));
                    }
                }
                OracleStep::HighlighterSwitch => {
                    switched = !switched;
                    streaming.replace_highlighter(highlighters[usize::from(switched)].clone());
                }
            }
        }
        // Mirrors the end of `highlight_stream`.
        if !state.carry.is_empty() {
            let trailing = if super::is_incomplete_utf8_prefix(&state.carry) {
                std::mem::take(&mut state.carry)
            } else if strip_existing_ansi {
                super::strip_ansi(&state.carry)
            } else {
                super::strip_string_escapes(&state.carry)
            };
            writes.push((
                "carry at the end",
                streaming.push_chunk(&super::AnsiChunk::new(trailing)),
            ));
        }
        writes.push(("finish", streaming.finish()));
        writes
    }

    /// No rules, or rules that color a continuation byte on its own, whole
    /// characters of two and three bytes, and words.
    fn oracle_highlighter(rules: bool) -> crate::highlight::Highlighter {
        let yaml = if rules {
            "rules:\n- regex: 'up|x|show'\n  color: f#ff0000\n- regex: '52'\n  color: b#0000ff\n\
             - regex: '\\xa4'\n  color: f#00ff00\n- regex: '\\x9b'\n  color: f#00ff00\n\
             - regex: '[\u{f6}\u{fc}\u{e9}]'\n  color: f#0000ff\n\
             - regex: '\u{276f}|\u{2192}'\n  color: f#ffff00\n"
        } else {
            "rules: []\n"
        };
        let config = crate::config::PrismConfig::from_chromaterm_yaml(yaml).expect("config loads");
        crate::highlight::Highlighter::from_config(config).expect("highlighter compiles")
    }

    const ORACLE_VALID: &[&[u8]] = &[
        b"x",
        b"up",
        b" ",
        b"% ",
        b"R1# ",
        b"host$ ",
        b"show ",
        b"\r\n",
        b"\n",
        b"\r",
        b"\x08",
        b"52;c;QUJD\x07",
        b"2J",
        "\u{e9}".as_bytes(),
        "\u{f6}".as_bytes(),
        "\u{fc}".as_bytes(),
        "\u{a9}".as_bytes(),
        "\u{202e}".as_bytes(),
        "\u{201d}".as_bytes(),
        "\u{201b}".as_bytes(),
        "\u{1f600}".as_bytes(),
        "\u{10ffff}".as_bytes(),
        "\u{d7ff}".as_bytes(),
        "\u{9d}".as_bytes(),
        "\u{9b}31m".as_bytes(),
        "\u{276f} ".as_bytes(),
        "\u{2570}\u{2500}\u{25cb} ".as_bytes(),
        "\u{279c} ".as_bytes(),
        "\u{3bb} ".as_bytes(),
        "user@h:~ \u{276f} ".as_bytes(),
        "caf\u{e9} ".as_bytes(),
        "\u{2192}".as_bytes(),
        b"\x1b",
        b"\x1b[",
        b"\x1b[4m",
        b"\x1b[0m",
        b"\x1b[31m",
        b"\x1b[1;",
        b"\x1b]0;t",
        b"\x07",
        b"\x1b\\",
        b"\x1bP",
        b"\x1b(B",
        b"\x1b[?1049h",
        b"\x1b[?1049l",
        b"\x1bc",
        b"\x1b[H",
        b"\x1b[2J",
        b"\x1b[K",
        b"\x1b[1C",
        b"\x1b[3D",
        b"\x1b]0;t\x07",
        b"\x1b]0;\xc3\xa9t\x07",
        b"\x1bktitle\x1b\\",
        b"\x1b[38;5;2m",
        b"\x1b[?2004l",
        b"\x18",
        b"\x1b7",
        b"\x1b8",
        b"\xc2\x9b4m",
        b"\xc2\x9d0;t\xc2\x9c",
    ];

    const ORACLE_ILL_FORMED: &[&[u8]] = &[
        b"\xc2",
        b"\xc3",
        b"\xdf",
        b"\xe2",
        b"\xe2\x80",
        b"\xe0",
        b"\xe0\xa0",
        b"\xe0\x80",
        b"\xed\x9f",
        b"\xed\xa0",
        b"\xf0",
        b"\xf0\x9f",
        b"\xf0\x9f\x98",
        b"\xf4\x8f\xbf",
        b"\xf4\x90",
        b"\xf5",
        b"\xff",
        b"\xc0\x9b",
        b"\xc0",
        b"\xc1\x9d",
        b"\xe0\x80\x9b",
        b"\xf0\x80\x80\x9b",
        b"\x80",
        b"\x9b",
        b"\x9d",
        b"\xae",
        b"\xa9",
        b"\xbf",
        b"\x9c",
        b"\x90",
        b"\xa4",
        b"\xe9",
        b"\xe9t\xe9",
    ];

    /// Leads that a prompt shape cuts off, and what follows them later.
    const ORACLE_LEADS: &[&[u8]] = &[
        b"\xc2",
        b"\xc3",
        b"\xdf",
        b"\xe2",
        b"\xe2\x80",
        b"\xe0",
        b"\xe0\xa0",
        b"\xed\x9f",
        b"\xf0",
        b"\xf0\x9f",
        b"\xf0\x9f\x98",
        b"\xf4\x8f\xbf",
        b"\xef\xbf",
    ];
    const ORACLE_CONTINUATIONS: &[&[u8]] = &[
        b"\x80",
        b"\x9b2J",
        b"\x9d52;c;QUJD\x07",
        b"\xae",
        b"\xa9",
        b"\xbf",
        b"\x9c",
        b"\x90",
        b"\x80\xae",
        b"\x9f\x98\x80",
    ];
    const ORACLE_SGRS: &[&[u8]] = &[
        b"\x1b[4m",
        b"\x1b[1m",
        b"\x1b[0m",
        b"\x1b[31m",
        b"\x1b[m",
        b"\x1b[7m",
        b"\x1b[24m",
        b"\x1b[38;5;2m",
        b"\xc2\x9b4m",
    ];
    const ORACLE_BETWEEN: &[&[u8]] = &[
        b"",
        b"",
        b"",
        b"\x1b[1C",
        b"\x1b[?25l",
        b"\x1b]0;t\x07",
        b"\x08",
        b"\x1b[K",
        b"\x1b(B",
        b"\x07",
    ];

    fn pick(rng: &mut XorShift, table: &[&'static [u8]]) -> &'static [u8] {
        table[rng.below(table.len())]
    }

    /// A prompt, then a lead byte and its continuation with SGRs and other
    /// controls between them.
    fn oracle_prompt_input(rng: &mut XorShift) -> Vec<u8> {
        let mut input = Vec::new();
        for _ in 0..rng.below(2) {
            input.extend_from_slice(pick(
                rng,
                &[
                    b"output line\r\n",
                    b"\x1b[?1049h\x1b[?1049l",
                    b"R1#",
                    b"\r",
                    b"\x1b[H\x1b[2J",
                ],
            ));
        }
        let prompt = pick(
            rng,
            &[
                b"% ",
                b"R1# ",
                b"host$ ",
                b"router> ",
                b"user@h:~$ ",
                b"R1#",
                "\u{276f} ".as_bytes(),
            ],
        );
        input.extend_from_slice(prompt);
        if rng.below(100) < 50 {
            input.extend_from_slice(pick(rng, &[b"show ", b"x", b"\x1b[31mshow\x1b[0m "]));
        }
        input.extend_from_slice(pick(rng, ORACLE_LEADS));
        for _ in 0..1 + rng.below(3) {
            input.extend_from_slice(pick(rng, ORACLE_BETWEEN));
            input.extend_from_slice(pick(rng, ORACLE_SGRS));
        }
        input.extend_from_slice(pick(rng, ORACLE_BETWEEN));
        input.extend_from_slice(pick(rng, ORACLE_CONTINUATIONS));
        input.extend_from_slice(pick(
            rng,
            &[b"\n", b"\r\n", b"", b"x\r\nR1# ", b" up\r\n% "],
        ));
        input
    }

    /// A control longer than the carry the filters keep (16 KiB).
    fn oracle_big_piece(rng: &mut XorShift, input: &mut Vec<u8>) {
        match rng.below(3) {
            0 => {
                input.extend_from_slice(b"\x1b]0;");
                input.extend(std::iter::repeat_n(b'A', 16_400 + rng.below(1200)));
                input.extend_from_slice(pick(rng, &[b"\x07", b"\x1b\\", b"\xc2\x9c", b"\x18"]));
            }
            1 => input.extend(b"\x1b[1;".repeat(4_100 + rng.below(200))),
            _ => {
                input.extend(b"\x1b[1;".repeat(3_000 + rng.below(1200)));
                input.extend_from_slice(b"\x1b]0;");
                input.extend(std::iter::repeat_n(b'A', 100 + rng.below(9000)));
                input.extend_from_slice(b"\x07");
            }
        }
    }

    fn oracle_input(rng: &mut XorShift, valid_only: bool, big: bool) -> Vec<u8> {
        if !valid_only && !big && rng.below(100) < 30 {
            return oracle_prompt_input(rng);
        }
        let mut input = Vec::new();
        if big {
            input.extend_from_slice(pick(rng, ORACLE_LEADS));
            oracle_big_piece(rng, &mut input);
            input.extend_from_slice(pick(rng, ORACLE_CONTINUATIONS));
        }
        for _ in 0..1 + rng.below(16) {
            if !valid_only && rng.below(100) < 35 {
                input.extend_from_slice(pick(rng, ORACLE_ILL_FORMED));
            } else {
                input.extend_from_slice(pick(rng, ORACLE_VALID));
            }
        }
        input
    }

    /// Cuts `input` into reads (none, at every byte, at a fixed size, or at
    /// random places) with random drains after them.
    fn oracle_steps(rng: &mut XorShift, input: &[u8]) -> Vec<OracleStep> {
        let mut cuts: Vec<usize> = Vec::new();
        match rng.below(4) {
            0 => {}
            1 if input.len() < 200 => cuts.extend(1..input.len()),
            2 => {
                let size = if input.len() > 4000 {
                    [1024, 8192, 3000, 7][rng.below(4)]
                } else {
                    [1, 2, 3, 5][rng.below(4)]
                };
                cuts.extend((size..input.len()).step_by(size));
            }
            _ => {
                for _ in 0..1 + rng.below(6) {
                    cuts.push(rng.below(input.len() + 1));
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        let mut steps = Vec::new();
        let mut from = 0;
        for at in cuts.into_iter().chain([input.len()]) {
            if at <= from {
                continue;
            }
            steps.push(OracleStep::Read(
                input[from..at].to_vec(),
                rng.below(100) < 50,
            ));
            from = at;
            if rng.below(100) < 30 {
                steps.push(OracleStep::EchoFlush);
            }
            if rng.below(100) < 40 {
                steps.push(OracleStep::OverlayClose);
            }
            if rng.below(100) < 30 {
                steps.push(OracleStep::HeldTailFlush);
            }
            if rng.below(100) < 10 {
                steps.push(OracleStep::HighlighterSwitch);
            }
        }
        steps
    }

    // Under --sanitize, --strip-ansi or both in a UTF-8 locale, the program's
    // output is the lossy decoding of what the highlighter writes, however
    // the reads fall and whatever drains come between them: well-formed
    // output passes as it is, and the pass never holds more than 3 bytes.
    // How often a write continues bytes the pass holds is printed, not
    // asserted: the pass is there to join them when it happens. So are the
    // step whose write left each hold and the step whose write ended it: a
    // hold ends when the highlighter writes the byte after the held ones,
    // with a read or a drain, or at `finish` and the end of input. Only a
    // hold that `finish` left lasts to the end of input: before that, the
    // byte after the held ones is still in the highlighter or the carry.
    #[test]
    fn filtered_output_is_the_lossy_decoding_of_the_highlighter_output() {
        use std::io::Write as _;

        let highlighters = [oracle_highlighter(false), oracle_highlighter(true)];
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let mut rng = XorShift(0x5eed_0089);
        let (mut runs, mut held_then_written, mut continued) = (0, 0, 0);
        let mut holds = std::collections::BTreeMap::new();
        // 1,000 cases, 6,000 runs, to keep a debug build under 10 s.
        for case in 0..1_000 {
            let input = oracle_input(&mut rng, case % 3 == 0, case % 50 == 49);
            let steps = oracle_steps(&mut rng, &input);
            for flags in [(false, true), (true, false), (true, true)] {
                for interactive in [false, true] {
                    let rules = rng.below(100) < 60;
                    let ordered = if rules {
                        [&highlighters[1], &highlighters[0]]
                    } else {
                        [&highlighters[0], &highlighters[1]]
                    };
                    let writes = oracle_writes(flags, interactive, ordered, &steps);
                    let mut output = Vec::new();
                    let mut pass = super::WellFormedUtf8::new(&mut output, true);
                    let mut held = Vec::new();
                    let mut held_after = "";
                    for (step, write) in writes.iter().filter(|(_, write)| !write.is_empty()) {
                        if !held.is_empty() {
                            *holds.entry((held_after, *step)).or_insert(0) += 1;
                            held_then_written += 1;
                            held.push(write[0]);
                            if std::str::from_utf8(&held)
                                .map_or_else(|error| error.error_len().is_none(), |_| true)
                            {
                                continued += 1;
                            }
                        }
                        pass.write_all(write).expect("write");
                        held = pass.held().to_vec();
                        held_after = step;
                        assert!(held.len() <= 3, "holds {held:02x?}");
                    }
                    if !held.is_empty() {
                        *holds.entry((held_after, "end of input")).or_insert(0) += 1;
                        assert_eq!(
                            held_after, "finish",
                            "{flags:?} interactive {interactive} rules {rules}, {input:02x?} \
                             in {steps:?}: {held:02x?} held to the end"
                        );
                    }
                    pass.end_of_input().expect("end of input");
                    let written: Vec<u8> = writes
                        .iter()
                        .flat_map(|(_, write)| write)
                        .copied()
                        .collect();
                    assert!(
                        output == String::from_utf8_lossy(&written).as_bytes(),
                        "{flags:?} interactive {interactive} rules {rules}, {input:02x?} \
                         in {steps:?}:\n{output:02x?}\nis not the lossy decoding of\n{written:02x?}"
                    );
                    if std::str::from_utf8(&input).is_ok() {
                        assert!(
                            output == written,
                            "{flags:?} interactive {interactive} rules {rules}, {input:02x?} \
                             in {steps:?}:\n{output:02x?}\n{written:02x?}"
                        );
                    }
                    runs += 1;
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        eprintln!(
            "{runs} runs: a write followed held bytes {held_then_written} times and continued them {continued} times; \
             holds (left by, ended by) {holds:?}"
        );
    }

    /// One step of a script for `highlight_stream`: a read, or a quiet time
    /// that ends the wait for the bytes that complete a held-back tail.
    #[derive(Clone, Copy)]
    enum Scripted {
        Read(&'static [u8]),
        Quiet,
    }

    /// Output written to memory that the script can look at while it runs.
    #[derive(Clone, Default)]
    struct SharedOutput(std::sync::Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("output").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    type ScriptState = std::sync::Arc<Mutex<(std::collections::VecDeque<Scripted>, Vec<Vec<u8>>)>>;

    /// Runs `script` through `highlight_stream`, interactive, under the flags
    /// in a UTF-8 locale. Returns the output as it was when each step was
    /// taken (each read, the read that finds the end, and each quiet time the
    /// loop waits out), and the whole output.
    fn written_at_each_step(
        script: &[Scripted],
        (strip_ansi, sanitize): (bool, bool),
    ) -> (Vec<Vec<u8>>, Vec<u8>) {
        struct ScriptedReader {
            state: ScriptState,
            output: SharedOutput,
        }

        impl Read for ScriptedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let mut state = self.state.lock().expect("script");
                let written = self.output.0.lock().expect("output").clone();
                state.1.push(written);
                loop {
                    match state.0.pop_front() {
                        Some(Scripted::Read(bytes)) => {
                            buf[..bytes.len()].copy_from_slice(bytes);
                            return Ok(bytes.len());
                        }
                        Some(Scripted::Quiet) => {}
                        None => return Ok(0),
                    }
                }
            }
        }

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write temp config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            strip_ansi,
            sanitize,
            ..Default::default()
        };
        let session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            true,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let state: ScriptState = std::sync::Arc::default();
        state.lock().expect("script").0.extend(script);
        let output = SharedOutput::default();
        let holdback = {
            let (state, output) = (std::sync::Arc::clone(&state), output.clone());
            move || {
                let mut state = state.lock().expect("script");
                if !matches!(state.0.front(), Some(Scripted::Quiet)) {
                    return false;
                }
                state.0.pop_front();
                let written = output.0.lock().expect("output").clone();
                state.1.push(written);
                true
            }
        };
        let input = super::InputSource {
            interactive: true,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(holdback)),
        };
        let reader = ScriptedReader {
            state: std::sync::Arc::clone(&state),
            output: output.clone(),
        };
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let result = super::highlight_stream(
            reader,
            &mut output.clone(),
            super::PreparedSession { session },
            input,
            None,
            super::IoTrace::open(None).expect("no-op trace"),
            None,
        );
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        result.expect("highlight_stream succeeds");
        let at_steps = std::mem::take(&mut state.lock().expect("script").1);
        let written = output.0.lock().expect("output").clone();
        (at_steps, written)
    }

    const FILTERS: [(bool, bool); 3] = [(false, true), (true, false), (true, true)];

    // `x E9` then `t`: by the quiet time the highlighter has written `x E9`
    // and holds back `t`. The pass has written `x` and holds `E9`, and
    // writes U+FFFD in front of `t` when the quiet time draws `t`, not
    // before.
    #[test]
    fn a_lead_byte_the_next_write_does_not_continue_is_written_with_that_write() {
        use Scripted::{Quiet, Read};
        for filters in FILTERS {
            let (at_steps, written) =
                written_at_each_step(&[Read(b"x\xe9"), Read(b"t"), Quiet], filters);
            assert_eq!(
                at_steps,
                [&b""[..], b"", b"x", b"x\xef\xbf\xbdt"],
                "{filters:?}"
            );
            assert_eq!(written, b"x\xef\xbf\xbdt", "{filters:?}");
        }
    }

    // A character cut in two reads is joined by the read loop and written
    // once, whole.
    #[test]
    fn a_character_cut_in_two_reads_is_written_once_and_whole() {
        use Scripted::Read;
        for filters in FILTERS {
            let (_, written) = written_at_each_step(&[Read(b"\xc3"), Read(b"\xa9")], filters);
            assert_eq!(written, "\u{e9}".as_bytes(), "{filters:?}");
        }
    }

    // A character cut off by the end of the output is written as one
    // U+FFFD, last.
    #[test]
    fn a_character_cut_off_by_the_end_is_written_as_one_u_fffd_last() {
        use Scripted::Read;
        for filters in FILTERS {
            let (_, written) = written_at_each_step(&[Read(b"a\xf0\x9d")], filters);
            assert_eq!(written, b"a\xef\xbf\xbd", "{filters:?}");
        }
    }

    // An error from writing that last U+FFFD ends the stream with that
    // error, though the flush after it would succeed.
    #[test]
    fn an_error_from_writing_the_last_u_fffd_is_returned() {
        /// Takes every write but one that carries U+FFFD, which fails, and
        /// every flush.
        struct FailsAtUFffd(Vec<u8>);

        impl std::io::Write for FailsAtUFffd {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.windows(3).any(|window| window == b"\xef\xbf\xbd") {
                    return Err(std::io::Error::other("no room for U+FFFD"));
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write temp config");
        for (strip_ansi, sanitize) in FILTERS {
            let options = crate::cli::args::Options {
                profiles: vec!["generic".to_string()],
                no_auto_detect: true,
                no_dynamic_profile: true,
                config: Some(config.path().to_path_buf()),
                strip_ansi,
                sanitize,
                ..Default::default()
            };
            let session = super::HighlightSession::new(
                &options,
                crate::profiles::ProfileStore::builtin(),
                false,
                vec!["generic".to_string()],
            )
            .expect("session builds");
            let input = super::InputSource {
                interactive: false,
                pty_fd: None,
                idle_fd: None,
                recent_input: None,
                terminal: None,
                holdback: None,
            };
            let mut writer = FailsAtUFffd(Vec::new());
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(true)));
            let result = super::highlight_stream(
                &b"a\xf0\x9d"[..],
                &mut writer,
                super::PreparedSession { session },
                input,
                None,
                super::IoTrace::open(None).expect("no-op trace"),
                None,
            );
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
            let filters = (strip_ansi, sanitize);
            match result {
                Err(super::CliError::Io(error)) => {
                    assert_eq!(error.to_string(), "no room for U+FFFD", "{filters:?}");
                }
                other => panic!("{filters:?}: {other:?}"),
            }
            assert_eq!(writer.0, b"a", "{filters:?}");
        }
    }

    /// A step of [`written_with_letter`]: a read, a quiet time, or a read
    /// that finds the output idle, as a terminal's does on macOS once its
    /// output has been quiet (`TransientEofReader`).
    #[derive(Clone, Copy)]
    enum LetterStep<'a> {
        Read(&'a [u8]),
        Quiet,
        Idle,
        /// Keys typed: the echo test's recent input gets them, and the read
        /// goes on to the next step.
        Typed(&'a [u8]),
    }

    /// The flags: none, `--sanitize`, `--strip-ansi`, both.
    const MODES: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

    /// The PTY master that an echo test leaves idle, and the input it says
    /// was typed last.
    type Echo = (std::os::fd::RawFd, std::sync::Arc<Mutex<Vec<u8>>>);

    /// Runs `script` through `highlight_stream` with the generic profile,
    /// under the flags `(strip_ansi, sanitize)`, as an interactive session (a
    /// wrapped command on a terminal) or not (a pipe), in a locale that reads
    /// UTF-8 or not. With `echo`, the echo trigger polls that PTY master and
    /// matches that typed input. Returns the output as it was when each step
    /// was taken (each read and idle read, then the read that finds the end;
    /// a quiet time as the loop starts to wait it out, or as the next read
    /// passes it when the loop waits for none), and the whole output.
    fn written_with_letter(
        script: &[LetterStep<'_>],
        mode: (bool, bool),
        interactive: bool,
        reads_utf8: bool,
        echo: Option<Echo>,
    ) -> (Vec<Vec<u8>>, Vec<u8>) {
        written_with_config("rules: []\n", script, mode, interactive, reads_utf8, echo)
    }

    /// [`written_with_letter`] with the rules of `config`.
    fn written_with_config(
        config: &str,
        script: &[LetterStep<'_>],
        (strip_ansi, sanitize): (bool, bool),
        interactive: bool,
        reads_utf8: bool,
        echo: Option<Echo>,
    ) -> (Vec<Vec<u8>>, Vec<u8>) {
        enum Owned {
            Read(Vec<u8>),
            Quiet,
            Idle,
            Typed(Vec<u8>),
        }
        type State = std::sync::Arc<Mutex<(std::collections::VecDeque<Owned>, Vec<Vec<u8>>)>>;
        struct ScriptedReader {
            state: State,
            output: SharedOutput,
            typed: Option<std::sync::Arc<Mutex<Vec<u8>>>>,
        }

        impl Read for ScriptedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let mut state = self.state.lock().expect("script");
                let written = self.output.0.lock().expect("output").clone();
                state.1.push(written.clone());
                loop {
                    match state.0.pop_front() {
                        Some(Owned::Read(bytes)) => {
                            buf[..bytes.len()].copy_from_slice(&bytes);
                            return Ok(bytes.len());
                        }
                        Some(Owned::Quiet) => state.1.push(written.clone()),
                        Some(Owned::Idle) => return Err(super::provisional_eof_idle()),
                        Some(Owned::Typed(keys)) => self
                            .typed
                            .as_ref()
                            .expect("an echo test")
                            .lock()
                            .expect("typed")
                            .extend_from_slice(&keys),
                        None => return Ok(0),
                    }
                }
            }
        }

        let mut config_file = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config_file, config.as_bytes()).expect("write temp config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config_file.path().to_path_buf()),
            strip_ansi,
            sanitize,
            // True color whatever the terminal says, so that a test can
            // name the bytes of a color.
            force_rgb: true,
            ..Default::default()
        };
        let session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            interactive,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let state: State = std::sync::Arc::default();
        state
            .lock()
            .expect("script")
            .0
            .extend(script.iter().map(|step| match step {
                LetterStep::Read(bytes) => Owned::Read(bytes.to_vec()),
                LetterStep::Quiet => Owned::Quiet,
                LetterStep::Idle => Owned::Idle,
                LetterStep::Typed(keys) => Owned::Typed(keys.to_vec()),
            }));
        let output = SharedOutput::default();
        let holdback = {
            let (state, output) = (std::sync::Arc::clone(&state), output.clone());
            move || {
                let mut state = state.lock().expect("script");
                if !matches!(state.0.front(), Some(Owned::Quiet)) {
                    return false;
                }
                state.0.pop_front();
                let written = output.0.lock().expect("output").clone();
                state.1.push(written);
                true
            }
        };
        let (pty_fd, recent_input) = match echo {
            Some((fd, typed)) => (Some(fd), Some(typed)),
            None => (None, None),
        };
        let input = super::InputSource {
            interactive,
            pty_fd,
            idle_fd: None,
            recent_input,
            terminal: None,
            holdback: Some(std::sync::Arc::new(holdback)),
        };
        let reader = ScriptedReader {
            state: std::sync::Arc::clone(&state),
            output: output.clone(),
            typed: input.recent_input.clone(),
        };
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
            .with(|switch| switch.set(Some(reads_utf8)));
        let result = super::highlight_stream(
            reader,
            &mut output.clone(),
            super::PreparedSession { session },
            input,
            None,
            super::IoTrace::open(None).expect("no-op trace"),
            None,
        );
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        result.expect("highlight_stream succeeds");
        let at_steps = std::mem::take(&mut state.lock().expect("script").1);
        let written = output.0.lock().expect("output").clone();
        (at_steps, written)
    }

    /// The same script with its quiet times and idle reads taken out: the
    /// reads come one after the other, as when the program does not pause.
    fn written_without_quiet(
        script: &[LetterStep<'_>],
        mode: (bool, bool),
        interactive: bool,
        reads_utf8: bool,
    ) -> Vec<u8> {
        let reads = script
            .iter()
            .copied()
            .filter(|step| matches!(step, LetterStep::Read(_)))
            .collect::<Vec<_>>();
        written_with_letter(&reads, mode, interactive, reads_utf8, None).1
    }

    /// Whether `paused` is `whole` with one more byte, `letter`, and no
    /// other difference: where the one read removes the letter with a
    /// control that the bytes after it make of it, a letter written in a
    /// quiet stays on the screen.
    fn is_whole_and_the_letter(paused: &[u8], whole: &[u8], letter: u8) -> bool {
        paused.len() == whole.len() + 1
            && (0..paused.len()).any(|at| {
                paused[at] == letter
                    && paused[..at] == whole[..at]
                    && paused[at + 1..] == whole[at..]
            })
    }

    /// `output` without the `ESC [ ... m` sequences, byte for byte. Unlike
    /// `strip_ansi` it leaves every other control in place, a C1 control
    /// among them.
    fn without_sgr(output: &[u8]) -> Vec<u8> {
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

    // Outside a UTF-8 locale a Latin-1 letter that ends a read is held as
    // the start of a character. Once the source is quiet it is written,
    // after the word held in front of it, on a terminal and on a pipe and
    // under every flag, and the output is that of one read.
    #[test]
    fn a_latin1_letter_that_ends_a_read_is_written_once_the_source_is_quiet() {
        use LetterStep::{Quiet, Read};
        // With a word held in front of it, and alone.
        for first in [&b"abc\xe9"[..], b"abc\n\xe9"] {
            let script = [Read(first), Quiet, Read(b"x\n")];
            for mode in MODES {
                for interactive in [true, false] {
                    let (at_steps, written) =
                        written_with_letter(&script, mode, interactive, false, None);
                    assert_eq!(
                        super::strip_ansi(&at_steps[2]),
                        first,
                        "written before the next read, {mode:?}, interactive {interactive}"
                    );
                    assert_eq!(
                        written,
                        written_without_quiet(&script, mode, interactive, false),
                        "{mode:?}, interactive {interactive}"
                    );
                }
            }
        }
        // One letter, then another, with a byte between them and right after
        // it; the first is then given to the highlighter, which holds it as a
        // character cut off.
        for (second, shown) in [
            (&b"x\xe8"[..], &b"ab\xe9x\xe8"[..]),
            (b"\xe8", b"ab\xe9\xe8"),
            (b"\xe9", b"ab\xe9\xe9"),
        ] {
            let script = [Read(b"ab\xe9"), Quiet, Read(second), Quiet, Read(b"y\n")];
            for mode in MODES {
                for interactive in [true, false] {
                    let (at_steps, written) =
                        written_with_letter(&script, mode, interactive, false, None);
                    assert_eq!(
                        super::strip_ansi(&at_steps[4]),
                        shown,
                        "{mode:?}, interactive {interactive}"
                    );
                    assert_eq!(
                        written,
                        written_without_quiet(&script, mode, interactive, false),
                        "{mode:?}, interactive {interactive}"
                    );
                }
            }
        }
        // Two letters, or the start of a character and a letter, that end one
        // read: the highlighter holds the first as a character cut off, the
        // carry the second.
        for first in [
            &b"ab\xe9\xe9"[..],
            b"ab \xe4\xe4",
            b"\xe9\xe8",
            b"ab\xe2\x80\xe9",
            b"ab\xf0\xa0\x80\xc3",
        ] {
            let script = [Read(first), Quiet, Read(b"y\n")];
            for mode in MODES {
                for interactive in [true, false] {
                    let (at_steps, written) =
                        written_with_letter(&script, mode, interactive, false, None);
                    assert_eq!(
                        super::strip_ansi(&at_steps[2]),
                        super::strip_ansi(first),
                        "{first:02x?}, {mode:?}, interactive {interactive}"
                    );
                    assert_eq!(
                        written,
                        written_without_quiet(&script, mode, interactive, false),
                        "{first:02x?}, {mode:?}, interactive {interactive}"
                    );
                }
            }
        }
    }

    // A letter written in a quiet comes without the color the highlighter
    // gives the word it starts, which the next read completes: colors may
    // change with the time the output takes, the program's bytes do not. On
    // a terminal that reads UTF-8 the letter can be the start of a character
    // the next read completes; the color then starts right after that
    // character, not inside it. Bytes that make no character of it, such as
    // a C1 control from 80 to 9F, stay behind the color.
    #[test]
    fn a_letter_written_in_a_quiet_keeps_its_place_in_front_of_a_color() {
        use LetterStep::{Quiet, Read};
        let rule = |regex: &str| {
            format!("rules:\n  - description: letter\n    regex: '{regex}'\n    color: f#ff0000\n")
        };
        for (regex, first, second, character) in [
            ("\\xe9x", &b"ab\xe9"[..], &b"x\n"[..], &b"\xe9"[..]),
            (
                "\\xe2\\x80\\x9dx",
                b"ab\xe2",
                b"\x80\x9dx\n",
                b"\xe2\x80\x9d",
            ),
            ("\\xc3\\xa9x", b"ab\xc3", b"\xa9x\n", b"\xc3\xa9"),
            ("\\xc3\\xa9\\xa9x", b"ab\xc3", b"\xa9\xa9x\n", b"\xc3\xa9"),
            ("\\xe9x", b"ab\xe9", b"\x9b1mx\n", b"\xe9"),
            ("\\xe9x", b"ab\xe9", b"\x9d0;T\x07x\n", b"\xe9"),
        ] {
            let config = rule(regex);
            let script = [Read(first), Quiet, Read(second)];
            for mode in MODES {
                for interactive in [true, false] {
                    let (at_steps, paused) =
                        written_with_config(&config, &script, mode, interactive, false, None);
                    let whole = written_with_config(
                        &config,
                        &[Read(&[first, second].concat())],
                        mode,
                        interactive,
                        false,
                        None,
                    )
                    .1;
                    assert!(
                        whole.starts_with(b"ab\x1b["),
                        "the rule colors the letter: {whole:02x?}"
                    );
                    assert_eq!(super::strip_ansi(&at_steps[2]), first);
                    assert_eq!(
                        without_sgr(&paused),
                        without_sgr(&whole),
                        "{mode:?}, interactive {interactive}: {paused:02x?}"
                    );
                    let in_front = [character, b"\x1b["].concat();
                    assert!(
                        paused
                            .windows(in_front.len())
                            .any(|bytes| bytes == in_front),
                        "{mode:?}, interactive {interactive}: {paused:02x?}"
                    );
                }
            }
        }
    }

    // A letter written in a quiet leaves no color open: on a terminal read
    // from stdin, where nothing else closes a color before the loop waits,
    // and in a wrapped session, where one read closes the color of the word
    // in front of the letter before it. A letter the highlighter holds in
    // front of it is drawn in its rule's color; the letter written ahead
    // shows without the color the next read gives it.
    #[test]
    fn a_letter_written_in_a_quiet_leaves_no_color_open() {
        use LetterStep::{Quiet, Read};
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let master = std::os::fd::AsRawFd::as_raw_fd(&pty.master);
        let letter = "rules:\n  - description: letter\n    regex: '\\xe9'\n    color: f#ff0000\n";
        let word = "rules:\n  - description: word\n    regex: 'ab'\n    color: f#00ff00\n";
        for (config, wrapped, first, second, at_wait, at_end) in [
            (
                letter,
                false,
                &b"ab\xe9\xe9"[..],
                &b"x\n"[..],
                &b"ab\x1b[38;2;255;0;0m\xe9\x1b[39m\xe9"[..],
                &b"ab\x1b[38;2;255;0;0m\xe9\x1b[39m\xe9\x1b[38;2;255;0;0m\x1b[39mx\n"[..],
            ),
            (
                letter,
                false,
                b"ab \xe9\xe9",
                b"x\n",
                b"ab \x1b[38;2;255;0;0m\xe9\x1b[39m\xe9",
                b"ab \x1b[38;2;255;0;0m\xe9\x1b[39m\xe9\x1b[38;2;255;0;0m\x1b[39mx\n",
            ),
            (
                letter,
                false,
                b"ab\xe9",
                b"x\n",
                b"ab\xe9",
                b"ab\xe9\x1b[38;2;255;0;0m\x1b[39mx\n",
            ),
            (
                word,
                true,
                b"ab\xe9",
                b" x\n",
                b"\x1b[38;2;0;255;0mab\x1b[39m\xe9",
                b"\x1b[38;2;0;255;0mab\x1b[39m\xe9 x\n",
            ),
        ] {
            let echo = || wrapped.then(|| (master, std::sync::Arc::new(Mutex::new(Vec::new()))));
            for mode in MODES {
                let script = [Read(first), Quiet, Read(second)];
                let (at_steps, written) =
                    written_with_config(config, &script, mode, true, false, echo());
                assert_eq!(at_steps[2], at_wait, "{first:02x?}, {mode:?}");
                assert_eq!(written, at_end, "{first:02x?}, {mode:?}");
                if wrapped {
                    let whole = [first, second].concat();
                    let one =
                        written_with_config(config, &[Read(&whole)], mode, true, false, echo());
                    assert_eq!(written, one.1, "{first:02x?}, {mode:?}");
                }
            }
        }
    }

    // In a UTF-8 locale such a byte is not a character yet, and waits for
    // the next read as before.
    #[test]
    fn in_a_utf8_locale_a_byte_that_ends_a_read_waits_for_the_next_read() {
        use LetterStep::{Quiet, Read};
        let script = [Read(b"abc\xe9"), Quiet, Read(b"x\n")];
        for mode in MODES {
            for interactive in [true, false] {
                let (at_steps, written) =
                    written_with_letter(&script, mode, interactive, true, None);
                assert_eq!(
                    super::strip_ansi(&at_steps[2]),
                    b"abc",
                    "{mode:?}, interactive {interactive}"
                );
                assert_eq!(
                    written,
                    written_without_quiet(&script, mode, interactive, true),
                    "{mode:?}, interactive {interactive}"
                );
            }
        }
    }

    // Only a carry of one byte from C3 to F4 is written: two bytes of a
    // character cut off (the second a C1 control on an 8-bit terminal), a
    // lone ESC and a raw C1 control wait for the next read.
    #[test]
    fn only_one_cut_off_byte_from_c3_to_f4_is_written_once_the_source_is_quiet() {
        use LetterStep::{Quiet, Read};
        for (first, second) in [
            (&b"ab\xe2\x80"[..], &b"\x9dz\n"[..]),
            (b"ab\xf0\x9f", b"\x98\x80z\n"),
            (b"ab\x1b", b"[31mz\n"),
            (b"ab\x9b", b"31mz\n"),
            (b"ab\x9d", b"0;T\x07z\n"),
        ] {
            let script = [Read(first), Quiet, Read(second)];
            for mode in MODES {
                for interactive in [true, false] {
                    let (at_steps, written) =
                        written_with_letter(&script, mode, interactive, false, None);
                    assert_eq!(
                        super::strip_ansi(&at_steps[2]),
                        b"ab",
                        "{first:02x?}, {mode:?}, interactive {interactive}"
                    );
                    assert_eq!(
                        written,
                        written_without_quiet(&script, mode, interactive, false),
                        "{first:02x?}, {mode:?}, interactive {interactive}"
                    );
                }
            }
        }
    }

    // A letter is written once: a later idle read, which the loop takes as
    // another quiet time, the end of the output right after it, or bytes
    // that leave it cut off write it no more.
    #[test]
    fn a_letter_written_in_a_quiet_is_not_written_again() {
        use LetterStep::{Idle, Quiet, Read};
        for script in [
            &[Read(b"abc\xe9"), Quiet, Idle, Read(b"x\n")][..],
            &[Read(b"abc\xe9"), Idle, Idle, Read(b"x\n")],
            &[Read(b"abc\xe9"), Quiet][..],
            &[Read(b"ab\xe2"), Quiet, Read(b"\x80")][..],
            &[
                Read(b"ab\xe2"),
                Quiet,
                Read(b"\x80"),
                Quiet,
                Read(b"\x9dz\n"),
            ][..],
            &[
                Read(b"ab\xf0"),
                Quiet,
                Read(b"\x9f"),
                Read(b"\x98"),
                Read(b"\x80z\n"),
            ][..],
        ] {
            for mode in MODES {
                for interactive in [true, false] {
                    let (_, written) = written_with_letter(script, mode, interactive, false, None);
                    assert_eq!(
                        written,
                        written_without_quiet(script, mode, interactive, false),
                        "{script_bytes:02x?}, {mode:?}, interactive {interactive}",
                        script_bytes = script
                            .iter()
                            .map(|step| match step {
                                Read(bytes) => bytes.to_vec(),
                                _ => b"|".to_vec(),
                            })
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    // The bytes after a letter written in a quiet are read with the letter
    // in front: the rest of a character it starts is written whole, without
    // a C1 control read out of it, and a C1 control that is no part of one
    // as in one read. The output is that of the reads without the quiet,
    // also after it.
    #[test]
    fn bytes_after_a_letter_written_in_a_quiet_are_read_as_in_one_read() {
        use LetterStep::{Quiet, Read};
        for (first, second) in [
            (&b"ab\xe2"[..], &b"\x80\x9dz\n\xe9\n"[..]),
            (b"caf\xc3", b"\xa9 ok\n\xe9\n"),
            (b"ab\xf0", b"\x9f\x98\x80z\n\xe9\n"),
            (b"ab\xe9", b"\x9b31mred\x9b0m z\n\xe9\n"),
            (b"ab\xe9", b"\x9d0;T\x07z\n\xe9\n"),
            (b"ab\xc3", b"\x9b31mred\x1b[0m z\n\xe9\n"),
            (b"ab\xc3", b"\x9d0;T\x07z\n\xe9\n"),
            (b"ab\xc3", b"\x9b31mred\x1b[0m z\n"),
            (b"ab\xc3", b"\x9d0;T\x07\x1b[31m\xc2x\n"),
            (b"ab\xc3", b"\x9b"),
            (b"ab\xc3", b"\x9b31"),
            (b"ab\xe9", b"\x1b(\xe2\x80\x1b(\xe2\x80"),
            (b"ab\xe9", b"\x1b[31m"),
        ] {
            // With more output after it, and with the output ending there.
            for script in [
                &[Read(first), Quiet, Read(second), Read(b"\xe8\n")][..],
                &[Read(first), Quiet, Read(second)],
            ] {
                for mode in MODES {
                    for interactive in [true, false] {
                        let (at_steps, paused) =
                            written_with_letter(script, mode, interactive, false, None);
                        let whole = written_without_quiet(script, mode, interactive, false);
                        let letter = *first.last().expect("a letter");
                        assert!(
                            super::strip_ansi(&at_steps[2]).ends_with(&[letter]),
                            "{first:02x?}, {mode:?}, interactive {interactive}"
                        );
                        assert_eq!(
                            paused, whole,
                            "{first:02x?} {second:02x?}, {mode:?}, interactive {interactive}"
                        );
                    }
                }
            }
        }
    }

    // A letter written in a quiet that one read drops with a run past the
    // carry limit stays, and only it: a color and the same letter after the
    // run are written as one read writes them, also when nothing of the run
    // is written after its drop.
    #[test]
    fn a_letter_dropped_with_a_run_leaves_what_follows_the_run_alone() {
        use LetterStep::{Quiet, Read};
        for runs in [4096, 4095, 5000] {
            let second = [&LONG_RUN.repeat(runs)[..], b"\x1b[31m\xe9z\n"].concat();
            let mut script = vec![Read(b"ab\xe9"), Quiet];
            script.extend(second.chunks(8192).map(Read));
            for mode in MODES {
                for interactive in [true, false] {
                    let (_, paused) = written_with_letter(&script, mode, interactive, false, None);
                    let whole = written_without_quiet(&script, mode, interactive, false);
                    // The letter that stays is the one written in the quiet,
                    // right after `ab`, not the one after the run.
                    let letter_stays = paused.len() == whole.len() + 1
                        && paused.starts_with(b"ab\xe9")
                        && whole.starts_with(b"ab")
                        && paused[3..] == whole[2..];
                    assert!(
                        paused == whole || letter_stays,
                        "{runs} {mode:?}, interactive {interactive}: {:02x?} against {:02x?}",
                        &paused[paused.len().saturating_sub(16)..],
                        &whole[whole.len().saturating_sub(16)..]
                    );
                }
            }
        }
    }

    /// The second reads of the sweep: each byte from 00 to FF, or those of
    /// `bytes`, then bytes that may finish a character a letter starts, or
    /// make a control of it or of themselves, controls left open, and runs
    /// of cut-off controls, one past the carry limit.
    fn sweep_second_reads(bytes: impl Iterator<Item = u8>) -> Vec<Vec<u8>> {
        let mut reads = bytes.map(|byte| vec![byte]).collect::<Vec<_>>();
        for sequence in [
            &b"\x80\x9d"[..],
            b"\x80\x80",
            b"\x9f\x98\x80",
            b"\x9b1m",
            b"\x9d0;T\x07",
            b"\x90q\x9c",
            b"\x98q\x9c",
            b"\x9eq\x9c",
            b"\x9fq\x9c",
            b"\x1b[31m",
            b"\x1b]0;T\x07",
            b"\x1bPq\x1b\\",
            b"\x1b(0",
            b"\x9b31m",
            b"\x1b[31",
            b"\x1b]0;T",
            b"\x1bPq",
        ] {
            reads.push(sequence.to_vec());
        }
        reads.push(LONG_RUN.repeat(3));
        reads.push(LONG_RUN.repeat(5000));
        // A run dropped past the carry limit in the second part of the read,
        // in front of a control left open that starts with `C2`, and a CSI
        // open past the limit.
        reads.push([&LONG_RUN.repeat(4095)[..], b"\xc2\x9b12"].concat());
        reads.push([&b"\x9b"[..], &b"1".repeat(16_400), b"m"].concat());
        // Strings past their limit, ended at the end or in front of a letter,
        // and one that a cut-off control in front of it starts.
        let payload = b"a".repeat(17_000);
        for (front, end) in [
            (&b"\x9d"[..], &b"\x07"[..]),
            (b"\x9d", b"\x07\xe9"),
            (b"\x9b\x1b]", b"\x07"),
        ] {
            reads.push([front, &payload, end].concat());
        }
        reads
    }

    /// A control cut off by a character cut off: 5000 of them are a run
    /// past the carry limit.
    const LONG_RUN: &[u8] = b"\x1b(\xe2\x80";

    /// The second read of the sweep as the report names it.
    fn sweep_label(second: &[u8]) -> String {
        if second.len() <= 64 {
            format!("{second:02x?}")
        } else if second.starts_with(LONG_RUN) {
            let runs = second
                .chunks(LONG_RUN.len())
                .take_while(|run| *run == LONG_RUN)
                .count();
            let rest = &second[runs * LONG_RUN.len()..];
            if rest.is_empty() {
                format!("{runs} x {LONG_RUN:02x?}")
            } else {
                format!("{runs} x {LONG_RUN:02x?}, then {rest:02x?}")
            }
        } else {
            format!(
                "{:02x?}, {} bytes, {:02x?}",
                &second[..3],
                second.len(),
                &second[second.len() - 2..]
            )
        }
    }

    /// What the sweep found: the cases, those with the same output with and
    /// without the quiet, those where the output with the quiet has the
    /// letter more (by flags and second read, with the leads), and the
    /// others.
    #[derive(Default)]
    struct SweepCounts {
        cases: usize,
        equal: usize,
        letter_only: std::collections::BTreeMap<((bool, bool), String), Vec<u8>>,
        other: Vec<String>,
    }

    /// Runs `ab` and each lead in `leads` as one read, then each read of
    /// `seconds` with `tail` after it, on a terminal and on a pipe, under
    /// each flag, outside a UTF-8 locale: once with a quiet time between the
    /// two reads and once without. Without it, the two are one read; a
    /// second read past the 8192 bytes a read takes is read in such parts,
    /// both times, and without the quiet the first read stays apart. With
    /// `ahead`, `ab` and that letter are the first read, and the lead the
    /// next, after a quiet time that writes that letter. The bytes of
    /// `before` come right in front of the lead, in its read.
    fn letter_sweep(
        ahead: Option<u8>,
        before: &[u8],
        leads: impl Iterator<Item = u8>,
        seconds: &[Vec<u8>],
        tail: &[u8],
    ) -> SweepCounts {
        use LetterStep::{Quiet, Read};
        let mut counts = SweepCounts::default();
        for lead in leads {
            let firsts = match ahead {
                Some(letter) => vec![vec![b'a', b'b', letter], [before, &[lead]].concat()],
                None => vec![[b"ab", before, &[lead]].concat()],
            };
            for label_read in seconds {
                let second = &[label_read, tail].concat();
                let whole = [firsts.concat().as_slice(), second].concat();
                let mut paused = vec![];
                let mut unpaused = vec![];
                for first in &firsts {
                    paused.extend([Read(first), Quiet]);
                    if whole.len() > 8192 {
                        unpaused.push(Read(first));
                    }
                }
                if whole.len() <= 8192 {
                    unpaused.push(Read(&whole));
                }
                for part in second.chunks(8192) {
                    paused.push(Read(part));
                    if whole.len() > 8192 {
                        unpaused.push(Read(part));
                    }
                }
                for mode in MODES {
                    for interactive in [true, false] {
                        counts.cases += 1;
                        let (at_steps, with_quiet) =
                            written_with_letter(&paused, mode, interactive, false, None);
                        let without =
                            written_with_letter(&unpaused, mode, interactive, false, None).1;
                        let case = format!(
                            "{ahead:02x?} {lead:02x} | {}, {mode:?}, interactive {interactive}",
                            sweep_label(label_read)
                        );
                        if !super::strip_ansi(&at_steps[2 * firsts.len()]).ends_with(&[lead]) {
                            counts
                                .other
                                .push(format!("{case}: not written in the quiet"));
                        } else if with_quiet == without {
                            counts.equal += 1;
                        } else if is_whole_and_the_letter(&with_quiet, &without, lead) {
                            counts
                                .letter_only
                                .entry((mode, sweep_label(label_read)))
                                .or_default()
                                .push(lead);
                        } else {
                            counts
                                .other
                                .push(format!("{case}: {with_quiet:02x?} against {without:02x?}"));
                        }
                    }
                }
            }
        }
        counts
    }

    // A letter written in a quiet changes nothing but itself. For the lead
    // of a character of two bytes and one of three, and second reads that
    // start with a byte of each kind, the output is that of one read, or
    // that output with the letter more where the one read drops it with a
    // run of cut-off controls past the carry limit. So it is after another
    // letter written in a quiet, and after a character in front of the lead
    // in its read, which the highlighter holds as cut off (one with no byte
    // that opens a control outside a UTF-8 locale), here with the shorter
    // second reads and more output after them. A sweep over every lead from
    // C3 to F4 and every byte is too slow to run here.
    #[test]
    fn a_letter_written_in_a_quiet_gives_the_output_of_one_read() {
        let bytes = [
            0x00, 0x07, 0x0a, 0x18, 0x1b, 0x20, 0x5b, 0x7f, 0x80, 0x85, 0x90, 0x9b, 0x9c, 0x9d,
            0x9f, 0xa0, 0xa9, 0xbf, 0xc2, 0xe2, 0xe9, 0xf0, 0xff,
        ];
        let seconds = sweep_second_reads(bytes.into_iter());
        let short = seconds
            .iter()
            .filter(|read| read.len() <= 64)
            .cloned()
            .collect::<Vec<_>>();
        // With more output after the second read, and with the output ending
        // there; after a letter written ahead, and after a character in front
        // of the lead, with more output.
        let check =
            |ahead: Option<u8>, before: &[u8], leads: &[u8], seconds: &[Vec<u8>], tail: &[u8]| {
                let counts = letter_sweep(ahead, before, leads.iter().copied(), seconds, tail);
                assert!(
                    counts.other.is_empty(),
                    "{ahead:02x?} {before:02x?} {tail:02x?}: {:#?}",
                    counts.other
                );
                for ((mode, second), leads) in &counts.letter_only {
                    assert!(
                        second.contains(" x [1b, 28, e2, 80]"),
                        "{ahead:02x?} {before:02x?} {tail:02x?}: {mode:?}, {second}: {leads:02x?}"
                    );
                }
                assert_eq!(
                    counts.equal + counts.letter_only.values().map(Vec::len).sum::<usize>(),
                    counts.cases
                );
            };
        check(None, b"", &[0xc3, 0xe9], &seconds, b"z\n");
        check(None, b"", &[0xc3, 0xe9], &seconds, b"");
        check(Some(0xe9), b"", &[0xc3, 0xe9], &short, b"z\n");
        check(None, b"\xe2\x80", &[0xe9], &short, b"z\n");
    }

    // A lone `C2` that ends a read waits for the next read, as before. It is
    // the one lead that the filters read with the byte after it as a C1
    // control in every locale, so the next read can make it part of a
    // control that one read removes. `E9` in its place is written, after the
    // quiet or as the echo of its key.
    #[test]
    fn a_lone_c2_that_ends_a_read_waits_for_the_next_read() {
        use LetterStep::{Quiet, Read};
        for second in [
            &b"\x9b31mred\x1b[0m z\n\xe9\n"[..],
            b"\x9b31mred\x1b[0m z\n",
            b"\x9d0;T\x07z\n\xe9\n",
            b"\x9d0;T\x07\x1b[31m\xc2x\n",
            b"\x9b",
            b"\x9b31",
            b"z\n",
        ] {
            for (lead, shown) in [(0xc2, &b"ab"[..]), (0xe9, b"ab\xe9")] {
                let first = [b"ab", &[lead][..]].concat();
                let script = [Read(&first), Quiet, Read(second)];
                for mode in MODES {
                    for interactive in [true, false] {
                        let (at_steps, written) =
                            written_with_letter(&script, mode, interactive, false, None);
                        assert_eq!(
                            super::strip_ansi(&at_steps[2]),
                            shown,
                            "{lead:02x} {second:02x?}, {mode:?}, interactive {interactive}"
                        );
                        if lead == 0xc2 {
                            assert_eq!(
                                written,
                                written_without_quiet(&script, mode, interactive, false),
                                "{second:02x?}, {mode:?}, interactive {interactive}"
                            );
                        }
                    }
                }
            }
        }
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let master = std::os::fd::AsRawFd::as_raw_fd(&pty.master);
        for (lead, shown) in [(0xc2, &b""[..]), (0xe9, b"\xe9")] {
            for mode in MODES {
                let typed_input = std::sync::Arc::new(Mutex::new(vec![lead]));
                let (at_steps, _) = written_with_letter(
                    &[Read(&[lead]), Read(b"a")],
                    mode,
                    true,
                    false,
                    Some((master, std::sync::Arc::clone(&typed_input))),
                );
                assert_eq!(
                    super::strip_ansi(&at_steps[1]),
                    shown,
                    "{lead:02x} {mode:?}"
                );
                let consumed = typed_input.lock().expect("typed").is_empty();
                assert_eq!(consumed, !shown.is_empty(), "{lead:02x} {mode:?}");
            }
        }
    }

    // A letter that is the echo of a key just typed is written at once,
    // with the token held in front of it that is echo too, in the first read
    // and in a later one; the typed input is matched as for any echo, and
    // consumed. Output that is not that echo waits for the quiet as before.
    #[test]
    fn a_typed_latin1_letter_is_written_with_its_echo() {
        use LetterStep::{Read, Typed};
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let master = std::os::fd::AsRawFd::as_raw_fd(&pty.master);
        for prompt in [&b""[..], b"$ "] {
            for (echo, typed, shown) in [
                (&b"\xe9"[..], &b"\xe9"[..], &b"\xe9"[..]),
                (b"caf\xe9", b"caf\xe9", b"caf\xe9"),
                (b"\xc3", b"\xc3", b"\xc3"),
                (b"\xe9", b"x", b""),
            ] {
                let mut script = vec![Read(prompt), Read(echo), Read(b"a")];
                if prompt.is_empty() {
                    script.remove(0);
                }
                let after_echo = script.len() - 1;
                for mode in MODES {
                    let typed_input = std::sync::Arc::new(Mutex::new(typed.to_vec()));
                    let (at_steps, written) = written_with_letter(
                        &script,
                        mode,
                        true,
                        false,
                        Some((master, std::sync::Arc::clone(&typed_input))),
                    );
                    assert_eq!(
                        super::strip_ansi(&at_steps[after_echo]),
                        [prompt, shown].concat(),
                        "{prompt:02x?} {echo:02x?} {mode:?}"
                    );
                    assert_eq!(
                        super::strip_ansi(&written),
                        [prompt, echo, b"a"].concat(),
                        "{prompt:02x?} {echo:02x?} {mode:?}"
                    );
                    let consumed = typed_input.lock().expect("typed").is_empty();
                    assert_eq!(
                        consumed,
                        !shown.is_empty(),
                        "{prompt:02x?} {echo:02x?} {mode:?}"
                    );
                }
                // In a UTF-8 locale the byte is not a character yet.
                let typed_input = std::sync::Arc::new(Mutex::new(typed.to_vec()));
                let (at_steps, _) = written_with_letter(
                    &script,
                    (false, false),
                    true,
                    true,
                    Some((master, typed_input)),
                );
                assert!(
                    !super::strip_ansi(&at_steps[after_echo]).ends_with(&echo[echo.len() - 1..]),
                    "{prompt:02x?} {echo:02x?} in a UTF-8 locale"
                );
            }
        }
        // A letter typed twice, and two letters: the echo of the second comes
        // while the first, written, is still the start of the carry.
        for typed in [&b"\xe4\xe4"[..], b"\xe9\xe8"] {
            let script = [
                Read(&typed[..1]),
                Typed(&typed[1..]),
                Read(&typed[1..]),
                Read(b"a"),
            ];
            for mode in MODES {
                let typed_input = std::sync::Arc::new(Mutex::new(typed[..1].to_vec()));
                let (at_steps, written) = written_with_letter(
                    &script,
                    mode,
                    true,
                    false,
                    Some((master, std::sync::Arc::clone(&typed_input))),
                );
                assert_eq!(
                    super::strip_ansi(&at_steps[1]),
                    &typed[..1],
                    "{typed:02x?} {mode:?}"
                );
                assert_eq!(
                    super::strip_ansi(&at_steps[2]),
                    typed,
                    "{typed:02x?} {mode:?}"
                );
                assert_eq!(
                    super::strip_ansi(&written),
                    [typed, b"a"].concat(),
                    "{typed:02x?} {mode:?}"
                );
                assert!(
                    typed_input.lock().expect("typed").is_empty(),
                    "{typed:02x?} {mode:?}"
                );
            }
        }
    }

    // A file read in has no quiet time: a letter at the end of a read waits
    // for the next read there, as before. The same input with a quiet time
    // shows the letter, so the test sees one written.
    #[test]
    fn a_letter_read_from_a_file_waits_for_the_next_read() {
        let mut file = tempfile::tempfile().expect("temp file");
        std::io::Write::write_all(&mut file, b"abc\xe9x\n").expect("file writes");
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(config.path(), "rules: []\n").expect("config writes");
        for ((strip_ansi, sanitize), quiet) in MODES
            .into_iter()
            .flat_map(|mode| [(mode, false), (mode, true)])
        {
            let options = crate::cli::args::Options {
                profiles: vec!["generic".to_string()],
                no_auto_detect: true,
                no_dynamic_profile: true,
                config: Some(config.path().to_path_buf()),
                strip_ansi,
                sanitize,
                ..Default::default()
            };
            let holdback: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> = if quiet {
                Some(std::sync::Arc::new(|| true))
            } else {
                None
            };
            let input = super::InputSource {
                interactive: false,
                pty_fd: None,
                idle_fd: Some(std::os::fd::AsRawFd::as_raw_fd(&file)),
                recent_input: None,
                terminal: None,
                holdback,
            };
            let writer = SharedWriter::default();
            let mut reader = BlockingPointReader {
                chunk: Some(b"abc\xe9".to_vec()),
                written: writer.clone(),
                shown_while_blocked: None,
            };
            let prepared = super::prepare_session(&options, false).expect("session prepares");
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(false)));
            let result = super::highlight_stream(
                &mut reader,
                &mut writer.clone(),
                prepared,
                input,
                None,
                super::IoTrace::open(None).expect("no-op trace"),
                None,
            );
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
            result.expect("stream succeeds");
            let shown = reader.shown_while_blocked.expect("blocking snapshot");
            assert_eq!(
                shown.contains(&0xe9),
                quiet,
                "{:?}, quiet {quiet}: {shown:02x?}",
                (strip_ansi, sanitize)
            );
            assert_eq!(super::strip_ansi(&writer.0.borrow()), b"abc\xe9");
        }
    }

    // The letter is not written while a string past its limit is being
    // dropped, as the read loop holds more than that one byte then. No read
    // seen so far leaves the carry at one such byte in that state, so the
    // state is set up here.
    #[test]
    fn a_letter_waits_while_a_string_is_dropped() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(false)));
        let state = super::ChunkFilterState {
            carry: vec![0xe9],
            ..Default::default()
        };
        assert_eq!(state.held_letter(), Some(0xe9));
        let mut dropping = super::ChunkFilterState::default();
        let mut string = b"\x1b]0;".to_vec();
        string.resize(super::MAX_INCOMPLETE_ESCAPE_BYTES + 1, b'a');
        for part in string.chunks(8192) {
            super::prepare_chunk(part, false, false, &mut dropping);
        }
        assert!(dropping.oversized_string_controls.takes_next_read());
        dropping.carry = vec![0xe9];
        assert_eq!(dropping.held_letter(), None);
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A character the highlighter holds as cut off in front of a typed
    // letter is drawn with the letter, so the keys typed must match it too:
    // a read that ends in such a character and the letter, where only the
    // letter was typed, draws nothing at once. Two letters typed and echoed
    // in one read are drawn at once.
    #[test]
    fn a_character_cut_off_in_front_of_a_typed_letter_is_drawn_only_as_echo() {
        use LetterStep::{Read, Typed};
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let master = std::os::fd::AsRawFd::as_raw_fd(&pty.master);
        for (echo, typed, shown) in [
            (&b"\xe2\x80\xe9"[..], &b"\xe9"[..], &b""[..]),
            (b"\xe4\xe9", b"\xe9", b""),
            (b"\xe4\xe9", b"\xe4\xe9", b"\xe4\xe9"),
        ] {
            for mode in MODES {
                let typed_input = std::sync::Arc::new(Mutex::new(typed.to_vec()));
                let (at_steps, written) = written_with_letter(
                    &[Read(echo), Read(b"a")],
                    mode,
                    true,
                    false,
                    Some((master, std::sync::Arc::clone(&typed_input))),
                );
                assert_eq!(
                    super::strip_ansi(&at_steps[1]),
                    shown,
                    "{echo:02x?} {typed:02x?} {mode:?}"
                );
                let consumed = typed_input.lock().expect("typed").is_empty();
                assert_eq!(
                    consumed,
                    !shown.is_empty(),
                    "{echo:02x?} {typed:02x?} {mode:?}"
                );
                let typed_input = std::sync::Arc::new(Mutex::new(typed.to_vec()));
                let one = written_with_letter(
                    &[Read(&[echo, b"a"].concat())],
                    mode,
                    true,
                    false,
                    Some((master, typed_input)),
                );
                assert_eq!(written, one.1, "{echo:02x?} {typed:02x?} {mode:?}");
            }
        }
        // After a letter written as the echo of its key, a character held is
        // matched as any other: the second `E9` of `x E9 E8` was not typed
        // there.
        for mode in MODES {
            let typed_input = std::sync::Arc::new(Mutex::new(b"\xe9".to_vec()));
            let script = [
                Read(b"\xe9"),
                Typed(b"\xe9x\xe8"),
                Read(b"x\xe9\xe8"),
                Read(b"a"),
            ];
            let (at_steps, written) = written_with_letter(
                &script,
                mode,
                true,
                false,
                Some((master, std::sync::Arc::clone(&typed_input))),
            );
            assert_eq!(super::strip_ansi(&at_steps[2]), b"\xe9x", "{mode:?}");
            assert_eq!(super::strip_ansi(&written), b"\xe9x\xe9\xe8a", "{mode:?}");
        }
    }

    // The letter is not written while the highlighter holds output in front
    // of it that is not a character the letter shows to be whole: written,
    // it would come before that output. The read loop draws such a tail
    // first, so the state is set up here.
    #[test]
    fn a_letter_waits_while_the_highlighter_holds_output_in_front_of_it() {
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            ..Default::default()
        };
        let mut session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut written = Vec::new();
        session
            .push(
                &mut written,
                &trace,
                &crate::highlight::AnsiChunk::from_slice(b"abc"),
            )
            .expect("push");
        assert!(session.streaming.holds_output(), "the word is held");
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(false)));
        let mut state = super::ChunkFilterState {
            carry: vec![0xe9],
            ..Default::default()
        };
        super::write_held_letter(&mut session, &mut state, &mut written, &trace, b"test")
            .expect("write");
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        assert!(!written.contains(&0xe9), "{written:02x?}");
        assert_eq!(state.written_letter, super::WrittenLetter::None);
    }

    // GNU screen and tmux read `ESC k title ST` as the window title. With
    // --sanitize it is removed like the other title strings, wherever the
    // reads fall; without it the bytes pass through untouched.
    #[test]
    fn sanitize_drops_a_screen_title_string_however_the_reads_fall() {
        for input in [
            b"one \x1bktitle\x1b\\two\n".as_slice(),
            // C0 controls that keep the terminal in the escape state.
            b"one \x1b\x00ktitle\x1b\\two\n".as_slice(),
            // Ended by another escape, and never ended at all.
            b"one \x1bktitle\x1b[1mtwo\n".as_slice(),
            b"one \x1bktitle two\n".as_slice(),
        ] {
            let whole = run_chunk_pipeline(&[input], ChunkPipeline::Sanitize);
            assert!(
                !whole.windows(5).any(|window| window == b"title"),
                "{:?} left the title in {:?}",
                input.escape_ascii().to_string(),
                whole.escape_ascii().to_string()
            );
            assert!(
                whole.starts_with(b"one "),
                "{:?}",
                whole.escape_ascii().to_string()
            );
            assert_eq!(
                run_chunk_pipeline(&[input], ChunkPipeline::Preserve),
                input,
                "without --sanitize the bytes pass through"
            );
            for split in 1..input.len() {
                let (first, second) = input.split_at(split);
                for pipeline in [ChunkPipeline::Sanitize, ChunkPipeline::Preserve] {
                    assert_eq!(
                        run_chunk_pipeline(&[first, second], pipeline),
                        run_chunk_pipeline(&[input], pipeline),
                        "split at {split} of {:?}",
                        input.escape_ascii().to_string()
                    );
                }
            }
            let bytes: Vec<&[u8]> = input.chunks(1).collect();
            assert_eq!(
                run_chunk_pipeline(&bytes, ChunkPipeline::Sanitize),
                whole,
                "one byte per read of {:?}",
                input.escape_ascii().to_string()
            );
        }
        assert_eq!(
            run_chunk_pipeline(&[b"one \x1bktitle\x1b\\two\n"], ChunkPipeline::Sanitize),
            b"one two\n"
        );
    }

    // Where a read boundary falls inside a UTF-8 character or a string payload
    // must not change what reaches the terminal.
    #[test]
    fn read_boundaries_inside_characters_and_payloads_do_not_change_output() {
        for input in [
            // A C1-valued byte that may complete a character inside a CSI.
            b"\x1b[\xe2\x9d\\".as_slice(),
            // An ESC whose next character is cut off by the read.
            b"\x90\x1b\xe2\x90\x9d".as_slice(),
            // A C1 byte inside a terminated OSC payload.
            b"\x1b]0;\x90t\x07visible\x1b\\after".as_slice(),
        ] {
            for pipeline in [
                ChunkPipeline::Library,
                ChunkPipeline::Preserve,
                ChunkPipeline::Sanitize,
                ChunkPipeline::Strip,
            ] {
                let whole = run_chunk_pipeline(&[input], pipeline);
                let bytewise: Vec<&[u8]> = input.chunks(1).collect();
                assert_eq!(
                    run_chunk_pipeline(&bytewise, pipeline),
                    whole,
                    "{pipeline:?} bytewise {input:02x?}"
                );
                for split in 1..input.len() {
                    let (first, second) = input.split_at(split);
                    assert_eq!(
                        run_chunk_pipeline(&[first, second], pipeline),
                        whole,
                        "{pipeline:?} split at {split} of {input:02x?}"
                    );
                }
            }
        }

        assert_eq!(
            run_chunk_pipeline(
                &[b"\x1b]0;\x90t\x07vis", b"ible\x1b\\after"],
                ChunkPipeline::Sanitize
            ),
            b"visible\x1b\\after"
        );
        assert_eq!(
            super::incomplete_sanitize_start(b"\x1b]0;\x90t\x07vis"),
            None
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum VtState {
        Ground,
        Escape,
        Intermediate,
        Csi,
        SingleShift,
        String { allows_bel: bool },
    }

    /// Width of the UTF-8 character starting at `idx`, or of the rest of
    /// `bytes` when the end cuts off a character that later bytes could still
    /// complete. E0, ED, F0 and F4 take a narrower first continuation byte.
    fn utf8_text_width(bytes: &[u8], idx: usize) -> Option<usize> {
        let (width, first_continuation) = match bytes[idx] {
            0xc2..=0xdf => (2, 0x80..=0xbf),
            0xe0 => (3, 0xa0..=0xbf),
            0xed => (3, 0x80..=0x9f),
            0xe1..=0xef => (3, 0x80..=0xbf),
            0xf0 => (4, 0x90..=0xbf),
            0xf4 => (4, 0x80..=0x8f),
            0xf1..=0xf3 => (4, 0x80..=0xbf),
            _ => return None,
        };
        match bytes.get(idx..idx + width) {
            Some(character) => std::str::from_utf8(character).is_ok().then_some(width),
            None => bytes[idx + 1..]
                .iter()
                .enumerate()
                .all(|(position, byte)| {
                    if position == 0 {
                        first_continuation.contains(byte)
                    } else {
                        (0x80..=0xbf).contains(byte)
                    }
                })
                .then_some(bytes.len() - idx),
        }
    }

    /// An independent model of how a VT parser walks `bytes`, with C1 controls
    /// recognized raw or UTF-8 encoded unless they belong to a UTF-8 character,
    /// and with the highlighter's rule that a single shift is still waiting
    /// for its character until a printable byte or a line ending. With
    /// `raw_c1_at_end`, a character cut off by the end is read byte by byte, so
    /// its C1-valued bytes act as raw controls. Returns the offset of the first
    /// string control it opens and the state it ends in.
    fn walk_vt_parser(bytes: &[u8], raw_c1_at_end: bool) -> (Option<usize>, VtState) {
        let mut state = VtState::Ground;
        let mut first_string = None;
        let mut idx = 0;
        while idx < bytes.len() {
            let byte = bytes[idx];
            let mut text_width = utf8_text_width(bytes, idx);
            if text_width.is_some_and(|width| idx + width == bytes.len())
                && std::str::from_utf8(&bytes[idx..]).is_err()
            {
                if !raw_c1_at_end {
                    // A character cut off by the end leaves the state as it is.
                    break;
                }
                text_width = None;
            }
            let c1 = match byte {
                0xc2 if matches!(bytes.get(idx + 1), Some(0x80..=0x9f)) => {
                    Some((bytes[idx + 1], 2))
                }
                0x80..=0x9f => Some((byte, 1)),
                _ => None,
            };

            if let VtState::String { allows_bel } = state {
                state = match (byte, c1) {
                    (_, Some((0x9c, width))) => {
                        idx += width;
                        VtState::Ground
                    }
                    (0x07, _) if allows_bel => VtState::Ground,
                    (0x18 | 0x1a, _) => VtState::Ground,
                    (0x1b, _) => VtState::Escape,
                    _ => {
                        idx += text_width.unwrap_or(1);
                        continue;
                    }
                };
                if c1.is_none() {
                    idx += 1;
                }
                continue;
            }

            if state != VtState::Ground && byte >= 0x80 {
                let is_csi_text = state == VtState::Csi && c1.is_none();
                if !is_csi_text {
                    if state == VtState::SingleShift && c1.is_none() {
                        // The shifted character completes the single shift.
                        state = VtState::Ground;
                        idx += text_width.unwrap_or(1);
                        continue;
                    }
                    // A C1 control or other non-ASCII byte ends the sequence
                    // and is read again.
                    state = VtState::Ground;
                    continue;
                }
                idx += text_width.unwrap_or(1);
                continue;
            }

            match state {
                VtState::Ground => {
                    if byte == 0x1b {
                        state = VtState::Escape;
                    } else if let Some((control, width)) = c1 {
                        match control {
                            0x8e | 0x8f => state = VtState::SingleShift,
                            0x9b => state = VtState::Csi,
                            0x90 | 0x98 | 0x9d | 0x9e | 0x9f => {
                                first_string.get_or_insert(idx);
                                state = VtState::String {
                                    allows_bel: control == 0x9d,
                                };
                            }
                            _ => {}
                        }
                        idx += width;
                        continue;
                    } else if let Some(width) = text_width {
                        idx += width;
                        continue;
                    }
                }
                VtState::Escape => {
                    state = match byte {
                        0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f | 0x1b => VtState::Escape,
                        b'[' => VtState::Csi,
                        b'N' | b'O' => VtState::SingleShift,
                        b']' | b'P' | b'X' | b'^' | b'_' => {
                            first_string.get_or_insert(idx);
                            VtState::String {
                                allows_bel: byte == b']',
                            }
                        }
                        0x20..=0x2f => VtState::Intermediate,
                        _ => VtState::Ground,
                    };
                }
                VtState::Intermediate => {
                    state = match byte {
                        0x1b => VtState::Escape,
                        0x18 | 0x1a | 0x30..=0x7e => VtState::Ground,
                        _ => VtState::Intermediate,
                    };
                }
                VtState::Csi => {
                    state = match byte {
                        0x1b => VtState::Escape,
                        0x18 | 0x1a | 0x40..=0x7e => VtState::Ground,
                        _ => VtState::Csi,
                    };
                }
                VtState::SingleShift => {
                    state = match byte {
                        0x1b => VtState::Escape,
                        b'\r' | b'\n' => {
                            // A line ending is not the shifted character.
                            state = VtState::Ground;
                            continue;
                        }
                        0x00..=0x1f | 0x7f if !matches!(byte, 0x18 | 0x1a) => VtState::SingleShift,
                        _ => VtState::Ground,
                    };
                }
                VtState::String { .. } => unreachable!("handled above"),
            }
            idx += 1;
        }
        (first_string, state)
    }

    struct XorShift(u64);

    impl XorShift {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }
    }

    // Read boundaries must not change what reaches the terminal, and
    // --sanitize output must never let a terminal open a string control,
    // however escapes, C0/C1 controls and UTF-8 are interleaved.
    #[test]
    fn chunking_never_changes_filtered_output_and_sanitize_opens_no_string() {
        const FRAGMENTS: &[&[u8]] = &[
            b"\x1b",
            b"\x1b[",
            b"\x1b]",
            b"\x1bP",
            b"\x1bX",
            b"\x1b^",
            b"\x1b_",
            b"\x1b\\",
            b"\x1bN",
            b"\x1b(",
            b"\x1b ",
            b"\x07",
            b"\x18",
            b"\x1a",
            b"\x00",
            b"\r",
            b"\n",
            b"\r\n",
            b"\x7f",
            b"\x01",
            b"[",
            b"]",
            b"P",
            b"\\",
            b";",
            b"0",
            b"1",
            b"m",
            b"J",
            b"a",
            b"z",
            b" ",
            b"\x9b",
            b"\x9d",
            b"\x90",
            b"\x9c",
            b"\x8e",
            b"\xc2\x9b",
            b"\xc2\x9d",
            b"\xc2\x9c",
            b"\xc2",
            "\u{e9}".as_bytes(),
            "\u{4e2d}".as_bytes(),
            "\u{275c}".as_bytes(),
            b"\xe2",
            b"\xe2\x9d",
            b"\xe0",
            b"\xed",
            b"\xf0",
            b"\xf0\x9f",
            b"\xf4",
            b"\x9f",
            b"\x9b\xf0\x9f\xc2",
            b"\x9b\xf0\x9f\xc2\x9c",
            b"\xff",
            // Latin-1 characters that xterm reads after ESC as string
            // introducers, ST and CSI, UTF-8 encoded and raw.
            b"\xc3",
            "\u{dd}".as_bytes(),
            "\u{d0}".as_bytes(),
            "\u{dc}".as_bytes(),
            "\u{db}".as_bytes(),
            b"\xdd",
            b"\xd0",
            b"\xdf",
            b"\x1b\xc3\x9d0;t\x07",
            b"\x1b\x00\xdd0;t\x07",
            b"\x1b\x1b\xc3\x90q\x1b\\",
            // UTF-8 C1 controls, which xterm ignores after ESC, and strings
            // that the byte after them would open there.
            b"\xc2\x80",
            b"\xc2\x8e",
            b"\x1b\xc2\x80]0;t\x07",
            b"\x1b\x00\xc2\x9b]0;t\x07",
            b"\x1b\xc2\x80\xc2\x81]0;t\x07",
            b"\x1b\xc2\x80\xc3\x9d0;t\x07",
            // Raw C1 controls, which xterm in UTF-8 mode and Alacritty also
            // ignore after ESC.
            b"\x1b\x80]0;x\x07",
            b"\x1b\x9b]",
            b"\x1b\x00\x8e]",
            // DOCS, which can switch xterm out of UTF-8.
            b"\x1b%@",
            b"\x1b%/G",
            b"\x1b%",
            b"%",
            // CSIs that hold a byte from 80 up, which xterm in UTF-8 mode
            // reads as the ASCII byte it mirrors or ignores, controls that an
            // ESC dropped before such a byte cancelled, and changes to DEC
            // private mode 42, which can also switch xterm out of UTF-8.
            b"\x1b[?4",
            b"?42",
            b"h",
            b"l",
            b"r",
            "\u{b2}".as_bytes(),
            b"\xb2",
            "\u{301}".as_bytes(),
            b"\x1b[?4\xc2\xb2h",
            b"\x1b[?4\xc2\x802h",
            b"\x1b[?4\x1b\xc2\xb2h",
            b"\x1b[1\x1b\xc3\x9e",
            b"\x1b[?42h",
            b"\x1b\x00[?1;042l",
            b"\x9b?42r",
            b"\xc2\x9b?1:42h",
            b"\x1b[?;;;;;;;;;;;;;;;;;;;;;;;;;;;;;4;2h",
            b"\x1b[31m",
            b"\x1b[0m",
            b"\x1b]0;title\x07",
            b"\x1b\x00]2;title\x07",
            b"\x1bPq\x1b\\",
            b"router# show ip\n",
        ];
        const PIPELINES: [ChunkPipeline; 4] = [
            ChunkPipeline::Library,
            ChunkPipeline::Preserve,
            ChunkPipeline::Sanitize,
            ChunkPipeline::Strip,
        ];

        let mut rng = XorShift(0x5eed_1e55_c0de_d00d);
        for case in 0..600 {
            let mut input = Vec::new();
            let large = case % 50 == 49;
            let fragments = if large { 2500 } else { 1 + rng.below(40) };
            for _ in 0..fragments {
                input.extend_from_slice(FRAGMENTS[rng.below(FRAGMENTS.len())]);
                if large && rng.below(8) == 0 {
                    input.extend_from_slice(b"\x1b[32mline\x1b[0m\n");
                }
            }

            let mut chunkings: Vec<Vec<&[u8]>> =
                vec![vec![input.as_slice()], input.chunks(8192).collect()];
            let mut random = Vec::new();
            let mut start = 0;
            while start < input.len() {
                let len = 1 + rng.below(if large { 2048 } else { 16 });
                let end = input.len().min(start + len);
                random.push(&input[start..end]);
                start = end;
            }
            chunkings.push(random);
            if !large {
                chunkings.push(input.chunks(1).collect());
            }

            for pipeline in PIPELINES {
                let expected = run_chunk_pipeline(&chunkings[0], pipeline);
                for chunks in &chunkings[1..] {
                    let output = run_chunk_pipeline(chunks, pipeline);
                    assert!(
                        output == expected,
                        "{pipeline:?} output depends on {} reads of {input:02x?}:\n{output:02x?}\n{expected:02x?}",
                        chunks.len()
                    );
                }
                // A pending single shift only selects the character set of the
                // next character, and a non-ASCII byte after ESC ends the escape
                // even when the end cuts its character off. Such a character can
                // also hold a C1-valued byte that the bytes dropped after it at
                // EOF showed to be a control, as an 8-bit terminal reads it.
                // Every other state is an open sequence.
                let (first_string, end_state) = walk_vt_parser(&expected, false);
                let ends_in_partial_char = (1..=3).any(|len| {
                    len <= expected.len()
                        && super::is_incomplete_utf8_prefix(&expected[expected.len() - len..])
                });
                let settled =
                    |state: VtState| matches!(state, VtState::Ground | VtState::SingleShift);
                assert!(
                    settled(end_state)
                        || (ends_in_partial_char
                            && (matches!(end_state, VtState::Escape | VtState::Intermediate)
                                || settled(walk_vt_parser(&expected, true).1))),
                    "{pipeline:?} left the terminal in {end_state:?} for {input:02x?}: {expected:02x?}"
                );
                if !large
                    && matches!(pipeline, ChunkPipeline::Library | ChunkPipeline::Preserve)
                    && walk_vt_parser(&input, false).1 == VtState::Ground
                {
                    // Nothing is left open at the end, so a highlighter with no
                    // rules must pass every byte through.
                    assert!(
                        expected == input,
                        "{pipeline:?} changed complete input {input:02x?}:\n{expected:02x?}"
                    );
                }
                if matches!(pipeline, ChunkPipeline::Sanitize | ChunkPipeline::Strip) {
                    assert_eq!(
                        first_string, None,
                        "{pipeline:?} let a string control through for {input:02x?}: {expected:02x?}"
                    );
                    assert_eq!(
                        escape_before_non_ascii_byte(&expected),
                        None,
                        "{pipeline:?} let a terminal read ESC with a non-ASCII byte for {input:02x?}: {expected:02x?}"
                    );
                    assert_eq!(
                        docs_escape(&expected),
                        None,
                        "{pipeline:?} let DOCS through for {input:02x?}: {expected:02x?}"
                    );
                    assert_eq!(
                        csi_that_could_switch_xterm_out_of_utf8(&expected),
                        None,
                        "{pipeline:?} let a CSI with a byte from 80 up or DECNRCM through for {input:02x?}: {expected:02x?}"
                    );
                }
            }
        }
    }

    /// Where the C0 controls and DEL that a VT parser executes or ignores in
    /// the escape state end, from `idx` on.
    fn skip_escape_state_controls(bytes: &[u8], mut idx: usize) -> usize {
        while matches!(
            bytes.get(idx),
            Some(0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f)
        ) {
            idx += 1;
        }
        idx
    }

    /// The offset of an ESC that, past its escape-state controls, is followed
    /// by a byte from 80 up that does not start a C1 string control. xterm
    /// looks a byte in A0-FF, or the character it starts, up in the Latin-1
    /// half of its escape table, which mirrors ASCII and so holds string
    /// introducers, CSI and ST. In UTF-8 mode it ignores a C1 control there,
    /// UTF-8 encoded or a lone raw byte, and Alacritty ignores every byte from
    /// 80 up, so the byte after that selects the sequence instead. An ESC
    /// before a C1 string control opens the string, which the string check
    /// finds.
    fn escape_before_non_ascii_byte(bytes: &[u8]) -> Option<usize> {
        (0..bytes.len())
            .filter(|&start| bytes[start] == 0x1b)
            .find(|&start| {
                let next = skip_escape_state_controls(bytes, start + 1);
                let control = match bytes.get(next..) {
                    Some([0xc2, control @ 0x80..=0x9f, ..] | [control @ 0x80..=0x9f, ..]) => {
                        Some(*control)
                    }
                    _ => None,
                };
                bytes.get(next).is_some_and(|byte| *byte >= 0x80)
                    && !control
                        .is_some_and(|control| matches!(control, 0x90 | 0x98 | 0x9d | 0x9e | 0x9f))
            })
    }

    /// The offset of an ESC that, past its escape-state controls, starts a
    /// DOCS sequence, which can switch xterm out of UTF-8.
    fn docs_escape(bytes: &[u8]) -> Option<usize> {
        (0..bytes.len()).find(|&start| {
            bytes[start] == 0x1b
                && bytes.get(skip_escape_state_controls(bytes, start + 1)) == Some(&b'%')
        })
    }

    /// The offset of a CSI that holds a byte from 80 up, which xterm in UTF-8
    /// mode reads as the ASCII byte it mirrors or ignores and Alacritty
    /// ignores, or that sets, resets or restores DEC private mode 42, which
    /// can switch xterm out of UTF-8. A CSI starts at ESC [, past escape-state
    /// controls, or at a C1 CSI outside a UTF-8 character, and runs on past C0
    /// controls, DEL and every byte from 80 up to its final byte, CAN, SUB or
    /// ESC.
    fn csi_that_could_switch_xterm_out_of_utf8(bytes: &[u8]) -> Option<usize> {
        let mut idx = 0;
        while idx < bytes.len() {
            let parameters = match bytes[idx..] {
                [0x1b, ..] => {
                    let introducer = skip_escape_state_controls(bytes, idx + 1);
                    (bytes.get(introducer) == Some(&b'[')).then_some(introducer + 1)
                }
                [0xc2, 0x9b, ..] => Some(idx + 2),
                [0x9b, ..] => Some(idx + 1),
                _ => None,
            };
            let Some(parameters) = parameters else {
                idx += utf8_text_width(bytes, idx).unwrap_or(1);
                continue;
            };
            let end = bytes[parameters..]
                .iter()
                .position(|byte| matches!(byte, 0x18 | 0x1a | 0x1b | 0x40..=0x7e))
                .map_or(bytes.len(), |offset| parameters + offset);
            if bytes[parameters..end].iter().any(|byte| *byte >= 0x80) {
                return Some(idx);
            }
            if matches!(bytes.get(end), Some(b'h' | b'l' | b'r'))
                && sets_dec_private_mode_42(&bytes[parameters..end])
            {
                return Some(idx);
            }
            idx = end;
        }
        None
    }

    /// True when xterm reads `parameters`, the bytes of a CSI before a final
    /// h, l or r, as DEC private modes that include 42. It runs C0 controls
    /// and ignores DEL there, ignores the whole sequence at an intermediate or
    /// a second private marker, and keeps 30 parameters, reading every digit
    /// after the 30th into it. A `:` counts as a `;`.
    fn sets_dec_private_mode_42(parameters: &[u8]) -> bool {
        let mut bytes = parameters
            .iter()
            .filter(|byte| !matches!(byte, 0x00..=0x1f | 0x7f));
        if bytes.next() != Some(&b'?') {
            return false;
        }
        let mut values = vec![0u32];
        for byte in bytes {
            match byte {
                b'0'..=b'9' => {
                    let value = values.last_mut().expect("a parameter");
                    *value = (*value * 10 + u32::from(byte - b'0')).min(65_535);
                }
                b';' | b':' if values.len() < 30 => values.push(0),
                b';' | b':' => {}
                _ => return false,
            }
        }
        values.contains(&42)
    }

    /// Runs `chunks` through `highlight_stream` with `--sanitize` and no
    /// highlighting rules, one read per chunk, and returns what it wrote.
    /// With `idle_fd`, the interactive read loop waits on that descriptor
    /// before each read and draws its held-back output when it stays idle.
    fn run_sanitized_stream(
        chunks: &[&[u8]],
        interactive: bool,
        idle_fd: Option<std::os::fd::RawFd>,
        trace_path: Option<&std::path::Path>,
    ) -> Vec<u8> {
        struct ChunkedReader(std::collections::VecDeque<Vec<u8>>);
        impl std::io::Read for ChunkedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(mut chunk) = self.0.pop_front() else {
                    return Ok(0);
                };
                if chunk.len() > buf.len() {
                    self.0.push_front(chunk.split_off(buf.len()));
                }
                buf[..chunk.len()].copy_from_slice(&chunk);
                Ok(chunk.len())
            }
        }

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write temp config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            sanitize: true,
            ..Default::default()
        };
        let session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            interactive,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let input = super::InputSource {
            interactive,
            pty_fd: None,
            idle_fd,
            recent_input: None,
            terminal: None,
            holdback: None,
        };
        let trace = super::IoTrace::open(trace_path).expect("trace opens");
        let reader = ChunkedReader(chunks.iter().map(|chunk| chunk.to_vec()).collect());
        let mut output = Vec::new();
        super::highlight_stream(
            reader,
            &mut output,
            super::PreparedSession { session },
            input,
            None,
            trace,
            None,
        )
        .expect("highlight_stream succeeds");
        output
    }

    /// Asserts that `input` sanitizes to `expected` in one read, a byte per
    /// read, and split anywhere into two or three reads, through the per-read
    /// filter and through `highlight_stream`.
    fn assert_sanitized_at_every_read_split(input: &[u8], expected: &[u8]) {
        let mut chunkings: Vec<Vec<&[u8]>> = vec![vec![input], input.chunks(1).collect()];
        for split in 1..input.len() {
            let (first, second) = input.split_at(split);
            chunkings.push(vec![first, second]);
        }
        let mut three_reads = Vec::new();
        for split in 1..input.len() {
            for second_split in split + 1..input.len() {
                three_reads.push(vec![
                    &input[..split],
                    &input[split..second_split],
                    &input[second_split..],
                ]);
            }
        }
        for chunks in chunkings.iter().chain(&three_reads) {
            assert_eq!(
                run_chunk_pipeline(chunks, ChunkPipeline::Sanitize),
                expected,
                "{input:02x?} in reads {chunks:02x?}"
            );
        }
        for chunks in &chunkings {
            for interactive in [false, true] {
                assert_eq!(
                    run_sanitized_stream(chunks, interactive, None, None),
                    expected,
                    "interactive {interactive}: {input:02x?} in reads {chunks:02x?}"
                );
            }
        }
    }

    // The ESC and the Latin-1 character or C1 control that xterm would read
    // with it may arrive in different reads, with the ESC's controls split
    // anywhere and the character's UTF-8 bytes split from each other.
    // Wherever the reads split, --sanitize drops the ESC and reads the rest
    // on its own.
    #[test]
    fn sanitize_drops_escapes_before_latin1_characters_at_every_read_split() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"a\x1b\xc3\x9d0;title\x07b", b"a\xc3\x9d0;title\x07b"),
            (
                b"a\x1b\x00\xc3\x9d0;title\x07b",
                b"a\x00\xc3\x9d0;title\x07b",
            ),
            (b"a\x1b\x1b\xc3\x9d0;title\x07b", b"a\xc3\x9d0;title\x07b"),
            (b"a\x1b\xdd0;title\x07b", b"a\xdd0;title\x07b"),
            (b"a\x1b\xc3\x90q\x1b\\b", b"a\xc3\x90q\x1b\\b"),
            (
                b"a\x1b\x00\x1b\r\n\x7f\xd8x\x1b\\b",
                b"a\x00\r\n\x7f\xd8x\x1b\\b",
            ),
            (b"a\x1b[1\x1b\x00\xc3\x9e0;t\x07b", b"a\x00\xc3\x9e0;t\x07b"),
            (b"a\x1b]0;x\x1b\xc3\x9f0;t\x07b", b"a\xc3\x9f0;t\x07b"),
            // A UTF-8 C1 control, which xterm ignores after ESC, is read on
            // its own, and one that starts a string is dropped with it.
            (b"a\x1b\xc2\x80]0;title\x07b", b"a\xc2\x80]0;title\x07b"),
            (b"a\x1b\x00\xc2\x9b]0;t\x07b", b"a\x00\xc2\x9b]0;t\x07b"),
            (
                b"a\x1b\x1b\xc2\x80\xc2\x81]0;t\x07b",
                b"a\xc2\x80\xc2\x81]0;t\x07b",
            ),
            (
                b"a\x1b\xc2\x80\xc3\x9d0;t\x07b",
                b"a\xc2\x80\xc3\x9d0;t\x07b",
            ),
            (b"a\x1b[1\x1b\xc2\x8e]0;t\x07b", b"a\xc2\x8e]0;t\x07b"),
            (b"a\x1b\x00\xc2\x9d0;t\x07b", b"ab"),
            // So is a raw C1 control, which xterm in UTF-8 mode and Alacritty
            // ignore there too.
            (b"a\x1b\x80]0;title\x07b", b"a\x80]0;title\x07b"),
            (b"a\x1b\x9b]0;t\x07b", b"a\x9b]0;t\x07b"),
            (b"a\x1b\x00\x8e]0;t\x07b", b"a\x00\x8e]0;t\x07b"),
            (b"a\x1b\x1b\x80\x81]0;t\x07b", b"a\x80\x81]0;t\x07b"),
            (b"a\x1b\x00\x9d0;t\x07b", b"ab"),
            // Cut off by the end of the input, which leaves it whole, as it
            // would be without the ESC.
            (b"a\x1b\x00\xc3", b"a\x00\xc3"),
            (b"a\x1b\xc2", b"a\xc2"),
            (b"a\x1b\xe2\x9d", b"a\xe2\x9d"),
            (b"a\x1b\x07\xf0\x9f\x8e", b"a\x07\xf0\x9f\x8e"),
        ];
        for &(input, expected) in cases {
            assert_sanitized_at_every_read_split(input, expected);
        }

        let tail = super::MAX_INCOMPLETE_ESCAPE_BYTES + 16;
        for rest in [b"\xc3\x9d0;title\x07b".as_slice(), b"\xc2\x80]0;title\x07b"] {
            // The end of a string discarded as oversized, and the ESC that
            // ended it, replayed when it closed the previous read.
            let mut oversized_string = b"a\x1b]0;".to_vec();
            oversized_string.resize(tail, b'x');
            oversized_string.push(0x1b);
            oversized_string.extend_from_slice(rest);
            // A run of escape-state controls past the limit for an open escape.
            let mut long_controls = b"a\x1b".to_vec();
            long_controls.resize(tail, 0);
            long_controls.extend_from_slice(rest);
            for (input, expected) in [
                (oversized_string, [b"a", rest].concat()),
                (
                    long_controls.clone(),
                    [&long_controls[..1], &long_controls[2..]].concat(),
                ),
            ] {
                let splits = (1..input.len())
                    .filter(|split| *split < 8 || split % 1000 == 0 || split + 8 >= tail);
                for split in splits {
                    let (first, second) = input.split_at(split);
                    assert_eq!(
                        run_chunk_pipeline(&[first, second], ChunkPipeline::Sanitize),
                        expected,
                        "split at {split} of {} bytes",
                        input.len()
                    );
                }
                assert_eq!(run_sanitized_stream(&[&input], false, None, None), expected);
            }
        }
    }

    // A C1 control after a dropped ESC run goes on with the chain whose
    // control the run's first ESC cancelled. A string control that it reaches
    // drops the chain from that control, as the filter for oversized strings
    // does, so the output is the same for a short string and a long one, and
    // a chain that ends without one loses the ESC run and the control that it
    // cancelled, wherever the reads split.
    #[test]
    fn sanitize_keeps_the_chain_of_a_c1_control_after_a_dropped_escape_at_every_read_split() {
        let chains = [
            b"a\x1b[1\x1b\xc2\x9b".as_slice(),
            b"a\x1b(\x1b\x00\x8e",
            b"a\x9b1\x1b\x1b\x9b",
            b"a\x8f\x1b\xc2\x8f",
        ];
        for chain in chains {
            assert_sanitized_at_every_read_split(&[chain, b"\x1b]0;t\x07b"].concat(), b"ab");
            assert_sanitized_at_every_read_split(&[chain, b"\x1b]0;t\x07"].concat(), b"a");
        }
        for (input, expected) in [
            (
                b"a\x1b[1\x1b\xc2\x9b1mb".as_slice(),
                b"a\xc2\x9b1mb".as_slice(),
            ),
            (b"a\x8e\x1b\x00\x9b1mb", b"a\x00\x9b1mb"),
            (b"a\x1b(\x1b\x8fxb", b"a\x8fxb"),
        ] {
            assert_sanitized_at_every_read_split(input, expected);
        }

        let tail = super::MAX_INCOMPLETE_ESCAPE_BYTES + 16;
        for chain in chains {
            let mut input = [chain, b"\x1b]0;"].concat();
            input.resize(tail, b'x');
            input.extend_from_slice(b"\x07b");
            let splits = (1..input.len())
                .filter(|split| *split < 16 || split % 1000 == 0 || split + 8 >= tail);
            for split in splits {
                let (first, second) = input.split_at(split);
                assert_eq!(
                    run_chunk_pipeline(&[first, second], ChunkPipeline::Sanitize),
                    b"ab",
                    "split at {split} of {} bytes",
                    input.len()
                );
            }
            assert_eq!(run_sanitized_stream(&[&input], false, None, None), b"ab");
        }
    }

    /// Fails when a terminal that reads `output` would run a CSI that sets,
    /// resets or restores DEC private mode 42 (DECNRCM), a CSI that holds a
    /// byte from 80 up or a DOCS sequence such as `ESC % @`, each of which
    /// can take xterm out of UTF-8, or would open a string control (OSC,
    /// DCS, SOS, PM, APC), 7-bit or C1, which such a switch lets a later
    /// character open. `--sanitize` promises to write none of them.
    fn assert_no_switch_out_of_utf8(output: &[u8], case: &dyn std::fmt::Debug) {
        assert_eq!(
            csi_that_could_switch_xterm_out_of_utf8(output),
            None,
            "a CSI that can switch the terminal out of UTF-8 was written for {case:02x?}: {output:02x?}"
        );
        assert_eq!(
            docs_escape(output),
            None,
            "DOCS was written for {case:02x?}: {output:02x?}"
        );
        assert_eq!(
            walk_vt_parser(output, false).0,
            None,
            "a string control was opened for {case:02x?}: {output:02x?}"
        );
    }

    /// `reads` through the per-read filter and highlighter, and through
    /// `highlight_stream` with real reads, interactive or not: each must
    /// write `expected`, no switch out of UTF-8 and no string control.
    fn assert_sanitized_reads(reads: &[&[u8]], expected: &[u8]) {
        let mut outputs = vec![run_chunk_pipeline(reads, ChunkPipeline::Sanitize)];
        for interactive in [false, true] {
            outputs.push(run_sanitized_stream(reads, interactive, None, None));
        }
        for output in outputs {
            assert_no_switch_out_of_utf8(&output, &reads);
            assert!(
                output == expected,
                "reads {reads:02x?}:\n{output:02x?}\n{expected:02x?}"
            );
        }
    }

    // In a UTF-8 locale a CSI that a read leaves open more than 1 KiB (1024
    // bytes) after its first byte is not carried to the next read, apart
    // from a character cut off at the end, and --sanitize drops the lone
    // `C2` bytes in it. Up to 1.7.0 it wrote what was left, `ESC [` alone,
    // and the next read finished it: `?42h` there made a DECNRCM switch. Now
    // it writes the introducers of such a control as `^` and `^?`, so the
    // next read is text, however many reads the rest takes and whatever
    // filler the control held. A control within the limit is carried and
    // removed whole.
    #[test]
    fn sanitize_writes_no_mode_42_switch_after_a_csi_past_the_limit() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let lone_c2 = vec![0xc2; 1100];
        let mixed = [vec![0xc2; 600], vec![0; 600]].concat();
        let interleaved: Vec<u8> = [0xc2, 0].repeat(600);
        let nul_600 = vec![0; 600];
        let cases: &[(&[&[u8]], &[u8])] = &[
            (&[b"x\x1b[", &lone_c2, b"?42hy"], b"x^[?42hy"),
            (&[b"x\xc2\x9b", &lone_c2, b"?42hy"], b"x^??42hy"),
            (&[b"x\x1b[", &lone_c2, b"?42ly"], b"x^[?42ly"),
            (&[b"x\x1b[", &lone_c2, b"?42ry"], b"x^[?42ry"),
            (&[b"x\xc2\x9b", &lone_c2, b"?42ly"], b"x^??42ly"),
            (&[b"x\x1b[?4".as_slice(), &lone_c2, b"2hy"], b"x^[?42hy"),
            (&[b"x\x1b(\x1b[", &lone_c2, b"?42hy"], b"x^(^[?42hy"),
            (&[b"x\x1b[1\x1b[", &lone_c2, b"?42hy"], b"x^[1^[?42hy"),
            (&[b"x\x1b[", &lone_c2, b"\x1b]0;T\x07y"], b"x^[y"),
            // A color after such a control is written as text too.
            (&[b"x\x1b[", &lone_c2, b"31my"], b"x^[31my"),
        ];
        for &(parts, expected) in cases {
            let (first, rest) = (parts[..2].concat(), parts[2]);
            assert_sanitized_reads(&[&first, rest], expected);
            // With the rest in two reads.
            let (rest_start, rest_end) = rest.split_at(2);
            assert_sanitized_reads(&[&first, rest_start, rest_end], expected);
        }
        for filler in [&mixed, &interleaved] {
            let first = [b"x\x1b[".as_slice(), filler].concat();
            let expected = [b"x^[".as_slice(), &nul_600, b"?42hy"].concat();
            assert_sanitized_reads(&[&first, b"?42hy"], &expected);
        }

        // One read cut by the stream's own read size, 8192 bytes.
        let input = [b"x\x1b[".as_slice(), &[0xc2; 9000], b"?42hy"].concat();
        assert_sanitized_reads(&input.chunks(8192).collect::<Vec<_>>(), b"x^[?42hy");
        for interactive in [false, true] {
            let output = run_sanitized_stream(&[&input], interactive, None, None);
            assert_no_switch_out_of_utf8(&output, &input);
            assert_eq!(output, b"x^[?42hy");
        }

        // Cut anywhere: a CSI of up to 1024 bytes before a `C2` cut off
        // at the end of the read is carried and removed whole, a longer one
        // is written inert, and a read that holds the final byte removes it
        // whole.
        for (introducer, inert) in [
            (b"\x1b[".as_slice(), b"x^[?42hy".as_slice()),
            (b"\xc2\x9b", b"x^??42hy"),
        ] {
            let input = [b"x".as_slice(), introducer, &lone_c2, b"?42hy"].concat();
            let final_byte = input.len() - 2;
            let expected = |split| {
                if (1027..=final_byte).contains(&split) {
                    inert
                } else {
                    b"xy".as_slice()
                }
            };
            for split in 1..input.len() {
                let (first, second) = input.split_at(split);
                let output = run_chunk_pipeline(&[first, second], ChunkPipeline::Sanitize);
                assert_no_switch_out_of_utf8(&output, &format!("split at {split}"));
                assert!(output == expected(split), "split at {split}: {output:02x?}");
            }
            for split in [1026, 1027, final_byte, final_byte + 1] {
                let (first, second) = input.split_at(split);
                assert_sanitized_reads(&[first, second], expected(split));
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // What the change to a CSI past the limit leaves as it was: a control
    // within the limit is judged whole, filler that --sanitize keeps gave
    // these bytes before (the highlighter made the control inert), the
    // string introducers and DOCS are dropped, --strip-ansi and the default
    // mode write what they wrote, and outside a UTF-8 locale nothing changes.
    #[test]
    fn filters_keep_their_output_around_a_control_past_the_limit() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let lone_c2 = vec![0xc2; 1100];
        let nul = vec![0; 1100];
        let nul_1025 = vec![0; 1025];
        let ten_c2 = vec![0xc2; 10];
        let ten_nul = vec![0; 10];
        let with = |parts: &[&[u8]]| parts.concat();
        // The two reads, then what is written.
        let cases: Vec<([&[u8]; 3], Vec<u8>)> = vec![
            // Within the limit, so judged whole: removed for its C2 bytes,
            // kept with C0 controls.
            ([b"x\x1b[".as_slice(), &ten_c2, b"?42hy"], b"xy".to_vec()),
            ([b"x\x1b[".as_slice(), &ten_c2, b"31my"], b"xy".to_vec()),
            (
                [b"x\x1b[".as_slice(), &ten_nul, b"31my"],
                with(&[b"x\x1b[".as_slice(), &ten_nul, b"31my"]),
            ),
            // Past the limit with filler that is kept.
            (
                [b"x\x1b[".as_slice(), &nul, b"?42hy"],
                with(&[b"x^[".as_slice(), &nul, b"?42hy"]),
            ),
            (
                [b"x\x1b%".as_slice(), &nul, b"@y"],
                with(&[b"x^%".as_slice(), &nul, b"@y"]),
            ),
            (
                [b"x\x1b(".as_slice(), &nul, b"By"],
                with(&[b"x^(".as_slice(), &nul, b"By"]),
            ),
            (
                [b"x\x1bN".as_slice(), &nul, b"zy"],
                with(&[b"x^N".as_slice(), &nul, b"zy"]),
            ),
            (
                [b"x\xc2\x8e".as_slice(), &nul, b"zy"],
                with(&[b"x^?".as_slice(), &nul, b"zy"]),
            ),
            (
                [b"x\x1b[1\x1b[".as_slice(), &nul, b"?42hy"],
                with(&[b"x^[1^[".as_slice(), &nul, b"?42hy"]),
            ),
            // A C2 ends DOCS and an ESC before it, an ESC that C0 controls
            // keep open past the limit is dropped, and strings are dropped.
            ([b"x\x1b%".as_slice(), &lone_c2, b"@y"], b"x@y".to_vec()),
            (
                [b"x\x1b".as_slice(), &lone_c2, b"]0;T\x07y"],
                b"x]0;T\x07y".to_vec(),
            ),
            (
                [b"x\x1b".as_slice(), &nul_1025, b"]0;t\x07y"],
                with(&[b"x".as_slice(), &nul_1025, b"]0;t\x07y"]),
            ),
            (
                [b"x\x1b]".as_slice(), &lone_c2, b"0;t\x07y"],
                b"xy".to_vec(),
            ),
            (
                [b"x\x1bP".as_slice(), &lone_c2, b"q#0\x1b\\y"],
                b"xy".to_vec(),
            ),
            (
                [b"x\xc2\x9d".as_slice(), &lone_c2, b"0;t\x07y"],
                b"xy".to_vec(),
            ),
            (
                [b"x\xc2\x90".as_slice(), &lone_c2, b"q\xc2\x9cy"],
                b"xy".to_vec(),
            ),
        ];
        for (parts, expected) in &cases {
            let first = parts[..2].concat();
            if parts[1].len() < 1024 {
                assert_sanitized_reads(&[&parts.concat()], expected);
            }
            assert_sanitized_reads(&[&first, parts[2]], expected);
        }

        // --strip-ansi and the default mode.
        for (parts, stripped, preserved) in [
            (
                [b"x\x1b[".as_slice(), &lone_c2, b"?42hy"],
                b"x?42hy".as_slice(),
                [b"x^[".as_slice(), &lone_c2, b"?42hy"].concat(),
            ),
            (
                [b"x\xc2\x9b".as_slice(), &lone_c2, b"?42hy"],
                b"x?42hy",
                [b"x^?".as_slice(), &lone_c2, b"?42hy"].concat(),
            ),
            (
                [b"x\x1b[?4".as_slice(), &lone_c2, b"2hy"],
                b"x2hy",
                [b"x^[?4".as_slice(), &lone_c2, b"2hy"].concat(),
            ),
            (
                [b"x\x1b[".as_slice(), &lone_c2, b"31my"],
                b"x31my",
                [b"x^[".as_slice(), &lone_c2, b"31my"].concat(),
            ),
        ] {
            let first = parts[..2].concat();
            let reads = [first.as_slice(), parts[2]];
            assert_eq!(run_chunk_pipeline(&reads, ChunkPipeline::Strip), stripped);
            assert_eq!(
                run_chunk_pipeline(&reads, ChunkPipeline::Preserve),
                preserved
            );
        }

        // Outside a UTF-8 locale no `C2` is dropped, and for these inputs the
        // highlighter makes the control inert, as before.
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(false)));
        for (introducer, inert) in [
            (b"\x1b[".as_slice(), b"^[".as_slice()),
            (b"\x9b", b"^"),
            (b"\x1b(\x1b[", b"^(^["),
        ] {
            let first = [b"x".as_slice(), introducer, &lone_c2].concat();
            let expected = [b"x".as_slice(), inert, &lone_c2, b"?42hy"].concat();
            assert_sanitized_reads(&[&first, b"?42hy"], &expected);
        }
        let input = [b"x\x1b[".as_slice(), &[0xc2; 9000], b"?42hy"].concat();
        assert_eq!(
            run_sanitized_stream(&[&input], false, None, None),
            [b"x^[".as_slice(), &[0xc2; 9000], b"?42hy"].concat()
        );
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    /// Whether a read of `reads` other than the last ends inside a CSI of
    /// `input` more than 1025 bytes after its introducer (`ESC [`, with
    /// escape-state controls between, or `C2 9B`), counting every byte up to
    /// its final byte, CAN, SUB, ESC or UTF-8 C1 control.
    fn a_read_ends_past_the_limit_inside_a_csi(input: &[u8], reads: &[&[u8]]) -> bool {
        let mut csi_start = None;
        let mut past_the_limit_at = vec![false; input.len() + 1];
        let mut idx = 0;
        while idx < input.len() {
            let after_escape = skip_escape_state_controls(input, idx + 1);
            if input[idx] == 0x1b && input.get(after_escape) == Some(&b'[') {
                csi_start = Some(idx);
                idx = after_escape;
            } else if input[idx..].starts_with(b"\xc2\x9b") {
                csi_start = Some(idx);
                idx += 1;
            } else if matches!(
                input[idx..],
                [0x1b | 0x18 | 0x1a, ..] | [0xc2, 0x80..=0x9f, ..]
            ) || (csi_start.is_some() && (0x40..=0x7e).contains(&input[idx]))
            {
                csi_start = None;
            }
            idx += 1;
            past_the_limit_at[idx] = csi_start.is_some_and(|start| idx - start > 1025);
        }
        let mut end = 0;
        reads[..reads.len() - 1].iter().any(|read| {
            end += read.len();
            past_the_limit_at[end]
        })
    }

    // Random output made of the bytes of a DECNRCM switch, other CSI bytes,
    // lone `C2` bytes and NUL, with runs of filler up to 2 KiB inside CSIs,
    // cut into random reads: --sanitize writes no switch out of UTF-8 and
    // opens no string control, read as the stream writes it in a UTF-8
    // locale (well-formed) or as it is outside one, and neither does
    // --strip-ansi. The seed is fixed, so a failure names a case that
    // replays.
    #[test]
    fn filters_write_no_mode_42_switch_for_random_filler_and_reads() {
        const INTRODUCERS: &[&[u8]] = &[b"\x1b[", b"\xc2\x9b", b"\x1b\0[", b"\x1b", b"\x9b"];
        const BEFORE: &[&[u8]] = &[b"", b"?", b"?4", b"?1;"];
        const FILLERS: &[&[u8]] = &[b"\xc2", b"\xc2\0", b"\0", b"\xc2\xc2\0", b"0", b";"];
        const AFTER: &[&[u8]] = &[b"?42", b"42", b"2", b";42", b"\xc2\x9b?42"];
        const FINALS: &[&[u8]] = &[b"h", b"l", b"r", b"m", b"\x1b[?42h"];
        const TEXT: &[&[u8]] = &[b"a", b"\xc2", b"\x9b", b"\0", b"\x1b", b"?42h", b"\n"];

        let mut rng = XorShift(0x0f1d_ec42_5eed_c2c2);
        let mut cut_past_the_limit = 0;
        for case in 0..600 {
            let reads_utf8 = case % 3 != 2;
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            let mut input = Vec::new();
            for _ in 0..1 + rng.below(3) {
                input.extend_from_slice(TEXT[rng.below(TEXT.len())]);
                input.extend_from_slice(INTRODUCERS[rng.below(INTRODUCERS.len())]);
                input.extend_from_slice(BEFORE[rng.below(BEFORE.len())]);
                let filler = FILLERS[rng.below(FILLERS.len())];
                input.extend(filler.iter().cycle().take(rng.below(2048)));
                input.extend_from_slice(AFTER[rng.below(AFTER.len())]);
                input.extend_from_slice(FINALS[rng.below(FINALS.len())]);
            }
            let mut reads = Vec::new();
            let mut start = 0;
            while start < input.len() {
                let end = input.len().min(start + 1 + rng.below(1600));
                reads.push(&input[start..end]);
                start = end;
            }
            cut_past_the_limit +=
                usize::from(a_read_ends_past_the_limit_inside_a_csi(&input, &reads));

            for pipeline in [ChunkPipeline::Sanitize, ChunkPipeline::Strip] {
                let output = run_chunk_pipeline(&reads, pipeline);
                let shown = if reads_utf8 {
                    String::from_utf8_lossy(&output).into_owned().into_bytes()
                } else {
                    output
                };
                assert_no_switch_out_of_utf8(
                    &shown,
                    &format!("case {case}, {pipeline:?}, UTF-8 {reads_utf8}, reads {reads:02x?}"),
                );
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
        println!("600 cases, {cut_past_the_limit} with a read cut past the limit inside a CSI");
        assert!(cut_past_the_limit >= 100, "{cut_past_the_limit}");
    }

    // `ESC % @` can switch xterm out of UTF-8, and its 9D in U+201D would
    // then open an OSC. --sanitize drops every DOCS wherever the reads split,
    // and a cut-off one is carried like any other incomplete escape.
    #[test]
    fn sanitize_drops_docs_at_every_read_split() {
        for (input, expected) in [
            (
                "a\x1b%@\u{201d}0;title\x07b".as_bytes(),
                "a\u{201d}0;title\x07b".as_bytes(),
            ),
            (b"a\x1b\x00%/Gb", b"ab"),
            (b"a\x1b[1\x1b%Gb", b"ab"),
            (b"a\x1b%\xc2\x80@b", b"a\xc2\x80@b"),
            (b"a\x1b%\x80@b", b"a\x80@b"),
            (b"a\x1b%\xc3\x80b", b"a\xc3\x80b"),
            (b"a\x1b%\x1b]0;t\x07b", b"ab"),
            // At the end of the input it is neutralized, as `ESC (` is.
            (b"a\x1b%", b"a^%"),
        ] {
            assert_sanitized_at_every_read_split(input, expected);
        }
    }

    // A CSI that holds a byte from 80 up or that a C1 control cancels, a
    // control that a dropped ESC run cancelled, and a change to DEC private
    // mode 42 can each take xterm out of UTF-8. --sanitize drops them
    // wherever the reads split, and keeps ASCII CSIs.
    #[test]
    fn sanitize_drops_csis_that_could_switch_xterm_out_of_utf8_at_every_read_split() {
        for (input, expected) in [
            (b"a\x1b[?4\xc2\xb2hb".as_slice(), b"ab".as_slice()),
            (b"a\x1b[?4\xb2hb", b"ab"),
            (b"a\x9b?4\xcc\x812hb", b"ab"),
            (b"a\x1b[?4\xc2\x802hb", b"a\xc2\x802hb"),
            (b"a\xc2\x9b?4\x802hb", b"a\x802hb"),
            (b"a\x1b[1\xc3\xa9\x1b[mb", b"a\x1b[mb"),
            (
                b"a\x1b[?4\x1b\xc2\xb2h\xe2\x80\x9d0;t\x07b",
                b"a\xc2\xb2h\xe2\x80\x9d0;t\x07b",
            ),
            (b"a\x1b[1\x1b\xc3\x9eb", b"a\xc3\x9eb"),
            (b"a\x1b(\x1b\x00\x80b", b"a\x00\x80b"),
            (b"a\x1b[?42h\xe2\x80\x9db", b"a\xe2\x80\x9db"),
            (b"a\x1b\x00[?1;042lb", b"ab"),
            (b"a\xc2\x9b?1:42rb", b"ab"),
            (b"a\x1b[?4\r2hb", b"ab"),
            (b"a\x1b[?25h\x9b?1049lb", b"a\x1b[?25h\x9b?1049lb"),
        ] {
            assert_sanitized_at_every_read_split(input, expected);
        }
        // After 29 other parameters xterm reads `4;2` as 42.
        let input = [b"a\x1b[?".as_slice(), &[b';'; 29], b"4;2hb"].concat();
        assert_sanitized_at_every_read_split(&input, b"ab");
    }

    // The interactive read loop draws output held back for a token after it
    // has been quiet for a while, but an ESC at the end of a read is carried
    // by the sanitizer and never held there, so the flush cannot draw it
    // before the character that the next read brings.
    #[test]
    fn sanitize_holdback_flush_does_not_draw_an_escape_before_a_latin1_character() {
        use std::os::fd::AsRawFd;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        for chunks in [
            [b"a\x1b".as_slice(), b"\xc3\x9d0;title\x07b"],
            [b"a\x1b\x00\xc3".as_slice(), b"\x9d0;title\x07b"],
            [b"a\x1b".as_slice(), b"\xdd0;title\x07b"],
            [b"a\x1b".as_slice(), b"\xc2\x80]0;title\x07b"],
            [b"a\x1b\x00\xc2".as_slice(), b"\x80]0;title\x07b"],
            [b"a\x1b".as_slice(), b"\x80]0;title\x07b"],
        ] {
            let trace_file = tempfile::NamedTempFile::new().expect("trace temp file");
            let output = run_sanitized_stream(
                &chunks,
                true,
                Some(pty.master.as_raw_fd()),
                Some(trace_file.path()),
            );
            let expected: Vec<u8> = chunks
                .concat()
                .into_iter()
                .filter(|byte| *byte != 0x1b)
                .collect();
            assert_eq!(output, expected, "{chunks:02x?}");

            let trace_text = std::fs::read_to_string(trace_file.path()).expect("read trace");
            let holdback = b"holdback"
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                trace_text.contains(&format!("FLUSH {holdback}")),
                "the holdback flush did not run for {chunks:02x?}; trace:\n{trace_text}"
            );
        }
    }

    // A UTF-8 prefix that a later byte of the read can never complete must
    // not hide a C1 string introducer inside it: whatever splits the read,
    // the CSI or ESC around it ends there and the introducer is stripped.
    #[test]
    fn sanitize_split_does_not_emit_c1_string_introducer_from_broken_utf8_prefix() {
        let cases: &[&[u8]] = &[
            b"\x9b\xf0\x9f\xc2\x9c",
            b"\x9b\xf0\x9f\xc2Gpayload\x9c",
            b"\x9b\xf0\x9f\xc2",
            b"\x9b\xf0\x9d\xc2\xa052;c;aGk=\x07",
            b"\x9b\xf0\x90\xc2q\x9c",
            b"\x9b\xe2\x9f\xc2\x9c",
            b"\x9b\xf0\x9f\x1b\\",
            b"\x1b[\xf0\x9f\xc2\x9c",
            b"\x1b[\xe2\x9d\xc2x\x07",
            b"\x1b\xf0\x9f\x9c\xc2\x1b[\x9c",
            b"\x1b\xf0\x9f\xa0\xc2G\x9c",
            // No byte can complete these, so the C1 byte in each is a control.
            b"\x9b\xe0\x9d",
            b"\x1b[\xf4\x90",
            // A cut-off character the next read shows can never complete.
            b"\xf0\x9f\x72\xe0",
            b"\xf0\x9f\x01",
            // Text that a split before the escape cuts off, holding an OSC.
            b"\xf0\x9d\x9c\x1b[31m",
        ];
        for input in cases {
            for pipeline in [ChunkPipeline::Sanitize, ChunkPipeline::Strip] {
                let whole = run_chunk_pipeline(&[input], pipeline);
                assert_eq!(
                    walk_vt_parser(&whole, false).0,
                    None,
                    "{pipeline:?} {input:02x?}: {whole:02x?}"
                );
                for size in 1..input.len() {
                    let chunks: Vec<&[u8]> = input.chunks(size).collect();
                    let output = run_chunk_pipeline(&chunks, pipeline);
                    assert_eq!(
                        walk_vt_parser(&output, false).0,
                        None,
                        "{pipeline:?} opened a string control for {input:02x?} in {size}-byte reads: {output:02x?}"
                    );
                    assert_eq!(
                        output, whole,
                        "{pipeline:?} output of {input:02x?} depends on {size}-byte reads"
                    );
                }
            }
        }

        // Two writes with a pause between them are enough.
        let output = run_chunk_pipeline(
            &[b"\x9b\xf0\x9f\xc2", b"hidden-payload\x9c"],
            ChunkPipeline::Sanitize,
        );
        assert_eq!(walk_vt_parser(&output, false).0, None, "{output:02x?}");

        // Without --sanitize, the end of input still drops the string that
        // such a C1 byte opens.
        for pipeline in [ChunkPipeline::Library, ChunkPipeline::Preserve] {
            let output = run_chunk_pipeline(&[b"\xf0\x9f\x01"], pipeline);
            assert_eq!(
                walk_vt_parser(&output, false),
                (None, VtState::Ground),
                "{pipeline:?}: {output:02x?}"
            );
        }
    }

    // Text in a legacy encoding is full of bytes that look like UTF-8 lead
    // bytes, which are never controls. A split before an escape that the read
    // cuts off must not step back over such text, or each read that ends that
    // way is held back, and several in a row are dropped.
    #[test]
    fn sanitize_split_does_not_carry_legacy_text_before_a_cut_off_escape() {
        // KOI8-R for "сообщение": every byte is a UTF-8 lead byte.
        let word = b"\xd3\xcf\xcf\xc2\xdd\xc5\xce\xc9\xc5";
        let mut read = b"ok ".to_vec();
        read.extend_from_slice(word);
        let text_len = read.len();
        read.extend_from_slice(b"\x1b[");
        assert_eq!(super::incomplete_sanitize_start(&read), Some(text_len));

        let reads: Vec<Vec<u8>> = (0..8)
            .map(|_| {
                let mut read = b"0m ".to_vec();
                read.extend_from_slice(&b"x".repeat(4000));
                read.push(b' ');
                read.extend_from_slice(word);
                read.extend_from_slice(b"\x1b[");
                read
            })
            .collect();
        let chunks: Vec<&[u8]> = reads.iter().map(Vec::as_slice).collect();
        let input = reads.concat();
        for pipeline in [
            ChunkPipeline::Preserve,
            ChunkPipeline::Sanitize,
            ChunkPipeline::Strip,
        ] {
            let whole = run_chunk_pipeline(&[&input], pipeline);
            let output = run_chunk_pipeline(&chunks, pipeline);
            assert!(
                output == whole,
                "{pipeline:?} output of {} reads is {} bytes, not {}",
                chunks.len(),
                output.len(),
                whole.len()
            );
        }
    }

    // Each split of a sanitized read checks the prefix before it, so a read
    // of controls that each end in a character the next one cuts off must not
    // be rescanned once per control.
    #[test]
    fn sanitize_split_stays_linear_for_runs_of_cut_off_characters() {
        for group in [
            b"\x1b\xf0\x9f\x9c".as_slice(),
            b"\x1b[\xf0\x9f\x9c".as_slice(),
            b"\x1b\xe2\x9d".as_slice(),
            b"\x1b\xc2".as_slice(),
        ] {
            let read = group.repeat(8192 / group.len());
            let mut state = super::ChunkFilterState::default();
            let started = std::time::Instant::now();
            for _ in 0..8 {
                let prepared = super::prepare_chunk(&read, false, true, &mut state);
                assert_eq!(walk_vt_parser(prepared.bytes(), false).0, None);
            }
            let elapsed = started.elapsed();

            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "8 reads of {group:02x?} runs took {elapsed:?}"
            );
        }
    }

    // Such a run arriving in small reads is carried whole, so every read
    // splits the growing carry again and steps back over a control per split.
    // Each of those splits must resume the scan near it instead of rescanning
    // the carry before it. The scans are measured by the bytes they cover
    // rather than by time, so a busy machine cannot fail the test. A worker
    // thread keeps a regression from hanging.
    #[test]
    fn sanitize_split_scans_a_carried_run_of_cut_off_characters_once_per_read() {
        use crate::highlight::TOP_LEVEL_SCAN_BYTES;

        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut opened_strings = Vec::new();
            let mut scans = Vec::new();
            for group in [b"\x1b\xf0\x9f\x9c".as_slice(), b"\x1b\xc2".as_slice()] {
                let input = group.repeat(64 * 1024 / group.len());
                let mut state = super::ChunkFilterState::default();
                let mut reassembled = 0;
                TOP_LEVEL_SCAN_BYTES.with(|scanned| scanned.set(0));
                for read in input.chunks(64) {
                    reassembled += state.carry.len() + read.len();
                    let prepared = super::prepare_chunk(read, false, true, &mut state);
                    if let Some(start) = walk_vt_parser(prepared.bytes(), false).0 {
                        opened_strings.push((group, start));
                    }
                }
                let scanned = TOP_LEVEL_SCAN_BYTES.with(std::cell::Cell::get);
                scans.push((group, scanned, reassembled));
            }
            let _ = sender.send((opened_strings, scans));
        });
        let (opened_strings, scans) = receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("64 KiB of each run in 64-byte reads should be split within 30s");
        assert!(opened_strings.is_empty(), "{opened_strings:02x?}");
        for (group, scanned, reassembled) in scans {
            assert!(
                scanned < 2 * reassembled,
                "splits of {reassembled} reassembled bytes of {group:02x?} runs scanned {scanned}"
            );
        }
    }

    /// Ends of a read that the split steps back over one control at a time:
    /// runs of controls that each end in a character the next one cuts off,
    /// shorter and longer than the split's pass cap.
    fn cut_off_character_endings() -> Vec<Vec<u8>> {
        let mut endings: Vec<Vec<u8>> = [6, 7, 8, 40, 1000]
            .into_iter()
            .map(|units| {
                let mut ending = b"\x1b[1\xe2\x80".repeat(units);
                ending.extend_from_slice(b"\x1b[");
                ending
            })
            .collect();
        for group in [
            b"\x1b\xf0\x9f\x9c".as_slice(),
            b"\x1b[\xf0\x9f\x9c",
            b"\x1b\xe2\x9d",
            b"\x1b\xc2",
        ] {
            endings.push(group.repeat(40));
        }
        endings
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    // However many such controls a read ends with, the text in front of them
    // is written at that read, in every mode, and only the controls wait for
    // the next read. Carrying the text with them holds it back, and reads that
    // keep ending the same way grow the carry until it is dropped whole.
    #[test]
    fn text_before_a_run_of_cut_off_characters_is_written_at_its_own_read() {
        let body = b"visible text that the user should see\r\n".repeat(180);
        // What the text ends with, right in front of the run.
        let fronts: [&[u8]; 4] = [
            b"",
            b"\x1b[0m",
            b"\xe2\x80",
            // KOI8-R: every byte is a UTF-8 lead byte.
            b"\xd3\xcf\xcf\xc2\xdd\xc5\xce\xc9\xc5",
        ];
        for ending in cut_off_character_endings() {
            for front in fronts {
                // CAN ends whatever the read before left unfinished.
                let mut read = b"\x18".to_vec();
                read.extend_from_slice(&body);
                read.extend_from_slice(front);
                let text_len = read.len();
                read.extend_from_slice(&ending);
                assert_eq!(
                    super::incomplete_sanitize_start(&read),
                    Some(text_len),
                    "split of text, {front:02x?} and {} bytes of {:02x?}",
                    ending.len(),
                    &ending[..8]
                );

                for (strip_existing_ansi, sanitize) in
                    [(false, false), (false, true), (true, false)]
                {
                    let mut state = super::ChunkFilterState::default();
                    for round in 0..4 {
                        let prepared =
                            super::prepare_chunk(&read, strip_existing_ansi, sanitize, &mut state);
                        assert!(
                            contains_bytes(prepared.bytes(), &body),
                            "read {round} of text, {front:02x?} and {} bytes of {:02x?} wrote \
                             {} bytes without its text (strip {strip_existing_ansi}, sanitize \
                             {sanitize})",
                            ending.len(),
                            &ending[..8],
                            prepared.bytes().len()
                        );
                        assert!(
                            state.carry == ending,
                            "read {round} of text, {front:02x?} and {} bytes of {:02x?} carried \
                             {} bytes (strip {strip_existing_ansi}, sanitize {sanitize})",
                            ending.len(),
                            &ending[..8],
                            state.carry.len()
                        );
                    }
                }
            }
        }
    }

    // The same reads through the whole pipeline: nothing is lost, whatever
    // the mode, and the filtered output opens no string control and does not
    // depend on where the reads fall.
    #[test]
    fn reads_that_keep_ending_in_cut_off_characters_lose_no_output() {
        for ending in cut_off_character_endings() {
            let reads: Vec<Vec<u8>> = (0..4)
                .map(|read| {
                    // CAN ends whatever the read before left unfinished.
                    let mut bytes = b"\x18".to_vec();
                    for line in 0.. {
                        let text = format!("LINE-{read}-{line:03} visible text\r\n");
                        if bytes.len() + text.len() + ending.len() > 8192 {
                            break;
                        }
                        bytes.extend_from_slice(text.as_bytes());
                    }
                    bytes.resize(8192 - ending.len(), b'.');
                    bytes.extend_from_slice(&ending);
                    bytes
                })
                .chain([b"\x18tail line\r\n".to_vec()])
                .collect();
            let chunks: Vec<&[u8]> = reads.iter().map(Vec::as_slice).collect();
            let input = reads.concat();
            let lines = |bytes: &[u8]| bytes.windows(5).filter(|window| window == b"LINE-").count();
            for pipeline in [
                ChunkPipeline::Preserve,
                ChunkPipeline::Sanitize,
                ChunkPipeline::Strip,
            ] {
                let whole = run_chunk_pipeline(&[&input], pipeline);
                let output = run_chunk_pipeline(&chunks, pipeline);
                assert_eq!(
                    lines(&output),
                    lines(&input),
                    "{pipeline:?} lines written of reads ending in {} bytes of {:02x?}",
                    ending.len(),
                    &ending[..8]
                );
                assert!(
                    output == whole,
                    "{pipeline:?} output of reads ending in {} bytes of {:02x?} is {} bytes, \
                     not {}",
                    ending.len(),
                    &ending[..8],
                    output.len(),
                    whole.len()
                );
                if !matches!(pipeline, ChunkPipeline::Preserve) {
                    assert_eq!(walk_vt_parser(&output, false).0, None, "{pipeline:?}");
                }
            }
        }
    }

    // A string left unfinished behind such a run is still carried with it and
    // dropped once it is oversized, without its payload or the text after it
    // getting through as a string.
    #[test]
    fn oversized_string_behind_a_run_of_cut_off_characters_stays_inert() {
        for units in [6, 7, 8, 40] {
            let mut first = b"visible text that the user should see\r\n".repeat(100);
            first.extend_from_slice(&b"\x1b[1\xe2\x80".repeat(units));
            first.extend_from_slice(b"\x1b]52;c;");
            first.extend_from_slice(&b"QUJD".repeat(1000));
            let payload = b"QUJD".repeat(2000);
            let reads: [&[u8]; 5] = [&first, &payload, &payload, &payload, b"\x07after\r\n"];
            let input = reads.concat();
            for pipeline in [ChunkPipeline::Sanitize, ChunkPipeline::Strip] {
                let whole = run_chunk_pipeline(&[&input], pipeline);
                let output = run_chunk_pipeline(&reads, pipeline);
                assert_eq!(
                    walk_vt_parser(&output, false).0,
                    None,
                    "{pipeline:?} {units} units"
                );
                assert!(
                    !contains_bytes(&output, b"QUJD"),
                    "{pipeline:?} {units} units"
                );
                assert!(
                    contains_bytes(&output, b"should see\r\n") && output.ends_with(b"after\r\n"),
                    "{pipeline:?} {units} units"
                );
                assert!(
                    output == whole,
                    "{pipeline:?} output of {units} units is {} bytes, not {}",
                    output.len(),
                    whole.len()
                );
            }
        }
    }

    // The carry is dropped once it is oversized. A string whose start is in
    // it can still be under its own limit then, when a run of controls is
    // carried in front of it. The rest of the string, up to where it ends,
    // goes with its start: written without it, the payload would be text.
    // So whatever the reads, a filtered mode writes none of the payload, and
    // the default mode writes the string whole or not at all.
    #[test]
    fn string_whose_start_is_dropped_with_an_oversized_carry_is_dropped_to_its_end() {
        let kinds: [(&[u8], &[u8]); 3] = [
            (b"\x1b]52;c;", b"\x07"),
            (b"\x1bP", b"\x1b\\"),
            (b"\xc2\x9d52;c;", b"\x07"),
        ];
        for units in [12, 200, 1000] {
            let run = b"\x1b[1\xe2\x80".repeat(units);
            let mut first = b"safe\r\n".to_vec();
            first.resize(8192 - run.len(), b'.');
            first.extend_from_slice(&run);
            for (introducer, terminator) in kinds {
                // Over the limit of a string, under it, and under it with the
                // input ending before the string does.
                for (payload, ended) in [(3 * 8192, true), (14_000, true), (14_000, false)] {
                    let mut rest = introducer.to_vec();
                    rest.extend_from_slice(&b"Q".repeat(payload));
                    if ended {
                        rest.extend_from_slice(terminator);
                        rest.extend_from_slice(b"after\r\n");
                    }
                    // Reads of 8192 bytes leave the longest string at exactly
                    // its limit when the carry passes its own; the other
                    // sizes fall around that.
                    for size in [
                        8192, 8191, 8193, 8185, 8132, 8000, 7000, 4096, 1024, 1000, 512,
                    ] {
                        let chunks: Vec<&[u8]> = [first.as_slice()]
                            .into_iter()
                            .chain(rest.chunks(size))
                            .collect();
                        for pipeline in [
                            ChunkPipeline::Preserve,
                            ChunkPipeline::Sanitize,
                            ChunkPipeline::Strip,
                        ] {
                            let case = format!(
                                "{pipeline:?}, {units} controls, {introducer:02x?} with {payload} \
                                 bytes, ended {ended}, {size}-byte reads"
                            );
                            let output = run_chunk_pipeline(&chunks, pipeline);
                            let written = output.iter().filter(|byte| **byte == b'Q').count();
                            let whole = matches!(pipeline, ChunkPipeline::Preserve)
                                && written == payload
                                && contains_bytes(&output, introducer);
                            assert!(
                                written == 0 || whole,
                                "{case}: {written} payload bytes written"
                            );
                            assert!(
                                whole || !output.contains(&0x07),
                                "{case}: terminator written"
                            );
                            assert!(output.starts_with(b"safe\r\n"), "{case}");
                            assert!(!ended || output.ends_with(b"after\r\n"), "{case}");
                            if !matches!(pipeline, ChunkPipeline::Preserve) {
                                assert_eq!(walk_vt_parser(&output, false).0, None, "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    // What that costs, pinned so that a change to it is a choice: a string
    // under its own limit, behind a run long enough to take the carry over
    // its limit with it, passes in one read and is dropped in small reads,
    // and the bytes that `--sanitize` leaves of the run are dropped with it.
    #[test]
    fn string_under_its_limit_behind_a_long_run_is_dropped_only_when_the_carry_overflows() {
        let mut string = b"\x1b]52;c;".to_vec();
        string.extend_from_slice(&b"Q".repeat(14_000));
        string.push(0x07);
        let mut input = b"safe\r\n".to_vec();
        input.extend_from_slice(&b"\x1b[1\xe2\x80".repeat(1000));
        input.extend_from_slice(&string);
        input.extend_from_slice(b"after\r\n");
        let small_reads: Vec<&[u8]> = input.chunks(1024).collect();
        let mut run_left_by_sanitize = b"safe\r\n".to_vec();
        run_left_by_sanitize.extend_from_slice(&[0x80; 1000]);
        run_left_by_sanitize.extend_from_slice(b"after\r\n");

        assert!(run_chunk_pipeline(&[&input], ChunkPipeline::Preserve) == input);
        assert!(run_chunk_pipeline(&[&input], ChunkPipeline::Sanitize) == run_left_by_sanitize);
        assert_eq!(
            run_chunk_pipeline(&[&input], ChunkPipeline::Strip),
            b"safe\r\nafter\r\n"
        );
        for pipeline in [
            ChunkPipeline::Preserve,
            ChunkPipeline::Sanitize,
            ChunkPipeline::Strip,
        ] {
            assert_eq!(
                run_chunk_pipeline(&small_reads, pipeline),
                b"safe\r\nafter\r\n",
                "{pipeline:?}"
            );
        }

        // A shorter run leaves room for the string, in any mode and any reads.
        let mut input = b"safe\r\n".to_vec();
        input.extend_from_slice(&b"\x1b[1\xe2\x80".repeat(12));
        input.extend_from_slice(&string);
        input.extend_from_slice(b"after\r\n");
        let small_reads: Vec<&[u8]> = input.chunks(1024).collect();
        for pipeline in [
            ChunkPipeline::Preserve,
            ChunkPipeline::Sanitize,
            ChunkPipeline::Strip,
        ] {
            assert!(
                run_chunk_pipeline(&small_reads, pipeline)
                    == run_chunk_pipeline(&[&input], pipeline),
                "{pipeline:?}"
            );
        }
        assert!(run_chunk_pipeline(&small_reads, ChunkPipeline::Preserve) == input);
    }

    // A split in front of such a run is one more place where a read is cut
    // in two and filtered in parts. Whatever stands in front of the run and
    // whatever the next read brings, `--sanitize` and `--strip-ansi` give the
    // bytes they give for one read, and no string control opens.
    #[test]
    fn filtered_output_does_not_depend_on_a_split_before_a_run_of_cut_off_characters() {
        const FRONTS: &[&[u8]] = &[
            b"visible text\r\n",
            b"a",
            b"\x1b[31m",
            b"\x1b[0m",
            b"\x1b[?25h",
            b"\x1bc",
            b"\x1b(B",
            b"\x1b]0;title\x07",
            b"\x9b2J",
            b"\x18",
            "\u{e9}".as_bytes(),
            "\u{201d}".as_bytes(),
            b"\xe2\x80",
            b"\xc2",
            b"\xf0\x9f",
            b"\x80",
            b"\xd3\xcf\xcf\xc2\xdd\xc5\xce\xc9\xc5",
        ];
        const UNITS: &[&[u8]] = &[
            b"\x1b[1\xe2\x80",
            // With `B2 h` after it, xterm reads a CSI that sets mode 42.
            b"\x1b[?4\xc2",
            b"\x1b\xc2",
            b"\x1b\xe2\x9d",
            b"\x1b\xf0\x9f\x9c",
            b"\x1b[\xf0\x9f\x9c",
            b"\x9b\xf0\x9f\xc2",
            b"\x1bN\xe2\x80",
            b"\x1b(\xe2\x80",
            b"\x1b]0;t\xe2\x9c",
        ];
        const ENDS: &[&[u8]] = &[b"", b"\x1b[", b"\x1b", b"\x1b]52;c;QUJD", b"\x9b1", b"\xe2"];
        const NEXT: &[&[u8]] = &[
            b"\xb2h",
            b"2h",
            b"h",
            b"0m",
            b"\x80",
            b"\x9d",
            b"\x9c",
            b"\x9d52;c;QUJD\x07",
            b"]52;c;QUJD\x07",
            b"\\",
            b"\x07",
            b"\x18",
            b"\x1b[0m",
            b"\x1b\\",
            b" after\r\n",
        ];

        let mut rng = XorShift(0x5eed_ca22_1ed0_0c47);
        for case in 0..3000 {
            let mut input = Vec::new();
            for _ in 0..rng.below(5) {
                input.extend_from_slice(FRONTS[rng.below(FRONTS.len())]);
            }
            let unit = UNITS[rng.below(UNITS.len())];
            input.extend_from_slice(&unit.repeat(5 + rng.below(40)));
            input.extend_from_slice(ENDS[rng.below(ENDS.len())]);
            let mut next = Vec::new();
            for _ in 0..1 + rng.below(4) {
                next.extend_from_slice(NEXT[rng.below(NEXT.len())]);
            }
            let whole = [input.as_slice(), next.as_slice()].concat();

            for pipeline in [ChunkPipeline::Sanitize, ChunkPipeline::Strip] {
                let expected = run_chunk_pipeline(&[&whole], pipeline);
                let output = run_chunk_pipeline(&[&input, &next], pipeline);
                assert_eq!(
                    walk_vt_parser(&output, false).0,
                    None,
                    "case {case} {pipeline:?} opened a string control for {input:02x?} then \
                     {next:02x?}: {output:02x?}"
                );
                assert_eq!(
                    output, expected,
                    "case {case} {pipeline:?} output of {input:02x?} then {next:02x?} depends on \
                     the reads"
                );
            }
        }
    }

    // Finding where the text ends in front of such a run must not rescan the
    // read once per control. Reads of text and a long run are scanned at most
    // twice, whole or in small parts: once for the split and, when the text
    // holds no control to resume from, once more to check the text.
    #[test]
    fn sanitize_split_before_a_long_run_of_cut_off_characters_stays_linear() {
        use crate::highlight::TOP_LEVEL_SCAN_BYTES;

        for line in [
            b"\x1b[32mvisible\x1b[0m text\r\n".as_slice(),
            b"visible text\r\n",
        ] {
            let mut read = b"\x18".to_vec();
            read.extend_from_slice(&line.repeat(150));
            read.extend_from_slice(&b"\x1b[1\xe2\x80".repeat(900));
            read.extend_from_slice(b"\x1b[");
            let input = read.repeat(4);
            for size in [64, 1000, read.len()] {
                let mut state = super::ChunkFilterState::default();
                let mut reassembled = 0;
                TOP_LEVEL_SCAN_BYTES.with(|scanned| scanned.set(0));
                for part in input.chunks(size) {
                    reassembled += state.carry.len() + part.len();
                    let prepared = super::prepare_chunk(part, false, true, &mut state);
                    assert_eq!(walk_vt_parser(prepared.bytes(), false).0, None);
                }
                let scanned = TOP_LEVEL_SCAN_BYTES.with(std::cell::Cell::get);
                assert!(
                    scanned < 2 * reassembled,
                    "splits of {reassembled} reassembled bytes in {size}-byte reads scanned \
                     {scanned}"
                );
            }
        }
    }

    /// Controls that the next ESC cancels before they end.
    const CUT_OFF_CONTROLS: [&[u8]; 7] = [
        b"\x1b",
        b"\x1b[",
        b"\x1b[1;",
        b"\x1b[?25",
        b"\x1b(",
        b"\x1b[\x01",
        b"\x1b[38;5;",
    ];

    // A run of cut-off controls carried past 16 KiB is dropped up to its
    // last control, which is kept whole, whatever the size of the reads and
    // wherever they cut the run or the SGR that closes it. A terminal shows
    // only the text around the run: `--strip-ansi` writes exactly that, and
    // the other modes write the text, whole controls of the run and the SGR.
    #[test]
    fn a_long_run_of_cut_off_controls_is_dropped_only_in_whole_controls() {
        let mut cases = Vec::new();
        for size in [1024, 8192] {
            // Reads of `size` bytes carry the run from its first control, so
            // the read that ends here takes the carry past 16 KiB.
            let overflow = (super::MAX_INCOMPLETE_ESCAPE_BYTES / size + 1) * size;
            for unit in CUT_OFF_CONTROLS {
                // Every place a read can end in a unit of a long run.
                for front in 0..unit.len() {
                    cases.push((size, unit, front, 40_000 / unit.len()));
                }
                // That read ending after one, two or three bytes of the SGR.
                for cut in 1..=3 {
                    let front = (overflow - cut) % unit.len();
                    cases.push((size, unit, front, (overflow - cut - front) / unit.len()));
                }
            }
        }
        for (size, unit, front, units) in cases {
            let front = &b"PPPPPPP"[..front];
            let input = [front, &unit.repeat(units), b"\x1b[0m RED\r\n"].concat();
            let chunks: Vec<&[u8]> = input.chunks(size).collect();
            let case = format!("{size}-byte reads of {front:?} and {units} x {unit:02x?}");
            assert_eq!(
                run_chunk_pipeline(&chunks, ChunkPipeline::Strip),
                [front, b" RED\r\n"].concat(),
                "{case}"
            );
            for pipeline in [ChunkPipeline::Preserve, ChunkPipeline::Sanitize] {
                let output = run_chunk_pipeline(&chunks, pipeline);
                let kept = output
                    .strip_prefix(front)
                    .and_then(|rest| rest.strip_suffix(b"\x1b[0m RED\r\n"));
                assert!(
                    kept.is_some_and(|kept| kept.chunks(unit.len()).all(|chunk| chunk == unit)),
                    "{case}, {pipeline:?}: {} bytes, starting {:02x?}",
                    output.len(),
                    &output[..output.len().min(16)]
                );
            }
        }
    }

    // However long the run, the carry stays within its limit.
    #[test]
    fn an_endless_run_of_cut_off_controls_keeps_the_carry_within_its_limit() {
        for unit in CUT_OFF_CONTROLS {
            let input = unit.repeat(200_000 / unit.len());
            for size in [1024, 8192] {
                for (strip_existing_ansi, sanitize) in
                    [(false, false), (false, true), (true, false)]
                {
                    let mut state = super::ChunkFilterState::default();
                    for read in input.chunks(size) {
                        let _ =
                            super::prepare_chunk(read, strip_existing_ansi, sanitize, &mut state);
                        assert!(
                            state.carry.len() <= super::MAX_INCOMPLETE_ESCAPE_BYTES,
                            "{size}-byte reads of {unit:02x?} carried {}",
                            state.carry.len()
                        );
                    }
                }
            }
        }
    }

    // A string behind such a run is written whole or dropped to its end, as
    // before, and the carry stays within its limit while it lasts. A string
    // whose ESC is the last byte of the read that takes the carry over its
    // limit is kept whole like any other control.
    #[test]
    fn a_string_behind_a_long_run_of_cut_off_controls_is_whole_or_gone() {
        let pipelines = [
            (ChunkPipeline::Preserve, false, false),
            (ChunkPipeline::Sanitize, false, true),
            (ChunkPipeline::Strip, true, false),
        ];
        let run = b"\x1b[1;".repeat(8000);
        for reads_utf8 in [false, true] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            let c1_osc: &[u8] = if reads_utf8 { b"\xc2\x9d0;" } else { b"\x9d0;" };
            let kinds: [(&[u8], &[u8]); 3] = [
                (b"\x1b]0;", b"\x07"),
                (b"\x1bP", b"\x1b\\"),
                (c1_osc, b"\x07"),
            ];
            for (introducer, terminator) in kinds {
                for payload in [100, 14_000, 200_000] {
                    let string = [introducer, &b"Q".repeat(payload), terminator].concat();
                    let input = [run.as_slice(), &string, b"after\r\n"].concat();
                    for size in [1024, 8192] {
                        let chunks: Vec<&[u8]> = input.chunks(size).collect();
                        for (pipeline, strip_existing_ansi, sanitize) in pipelines {
                            let case = format!(
                                "UTF-8 {reads_utf8}, {size}-byte reads, {pipeline:?}, \
                                 {introducer:02x?} with {payload} bytes"
                            );
                            let mut state = super::ChunkFilterState::default();
                            for read in &chunks {
                                let _ = super::prepare_chunk(
                                    read,
                                    strip_existing_ansi,
                                    sanitize,
                                    &mut state,
                                );
                                assert!(
                                    state.carry.len() <= super::MAX_INCOMPLETE_ESCAPE_BYTES,
                                    "{case}: carried {}",
                                    state.carry.len()
                                );
                            }
                            let output = run_chunk_pipeline(&chunks, pipeline);
                            let rest = output.strip_suffix(b"after\r\n");
                            let rest = match pipeline {
                                ChunkPipeline::Preserve => {
                                    rest.map(|rest| rest.strip_suffix(&string[..]).unwrap_or(rest))
                                }
                                _ => rest,
                            };
                            assert!(
                                rest.is_some_and(|units| {
                                    units.chunks(4).all(|unit| unit == b"\x1b[1;")
                                        && (units.is_empty()
                                            || !matches!(pipeline, ChunkPipeline::Strip))
                                }),
                                "{case}: {} bytes, {} payload bytes, ending {:02x?}",
                                output.len(),
                                output.iter().filter(|byte| **byte == b'Q').count(),
                                &output[output.len().saturating_sub(16)..]
                            );
                        }
                    }
                }
            }
            for size in [1024, 8192] {
                // The read that takes the carry over its limit ends after the
                // ESC of the string.
                let overflow = (super::MAX_INCOMPLETE_ESCAPE_BYTES / size + 1) * size;
                let front = &b"PPP"[..(overflow - 1) % 4];
                let units = (overflow - 1 - front.len()) / 4;
                let input = [front, &b"\x1b[1;".repeat(units), b"\x1b]0;t\x07after\r\n"].concat();
                let chunks: Vec<&[u8]> = input.chunks(size).collect();
                for (pipeline, written) in [
                    (ChunkPipeline::Preserve, &b"\x1b]0;t\x07after\r\n"[..]),
                    (ChunkPipeline::Sanitize, b"after\r\n"),
                    (ChunkPipeline::Strip, b"after\r\n"),
                ] {
                    assert_eq!(
                        run_chunk_pipeline(&chunks, pipeline),
                        [front, written].concat(),
                        "UTF-8 {reads_utf8}, {size}-byte reads, {pipeline:?}"
                    );
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A single shift waits for its character past any C0 controls. Checking
    // at each of them whether the character is cut off must not walk back
    // over the rest of the buffer: with a tail of bytes from 80 to BF behind
    // the controls, a read would cost its length once per control, on every
    // scan of it. The walk is counted in bytes, so a busy machine cannot
    // fail the test, and compared with the bytes each read can leave buffered.
    #[test]
    fn single_shift_before_c0_controls_does_not_walk_back_over_the_buffer_per_control() {
        use crate::highlight::UTF8_WALK_BACK_BYTES;

        let mut cases: Vec<(String, Vec<Vec<u8>>)> = Vec::new();
        for shift in [b"\x1bN".as_slice(), b"\x1bO", b"\x8e", b"\xc2\x8f"] {
            let mut read = shift.to_vec();
            read.resize(4096, 0x00);
            read.resize(8192, 0xa0);
            cases.push((format!("{shift:02x?} whole reads"), vec![read.clone(); 4]));

            // One byte at a time behind a first read: the rest of the tail.
            let mut drip = vec![read];
            drip.extend(std::iter::repeat_n(vec![0xa0], 300));
            cases.push((format!("{shift:02x?} one-byte reads"), drip));

            // A string opened at the end of the read keeps the shift and
            // its controls carried in front of the string's payload.
            let mut carried = b"\x07".to_vec();
            carried.extend_from_slice(shift);
            carried.resize(8192 - 2, 0x00);
            carried.extend_from_slice(b"\x1b]");
            carried.resize(2 * 8192, 0xa0);
            let reads = carried.chunks(8192).map(<[u8]>::to_vec).collect();
            cases.push((format!("{shift:02x?} with a string carried"), reads));
        }

        for (name, reads) in &cases {
            let chunks: Vec<&[u8]> = reads.iter().map(Vec::as_slice).collect();
            // What can be buffered when each read is scanned, summed.
            let buffered: usize = (1..=chunks.len())
                .map(|read| {
                    chunks[..read]
                        .iter()
                        .map(|chunk| chunk.len())
                        .sum::<usize>()
                })
                .sum();
            for pipeline in [
                ChunkPipeline::Preserve,
                ChunkPipeline::Sanitize,
                ChunkPipeline::Strip,
            ] {
                UTF8_WALK_BACK_BYTES.with(|walked| walked.set(0));
                let _ = run_chunk_pipeline(&chunks, pipeline);
                let walked = UTF8_WALK_BACK_BYTES.with(std::cell::Cell::get);
                assert!(
                    walked <= 2 * buffered,
                    "{pipeline:?}, {name}: walked back over {walked} bytes for {buffered} buffered"
                );
            }
        }
    }

    // The same guarantees with the UTF-8 switch on, where an isolated invalid
    // raw byte from 80 to 9F is text: however the reads fall, `--sanitize` and
    // `--strip-ansi` give the same bytes and never let a terminal that reads
    // UTF-8 open a string control. On such a terminal a raw byte outside a
    // character is an invalid one, so the walk reads it as FF. The input leans
    // on raw C1 openers, line ends and the terminators that used to close such
    // a string.
    #[test]
    fn utf8_terminal_switch_keeps_filtered_output_closed_and_independent_of_reads() {
        const FRAGMENTS: &[&[u8]] = &[
            b"\x90",
            b"\x98",
            b"\x9d",
            b"\x9e",
            b"\x9f",
            b"\x9d0;title",
            b"\x9d52;c;QUJD",
            b"\x90q",
            b"\x9b31m",
            b"\x9c",
            b"\xc2\x9d",
            b"\xc2\x9c",
            b"\xc2\x90",
            b"\x07",
            b"\x18",
            b"\n",
            b"\r\n",
            b"\r",
            b"\x1b",
            b"\x1b]0;t",
            b"\x1bP",
            b"\x1b\\",
            b"\x1b[31m",
            b"\x1b[",
            b"\xf0\x9f",
            b"\xe2\x80",
            b"\xe2\x80\x9d",
            b"\xc3",
            "\u{e9}".as_bytes(),
            b"text ",
            b"router# show ip\n",
        ];

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        // The switch is on for this thread: the raw byte is text.
        assert_eq!(
            run_chunk_pipeline(&[b"a\x9f b\nc\n"], ChunkPipeline::Sanitize),
            b"a\x9f b\nc\n"
        );
        let mut rng = XorShift(0x0c15_7e87_0b0d_5eed);
        for case in 0..600 {
            let mut input = Vec::new();
            let large = case % 50 == 49;
            let fragments = if large { 2500 } else { 1 + rng.below(40) };
            for _ in 0..fragments {
                input.extend_from_slice(FRAGMENTS[rng.below(FRAGMENTS.len())]);
            }

            let mut chunkings: Vec<Vec<&[u8]>> =
                vec![vec![input.as_slice()], input.chunks(8192).collect()];
            let mut random = Vec::new();
            let mut start = 0;
            while start < input.len() {
                let len = 1 + rng.below(if large { 2048 } else { 16 });
                let end = input.len().min(start + len);
                random.push(&input[start..end]);
                start = end;
            }
            chunkings.push(random);
            if !large {
                chunkings.push(input.chunks(1).collect());
            }

            for pipeline in [ChunkPipeline::Sanitize, ChunkPipeline::Strip] {
                let expected = run_chunk_pipeline(&chunkings[0], pipeline);
                for chunks in &chunkings[1..] {
                    let output = run_chunk_pipeline(chunks, pipeline);
                    assert!(
                        output == expected,
                        "{pipeline:?} output depends on {} reads of {input:02x?}:\n{output:02x?}\n{expected:02x?}",
                        chunks.len()
                    );
                }
                let shown = raw_c1_as_ff(&expected);
                let (first_string, _) = walk_vt_parser(&shown, false);
                assert_eq!(
                    first_string, None,
                    "{pipeline:?} let a string control through for {input:02x?}: {expected:02x?}"
                );
                assert_eq!(
                    escape_before_non_ascii_byte(&expected),
                    None,
                    "{pipeline:?} let a terminal read ESC with a non-ASCII byte for {input:02x?}: {expected:02x?}"
                );
                assert_eq!(
                    csi_that_could_switch_xterm_out_of_utf8(&shown),
                    None,
                    "{pipeline:?} let a CSI with a byte from 80 up or DECNRCM through for {input:02x?}: {expected:02x?}"
                );
                assert_eq!(
                    decoded_c1_made_by_the_filter(input.as_slice(), &expected),
                    None,
                    "{pipeline:?} made a C2 C1 pair for {input:02x?}: {expected:02x?}"
                );
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    /// `bytes` as a terminal that reads UTF-8 sees them: a byte from 80 to 9F
    /// that is not part of a valid character is an invalid byte, like FF. A
    /// character cut off by the end is left as it is.
    fn raw_c1_as_ff(bytes: &[u8]) -> Vec<u8> {
        let mut shown = Vec::with_capacity(bytes.len());
        let chunks: Vec<_> = bytes.utf8_chunks().collect();
        for (index, chunk) in chunks.iter().enumerate() {
            shown.extend_from_slice(chunk.valid().as_bytes());
            let invalid = chunk.invalid();
            let cut_off = index + 1 == chunks.len()
                && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
            if cut_off {
                shown.extend_from_slice(invalid);
            } else {
                shown.extend(invalid.iter().map(|byte| match byte {
                    0x80..=0x9f => 0xff,
                    other => *other,
                }));
            }
        }
        shown
    }

    /// The offset of a `C2 80..9F` pair in `output` when `input` holds fewer
    /// such pairs: the filter put a `C2` next to a byte it did not precede.
    fn decoded_c1_made_by_the_filter(input: &[u8], output: &[u8]) -> Option<usize> {
        let pairs = |bytes: &[u8]| {
            bytes
                .windows(2)
                .filter(|pair| pair[0] == 0xc2 && (0x80..=0x9f).contains(&pair[1]))
                .count()
        };
        (pairs(output) > pairs(input)).then(|| {
            output
                .windows(2)
                .position(|pair| pair[0] == 0xc2 && (0x80..=0x9f).contains(&pair[1]))
                .unwrap_or(0)
        })
    }

    // When a filter processes the bytes it drops a `C2` that begins no
    // character, and an ESC in front of a raw byte, however the reads fall:
    // no removal joins a `C2` with a raw byte into a C1 control, and
    // `ESC 9D ]52` is no OSC 52. Outside a UTF-8 locale the same inputs keep
    // their 1.4.1 bytes, also however the reads fall.
    #[test]
    fn filters_keep_raw_c1_text_and_drop_lone_c2_however_the_reads_fall() {
        type Case = (&'static [u8], &'static [u8], &'static [u8]);
        const IN_UTF8: &[Case] = &[
            (
                b"A\xc2\x1b]0;x\x07\x9d0;PWNED\x07B\n",
                b"A\x9d0;PWNED\x07B\n",
                b"A\x9d0;PWNED\x07B\n",
            ),
            (
                b"A\xc2\x8e\xc2\x1b\x9d0;x\x07B\n",
                b"A\xc2\x8e\x9d0;x\x07B\n",
                b"A\x9d0;x\x07B\n",
            ),
            (
                b"A\x1b\x9d]52;c;QUJD\x07B\n",
                b"A\x9d]52;c;QUJD\x07B\n",
                b"A\x9d]52;c;QUJD\x07B\n",
            ),
            (b"A\x1b]0;x\x9cSECRET\x07B\n", b"AB\n", b"AB\n"),
            (
                b"Stav: dr\x9e\xed, rest of line\nnext\n",
                b"Stav: dr\x9e\xed, rest of line\nnext\n",
                b"Stav: dr\x9e\xed, rest of line\nnext\n",
            ),
        ];
        const IN_EIGHT_BIT: &[Case] = &[
            (
                b"A\xc2\x1b]0;x\x07\x9d0;PWNED\x07B\n",
                b"A\xc2B\n",
                b"A\xc2B\n",
            ),
            (
                b"A\xc2\x8e\xc2\x1b\x9d0;x\x07B\n",
                b"A\xc2\x8e\xc2B\n",
                b"A\xc2B\n",
            ),
            (b"A\x1b\x9d]52;c;QUJD\x07B\n", b"AB\n", b"AB\n"),
            (
                b"A\x1b]0;x\x9cSECRET\x07B\n",
                b"ASECRET\x07B\n",
                b"ASECRET\x07B\n",
            ),
            (
                b"Stav: dr\x9e\xed, rest of line\nnext\n",
                b"Stav: dr",
                b"Stav: dr",
            ),
        ];
        for (reads_utf8, cases) in [(true, IN_UTF8), (false, IN_EIGHT_BIT)] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            for (input, sanitized, stripped) in cases {
                let mut chunkings: Vec<Vec<&[u8]>> = vec![vec![input], input.chunks(1).collect()];
                for cut in 0..=input.len() {
                    chunkings.push(vec![&input[..cut], &input[cut..]]);
                }
                for (pipeline, expected) in [
                    (ChunkPipeline::Sanitize, sanitized),
                    (ChunkPipeline::Strip, stripped),
                ] {
                    for chunks in &chunkings {
                        let output = run_chunk_pipeline(chunks, pipeline);
                        assert!(
                            output == *expected,
                            "UTF-8 {reads_utf8}, {pipeline:?}, {} reads of {input:02x?}:\n{output:02x?}\n{expected:02x?}",
                            chunks.len()
                        );
                    }
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    /// `input` through the sanitize and the strip pipelines, in one read, a
    /// byte a read and cut in two at every byte, against the bytes each must
    /// give.
    fn assert_filtered_however_the_reads_fall(input: &[u8], sanitized: &[u8], stripped: &[u8]) {
        let mut chunkings: Vec<Vec<&[u8]>> = vec![vec![input], input.chunks(1).collect()];
        for cut in 0..=input.len() {
            chunkings.push(vec![&input[..cut], &input[cut..]]);
        }
        for (pipeline, expected) in [
            (ChunkPipeline::Sanitize, sanitized),
            (ChunkPipeline::Strip, stripped),
        ] {
            for chunks in &chunkings {
                let output = run_chunk_pipeline(chunks, pipeline);
                assert!(
                    output == expected,
                    "{pipeline:?}, {} reads of {input:02x?}:\n{output:02x?}\n{expected:02x?}",
                    chunks.len()
                );
            }
        }
    }

    // On a terminal that reads UTF-8 a control ends a character cut short in
    // front of it, and a byte from 80 to BF after the control stands alone.
    // A filter that removes the control would make one character of the two,
    // one the device never sent: `E2 80` and `AE` are U+202E, which turns the
    // rest of the line right to left. Where a filter removes a control right
    // after such a character it writes `?` in its place, however the reads
    // fall. A lone `C2` is still dropped, and dropping it brings no character
    // together either.
    #[test]
    fn filters_keep_a_character_cut_short_apart_from_the_bytes_after_a_removed_control() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));

        for (input, sanitized, stripped) in [
            (
                b"ab\xe2\x80\x1b]0;t\x07\xaecd\n".as_slice(),
                b"ab\xe2\x80?\xaecd\n".as_slice(),
                b"ab\xe2\x80?\xaecd\n".as_slice(),
            ),
            (
                b"a\xe2\x80\xc2\x1b]0;t\x07\xaeb\n",
                b"a\xe2\x80?\xaeb\n",
                b"a\xe2\x80?\xaeb\n",
            ),
            // `--sanitize` keeps the SGR, which ends the character itself.
            (
                b"% \xe2\x80\x1b[4m\xaeabc\n",
                b"% \xe2\x80\x1b[4m\xaeabc\n",
                b"% \xe2\x80?\xaeabc\n",
            ),
            // Both drop an ESC in front of a byte from 80 up.
            (
                b"ab\xe2\x80\x1b\xaecd\n",
                b"ab\xe2\x80?\xaecd\n",
                b"ab\xe2\x80?\xaecd\n",
            ),
            (
                b"x\xe2\x1b\x80\xaey\n",
                b"x\xe2?\x80\xaey\n",
                b"x\xe2?\x80\xaey\n",
            ),
            // A string reached through controls that each cut off the one
            // before is dropped with all of them.
            (
                b"x\xe2\x80\x1b[1;\x1b[1;\x1b]0;t\x07\xaey\n",
                b"x\xe2\x80?\xaey\n",
                b"x\xe2\x80?\xaey\n",
            ),
        ] {
            assert_filtered_however_the_reads_fall(input, sanitized, stripped);
        }

        // Every kind of lead byte, cut after each of its bytes, and every
        // string control in its 7-bit and its UTF-8 form, with each
        // terminator.
        for (cut, rest) in [
            (b"\xdf".as_slice(), b"\xbf".as_slice()),
            (b"\xe2\x80", b"\xae"),
            (b"\xe2", b"\x80\xae"),
            (b"\xe0\xa0", b"\x80"),
            (b"\xe0", b"\xa0\x80"),
            (b"\xed\x9f", b"\xbf"),
            (b"\xf0\x9f\x98", b"\x80"),
            (b"\xf0\x9f", b"\x98\x80"),
            (b"\xf0", b"\x9f\x98\x80"),
            (b"\xf4\x8f\xbf", b"\xbf"),
            (b"\xf4\x8f", b"\xbf\xbf"),
            (b"\xf4", b"\x8f\xbf\xbf"),
        ] {
            for control in [
                b"\x1b]0;t\x07".as_slice(),
                b"\x1b]0;t\x1b\\",
                b"\x1bPq\x1b\\",
                b"\x1bXs\x1b\\",
                b"\x1b^p\x1b\\",
                b"\x1b_a\x1b\\",
                b"\xc2\x9d0;t\x07",
                b"\xc2\x9d0;t\xc2\x9c",
                b"\xc2\x90q\xc2\x9c",
                b"\xc2\x98s\xc2\x9c",
                b"\xc2\x9ep\xc2\x9c",
                b"\xc2\x9fa\xc2\x9c",
            ] {
                let input = [b"x".as_slice(), cut, control, rest, b"y\n"].concat();
                let expected = [b"x".as_slice(), cut, b"?", rest, b"y\n"].concat();
                assert_filtered_however_the_reads_fall(&input, &expected, &expected);
            }
            let sgr = [b"x".as_slice(), cut, b"\x1b[31m", rest, b"y\n"].concat();
            let stripped = [b"x".as_slice(), cut, b"?", rest, b"y\n"].concat();
            assert_filtered_however_the_reads_fall(&sgr, &sgr, &stripped);
        }

        // A `C2` in front of a control is dropped as before, and nothing
        // takes its place.
        assert_filtered_however_the_reads_fall(
            b"x\xc2\x1b]0;t\x07\x9dy\n",
            b"x\x9dy\n",
            b"x\x9dy\n",
        );

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // Whole characters next to a control, one split by a read with nothing
    // removed between, a character cut short with no byte after the control
    // that could go on with it, and such a byte with no character cut short
    // in front keep their bytes; where the terminal reads 8-bit bytes nothing
    // changes. The bytes are 1.6.10's.
    #[test]
    fn filters_leave_whole_characters_and_the_8_bit_locale_as_they_were() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        for (input, sanitized, stripped) in [
            (
                b"ab\xe2\x80\xaecd\x1b]0;t\x07\n".as_slice(),
                b"ab\xe2\x80\xaecd\n".as_slice(),
                b"ab\xe2\x80\xaecd\n".as_slice(),
            ),
            (
                b"\x1b]0;t\x07\xe2\x80\xae\x1b[1m\xf0\x9f\x98\x80\n",
                b"\xe2\x80\xae\x1b[1m\xf0\x9f\x98\x80\n",
                b"\xe2\x80\xae\xf0\x9f\x98\x80\n",
            ),
            (
                b"ab\x1b\xe2\x82\xaccd\n",
                b"ab\xe2\x82\xaccd\n",
                b"ab\xe2\x82\xaccd\n",
            ),
            (b"a\xc3\x1b]0;t\x07b\n", b"a\xc3b\n", b"a\xc3b\n"),
            (
                b"a\xc3\x1b]0;t\x07\xe2\x82\xac\n",
                b"a\xc3\xe2\x82\xac\n",
                b"a\xc3\xe2\x82\xac\n",
            ),
            (b"a\x1b]0;t\x07\xa9b\n", b"a\xa9b\n", b"a\xa9b\n"),
        ] {
            assert_filtered_however_the_reads_fall(input, sanitized, stripped);
        }

        // There the `80` after `E2` is the C1 control PAD, which
        // `--strip-ansi` removes as it removes every control.
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(false)));
        for (input, sanitized, stripped) in [
            (
                b"ab\xe2\x80\x1b]0;t\x07\xaecd\n".as_slice(),
                b"ab\xe2\x80\xaecd\n".as_slice(),
                b"ab\xe2\xaecd\n".as_slice(),
            ),
            (
                b"a\xe2\x80\xc2\x1b]0;t\x07\xaeb\n",
                b"a\xe2\x80\xc2\xaeb\n",
                b"a\xe2\xc2\xaeb\n",
            ),
            (
                b"% \xe2\x80\x1b[4m\xaeabc\n",
                b"% \xe2\x80\x1b[4m\xaeabc\n",
                b"% \xe2\xaeabc\n",
            ),
            (
                b"ab\xe2\x80\x1b\xaecd\n",
                b"ab\xe2\x80\xaecd\n",
                b"ab\xe2\xaecd\n",
            ),
        ] {
            assert_filtered_however_the_reads_fall(input, sanitized, stripped);
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    #[test]
    fn preserve_mode_hides_split_string_payloads_from_dynamic_profile_detection() {
        for (prefix, tail) in [
            (
                b"\x1b]0;".as_slice(),
                b"--- JUNOS 22.4R3 Kernel 64-bit\n\x07visible\n".as_slice(),
            ),
            (
                b"\x1bP".as_slice(),
                b"--- JUNOS 22.4R3 Kernel 64-bit\n\x1b\\visible\n".as_slice(),
            ),
            (
                b"\x9d0;".as_slice(),
                b"--- JUNOS 22.4R3 Kernel 64-bit\n\x07visible\n".as_slice(),
            ),
            (
                b"\x90".as_slice(),
                b"--- JUNOS 22.4R3 Kernel 64-bit\n\x9cvisible\n".as_slice(),
            ),
            (
                b"\x1b[1\x1b]0;".as_slice(),
                b"--- JUNOS 22.4R3 Kernel 64-bit\n\x07visible\n".as_slice(),
            ),
        ] {
            let mut state = super::ChunkFilterState::default();
            let first = super::prepare_chunk(prefix, false, false, &mut state);
            let second = super::prepare_chunk(tail, false, false, &mut state);

            assert!(first.bytes().is_empty());
            assert_eq!(second.bytes(), [prefix, tail].concat());
            assert_eq!(second.visible_bytes(), b"visible\n");

            let store = crate::profiles::ProfileStore::builtin();
            let mut runtime =
                crate::profile_runtime::ProfileRuntime::new(vec!["generic".to_string()]);
            assert_eq!(runtime.observe_output(first.visible_bytes(), &store), None);
            assert_eq!(runtime.observe_output(second.visible_bytes(), &store), None);
            assert_eq!(runtime.active_profiles(), vec!["generic".to_string()]);
        }
    }

    #[test]
    fn sanitize_mode_drops_split_c1_string_escape_across_reads() {
        let mut carry = super::ChunkFilterState::default();
        let first = super::prepare_chunk(b"safe\x9d52;c;", false, true, &mut carry);
        let second = super::prepare_chunk(b"aGVsbG8=\x07 after", false, true, &mut carry);
        let mut visible = first.bytes().to_vec();
        visible.extend_from_slice(second.bytes());
        assert_eq!(
            visible,
            b"safe after",
            "split C1 OSC 52 leaked into sanitized output: {:?}",
            String::from_utf8_lossy(&visible)
        );
    }

    #[test]
    fn filtered_modes_drop_split_utf8_encoded_c1_strings() {
        for (strip_existing_ansi, sanitize) in [(true, false), (false, true)] {
            for (input, expected) in [
                (
                    b"safe\xc2\x9d52;c;aGVsbG8=\x07 after".as_slice(),
                    b"safe after".as_slice(),
                ),
                (
                    b"safe\xc2\x90dcs\xc2\x9c after".as_slice(),
                    b"safe after".as_slice(),
                ),
            ] {
                for split in 0..=input.len() {
                    let mut state = super::ChunkFilterState::default();
                    let mut output = super::prepare_chunk(
                        &input[..split],
                        strip_existing_ansi,
                        sanitize,
                        &mut state,
                    )
                    .bytes()
                    .to_vec();
                    output.extend_from_slice(
                        super::prepare_chunk(
                            &input[split..],
                            strip_existing_ansi,
                            sanitize,
                            &mut state,
                        )
                        .bytes(),
                    );

                    assert_eq!(output, expected, "unsafe split at {split}");
                    assert!(state.carry.is_empty(), "carry remained at split {split}");
                }
            }
        }
    }

    #[test]
    fn filtered_modes_keep_discarding_oversized_utf8_encoded_c1_strings() {
        for (strip_existing_ansi, sanitize) in [(true, false), (false, true)] {
            let mut state = super::ChunkFilterState::default();
            let mut oversized = b"safe\xc2\x90".to_vec();
            oversized.extend(std::iter::repeat_n(
                b'x',
                crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES + 1,
            ));

            let mut output =
                super::prepare_chunk(&oversized, strip_existing_ansi, sanitize, &mut state)
                    .bytes()
                    .to_vec();
            output.extend_from_slice(
                super::prepare_chunk(b"\xc2", strip_existing_ansi, sanitize, &mut state).bytes(),
            );
            output.extend_from_slice(
                super::prepare_chunk(b"\x9c after", strip_existing_ansi, sanitize, &mut state)
                    .bytes(),
            );

            assert_eq!(output, b"safe after");
            assert!(state.carry.is_empty());
        }
    }

    // A string over 16 KiB spans several reads, so the character cut short
    // in front of it leaves with an earlier read than the bytes after its
    // terminator. A `?` takes the string's place, so the two cannot become
    // one character on a terminal that reads UTF-8, wherever the reads fall:
    // 8 KiB as stdin is read, 1 KiB as a command is read on macOS, or cut
    // near the start, the limit and the end. The filters drop a lone `C2`
    // themselves.
    #[test]
    fn an_oversized_string_after_a_cut_character_is_replaced_however_the_reads_fall() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let payload = vec![b'A'; 17_000];

        for (cut, rest, preserved, filtered) in [
            (
                b"\xc2".as_slice(),
                b"\x9d".as_slice(),
                b"x\xc2?\x9d52;c;QUJD\x07\n".as_slice(),
                b"x?\x9d52;c;QUJD\x07\n".as_slice(),
            ),
            (
                b"\xe2\x80",
                b"\xae",
                b"x\xe2\x80?\xae52;c;QUJD\x07\n",
                b"x\xe2\x80?\xae52;c;QUJD\x07\n",
            ),
        ] {
            let input = [
                b"x".as_slice(),
                cut,
                b"\x1b]0;",
                &payload,
                b"\x07",
                rest,
                b"52;c;QUJD\x07\n",
            ]
            .concat();
            let start = 1 + cut.len();
            let limit = start + crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES;
            let end = start + 4 + payload.len();
            let mut chunkings: Vec<Vec<&[u8]>> = vec![
                vec![&input],
                input.chunks(8192).collect(),
                input.chunks(1024).collect(),
                vec![
                    &input[..start],
                    &input[start..8_000],
                    &input[8_000..16_000],
                    &input[16_000..=end],
                    &input[end + 1..],
                ],
            ];
            for at in (0..start + 6)
                .chain(limit - 3..limit + 3)
                .chain(end - 2..input.len())
            {
                chunkings.push(vec![&input[..at], &input[at..]]);
            }
            for (pipeline, expected) in [
                (ChunkPipeline::Preserve, preserved),
                (ChunkPipeline::Sanitize, filtered),
                (ChunkPipeline::Strip, filtered),
            ] {
                for chunks in &chunkings {
                    let output = run_chunk_pipeline(chunks, pipeline);
                    assert!(
                        output == expected,
                        "{pipeline:?}, {} reads of {:02x?}:\n{output:02x?}",
                        chunks.len(),
                        &input[..start]
                    );
                }
            }
        }

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A run of controls that each cut off the one before, over 16 KiB of
    // `ESC [ 1 ;`, with a string still open behind it when the carry passes
    // its limit: the run is dropped and the string is discarded through its
    // terminator. The character cut short in front of the run and the byte
    // from 80 to BF after the string must not meet, wherever the reads fall.
    #[test]
    fn a_string_behind_a_dropped_run_after_a_cut_character_is_replaced_however_the_reads_fall() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));

        // Under the carry's limit until the string starts, and over it
        // before the string starts.
        for units in [3_400, 4_200] {
            let run = b"\x1b[1;".repeat(units);
            for (cut, rest, preserved, filtered) in [
                (
                    b"\xc2".as_slice(),
                    b"\x9d".as_slice(),
                    b"x\xc2?\x9d52;c;QUJD\x07\n".as_slice(),
                    b"x?\x9d52;c;QUJD\x07\n".as_slice(),
                ),
                (
                    b"\xe2\x80",
                    b"\xae",
                    b"x\xe2\x80?\xae52;c;QUJD\x07\n",
                    b"x\xe2\x80?\xae52;c;QUJD\x07\n",
                ),
            ] {
                for (introducer, terminator) in [
                    (b"\x1b]0;".as_slice(), b"\x07".as_slice()),
                    (b"\x1bP", b"\x1b\\"),
                    (b"\xc2\x9d0;", b"\xc2\x9c"),
                ] {
                    let input = [
                        b"x".as_slice(),
                        cut,
                        &run,
                        introducer,
                        &[b'A'; 10_000],
                        terminator,
                        rest,
                        b"52;c;QUJD\x07\n",
                    ]
                    .concat();
                    let run_start = 1 + cut.len();
                    let string_end = run_start + run.len() + introducer.len() + 10_000;
                    let mut chunkings: Vec<Vec<&[u8]>> = vec![
                        vec![&input],
                        input.chunks(8192).collect(),
                        input.chunks(1024).collect(),
                        vec![
                            &input[..run_start],
                            &input[run_start..12_000],
                            &input[12_000..string_end - 100],
                            &input[string_end - 100..string_end],
                            &input[string_end..],
                        ],
                    ];
                    for at in (0..run_start + 3)
                        .chain([4_096, 8_191, 8_192, 8_193, 16_384, 16_385, 17_000])
                        .chain(string_end - 2..input.len())
                    {
                        chunkings.push(vec![&input[..at], &input[at..]]);
                    }
                    for (pipeline, expected) in [
                        (ChunkPipeline::Preserve, preserved),
                        (ChunkPipeline::Sanitize, filtered),
                        (ChunkPipeline::Strip, filtered),
                    ] {
                        for chunks in &chunkings {
                            let output = run_chunk_pipeline(chunks, pipeline);
                            assert!(
                                output == expected,
                                "{pipeline:?}, {units} units, {} reads, first {}, {introducer:02x?} after {cut:02x?}:\n{output:02x?}",
                                chunks.len(),
                                chunks[0].len()
                            );
                        }
                    }
                }
            }
        }

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A run of controls that each cut off the one before, `ESC ( E2 80` over
    // and over, can end in a character cut off by the end of a read. Once the
    // carry passes 16 KiB no control is open at its end to keep, so the run
    // is dropped whole, that character with it. The character cut short in
    // front of the run has gone out with an earlier read, and a byte from 80
    // to BF after the run would make one character with it that the device
    // never sent: `E2 80` and `AE` the right-to-left override U+202E, `C2`
    // and `9D` the C1 control U+009D, which opens an OSC. A `?` goes in front
    // of that byte in every mode, as after a dropped string, wherever the
    // reads fall and when it is the last byte of the input.
    #[test]
    fn a_run_dropped_whole_at_the_carry_limit_joins_no_character_across_it() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        let links = b"\x1b(\xe2\x80".repeat(4096);
        let mostly_ascii = [b"\x1b[1;".repeat(4100).as_slice(), b"\x1b(\xe2\x80"].concat();
        let u202e: (&[u8], &[u8], &[u8], &[u8]) =
            (b"\xe2\x80", b"\xaey\n", b"x\xe2\x80", b"x\xe2\x80");
        let u009d: (&[u8], &[u8], &[u8], &[u8]) = (b"\xc2", b"\x9d0;T\x07y\n", b"x\xc2", b"x");

        // The run, the character the read cuts off after it; the character
        // cut short in front of the run, what comes next, and what is written
        // of `x` and that character without and with a filter, which drops a
        // lone `C2`.
        let mut cases = Vec::new();
        for tail in [b"\xc2".as_slice(), b"\xc3", b"\xe2", b"\xf0\x9f"] {
            cases.push((links.as_slice(), tail, u202e));
        }
        cases.push((mostly_ascii.as_slice(), b"\xc2", u202e));
        cases.push((links.as_slice(), b"\xe2\x80", u009d));
        for (run, tail, (cut, next, preserved, filtered)) in cases {
            let first = [b"x", cut, run, tail].concat();
            // Each way of reading `first` ends with the read that takes the
            // carry past its limit.
            let mut chunkings: Vec<(Vec<&[u8]>, Vec<u8>)> = vec![
                (vec![&first, next], next.to_vec()),
                (first.chunks(8192).chain([next]).collect(), next.to_vec()),
                (first.chunks(4096).chain([next]).collect(), next.to_vec()),
                // The byte after the run is the last of the input.
                (vec![&first, &next[..1]], next[..1].to_vec()),
            ];
            if run == links {
                // Bytes one at a time near the limit: the carry passes it at
                // the first byte of the character after the run, so the `?`
                // goes in front of the next byte, the rest of that character.
                let near = first.len() - 32;
                let mut chunks: Vec<&[u8]> = first[..near].chunks(8192).collect();
                chunks.extend(first[near..].chunks(1));
                chunks.extend(next.chunks(1));
                chunkings.push((chunks, [&tail[1..], next].concat()));
            }
            for (pipeline, front) in [
                (ChunkPipeline::Preserve, preserved),
                (ChunkPipeline::Sanitize, filtered),
                (ChunkPipeline::Strip, filtered),
            ] {
                for (chunks, after) in &chunkings {
                    let output = run_chunk_pipeline(chunks, pipeline);
                    assert!(
                        output == [front, b"?", after].concat(),
                        "{pipeline:?}, {} reads, first {}, {cut:02x?} and {tail:02x?} around {} \
                         bytes:\n{:02x?}",
                        chunks.len(),
                        chunks[0].len(),
                        run.len(),
                        &output[..output.len().min(48)]
                    );
                }
            }
        }

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // The `?` goes only in front of a byte from 80 to BF that comes first
    // after such a run, and only in a UTF-8 locale. An empty read leaves it
    // for the byte after; any other first byte takes it away. A drain that
    // keeps the last control, open at the end of the carry, and a run that
    // stays under the limit drop nothing that ends a character, and write
    // none. A string still open at the end of the carry, under its own limit
    // behind a run carried in front of it, is dropped through its terminator,
    // which writes its own `?`, and no second one.
    #[test]
    fn a_run_dropped_whole_at_the_carry_limit_writes_no_other_question_mark() {
        let links = |count: usize| b"\x1b(\xe2\x80".repeat(count);
        let first = [b"x\xe2\x80".as_slice(), &links(4096), b"\xc2"].concat();
        let pipelines = [
            ChunkPipeline::Preserve,
            ChunkPipeline::Sanitize,
            ChunkPipeline::Strip,
        ];
        let string_behind_a_run = [
            b"x\xe2\x80".as_slice(),
            &b"\x1b\xe2\x9d".repeat(1700),
            b"\x1b]52;c;",
            &b"Q".repeat(14_000),
            b"\x07\xaey\n",
        ]
        .concat();

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(true)));
        for pipeline in pipelines {
            let chunks: Vec<&[u8]> = string_behind_a_run.chunks(1024).collect();
            assert_eq!(
                run_chunk_pipeline(&chunks, pipeline),
                b"x\xe2\x80?\xaey\n",
                "{pipeline:?}, a string behind a run"
            );
            for (chunks, expected) in [
                (
                    vec![first.as_slice(), b"", b"\xaey\n"],
                    b"x\xe2\x80?\xaey\n".as_slice(),
                ),
                (vec![&first, b"y", b"\xae\n"], b"x\xe2\x80y\xae\n"),
                (vec![&first, b"\xc3", b"\xa9\n"], b"x\xe2\x80\xc3\xa9\n"),
            ] {
                let output = run_chunk_pipeline(&chunks, pipeline);
                assert!(
                    output == expected,
                    "{pipeline:?}, then {:02x?}:\n{output:02x?}",
                    &chunks[1..]
                );
            }
            for chunks in [
                // The carry passes its limit inside a run of `ESC [ 1 ;`, and
                // the control open at its end is kept; `--sanitize` drops it
                // with `AE y`, its end.
                vec![
                    [b"x\xe2\x80".as_slice(), &b"\x1b[1;".repeat(4200)].concat(),
                    b"\xaey\n".to_vec(),
                ],
                // 4095 links and the character stay under the limit.
                vec![
                    [b"x\xe2\x80".as_slice(), &links(4095), b"\xc2"].concat(),
                    b"\xaey\n".to_vec(),
                ],
            ] {
                let chunks: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
                let output = run_chunk_pipeline(&chunks, pipeline);
                assert!(
                    !output.contains(&b'?') && output.ends_with(b"\n"),
                    "{pipeline:?}, {} bytes:\n{:02x?}",
                    chunks[0].len(),
                    &output[output.len().saturating_sub(48)..]
                );
            }
        }

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(false)));
        for pipeline in pipelines {
            let output = run_chunk_pipeline(&[&first, b"\xaey\n"], pipeline);
            assert!(
                !output.contains(&b'?') && output.ends_with(b"\xaey\n"),
                "{pipeline:?} outside UTF-8:\n{output:02x?}"
            );
        }

        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A read that ends inside a run of controls that each end in a character
    // the split cut off steps back over more of them than the split allows.
    // The read is then split in front of the run, not at its start, so the
    // text in front of the run is written with it and is not in the carry
    // that its limit drops, nor is a complete control in front of the run
    // (below). Past the limit the run is dropped, the text not. Outside a
    // UTF-8 locale a Latin-1 letter from C2 to F4 right after such a control
    // is read as a character the run cuts off and is dropped with the run,
    // and a raw SS2 or SS3 that shifts a byte from A0 to BF right after a
    // letter from F1 to F4 reads as the rest of one and goes with the run
    // (below).
    #[test]
    fn text_in_front_of_a_run_past_the_split_cap_is_not_dropped_with_the_carry() {
        let units = 6_000;
        let input = [
            b"visible\r\n".as_slice(),
            &b"\x1b[1\xe2\x80".repeat(units),
            b"\x1b[0m after\r\n",
        ]
        .concat();
        for reads_utf8 in [true, false] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            for size in [1024, 4096, 8192] {
                let chunks: Vec<&[u8]> = input.chunks(size).collect();
                for pipeline in [
                    ChunkPipeline::Preserve,
                    ChunkPipeline::Sanitize,
                    ChunkPipeline::Strip,
                ] {
                    let output = run_chunk_pipeline(&chunks, pipeline);
                    let written_units = output
                        .windows(3)
                        .filter(|window| *window == b"\x1b[1")
                        .count();
                    assert!(
                        output.starts_with(b"visible\r\n")
                            && output.ends_with(b" after\r\n")
                            && written_units < units,
                        "UTF-8 {reads_utf8}, {size}-byte reads, {pipeline:?}: {} bytes, \
                         {written_units} units, starting {:02x?}",
                        output.len(),
                        &output[..output.len().min(16)]
                    );
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A complete control right in front of such a run, with only a character
    // that the run's first control cuts off between them, is not part of the
    // run: past the limit it is written as it is when nothing follows it, and
    // the run, that character with it, as when nothing stands in front. So
    // `a ESC O T C2`, then `ESC ( E2 80` over and over, and `z LF` in a later
    // read keep `ESC O T`, and outside a UTF-8 locale `a 8F A9 C2` and the
    // run keep the raw SS3 `8F A9`. Under the limit every byte of it is
    // written. Text in front of the run keeps its cut-off character, and a
    // control that the run cancels goes with the run, as before. A control
    // that reads as the rest of a character cut short goes with the run
    // (below).
    #[test]
    fn a_complete_control_in_front_of_a_long_run_is_not_dropped_with_it() {
        let pipelines = [
            ChunkPipeline::Preserve,
            ChunkPipeline::Sanitize,
            ChunkPipeline::Strip,
        ];
        for reads_utf8 in [true, false] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            let rest = [b"\xc2".as_slice(), &b"\x1b(\xe2\x80".repeat(5000)].concat();
            for control in [
                b"\x1bOT".as_slice(),
                b"\x1bNT",
                b"\xc2\x8fT",
                b"\x1b[31m",
                b"\x1b[2J",
                b"\x1b]0;title\x07",
                b"\x1b]0;title\x1b\\",
            ] {
                let front = [b"a", control].concat();
                for size in [rest.len(), 8192, 4096] {
                    let mut rest_reads: Vec<&[u8]> = rest.chunks(size).collect();
                    rest_reads.push(b"z\n");
                    let first = [&front, rest_reads[0]].concat();
                    let mut reads = vec![first.as_slice()];
                    reads.extend_from_slice(&rest_reads[1..]);
                    for pipeline in pipelines {
                        let output = run_chunk_pipeline(&reads, pipeline);
                        let expected = [
                            run_chunk_pipeline(&[&front], pipeline),
                            run_chunk_pipeline(&rest_reads, pipeline),
                        ]
                        .concat();
                        assert!(
                            output == expected,
                            "UTF-8 {reads_utf8}, {control:02x?}, {size}-byte reads, {pipeline:?}: \
                             {} bytes, starting {:02x?}",
                            output.len(),
                            &output[..output.len().min(16)]
                        );
                    }
                }
            }

            let reads = [[b"a\x1bOT".as_slice(), &rest].concat(), b"z\n".to_vec()];
            let reads: Vec<&[u8]> = reads.iter().map(Vec::as_slice).collect();
            let kept = b"a\x1bOT\x1b(\xe2\x80z\n".as_slice();
            let stripped = if reads_utf8 {
                b"aT\xe2\x80z\n".as_slice()
            } else {
                b"aT\xe2z\n"
            };
            for (pipeline, written) in [
                (ChunkPipeline::Preserve, kept),
                (ChunkPipeline::Sanitize, kept),
                (ChunkPipeline::Strip, stripped),
            ] {
                assert_eq!(
                    run_chunk_pipeline(&reads, pipeline),
                    written,
                    "UTF-8 {reads_utf8}, {pipeline:?}"
                );
            }
            if !reads_utf8 {
                // A raw SS3 and the byte it shifts, a control outside a
                // UTF-8 locale, stays in front the same way.
                let reads = [[b"a\x8f\xa9".as_slice(), &rest].concat(), b"z\n".to_vec()];
                let reads: Vec<&[u8]> = reads.iter().map(Vec::as_slice).collect();
                for (pipeline, written) in [
                    (
                        ChunkPipeline::Preserve,
                        b"a\x8f\xa9\x1b(\xe2\x80z\n".as_slice(),
                    ),
                    (ChunkPipeline::Sanitize, b"a\x8f\xa9\x1b(\xe2\x80z\n"),
                    (ChunkPipeline::Strip, b"a\xa9\xe2z\n"),
                ] {
                    assert_eq!(
                        run_chunk_pipeline(&reads, pipeline),
                        written,
                        "raw SS3, {pipeline:?}"
                    );
                }
            }

            let short = [b"a\x1bOT\xc2".as_slice(), &b"\x1b(\xe2\x80".repeat(4000)].concat();
            let whole = [short.as_slice(), b"z\n"].concat();
            for pipeline in pipelines {
                assert_eq!(
                    run_chunk_pipeline(&[&short, b"z\n"], pipeline),
                    run_chunk_pipeline(&[&whole], pipeline),
                    "UTF-8 {reads_utf8}, 4000 controls, {pipeline:?}"
                );
            }

            for (front, written) in [
                (b"b\xc2".as_slice(), b"b\xc2\x1b(\xe2\x80z\n".as_slice()),
                (b"a\x1b[1\xc2", b"a\x1b(\xe2\x80z\n"),
            ] {
                let first = [front, &rest[1..]].concat();
                assert_eq!(
                    run_chunk_pipeline(&[&first, b"z\n"], ChunkPipeline::Preserve),
                    written,
                    "UTF-8 {reads_utf8}, {front:02x?}"
                );
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // A run that ends in a character a read cut off is dropped whole past
    // the limit, but not the complete control in front of it: `a ESC O T
    // C2`, then `ESC ( E2 80` over and over and `C2`, then `AE y` in a later
    // read keep `ESC O T`, and in a UTF-8 locale `AE` gets its `?`, as after
    // any run dropped whole.
    #[test]
    fn a_complete_control_in_front_of_a_run_dropped_whole_is_not_dropped_with_it() {
        let first = [
            b"a\x1bOT\xc2".as_slice(),
            &b"\x1b(\xe2\x80".repeat(4096),
            b"\xc2",
        ]
        .concat();
        for reads_utf8 in [true, false] {
            crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD
                .with(|switch| switch.set(Some(reads_utf8)));
            let question_mark: &[u8] = if reads_utf8 { b"?" } else { b"" };
            for (pipeline, front) in [
                (ChunkPipeline::Preserve, b"a\x1bOT".as_slice()),
                (ChunkPipeline::Sanitize, b"a\x1bOT"),
                (ChunkPipeline::Strip, b"aT"),
            ] {
                for size in [first.len(), 8192, 4096] {
                    let mut reads: Vec<&[u8]> = first.chunks(size).collect();
                    reads.push(b"\xaey\n");
                    let output = run_chunk_pipeline(&reads, pipeline);
                    assert_eq!(
                        output,
                        [front, question_mark, b"\xaey\n"].concat(),
                        "UTF-8 {reads_utf8}, {size}-byte reads, {pipeline:?}"
                    );
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    // Outside a UTF-8 locale a raw SS3 or SS2 can shift a byte that, with a
    // Latin-1 letter from F1 to F4 in front, reads as a character cut short:
    // `F4 8F BF` in front of `C2` and a run. Split right after that control,
    // the bytes in front would end in that character, so the control goes
    // with the run, as before, and the text in front of it is written.
    #[test]
    fn text_stays_in_front_of_a_run_after_a_control_read_as_a_character_cut_short() {
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(Some(false)));
        let run = b"\x1b(\xe2\x80".repeat(5000);
        // The bytes in front of the run, and what each pipeline writes of
        // them and of the run's last control: the output of the build before
        // complete controls in front of a run were kept.
        let cases: [(&[u8], &[u8], &[u8]); 4] = [
            (
                b"text \x1b(\xf4\x8f\xbf\xc2",
                b"text \x1b(\xe2\x80z\n",
                b"text \xe2z\n",
            ),
            (
                b"text \xf4\x8f\xf4\x8f\xbf\xc2",
                b"text \xf4\x1b(\xe2\x80z\n",
                b"text \xf4\xe2z\n",
            ),
            (
                b"text \xf1\x8e\xf1\x8e\xa9\xc2",
                b"text \xf1\x1b(\xe2\x80z\n",
                b"text \xf1\xe2z\n",
            ),
            (
                b"\xe2\x80\xf4\x8f\xf4\x8f\xbf\xc2",
                b"\xe2\x80\xf4\x1b(\xe2\x80z\n",
                b"\xe2\xf4\xe2z\n",
            ),
        ];
        for (front, kept, stripped) in cases {
            let first = [front, &run].concat();
            for size in [first.len(), 8192, 4096] {
                let mut reads: Vec<&[u8]> = first.chunks(size).collect();
                reads.push(b"z\n");
                for (pipeline, written) in [
                    (ChunkPipeline::Preserve, kept),
                    (ChunkPipeline::Sanitize, kept),
                    (ChunkPipeline::Strip, stripped),
                ] {
                    assert_eq!(
                        run_chunk_pipeline(&reads, pipeline),
                        written,
                        "{front:02x?}, {size}-byte reads, {pipeline:?}"
                    );
                }
            }
        }
        crate::highlight::TERMINAL_READS_UTF8_IN_THIS_THREAD.with(|switch| switch.set(None));
    }

    #[test]
    fn filtered_modes_resume_after_split_can_or_sub_cancels_string() {
        for (strip_existing_ansi, sanitize) in [(true, false), (false, true)] {
            for control in [
                b"\x1b]52;abc".as_slice(),
                b"\x1bPabc".as_slice(),
                b"\x9d52;abc".as_slice(),
                b"\x90abc".as_slice(),
            ] {
                for cancel in [0x18, 0x1a] {
                    let mut state = super::ChunkFilterState::default();
                    let mut first = b"before".to_vec();
                    first.extend_from_slice(control);
                    let mut output =
                        super::prepare_chunk(&first, strip_existing_ansi, sanitize, &mut state)
                            .bytes()
                            .to_vec();
                    let second = [cancel, b'a', b'f', b't', b'e', b'r', b'\n'];
                    output.extend_from_slice(
                        super::prepare_chunk(&second, strip_existing_ansi, sanitize, &mut state)
                            .bytes(),
                    );

                    assert_eq!(output, b"beforeafter\n");
                    assert!(state.carry.is_empty());
                }
            }
        }
    }

    #[test]
    fn sanitize_mode_keeps_discarding_oversized_strings_until_their_terminator() {
        for (introducer, terminator) in [
            (b"\x1b]".as_slice(), b"\x07".as_slice()),
            (b"\x9d".as_slice(), b"\x07".as_slice()),
            (b"\x1bP".as_slice(), b"\x1b\\".as_slice()),
            (b"\x1bX".as_slice(), b"\x1b\\".as_slice()),
            (b"\x1b^".as_slice(), b"\x1b\\".as_slice()),
            (b"\x1b_".as_slice(), b"\x1b\\".as_slice()),
            (b"\x90".as_slice(), b"\x9c".as_slice()),
            (b"\x98".as_slice(), b"\x9c".as_slice()),
            (b"\x9e".as_slice(), b"\x9c".as_slice()),
            (b"\x9f".as_slice(), b"\x9c".as_slice()),
        ] {
            let mut carry = super::ChunkFilterState::default();
            let mut first = b"safe".to_vec();
            first.extend_from_slice(introducer);
            first.extend(std::iter::repeat_n(
                b'x',
                crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES + 1,
            ));

            let mut output = super::prepare_chunk(&first, false, true, &mut carry)
                .bytes()
                .to_vec();
            // A nested 7-bit ESC would end the string as it does in a terminal,
            // so the nested control is the C1 form, which stays payload.
            output.extend_from_slice(
                super::prepare_chunk(b"\x9b2J", false, true, &mut carry).bytes(),
            );
            if terminator == b"\x1b\\" {
                output.extend_from_slice(
                    super::prepare_chunk(b"\x1b", false, true, &mut carry).bytes(),
                );
                output.extend_from_slice(
                    super::prepare_chunk(b"\\after", false, true, &mut carry).bytes(),
                );
            } else {
                let mut final_chunk = terminator.to_vec();
                final_chunk.extend_from_slice(b"after");
                output.extend_from_slice(
                    super::prepare_chunk(&final_chunk, false, true, &mut carry).bytes(),
                );
            }

            assert_eq!(
                output, b"safeafter",
                "payload escaped from {introducer:02x?}: {output:02x?}"
            );
            assert!(carry.carry.is_empty());
        }
    }

    #[test]
    fn sanitize_mode_resumes_after_split_can_or_sub_cancels_oversized_string() {
        for control in [
            b"\x1b]52;".as_slice(),
            b"\x1bP".as_slice(),
            b"\x9d52;".as_slice(),
            b"\x90".as_slice(),
        ] {
            for cancel in [0x18, 0x1a] {
                let mut state = super::ChunkFilterState::default();
                let mut first = b"before".to_vec();
                first.extend_from_slice(control);
                first.extend(std::iter::repeat_n(
                    b'x',
                    crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES + 1,
                ));

                let mut output = super::prepare_chunk(&first, false, true, &mut state)
                    .bytes()
                    .to_vec();
                output.extend_from_slice(
                    super::prepare_chunk(&[cancel], false, true, &mut state).bytes(),
                );
                output.extend_from_slice(
                    super::prepare_chunk(b"after\n", false, true, &mut state).bytes(),
                );

                assert_eq!(output, b"beforeafter\n");
                assert!(state.carry.is_empty());
            }
        }
    }

    #[test]
    fn sanitize_oversized_discard_ignores_non_c1_utf8_continuations() {
        let mut carry = super::ChunkFilterState::default();
        let mut first = b"safe\x1bP".to_vec();
        first.extend(std::iter::repeat_n(
            b'x',
            crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES + 1,
        ));

        let mut output = super::prepare_chunk(&first, false, true, &mut carry)
            .bytes()
            .to_vec();
        for chunk in [
            b"\xc2".as_slice(),
            b"\xa9".as_slice(),
            b"\xe2".as_slice(),
            b"\x9d".as_slice(),
            b"\x9c\x9b2J".as_slice(),
            b"\x1b".as_slice(),
            b"\\after".as_slice(),
        ] {
            output.extend_from_slice(super::prepare_chunk(chunk, false, true, &mut carry).bytes());
        }

        assert_eq!(output, b"safeafter");
        assert!(carry.carry.is_empty());
    }

    #[test]
    fn sanitize_tracker_rebases_after_filtering_a_visible_prefix() {
        let mut carry = super::ChunkFilterState::default();
        let mut output = super::prepare_chunk(b"safe\x1b]ab\x1b]", false, true, &mut carry)
            .bytes()
            .to_vec();
        output
            .extend_from_slice(super::prepare_chunk(b"\x07after", false, true, &mut carry).bytes());

        assert_eq!(output, b"safeafter");
        assert!(carry.carry.is_empty());
    }

    #[test]
    fn sanitize_mode_carries_cancelled_prefix_until_nested_string_terminates() {
        for (first, second) in [
            (
                b"safe\x1b[1\x1b]52;c;".as_slice(),
                b"SGVsbG8=\x07Jafter".as_slice(),
            ),
            (
                b"safe\x1b(\x1b]52;c;".as_slice(),
                b"SGVsbG8=\x07Jafter".as_slice(),
            ),
            (
                b"safe\x9b1\x9d52;c;".as_slice(),
                b"SGVsbG8=\x07Jafter".as_slice(),
            ),
            (
                b"safe\x1b[1\x1b".as_slice(),
                b"]52;c;SGVsbG8=\x07Jafter".as_slice(),
            ),
        ] {
            let mut carry = super::ChunkFilterState::default();
            let mut output = super::prepare_chunk(first, false, true, &mut carry)
                .bytes()
                .to_vec();
            output.extend_from_slice(super::prepare_chunk(second, false, true, &mut carry).bytes());

            assert_eq!(output, b"safeJafter", "unsafe output for {first:02x?}");
            assert!(carry.carry.is_empty());
        }
    }

    #[test]
    fn sanitize_mode_discards_oversized_string_reached_through_cancelled_csi() {
        let mut carry = super::ChunkFilterState::default();
        let mut first = b"safe\x1b[1\x1b]52;c;".to_vec();
        first.extend(std::iter::repeat_n(
            b'x',
            crate::highlight::MAX_INCOMPLETE_ESCAPE_BYTES + 1,
        ));

        let mut output = super::prepare_chunk(&first, false, true, &mut carry)
            .bytes()
            .to_vec();
        output.extend_from_slice(super::prepare_chunk(b"\x9b2J", false, true, &mut carry).bytes());
        output.extend_from_slice(
            super::prepare_chunk(b"\x07Jafter", false, true, &mut carry).bytes(),
        );

        assert_eq!(output, b"safeJafter");
        assert!(carry.carry.is_empty());
    }

    #[test]
    fn sanitize_mode_preserves_split_utf8_across_reads() {
        let mut carry = super::ChunkFilterState::default();
        let first = super::prepare_chunk(b"prompt \xe2", false, true, &mut carry);
        let second = super::prepare_chunk(b"\x9d\xaf ready", false, true, &mut carry);
        let mut visible = first.bytes().to_vec();
        visible.extend_from_slice(second.bytes());
        assert_eq!(visible, "prompt \u{276f} ready".as_bytes());
    }

    #[test]
    fn strip_mode_preserves_utf8_when_each_c1_valued_continuation_is_split() {
        let mut carry = super::ChunkFilterState::default();
        let chunks = [
            b"prompt \xe2".as_slice(),
            b"\x9d".as_slice(),
            b"\xaf ready".as_slice(),
        ];
        let mut visible = Vec::new();

        for chunk in chunks {
            visible.extend_from_slice(super::prepare_chunk(chunk, true, false, &mut carry).bytes());
        }

        assert!(carry.carry.is_empty());
        assert_eq!(visible, "prompt \u{276f} ready".as_bytes());
    }

    // The slow-rule warning names the slowest rule once per session; the
    // threshold is injected so the test does not depend on wall-clock time.
    #[test]
    fn slow_rule_warning_fires_once_per_session() {
        let store = crate::profiles::ProfileStore::builtin();
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session = super::HighlightSession::new(
            &options,
            store.clone(),
            false,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer: Vec<u8> = Vec::new();
        let chunk = crate::highlight::AnsiChunk::from_slice(b"status up\n");
        session
            .push(&mut writer, &trace, &chunk)
            .expect("push succeeds");

        let warning = session
            .slow_rule_warning_at(std::time::Duration::ZERO)
            .expect("zero threshold names the slowest rule");
        assert!(
            warning.contains("--benchmark"),
            "warning should point at --benchmark: {warning}"
        );
        assert!(
            session
                .slow_rule_warning_at(std::time::Duration::ZERO)
                .is_none(),
            "warning must fire at most once per session"
        );
        // A healthy rule set never crosses the real threshold.
        let mut fresh =
            super::HighlightSession::new(&options, store, false, vec!["generic".to_string()])
                .expect("session builds");
        fresh
            .push(&mut writer, &trace, &chunk)
            .expect("push succeeds");
        assert!(fresh.slow_rule_warning().is_none());
    }

    /// A rule file where a line of `a` and a line of `b` each make one rule
    /// hit its match limit, for a session to load and reload.
    fn pathological_rules_config() -> tempfile::NamedTempFile {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(
            config.path(),
            "rules:\n  - description: first pathological rule\n    regex: '^(a+)+$'\n    \
             color: f#ff0000\n  - description: second pathological rule\n    \
             regex: '^(b+)+$'\n    color: f#00ff00\n",
        )
        .expect("config writes");
        config
    }

    fn pathological_rules_session(
        options: &crate::cli::args::Options,
    ) -> super::HighlightSession<'_> {
        super::HighlightSession::new(
            options,
            crate::profiles::ProfileStore::builtin(),
            false,
            vec!["generic".to_string()],
        )
        .expect("session builds")
    }

    /// 8 KiB of `letter`, then `!`: one of the pathological rules runs out
    /// of its match limit on it.
    fn pathological_line(letter: u8) -> crate::highlight::AnsiChunk {
        let mut line = vec![letter; 8 * 1024];
        line.extend_from_slice(b"!\n");
        crate::highlight::AnsiChunk::new(line)
    }

    /// Every rule warning the session gives now, with the slow-rule
    /// threshold at `threshold`.
    fn rule_warnings(
        session: &mut super::HighlightSession<'_>,
        threshold: std::time::Duration,
    ) -> Vec<String> {
        std::iter::from_fn(|| session.slow_rule_warning_at(threshold)).collect()
    }

    const RULE_MESSAGE_PROBE: &str = "PRISMTTY_RULE_MESSAGE_PROBE";
    const RULE_MESSAGE_PROBE_DIR: &str = "PRISMTTY_RULE_MESSAGE_PROBE_DIR";
    const RULE_MESSAGE_TEXT: &str = "rule 'runaway rule' stopped after a bounded regex match error";

    fn rule_message_probe_test_name() -> String {
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        format!("{module}::rule_message_stream_probe")
    }

    fn write_rule_message_probe_config(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;

        // Private whatever the umask: a runtime directory that the group can
        // write to turns live reload off.
        std::fs::create_dir_all(dir.join("runtime")).expect("runtime directory creates");
        std::fs::set_permissions(dir.join("runtime"), std::fs::Permissions::from_mode(0o700))
            .expect("runtime directory mode");
        std::fs::write(
            dir.join("rules.yml"),
            "rules:\n  - description: runaway rule\n    regex: '^(a+)+$'\n    \
             color: bold\n  - description: colored word\n    regex: '\\bdown\\b'\n    \
             color: f#ff0000\n",
        )
        .expect("probe config writes");
    }

    fn set_rule_message_reload_marker(path: &std::path::Path, seconds: u64) {
        use std::io::Write;
        use std::time::{Duration, SystemTime};

        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .expect("reload marker opens");
        (&file)
            .write_all(seconds.to_string().as_bytes())
            .expect("reload marker writes");
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
        )
        .expect("reload marker time changes");
    }

    struct RuleMessageProbeReader {
        mode: String,
        reads: usize,
        token: Vec<u8>,
        recent_input: Option<std::sync::Arc<Mutex<Vec<u8>>>>,
    }

    impl std::io::Read for RuleMessageProbeReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let bytes = match (self.mode.as_str(), self.reads) {
                ("idle", 0) => self.token.clone(),
                ("idle", 1) => {
                    std::io::stdin().read_exact(&mut [0_u8; 1])?;
                    Vec::new()
                }
                ("read", 0) => b"ready\n".to_vec(),
                ("read", 1) => self.token.clone(),
                ("read", 2) => {
                    std::io::stdin().read_exact(&mut [0_u8; 1])?;
                    if let Some(recent) = &self.recent_input {
                        *recent.lock().unwrap() = self.token.clone();
                    }
                    self.token.clone()
                }
                ("color", 0) => {
                    let mut line = vec![b'a'; 40];
                    line.extend_from_slice(b"b down\n");
                    line
                }
                _ => Vec::new(),
            };
            self.reads += 1;
            buffer[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    // Runs only in the isolated test process started by the tests below. Its
    // stdin is the gate that keeps the next read and EOF from happening before
    // the parent has inspected this process's stderr.
    #[test]
    fn rule_message_stream_probe() {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let Ok(mode) = std::env::var(RULE_MESSAGE_PROBE) else {
            return;
        };
        let dir = std::path::PathBuf::from(
            std::env::var_os(RULE_MESSAGE_PROBE_DIR).expect("probe directory is set"),
        );
        let token = format!("{}b", "a".repeat(40)).into_bytes();
        let recent_input = (mode == "read").then(|| std::sync::Arc::new(Mutex::new(token.clone())));
        let reader = RuleMessageProbeReader {
            mode: mode.clone(),
            reads: 0,
            token,
            recent_input: recent_input.clone(),
        };
        let options = crate::cli::args::Options {
            config: Some(dir.join("rules.yml")),
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            ..Default::default()
        };
        let prepared = super::prepare_session(&options, true).expect("session prepares");
        let trace = super::IoTrace::open(None).expect("no-op trace");

        let pty = (mode != "color").then(|| nix::pty::openpty(None, None).expect("openpty"));
        let pty_fd = pty.as_ref().map(|pty| pty.master.as_raw_fd());
        let holdback: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> = match mode.as_str() {
            "idle" => Some(std::sync::Arc::new(|| true)),
            "read" => Some(std::sync::Arc::new(|| {
                panic!("the read-triggered echo must not reach the idle holdback")
            })),
            _ => None,
        };
        let input = super::InputSource {
            interactive: true,
            pty_fd,
            idle_fd: pty_fd,
            recent_input,
            terminal: None,
            holdback,
        };
        let reload_watcher = (mode == "read")
            .then(|| {
                super::super::runtime::register_for_reload(super::super::runtime::reload_baseline())
            })
            .flatten();

        if mode == "color" {
            let stdout = std::io::stdout();
            let mut writer = std::io::BufWriter::new(stdout.lock());
            super::highlight_stream(
                reader,
                &mut writer,
                prepared,
                input,
                reload_watcher,
                trace,
                None,
            )
            .expect("highlight stream succeeds");
            writer.flush().expect("probe stdout flushes");
        } else {
            super::highlight_stream(
                reader,
                &mut Vec::new(),
                prepared,
                input,
                reload_watcher,
                trace,
                None,
            )
            .expect("highlight stream succeeds");
        }
    }

    fn run_gated_rule_message_probe(mode: &str) -> (bool, bool, String) {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let temp = tempfile::tempdir().expect("probe tempdir");
        write_rule_message_probe_config(temp.path());
        let reload_marker = temp.path().join("runtime/reload");
        if mode == "read" {
            set_rule_message_reload_marker(&reload_marker, 100);
        }

        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &rule_message_probe_test_name(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RULE_MESSAGE_PROBE, mode)
            .env(RULE_MESSAGE_PROBE_DIR, temp.path())
            .env("PRISMTTY_RUNTIME_DIR", temp.path().join("runtime"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("probe starts");
        let stderr = child.stderr.take().expect("probe stderr");
        let (line_tx, line_rx) = mpsc::channel();
        let stderr_reader = std::thread::spawn(move || {
            let mut all = String::new();
            for line in BufReader::new(stderr).lines() {
                let line = line.expect("probe stderr reads");
                all.push_str(&line);
                all.push('\n');
                let _ = line_tx.send(line);
            }
            all
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut warning_before_gate = false;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match line_rx.recv_timeout(remaining) {
                Ok(line) if line.contains(RULE_MESSAGE_TEXT) => {
                    warning_before_gate = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let running_before_gate = child.try_wait().expect("probe status polls").is_none();
        if mode == "read" {
            set_rule_message_reload_marker(&reload_marker, 200);
        }
        let mut gate = child.stdin.take().expect("probe gate");
        let gate_result = gate.write_all(b"g");
        drop(gate);
        let status = child.wait().expect("probe exits");
        let stderr = stderr_reader.join().expect("stderr reader joins");
        assert!(gate_result.is_ok(), "probe gate did not open: {stderr}");
        assert!(status.success(), "probe failed: {stderr}");
        (warning_before_gate, running_before_gate, stderr)
    }

    #[test]
    fn rule_message_from_idle_echo_is_reported_before_the_stream_reads_again() {
        let (warning_before_gate, running_before_gate, stderr) =
            run_gated_rule_message_probe("idle");
        assert!(
            running_before_gate,
            "stream ended before the gate: {stderr}"
        );
        assert!(
            warning_before_gate,
            "idle echo warning was not written before the gated read: {stderr}"
        );
        assert_eq!(stderr.matches(RULE_MESSAGE_TEXT).count(), 1, "{stderr}");
    }

    #[test]
    fn rule_message_from_read_echo_is_reported_before_a_successful_reload() {
        let (warning_before_gate, running_before_gate, stderr) =
            run_gated_rule_message_probe("read");
        assert!(
            running_before_gate,
            "stream ended before the gate: {stderr}"
        );
        assert!(
            warning_before_gate,
            "read echo warning was not written before the gated reload: {stderr}"
        );
        assert_eq!(
            stderr.matches(RULE_MESSAGE_TEXT).count(),
            2,
            "the reload generation must name the rule again: {stderr}"
        );
    }

    #[test]
    fn rule_message_in_stdin_mode_closes_an_open_color_first() {
        use std::process::Stdio;

        let temp = tempfile::tempdir().expect("probe tempdir");
        write_rule_message_probe_config(temp.path());
        // stdout and stderr share one open file, so its bytes are in the
        // order they were written. A file and not a pipe: a pipe made here
        // could be inherited by a child of another test and never end.
        let combined_path = temp.path().join("combined");
        let stdout = std::fs::File::create(&combined_path).expect("combined file creates");
        let stderr = stdout.try_clone().expect("combined file clones");
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &rule_message_probe_test_name(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RULE_MESSAGE_PROBE, "color")
            .env(RULE_MESSAGE_PROBE_DIR, temp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .status()
            .expect("probe runs");
        let combined = std::fs::read(&combined_path).expect("combined output reads");
        assert!(status.success(), "{}", String::from_utf8_lossy(&combined));

        let message = combined
            .windows(RULE_MESSAGE_TEXT.len())
            .position(|window| window == RULE_MESSAGE_TEXT.as_bytes())
            .expect("rule message is present");
        assert!(
            combined[..message]
                .windows(b"\x1b[39m".len())
                .any(|window| window == b"\x1b[39m"),
            "the open color was not closed before the message: {}",
            String::from_utf8_lossy(&combined)
        );
    }

    // A rule that a match error switches off is named once, and each such
    // rule is named. The warning about a slow rule is a message of its own:
    // a match error does not silence it.
    #[test]
    fn a_match_error_does_not_silence_another_rule_or_the_slow_rule_warning() {
        let config = pathological_rules_config();
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session = pathological_rules_session(&options);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();
        let never = std::time::Duration::MAX;

        session
            .push(&mut writer, &trace, &pathological_line(b'a'))
            .expect("push succeeds");
        let warnings = rule_warnings(&mut session, never);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "prismtty: rule 'first pathological rule' stopped after a bounded regex match error: "
            ),
            "{warnings:?}"
        );
        // The rule is off now, and the same line again names nothing.
        session
            .push(&mut writer, &trace, &pathological_line(b'a'))
            .expect("push succeeds");
        assert_eq!(rule_warnings(&mut session, never), Vec::<String>::new());

        session
            .push(&mut writer, &trace, &pathological_line(b'b'))
            .expect("push succeeds");
        let warnings = rule_warnings(&mut session, never);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "prismtty: rule 'second pathological rule' stopped after a bounded regex match error: "
            ),
            "{warnings:?}"
        );

        let warnings = rule_warnings(&mut session, std::time::Duration::ZERO);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("matching; a slow regex is degrading throughput"),
            "{warnings:?}"
        );
        assert_eq!(
            rule_warnings(&mut session, std::time::Duration::ZERO),
            Vec::<String>::new(),
            "the slow-rule warning fires once"
        );
    }

    // The slow-rule warning repeats the rule's description, which comes from
    // a file: a long one is cut to its first and last 100 characters.
    #[test]
    fn the_slow_rule_warning_cuts_a_long_rule_description() {
        let config = tempfile::NamedTempFile::new().expect("temp config");
        std::fs::write(
            config.path(),
            format!(
                "rules:\n  - description: {}\n    regex: x\n    color: bold\n",
                "D".repeat(100_000)
            ),
        )
        .expect("config writes");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            false,
            Vec::new(),
        )
        .expect("session builds");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();
        session
            .push(
                &mut writer,
                &trace,
                &crate::highlight::AnsiChunk::from_slice(b"x\n"),
            )
            .expect("push succeeds");

        let warnings = rule_warnings(&mut session, std::time::Duration::ZERO);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let named = format!(
            "prismtty: rule '{}...{}' has spent ",
            "D".repeat(100),
            "D".repeat(100)
        );
        assert!(
            warnings[0].starts_with(&named) && warnings[0].len() < 1000,
            "{} bytes: {}",
            warnings[0].len(),
            warnings[0].chars().take(300).collect::<String>()
        );
    }

    // The other order: a slow-rule warning given first does not silence a
    // match error that comes after it.
    #[test]
    fn the_slow_rule_warning_does_not_silence_a_match_error() {
        let config = pathological_rules_config();
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session = pathological_rules_session(&options);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();

        session
            .push(
                &mut writer,
                &trace,
                &crate::highlight::AnsiChunk::from_slice(b"status up\n"),
            )
            .expect("push succeeds");
        let warnings = rule_warnings(&mut session, std::time::Duration::ZERO);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("matching; a slow regex is degrading throughput"),
            "{warnings:?}"
        );

        session
            .push(&mut writer, &trace, &pathological_line(b'a'))
            .expect("push succeeds");
        let warnings = rule_warnings(&mut session, std::time::Duration::ZERO);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "prismtty: rule 'first pathological rule' stopped after a bounded regex match error: "
            ),
            "{warnings:?}"
        );
    }

    // One read can give both messages, the match error first. A reload
    // starts a new generation, whose rules are tried, named and timed anew.
    #[test]
    fn one_read_can_give_a_match_error_and_the_slow_rule_warning() {
        let config = pathological_rules_config();
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let mut session = pathological_rules_session(&options);
        let trace = super::IoTrace::open(None).expect("no-op trace");
        let mut writer = Vec::new();

        for generation in ["first", "reloaded"] {
            session
                .push(&mut writer, &trace, &pathological_line(b'a'))
                .expect("push succeeds");
            let warnings = rule_warnings(&mut session, std::time::Duration::ZERO);
            assert_eq!(warnings.len(), 2, "{generation}: {warnings:?}");
            assert!(
                warnings[0].starts_with(
                    "prismtty: rule 'first pathological rule' stopped after a bounded regex match error: "
                ),
                "{generation}: {warnings:?}"
            );
            assert!(
                warnings[1].contains("matching; a slow regex is degrading throughput"),
                "{generation}: {warnings:?}"
            );
            session
                .reload_with_store(
                    &mut writer,
                    &trace,
                    crate::profiles::ProfileStore::builtin(),
                    &[],
                )
                .expect("reload succeeds");
        }
    }

    #[test]
    fn dynamic_profile_observation_reuses_prepared_visible_chunk() {
        let source = include_str!("stream.rs");
        let runtime_source = source.split("#[cfg(test)]").next().unwrap_or(source);

        assert!(!runtime_source.contains("let visible_chunk = strip_ansi(chunk)"));
        assert!(runtime_source.contains("visible_bytes()"));
    }

    #[test]
    fn consume_echo_suffix_matches_only_genuine_echo() {
        // A buffered token that is a suffix of recent input is genuine echo:
        // matched and cleared so retained input cannot linger past its use.
        let mut recent = b"update add test.example.com 3600 A 192.0.2.1".to_vec();
        assert!(super::consume_echo_suffix(&mut recent, b"192.0.2.1"));
        assert!(
            recent.is_empty(),
            "matched input is cleared after the echo tail is surfaced"
        );
        // The same program-output bytes no longer match once consumed.
        assert!(!super::consume_echo_suffix(&mut recent, b"192.0.2.1"));

        // A program-output token that was never typed does not match (this is the
        // echo-off regression guard): recent input is the keystroke, not "Vlan11".
        let mut typed = b"x".to_vec();
        assert!(!super::consume_echo_suffix(&mut typed, b"Vlan11"));
        assert_eq!(typed, b"x", "non-matching input is left untouched");

        // Empty recent input matches nothing.
        let mut empty = Vec::new();
        assert!(!super::consume_echo_suffix(&mut empty, b"Vlan11"));
    }

    #[test]
    fn consume_echo_suffix_ignores_trailing_completion_trigger() {
        // A device consumes Tab/`?` from the command line without echoing it, so
        // the buffered redraw tail still matches the typed command once the
        // trailing trigger byte is ignored.
        let mut tab = b"sh lo\t".to_vec();
        assert!(super::consume_echo_suffix(&mut tab, b"lo"));
        assert!(tab.is_empty(), "matched input is cleared");

        let mut question = b"sh lo?".to_vec();
        assert!(super::consume_echo_suffix(&mut question, b"lo"));

        // A program-output token still does not match non-trigger type-ahead.
        let mut typed = b"x".to_vec();
        assert!(!super::consume_echo_suffix(&mut typed, b"Vlan11"));
        assert_eq!(typed, b"x");

        // recent_input of only trigger bytes collapses match_end to 0: no false
        // match, no panic.
        let mut all_triggers = b"\t\t?".to_vec();
        assert!(!super::consume_echo_suffix(&mut all_triggers, b"lo"));
        assert_eq!(all_triggers, b"\t\t?");
    }

    #[test]
    fn should_flush_input_echo_requires_interactive_buffered_and_recent_input() {
        // Not interactive: the interactive guard short-circuits, so a
        // non-interactive stream never flushes.
        assert!(super::should_flush_input_echo(false, None, b"tok", false, false, None).is_none());
        // Interactive but nothing buffered: never flushes.
        let recent = Mutex::new(b"tok".to_vec());
        assert!(
            super::should_flush_input_echo(true, None, b"", false, false, Some(&recent)).is_none()
        );
        // Interactive with buffered echo but no recent_input source: never flushes.
        assert!(super::should_flush_input_echo(true, None, b"tok", false, false, None).is_none());
    }

    #[test]
    fn should_flush_input_echo_flushes_only_matching_idle_echo() {
        use nix::pty::openpty;
        use std::os::fd::AsRawFd;

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();
        let slave_fd = pty.slave.as_raw_fd();

        // Buffered token is a suffix of recent input + idle: flush and clear it.
        // ECHO state is irrelevant now; the suffix match is the sole
        // discriminator, which is what lets raw-mode/ssh echo (ECHO off) surface.
        let recent = Mutex::new(b"router# show ".to_vec());
        assert_eq!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"show ",
                false,
                false,
                Some(&recent),
            ),
            Some("echo-suffix"),
        );
        assert!(
            recent.lock().unwrap().is_empty(),
            "matched input is cleared after the echo tail is surfaced"
        );

        // Token is not recent input (program output): do not flush, leave it.
        let recent = Mutex::new(b"x".to_vec());
        assert!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"Vlan11",
                false,
                false,
                Some(&recent),
            )
            .is_none()
        );
        assert_eq!(recent.lock().unwrap().as_slice(), b"x");

        // Pending data == not idle: wait, do not consume.
        assert_eq!(
            // SAFETY: `slave_fd` is the open PTY slave from openpty and the buffer is a valid
            // 1-byte slice.
            unsafe { nix::libc::write(slave_fd, b"x".as_ptr().cast(), 1) },
            1
        );
        let recent = Mutex::new(b"show ".to_vec());
        assert!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"show ",
                false,
                false,
                Some(&recent),
            )
            .is_none()
        );
        assert_eq!(recent.lock().unwrap().as_slice(), b"show ");
    }

    #[test]
    fn should_flush_input_echo_flushes_buffered_prompt_echo_without_byte_match() {
        use nix::pty::openpty;
        use std::os::fd::AsRawFd;

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();
        let slave_fd = pty.slave.as_raw_fd();

        // The device redrew a `prompt# command` line and went idle. The buffered
        // tail is the child's own prompt echo even though the consumed completion
        // trigger (and a device-completed word) broke the byte match. It flushes
        // on strict idle and must NOT drop typed-ahead input.
        let recent = Mutex::new(b"sh lo\t".to_vec());
        assert_eq!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"log",
                true,
                false,
                Some(&recent),
            ),
            Some("prompt-echo"),
        );
        assert_eq!(
            recent.lock().unwrap().as_slice(),
            b"sh lo\t",
            "prompt-echo flush must not drop typed-ahead input"
        );

        // Without the prompt-echo flag and without a byte match, nothing flushes.
        let recent = Mutex::new(b"sh lo\t".to_vec());
        assert!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"zzz",
                false,
                false,
                Some(&recent),
            )
            .is_none()
        );

        // Strict idle: pending output means the prompt-echo tail is not flushed
        // (a continuation may still arrive), unlike the lenient echo-suffix path.
        assert_eq!(
            // SAFETY: `slave_fd` is the open PTY slave from openpty and the buffer is a valid
            // 1-byte slice.
            unsafe { nix::libc::write(slave_fd, b"x".as_ptr().cast(), 1) },
            1
        );
        let recent = Mutex::new(b"sh lo\t".to_vec());
        assert!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"log",
                true,
                false,
                Some(&recent),
            )
            .is_none()
        );
    }

    // End-to-end read-loop decision: the highlighter buffers the Cisco Tab redraw
    // tail, the real `should_flush_input_echo` gate decides to flush it on idle
    // via the prompt-echo trigger (the typed "sh lo\t" is not a byte suffix of the
    // device-completed "log"), and the flush surfaces exactly the tail. A local
    // PTY cannot reproduce the live bug (it splits the redraw at the LF, which
    // emits the tail), so the single-chunk delivery is driven through `push_str`.
    #[test]
    fn read_loop_surfaces_cisco_tab_redraw_tail_on_idle() {
        use nix::pty::openpty;
        use std::os::fd::AsRawFd;

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();

        let highlighter =
            crate::highlight::Highlighter::from_config(crate::config::PrismConfig::default())
                .expect("empty config compiles");
        let mut streaming = crate::highlight::StreamingHighlighter::new_interactive(highlighter);
        let _ = streaming.push_str("LAB-N9K-CORE-01# ");
        let _ = streaming.push_str("sh lo");
        let redraw = "\x1b[23D\x1b[J\rLAB-N9K-CORE-01# sh log\r\r\nlogging   login     \r\r\n\x1b[J\rLAB-N9K-CORE-01# sh log";
        let _ = streaming.push_str(redraw);

        let recent = Mutex::new(b"sh lo\t".to_vec());
        assert_eq!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                streaming.buffered_echo(),
                streaming.buffered_echo_completes_prompt_line(),
                streaming.buffered_echo_completes_line_edit_redraw(),
                Some(&recent),
            ),
            Some("prompt-echo"),
            "idle prompt-echo redraw tail must be flushed by the read-loop gate"
        );
        // The prompt-echo path must not consume typed-ahead input.
        assert_eq!(recent.lock().unwrap().as_slice(), b"sh lo\t");
        // The flush surfaces exactly the buffered tail.
        assert_eq!(
            crate::highlight::strip_ansi(&streaming.flush_buffered_echo()),
            b"log"
        );
    }

    // The strict-idle conjunct on the line-edit arm is load-bearing: with output
    // already queued the redraw's continuation may still be arriving, and
    // flushing mid-burst would tear a span. Pin it, so deleting the poll cannot
    // pass CI.
    #[test]
    fn should_flush_input_echo_holds_the_line_edit_tail_while_output_is_pending() {
        use nix::pty::openpty;
        use std::os::fd::AsRawFd;

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();
        let slave_fd = pty.slave.as_raw_fd();

        // Idle master: the line-edit tail flushes.
        let recent = Mutex::new(b"\x1b[A".to_vec());
        assert_eq!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"operator",
                false,
                true,
                Some(&recent),
            ),
            Some("line-edit-redraw"),
        );

        // Same state, but the child has more to say: hold the tail.
        // SAFETY: `slave_fd` is the open PTY slave from openpty and the buffer is
        // a valid 1-byte slice.
        assert_eq!(unsafe { libc::write(slave_fd, b"x".as_ptr().cast(), 1) }, 1);
        assert!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                b"operator",
                false,
                true,
                Some(&recent),
            )
            .is_none(),
            "a pending continuation must keep the line-edit tail buffered"
        );
        // The arrow key is never consumed by this path, idle or busy.
        assert_eq!(recent.lock().unwrap().as_slice(), b"\x1b[A");
    }

    // End-to-end read-loop decision for the history-recall shape: the shell
    // backspaces over the input line and rewrites it ending mid-token, the arrow
    // key that triggered it is nothing like the recalled text, and only the
    // line-edit provenance can surface the tail on idle.
    #[test]
    fn read_loop_surfaces_history_recall_tail_on_idle() {
        use nix::pty::openpty;
        use std::os::fd::AsRawFd;

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();

        let highlighter =
            crate::highlight::Highlighter::from_config(crate::config::PrismConfig::default())
                .expect("empty config compiles");
        let mut streaming = crate::highlight::StreamingHighlighter::new_interactive(highlighter);
        let _ = streaming.push_str("user@host:~$ deploy\r\n");
        let _ = streaming
            .push_str("\x08\x08\x08\x08\x08\x08vault login -method=userpass username=operator");

        // The arrow key, not the recalled text: the byte match cannot fire.
        let recent = Mutex::new(b"\x1b[A".to_vec());
        assert_eq!(
            super::should_flush_input_echo(
                true,
                Some(master_fd),
                streaming.buffered_echo(),
                streaming.buffered_echo_completes_prompt_line(),
                streaming.buffered_echo_completes_line_edit_redraw(),
                Some(&recent),
            ),
            Some("line-edit-redraw"),
            "idle line-edit redraw tail must be flushed by the read-loop gate"
        );
        // Like the prompt-echo path, it must not consume typed-ahead input.
        assert_eq!(recent.lock().unwrap().as_slice(), b"\x1b[A");
        assert_eq!(
            crate::highlight::strip_ansi(&streaming.flush_buffered_echo()),
            b"operator"
        );
    }

    // End-to-end wiring through `highlight_stream`: the read loop must actually
    // pass `session.buffered_prompt_echo()` to the gate and invoke the flush, so
    // a device-completed Tab redraw surfaces on idle. The reader delivers the
    // redraw as a single chunk (a real PTY splits it at the LF; see the comment
    // on `read_loop_surfaces_cisco_tab_redraw_tail_on_idle`); the idle PTY master
    // makes `input_source_idle_strict` true.
    #[test]
    fn highlight_stream_wires_prompt_echo_flush_end_to_end() {
        use nix::pty::openpty;
        use std::collections::VecDeque;
        use std::io::Read;
        use std::os::fd::AsRawFd;

        struct ChunkedReader(VecDeque<Vec<u8>>);
        impl Read for ChunkedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front() {
                    Some(c) => {
                        let n = c.len().min(buf.len());
                        buf[..n].copy_from_slice(&c[..n]);
                        Ok(n)
                    }
                    None => Ok(0),
                }
            }
        }

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();

        let reader = ChunkedReader(VecDeque::from(vec![
            b"LAB-N9K-CORE-01# ".to_vec(),
            b"sh lo".to_vec(),
            b"\x1b[23D\x1b[J\rLAB-N9K-CORE-01# sh log\r\r\nlogging   login     \r\r\n\x1b[J\rLAB-N9K-CORE-01# sh log".to_vec(),
        ]));
        let mut writer: Vec<u8> = Vec::new();
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            profiles: vec!["cisco".to_string()],
            config: Some(config.path().to_path_buf()),
            no_auto_detect: true,
            no_dynamic_profile: true,
            ..Default::default()
        };
        let recent = std::sync::Arc::new(Mutex::new(b"sh lo\t".to_vec()));
        let input = super::InputSource {
            interactive: true,
            pty_fd: Some(master_fd),
            idle_fd: None,
            recent_input: Some(recent.clone()),
            terminal: None,
            holdback: None,
        };
        // Real trace so we can assert the prompt-echo flush fired DURING the read
        // loop (a FLUSH marker), distinguishing it from finish() emitting the
        // buffered tail at EOF, which happens regardless and would make a
        // writer-content assertion a tautology.
        let trace_file = tempfile::NamedTempFile::new().expect("trace temp file");
        let trace_path = trace_file.path().to_path_buf();
        let trace = super::IoTrace::open(Some(trace_path.as_path())).expect("trace opens");
        let prepared = super::prepare_session(&options, true).expect("session prepares");

        super::highlight_stream(reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");

        let trace_text = std::fs::read_to_string(&trace_path).expect("read trace");

        // A FLUSH record whose hex payload decodes to "prompt-echo" proves the
        // read loop passed `session.buffered_prompt_echo()` into the gate and
        // invoked the flush mid-stream (the wiring under test). finish() never
        // logs FLUSH, so this cannot pass via the EOF tail emission.
        let saw_prompt_echo_flush = trace_text.lines().any(|line| {
            let mut fields = line.split_whitespace();
            let _ts = fields.next();
            if fields.next() != Some("FLUSH") {
                return false;
            }
            let bytes: Vec<u8> = fields
                .filter_map(|h| u8::from_str_radix(h, 16).ok())
                .collect();
            bytes == b"prompt-echo"
        });
        assert!(
            saw_prompt_echo_flush,
            "no FLUSH prompt-echo marker; trace:\n{trace_text}"
        );
        // The prompt-echo path must not consume typed-ahead input.
        assert_eq!(recent.lock().unwrap().as_slice(), b"sh lo\t");
    }

    // End-to-end wiring for the line-edit trigger: the read loop must pass
    // `session.buffered_line_edit_redraw()` into the gate and flush mid-stream,
    // so a history recall that ends mid-token is drawn without waiting for the
    // next keystroke.
    #[test]
    fn highlight_stream_wires_line_edit_redraw_flush_end_to_end() {
        use nix::pty::openpty;
        use std::collections::VecDeque;
        use std::io::Read;
        use std::os::fd::AsRawFd;

        struct ChunkedReader(VecDeque<Vec<u8>>);
        impl Read for ChunkedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front() {
                    Some(c) => {
                        let n = c.len().min(buf.len());
                        buf[..n].copy_from_slice(&c[..n]);
                        Ok(n)
                    }
                    None => Ok(0),
                }
            }
        }

        let pty = openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();

        let reader = ChunkedReader(VecDeque::from(vec![
            b"user@host:~$ deploy\r\n".to_vec(),
            b"\x08\x08\x08\x08\x08\x08vault login -method=userpass username=operator".to_vec(),
        ]));
        let mut writer: Vec<u8> = Vec::new();
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            config: Some(config.path().to_path_buf()),
            no_auto_detect: true,
            no_dynamic_profile: true,
            ..Default::default()
        };
        let recent = std::sync::Arc::new(Mutex::new(b"\x1b[A".to_vec()));
        let input = super::InputSource {
            interactive: true,
            pty_fd: Some(master_fd),
            idle_fd: None,
            recent_input: Some(recent.clone()),
            terminal: None,
            holdback: None,
        };
        let trace_file = tempfile::NamedTempFile::new().expect("trace temp file");
        let trace_path = trace_file.path().to_path_buf();
        let trace = super::IoTrace::open(Some(trace_path.as_path())).expect("trace opens");
        let prepared = super::prepare_session(&options, true).expect("session prepares");

        super::highlight_stream(reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");

        let trace_text = std::fs::read_to_string(&trace_path).expect("read trace");
        let saw_line_edit_flush = trace_text.lines().any(|line| {
            let mut fields = line.split_whitespace();
            let _ts = fields.next();
            if fields.next() != Some("FLUSH") {
                return false;
            }
            let bytes: Vec<u8> = fields
                .filter_map(|h| u8::from_str_radix(h, 16).ok())
                .collect();
            bytes == b"line-edit-redraw"
        });
        assert!(
            saw_line_edit_flush,
            "no FLUSH line-edit-redraw marker; trace:\n{trace_text}"
        );
        // The arrow key stays in recent_input: this path never consumes it.
        assert_eq!(recent.lock().unwrap().as_slice(), b"\x1b[A");
    }

    /// Collects written bytes where a reader can see them mid-stream.
    #[derive(Clone, Default)]
    struct SharedWriter(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl std::io::Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Supplies a held partial line, one provisional-EOF idle turn, then more
    /// output. The snapshot is taken when the stream asks for the later bytes,
    /// after it has handled the idle turn but before it can see those bytes.
    struct ProvisionalIdleReader {
        step: u8,
        written: SharedWriter,
        shown_after_idle: Option<Vec<u8>>,
    }

    impl std::io::Read for &mut ProvisionalIdleReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            match self.step {
                0 => {
                    self.step = 1;
                    let chunk = b"PRE\nstatus fail";
                    buffer[..chunk.len()].copy_from_slice(chunk);
                    Ok(chunk.len())
                }
                1 => {
                    self.step = 2;
                    Err(super::provisional_eof_idle())
                }
                2 => {
                    self.step = 3;
                    self.shown_after_idle = Some(self.written.0.borrow().clone());
                    let chunk = b" done\n";
                    buffer[..chunk.len()].copy_from_slice(chunk);
                    Ok(chunk.len())
                }
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn provisional_eof_idle_flushes_a_tail_without_ending_the_stream() {
        use std::os::fd::AsRawFd;

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let mut writer = SharedWriter::default();
        let mut reader = ProvisionalIdleReader {
            step: 0,
            written: writer.clone(),
            shown_after_idle: None,
        };
        let input = super::InputSource {
            interactive: true,
            pty_fd: Some(pty.master.as_raw_fd()),
            idle_fd: None,
            recent_input: None,
            terminal: None,
            // The ordinary quiet-source path must not flush the tail; this
            // test exercises only the reader's provisional-idle turn.
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let prepared = super::prepare_session(&options, true).expect("session prepares");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        super::highlight_stream(&mut reader, &mut writer, prepared, input, None, trace, None)
            .expect("stream succeeds");

        let shown_after_idle = reader.shown_after_idle.expect("idle snapshot");
        assert_eq!(super::strip_ansi(&shown_after_idle), b"PRE\nstatus fail");
        assert_eq!(
            super::strip_ansi(&writer.0.borrow()),
            b"PRE\nstatus fail done\n"
        );
    }

    /// Supplies `reads[0]`, then `reads[1]`, a read held with output waiting
    /// after it, one provisional-EOF idle turn, then the rest, `reads[2]`.
    /// Output waits from the second read on: a byte is written to the
    /// terminal the stream checks just before that read returns. Snapshots
    /// are taken when the stream asks for the idle turn and for the rest.
    struct HeldReadIdleReader {
        reads: [&'static [u8]; 3],
        step: u8,
        written: SharedWriter,
        terminal: std::fs::File,
        shown_before_idle: Option<Vec<u8>>,
        shown_after_idle: Option<Vec<u8>>,
    }

    impl std::io::Read for &mut HeldReadIdleReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.step += 1;
            let chunk: &[u8] = match self.step {
                1 => self.reads[0],
                2 => {
                    std::io::Write::write_all(&mut self.terminal, b"x")?;
                    self.reads[1]
                }
                3 => {
                    self.shown_before_idle = Some(self.written.0.borrow().clone());
                    return Err(super::provisional_eof_idle());
                }
                4 => {
                    self.shown_after_idle = Some(self.written.0.borrow().clone());
                    self.reads[2]
                }
                _ => b"",
            };
            buffer[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    // A read held for the output after it is drawn at a provisional-EOF idle
    // turn, as it is drawn when nothing waits.
    #[test]
    fn a_read_held_for_the_output_after_it_is_drawn_at_a_provisional_eof_idle_turn() {
        use std::os::fd::AsRawFd;

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let mut writer = SharedWriter::default();
        let mut reader = HeldReadIdleReader {
            reads: [
                b"% ",
                b"\x1b[32ms",
                b"sh\x1b[39m user@host.example.net\x1b[24D",
            ],
            step: 0,
            written: writer.clone(),
            terminal: std::fs::File::from(pty.slave),
            shown_before_idle: None,
            shown_after_idle: None,
        };
        let input = super::InputSource {
            interactive: true,
            pty_fd: Some(pty.master.as_raw_fd()),
            idle_fd: Some(pty.master.as_raw_fd()),
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let prepared = super::prepare_session(&options, true).expect("session prepares");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        super::highlight_stream(&mut reader, &mut writer, prepared, input, None, trace, None)
            .expect("stream succeeds");

        assert_eq!(reader.shown_before_idle.expect("held snapshot"), b"% ");
        assert_eq!(
            reader.shown_after_idle.expect("idle snapshot"),
            b"% \x1b[39ms"
        );
        assert_eq!(
            super::strip_ansi(&writer.0.borrow()),
            b"% ssh user@host.example.net"
        );
    }

    // A prompt and a typed command in one read, held for the output after
    // them, are drawn at a provisional-EOF idle turn as they are drawn when
    // nothing waits.
    #[test]
    fn a_prompt_and_command_held_for_the_output_after_them_are_drawn_at_a_provisional_eof_idle_turn()
     {
        use std::os::fd::AsRawFd;

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let mut writer = SharedWriter::default();
        let mut reader = HeldReadIdleReader {
            reads: [b"\r\n", b"router# \x1b[31mshow", b"\x08 \x08\x1b[31mx"],
            step: 0,
            written: writer.clone(),
            terminal: std::fs::File::from(pty.slave),
            shown_before_idle: None,
            shown_after_idle: None,
        };
        let input = super::InputSource {
            interactive: true,
            pty_fd: Some(pty.master.as_raw_fd()),
            idle_fd: Some(pty.master.as_raw_fd()),
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let prepared = super::prepare_session(&options, true).expect("session prepares");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        super::highlight_stream(&mut reader, &mut writer, prepared, input, None, trace, None)
            .expect("stream succeeds");

        assert_eq!(reader.shown_before_idle.expect("held snapshot"), b"\r\n");
        assert_eq!(
            reader.shown_after_idle.expect("idle snapshot"),
            b"\r\nrouter# \x1b[39mshow"
        );
        assert_eq!(
            super::strip_ansi(&writer.0.borrow()),
            b"\r\nrouter# show\x08 \x08x"
        );
    }

    /// Returns one chunk, then records what had been written by the time the
    /// stream asked for more: the point where a real stream blocks, and what
    /// the terminal shows while it waits.
    struct BlockingPointReader {
        chunk: Option<Vec<u8>>,
        written: SharedWriter,
        shown_while_blocked: Option<Vec<u8>>,
    }

    impl std::io::Read for &mut BlockingPointReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(chunk) = self.chunk.take() {
                buf[..chunk.len()].copy_from_slice(&chunk);
                return Ok(chunk.len());
            }
            self.shown_while_blocked = Some(self.written.0.borrow().clone());
            Ok(0)
        }
    }

    fn shown_while_blocked(chunk: &[u8], pty_fd: Option<std::os::fd::RawFd>) -> Vec<u8> {
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            profiles: vec!["cisco".to_string()],
            config: Some(config.path().to_path_buf()),
            no_auto_detect: true,
            no_dynamic_profile: true,
            ..Default::default()
        };
        let mut writer = SharedWriter::default();
        let mut reader = BlockingPointReader {
            chunk: Some(chunk.to_vec()),
            written: writer.clone(),
            shown_while_blocked: None,
        };
        let input = super::InputSource {
            interactive: true,
            pty_fd,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: None,
        };
        let prepared = super::prepare_session(&options, true).expect("session prepares");
        let trace = super::IoTrace::open(None).expect("no-op trace");
        super::highlight_stream(&mut reader, &mut writer, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");
        reader
            .shown_while_blocked
            .expect("the stream read past the chunk")
    }

    // Stdin mode installs no signal handlers and the terminal echoes typing on
    // its own, so a highlight color left open while waiting for input leaked
    // into everything after Ctrl-C, Ctrl-Z or idle typing in `tail -f | ct`.
    // While blocked the terminal must look exactly as it would at EOF.
    #[test]
    fn stdin_mode_closes_the_highlight_color_before_waiting_for_input() {
        let chunk = b"Gi0/1 192.0.2.1 down\r\n";
        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            profiles: vec!["cisco".to_string()],
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let mut at_eof = Vec::new();
        let mut session = super::prepare_session(&options, true)
            .expect("session prepares")
            .session;
        let trace = super::IoTrace::open(None).expect("no-op trace");
        session
            .push(
                &mut at_eof,
                &trace,
                &crate::highlight::AnsiChunk::from_slice(chunk),
            )
            .expect("push succeeds");
        let open_color = at_eof.clone();
        session
            .finish(&mut at_eof, &trace)
            .expect("finish succeeds");
        assert_ne!(open_color, at_eof, "the chunk must leave a color open");

        assert_eq!(
            String::from_utf8_lossy(&shown_while_blocked(chunk, None)),
            String::from_utf8_lossy(&at_eof)
        );

        // PTY mode keeps the overlay across reads: the child's own echo comes
        // back through the highlighter, and EOF or a signal resets it.
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let master_fd = std::os::fd::AsRawFd::as_raw_fd(&pty.master);
        assert_eq!(
            String::from_utf8_lossy(&shown_while_blocked(chunk, Some(master_fd))),
            String::from_utf8_lossy(&open_color)
        );
    }

    // The holdback wait is bounded both ways: a quiet source is reported idle
    // only once the full timeout has passed, and pending output ends the wait
    // at once so a busy stream gains no latency.
    #[test]
    fn wait_idle_waits_out_a_quiet_source_and_returns_early_on_output() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let master_fd = pty.master.as_raw_fd();
        let slave_fd = pty.slave.as_raw_fd();

        let started = Instant::now();
        assert!(super::wait_idle(Some(master_fd), Duration::from_millis(50)));
        assert!(started.elapsed() >= Duration::from_millis(50));

        // SAFETY: `slave_fd` is the open PTY slave from openpty and the buffer
        // is a valid 1-byte slice.
        assert_eq!(unsafe { libc::write(slave_fd, b"x".as_ptr().cast(), 1) }, 1);
        // Returned at once, not at the end of its 30 seconds; the margin
        // only absorbs a stalled runner.
        let started = Instant::now();
        assert!(!super::wait_idle(Some(master_fd), Duration::from_secs(30)));
        assert!(
            started.elapsed() < Duration::from_secs(25),
            "wait_idle waited out its timeout with output pending"
        );

        assert!(!super::wait_idle(None, Duration::from_secs(5)));
    }

    // Once the PTY reader has seen the wrapped command exit, what it still
    // returns was queued before the exit or comes from a leftover background
    // job, so the read loop no longer waits out the holdback before each
    // read: a job trickling bytes would otherwise buy another wait every
    // time. The held-back tail is drawn once, when the stream ends.
    #[test]
    fn held_back_tail_is_not_waited_for_after_the_child_exit_is_seen() {
        use std::collections::VecDeque;
        use std::os::fd::AsRawFd;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ExitedChildReader {
            chunks: VecDeque<&'static [u8]>,
            exit_seen: Arc<AtomicBool>,
        }
        impl std::io::Read for ExitedChildReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                // The exit is seen with the read that returns the command's
                // last bytes; the later chunks stand for a leftover job.
                self.exit_seen.store(true, Ordering::Release);
                let Some(chunk) = self.chunks.pop_front() else {
                    return Ok(0);
                };
                buf[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            }
        }

        // A silent PTY: a holdback wait on its master would run its full
        // course and then draw the tail.
        let quiet = nix::pty::openpty(None, None).expect("openpty");
        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write temp config");
        let options = crate::cli::args::Options {
            profiles: vec!["generic".to_string()],
            no_auto_detect: true,
            no_dynamic_profile: true,
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            true,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let mut prepared = super::PreparedSession { session };
        let exit_seen = Arc::new(AtomicBool::new(false));
        prepared.end_holdback_at_child_exit(Arc::clone(&exit_seen));
        let input = super::InputSource {
            interactive: true,
            pty_fd: None,
            idle_fd: Some(quiet.master.as_raw_fd()),
            recent_input: None,
            terminal: None,
            holdback: None,
        };
        let trace_file = tempfile::NamedTempFile::new().expect("trace temp file");
        let trace = super::IoTrace::open(Some(trace_file.path())).expect("trace opens");
        let reader = ExitedChildReader {
            chunks: VecDeque::from([b"lastword".as_slice(), b"ab", b"cd"]),
            exit_seen,
        };
        let mut output = Vec::new();
        super::highlight_stream(reader, &mut output, prepared, input, None, trace, None)
            .expect("highlight_stream succeeds");

        assert_eq!(String::from_utf8_lossy(&output), "lastwordabcd");
        let trace_text = std::fs::read_to_string(trace_file.path()).expect("read trace");
        let holdback = b"holdback"
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !trace_text.contains(&format!("FLUSH {holdback}")),
            "a holdback wait ran after the child exit was seen; trace:\n{trace_text}"
        );
    }

    // Startup detection rescans its whole sample, so running it on every read
    // made byte-paced output (keystroke echo, a serial console) cost
    // milliseconds per byte once the sample grew. Like the dynamic runtime, it
    // reruns only at a line end, a prompt-like ending, every 4 KiB of new
    // output, and once more when the sample is full.
    #[test]
    fn startup_auto_detect_reruns_at_line_ends_prompts_and_intervals() {
        use super::{
            AUTO_DETECT_BYTE_INTERVAL, AUTO_DETECT_SAMPLE_LIMIT, should_rerun_auto_detect,
        };

        assert!(!should_rerun_auto_detect(b"x", 1, 100));
        assert!(!should_rerun_auto_detect(b"show ver", 8, 100));
        assert!(!should_rerun_auto_detect(b"", 4, 100));
        assert!(should_rerun_auto_detect(b"version 17.3\n", 13, 100));
        assert!(should_rerun_auto_detect(b"\r", 1, 100));
        for prompt in [&b"Router1#"[..], b"#", b"admin@mx480> ", b"$ ", b"%"] {
            assert!(
                should_rerun_auto_detect(prompt, prompt.len(), 100),
                "{:?}",
                String::from_utf8_lossy(prompt)
            );
        }
        assert!(!should_rerun_auto_detect(
            b"x",
            AUTO_DETECT_BYTE_INTERVAL - 1,
            100
        ));
        assert!(should_rerun_auto_detect(
            b"x",
            AUTO_DETECT_BYTE_INTERVAL,
            100
        ));
        assert!(should_rerun_auto_detect(b"x", 1, AUTO_DETECT_SAMPLE_LIMIT));
    }

    // The read loop must consult `should_rerun_auto_detect` before each pass,
    // or the gate tested above saves nothing. Output that arrives a byte per
    // read gets a pass for its first read and one at each line end, and none
    // for the bytes in between. End of input adds one for an unterminated
    // tail but none after a final line end, since each pass restarts the
    // count of new bytes.
    #[test]
    fn byte_paced_output_reruns_startup_detection_only_at_line_ends() {
        use crate::cli::profile_selection::DETECTION_PASSES;

        /// Hands the stream one byte per read, as keystroke echo or a slow
        /// serial console does.
        struct BytePacedReader<'a>(&'a [u8]);
        impl std::io::Read for BytePacedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.split_first() {
                    Some((&byte, rest)) => {
                        buf[0] = byte;
                        self.0 = rest;
                        Ok(1)
                    }
                    None => Ok(0),
                }
            }
        }

        let config = tempfile::NamedTempFile::new().expect("config file");
        let detection_passes = |output: &[u8]| {
            let options = crate::cli::args::Options {
                config: Some(config.path().to_path_buf()),
                ..crate::cli::args::Options::default()
            };
            let input = super::InputSource {
                interactive: false,
                pty_fd: None,
                idle_fd: None,
                recent_input: None,
                terminal: None,
                holdback: None,
            };
            // The built-in store, so a profiles.d detection hint on this host
            // cannot end detection early and change the count.
            let session = super::HighlightSession::new(
                &options,
                crate::profiles::ProfileStore::builtin(),
                false,
                vec!["generic".to_string()],
            )
            .expect("session builds");
            let prepared = super::PreparedSession { session };
            let trace = super::IoTrace::open(None).expect("no-op trace");
            let reader = BytePacedReader(output);
            DETECTION_PASSES.with(|passes| passes.set(0));

            super::highlight_stream(reader, &mut Vec::new(), prepared, input, None, trace, None)
                .expect("highlight_stream succeeds");
            DETECTION_PASSES.with(std::cell::Cell::get)
        };

        assert_eq!(detection_passes(b"show version\nuptime"), 3);
        assert_eq!(detection_passes(b"show version\nuptime\n"), 3);
    }

    /// The most sample bytes startup detection may be handed in one run:
    /// - its budget, less one byte, by the passes before the budget is spent,
    ///   and the pass that crosses it;
    /// - after that, the passes on a sample that is not full yet: each comes
    ///   512 bytes of sample or more after the pass before it, so there are
    ///   128 at most, the last on less than 64 KiB, the one before it on 512
    ///   bytes less, and so on;
    /// - one pass on the full sample or at the end of the input.
    ///
    /// A pass is handed at most the sample one byte short of full and the
    /// chunk that came then. A chunk can be larger than a read: a control
    /// string carried over reads, 16 KiB at most, comes out with the read
    /// that ends it.
    fn startup_detection_scan_bound() -> usize {
        use super::{
            AUTO_DETECT_PROMPT_INTERVAL, AUTO_DETECT_SAMPLE_LIMIT, AUTO_DETECT_SCAN_BUDGET,
            MAX_INCOMPLETE_ESCAPE_BYTES,
        };

        let largest_pass = AUTO_DETECT_SAMPLE_LIMIT + MAX_INCOMPLETE_ESCAPE_BYTES + 8192;
        let spaced_passes: usize = (1..=AUTO_DETECT_SAMPLE_LIMIT / AUTO_DETECT_PROMPT_INTERVAL)
            .map(|pass| pass * AUTO_DETECT_PROMPT_INTERVAL)
            .sum();
        AUTO_DETECT_SCAN_BUDGET + largest_pass + spaced_passes + largest_pass
    }

    // Each pass is handed the whole sample, so output paced at one line end
    // per read cost a pass per read: 64 KiB sent a byte at a time was 65,536
    // passes over 2 GiB in total. The passes have a budget of sample bytes.
    // Below it they run as before. Once it is spent, a line end no longer asks
    // for a pass: only 4 KiB of new output or a full sample does, and a
    // prompt-like ending when 512 bytes came since the last pass.
    #[test]
    fn startup_auto_detect_scan_budget_bounds_line_end_paced_reads() {
        use super::{
            AUTO_DETECT_BYTE_INTERVAL, AUTO_DETECT_PROMPT_INTERVAL, AUTO_DETECT_SAMPLE_LIMIT,
            AUTO_DETECT_SCAN_BUDGET, auto_detect_pass_due,
        };
        assert_eq!(startup_detection_scan_bound(), 37_961_728);

        // The read loop's bookkeeping without the passes themselves: the
        // sample length at each pass when every read brings `read`, until the
        // sample is full.
        let pass_lengths = |read: &[u8]| {
            let mut lengths = Vec::new();
            let (mut sample_len, mut since_pass, mut scanned) = (0, 0, 0);
            while sample_len < AUTO_DETECT_SAMPLE_LIMIT {
                sample_len += read.len();
                since_pass += read.len();
                // The first read always gets a pass.
                if lengths.is_empty() || auto_detect_pass_due(read, since_pass, sample_len, scanned)
                {
                    since_pass = 0;
                    scanned += sample_len;
                    lengths.push(sample_len);
                }
            }
            lengths
        };

        // The costliest reads: one line end each.
        let lengths = pass_lengths(b"\n");
        let scanned: usize = lengths.iter().sum();
        assert!(
            scanned <= startup_detection_scan_bound(),
            "{} passes were handed {scanned} bytes",
            lengths.len()
        );
        // A pass per read up to the budget, then one every 4 KiB, the last of
        // them on the full sample.
        let per_read = lengths
            .iter()
            .zip(1..)
            .take_while(|&(&length, read)| length == read)
            .count();
        assert_eq!(per_read, 8192);
        assert!(per_read * (per_read - 1) / 2 < AUTO_DETECT_SCAN_BUDGET);
        assert!(per_read * (per_read + 1) / 2 >= AUTO_DETECT_SCAN_BUDGET);
        let spaced: Vec<usize> = (1..=14)
            .map(|pass| per_read + pass * AUTO_DETECT_BYTE_INTERVAL)
            .collect();
        assert_eq!(lengths[per_read..], spaced);
        assert_eq!(lengths.last(), Some(&AUTO_DETECT_SAMPLE_LIMIT));
        assert_eq!(scanned, 34_103_296);

        // The other reads that ask for a pass each time are bounded the same.
        for read in [&b"\r"[..], b"#", b"> ", b"x\n", b"\t \n", b"Router1#"] {
            let lengths = pass_lengths(read);
            let scanned: usize = lengths.iter().sum();
            assert!(
                scanned <= startup_detection_scan_bound(),
                "{:?}: {} passes were handed {scanned} bytes",
                String::from_utf8_lossy(read),
                lengths.len()
            );
            assert!(lengths.last() >= Some(&AUTO_DETECT_SAMPLE_LIMIT));
        }

        // One prompt character per read: a pass per read up to the budget,
        // then one every 512 bytes, the last of them on the full sample.
        let lengths = pass_lengths(b"#");
        let spaced: Vec<usize> = (1..=112)
            .map(|pass| per_read + pass * AUTO_DETECT_PROMPT_INTERVAL)
            .collect();
        assert_eq!(lengths[per_read..], spaced);
        assert_eq!(lengths.last(), Some(&AUTO_DETECT_SAMPLE_LIMIT));
        assert_eq!(lengths.iter().sum::<usize>(), 37_715_968);

        // With the budget spent, 4 KiB of new output or a full sample asks
        // for a pass, and a prompt-like ending when 512 bytes came since the
        // last pass. A line end alone does not.
        let spent = AUTO_DETECT_SCAN_BUDGET;
        assert!(auto_detect_pass_due(b"Router1#\r\n", 10, 100, spent - 1));
        assert!(!auto_detect_pass_due(b"Router1#\r\n", 10, 100, spent));
        assert!(!auto_detect_pass_due(
            b"\n",
            AUTO_DETECT_BYTE_INTERVAL - 1,
            100,
            spent
        ));
        assert!(auto_detect_pass_due(
            b"x",
            AUTO_DETECT_BYTE_INTERVAL,
            100,
            spent
        ));
        assert!(auto_detect_pass_due(
            b"x",
            1,
            AUTO_DETECT_SAMPLE_LIMIT,
            spent
        ));
        for prompt in [
            &b"alice@box:~$ "[..],
            b"switch#",
            b"admin@mx1> ",
            b"%",
            b"Router1#\r\n",
        ] {
            assert!(
                !auto_detect_pass_due(prompt, AUTO_DETECT_PROMPT_INTERVAL - 1, 100, spent),
                "{:?}",
                String::from_utf8_lossy(prompt)
            );
            assert!(
                auto_detect_pass_due(prompt, AUTO_DETECT_PROMPT_INTERVAL, 100, spent),
                "{:?}",
                String::from_utf8_lossy(prompt)
            );
        }
        assert!(!auto_detect_pass_due(
            b"ok\n",
            AUTO_DETECT_PROMPT_INTERVAL,
            100,
            spent
        ));
    }

    /// Hands the stream one of `reads` per read.
    struct OneReadEach<I>(I);

    impl<'a, I: Iterator<Item = &'a [u8]>> Read for OneReadEach<I> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some(read) = self.0.next() else {
                return Ok(0);
            };
            buffer[..read.len()].copy_from_slice(read);
            Ok(read.len())
        }
    }

    /// Runs `reads`, one per read, through `highlight_stream` as stdin mode
    /// does, with the profiles of `store`: startup detection on, no dynamic
    /// runtime. Returns the sample length each detection pass was handed, and
    /// each profile switch with the number of the read it came in.
    fn startup_detection_passes<'a>(
        store: crate::profiles::ProfileStore,
        reads: impl Iterator<Item = &'a [u8]>,
    ) -> (Vec<usize>, Vec<(usize, String)>) {
        use crate::cli::profile_selection::DETECTION_SAMPLE_LENGTHS;

        let config = tempfile::NamedTempFile::new().expect("config file");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..crate::cli::args::Options::default()
        };
        let input = super::InputSource {
            interactive: false,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: None,
        };
        let session =
            super::HighlightSession::new(&options, store, false, vec!["generic".to_string()])
                .expect("session builds");
        let prepared = super::PreparedSession { session };
        let trace_file = tempfile::NamedTempFile::new().expect("trace");
        let trace = super::IoTrace::open(Some(trace_file.path())).expect("trace opens");
        DETECTION_SAMPLE_LENGTHS.with(|lengths| lengths.borrow_mut().clear());

        super::highlight_stream(
            OneReadEach(reads),
            &mut Vec::new(),
            prepared,
            input,
            None,
            trace,
            None,
        )
        .expect("highlight_stream succeeds");

        let lengths = DETECTION_SAMPLE_LENGTHS.with(|lengths| lengths.borrow().clone());
        let mut read = 0;
        let mut switches = Vec::new();
        let trace_text = std::fs::read_to_string(trace_file.path()).expect("read trace");
        for line in trace_text.lines() {
            let mut fields = line.split_whitespace();
            let _time = fields.next();
            match fields.next() {
                Some("OUT") => read += 1,
                Some("PROFILE") => {
                    let names: Vec<u8> = fields
                        .map(|hex| u8::from_str_radix(hex, 16).expect("hex byte"))
                        .collect();
                    switches.push((read, String::from_utf8(names).expect("profile names")));
                }
                _ => {}
            }
        }
        (lengths, switches)
    }

    /// A store with one device profile, selected by the banner `LateOS
    /// Software`. When a pass runs does not depend on the store, and one pass
    /// over a full sample of letters costs 40 ms with the built-in profiles
    /// in a test build, where the tests that use this store make hundreds.
    fn lateos_store() -> crate::profiles::ProfileStore {
        let mut store = crate::profiles::ProfileStore::default();
        store.insert_profile("generic".to_string(), Vec::new(), Vec::new(), Vec::new());
        store.insert_profile(
            "lateos".to_string(),
            Vec::new(),
            vec!["lateos software".to_string()],
            Vec::new(),
        );
        store
    }

    // The budget must not touch an ordinary session: 64 KiB in 80-byte lines,
    // one line per read, gets a pass for every line until the sample is full,
    // 27 MB in total.
    #[test]
    fn line_paced_output_of_80_byte_lines_keeps_a_pass_for_every_line() {
        let line =
            b"the quick brown fox jumps over the lazy dog and then runs on to the line end ok\n";
        assert_eq!(line.len(), 80);

        let (lengths, switches) =
            startup_detection_passes(lateos_store(), std::iter::repeat_n(&line[..], 1000));

        let every_line: Vec<usize> = (1..=820).map(|read| read * 80).collect();
        assert_eq!(lengths, every_line);
        assert_eq!(lengths.iter().sum::<usize>(), 26_928_800);
        assert!(switches.is_empty(), "{switches:?}");
    }

    /// The banner that selects the device profile of [`lateos_store`], on a
    /// line of its own.
    const LATE_BANNER: &[u8] = b"\r\nLateOS Software\r\n";

    /// Reads that spend the scan budget on a sample of 58 KiB: 56 KiB in
    /// seven reads of `fill`, then a thousand line ends, one per read. The
    /// pass for the 579th of them spends it.
    fn reads_spending_the_scan_budget(fill: &[u8; 8192]) -> Vec<&[u8]> {
        let mut reads = vec![&fill[..]; 7];
        reads.extend(std::iter::repeat_n(&b"\n"[..], 1000));
        reads
    }

    // A device that announces itself late, after the budget is spent, is still
    // recognized: by the pass that 4 KiB of new output gets.
    #[test]
    fn banner_after_the_scan_budget_is_spent_selects_its_profile_within_4_kib() {
        use super::AUTO_DETECT_BYTE_INTERVAL;

        let mut reads = reads_spending_the_scan_budget(&[b'a'; 8192]);
        reads.push(LATE_BANNER);
        let banner_read = reads.len();
        reads.extend(std::iter::repeat_n(&b"ok\n"[..], 2000));
        let sample_len_at =
            |read: usize| -> usize { reads[..read].iter().map(|bytes| bytes.len()).sum() };

        let (lengths, switches) = startup_detection_passes(lateos_store(), reads.iter().copied());

        let scanned: usize = lengths.iter().sum();
        assert!(
            scanned <= startup_detection_scan_bound(),
            "{} passes were handed {scanned} bytes",
            lengths.len()
        );
        let [(switch_read, profiles)] = &switches[..] else {
            panic!("{switches:?}");
        };
        assert_eq!(profiles, "generic, lateos");
        assert!(
            sample_len_at(*switch_read) <= sample_len_at(banner_read) + AUTO_DETECT_BYTE_INTERVAL,
            "banner in read {banner_read}, selected in read {switch_read}"
        );
    }

    // The same when less than 4 KiB of the sample is left after the banner:
    // the pass on the full sample selects the profile, not the end of input.
    #[test]
    fn banner_after_the_scan_budget_is_spent_selects_its_profile_on_the_full_sample() {
        use super::AUTO_DETECT_SAMPLE_LIMIT;

        let mut reads = reads_spending_the_scan_budget(&[b'a'; 8192]);
        // 4 KiB of new output: the last spaced pass before the banner.
        reads.push(&[b'a'; 4096]);
        reads.push(LATE_BANNER);
        reads.extend([&[b'a'; 1000][..]; 4]);
        let full_read = reads.len();
        reads.extend(std::iter::repeat_n(&b"ok\n"[..], 50));
        let sample_len_at =
            |read: usize| -> usize { reads[..read].iter().map(|bytes| bytes.len()).sum() };
        assert!(sample_len_at(full_read - 1) < AUTO_DETECT_SAMPLE_LIMIT);
        assert!(sample_len_at(full_read) >= AUTO_DETECT_SAMPLE_LIMIT);

        let (lengths, switches) = startup_detection_passes(lateos_store(), reads.iter().copied());

        let scanned: usize = lengths.iter().sum();
        assert!(
            scanned <= startup_detection_scan_bound(),
            "{} passes were handed {scanned} bytes",
            lengths.len()
        );
        let [(switch_read, profiles)] = &switches[..] else {
            panic!("{switches:?}");
        };
        assert_eq!(profiles, "generic, lateos");
        assert!(
            *switch_read <= full_read,
            "sample full in read {full_read}, selected in read {switch_read}"
        );
    }

    // The first read's pass is handed its bytes like any other, so they count
    // toward the budget: after a first read of 8 KiB, one line end per read
    // spends it with the pass on 11,585 bytes. Left out, they would buy one
    // pass more.
    #[test]
    fn first_read_counts_toward_the_scan_budget() {
        use super::AUTO_DETECT_SCAN_BUDGET;

        let mut reads = vec![&[b'a'; 8192][..]];
        reads.extend(std::iter::repeat_n(&b"\n"[..], 3400));

        let (lengths, _switches) = startup_detection_passes(lateos_store(), reads.iter().copied());

        // The first read, a pass per line end until the budget is spent, and
        // the end of the input.
        let mut expected: Vec<usize> = (8192..=11_585).collect();
        expected.push(8192 + 3400);
        assert_eq!(lengths, expected);
        let line_end_passes: usize = (8193..=11_585).sum();
        assert!(line_end_passes < AUTO_DETECT_SCAN_BUDGET);
        assert!(8192 + line_end_passes >= AUTO_DETECT_SCAN_BUDGET);
    }

    /// A session with the built-in profiles whose first sign of its host is
    /// the prompt in the first read of `login`, shown after the scan budget
    /// is spent and a screen of short lines. Returns the number of the read
    /// that holds the prompt and each profile switch with the number of its
    /// read.
    fn prompt_after_the_scan_budget_is_spent(
        login: &[&'static [u8]],
    ) -> (usize, Vec<(usize, String)>) {
        use super::{
            AUTO_DETECT_BYTE_INTERVAL, AUTO_DETECT_PROMPT_INTERVAL, AUTO_DETECT_SCAN_BUDGET,
        };

        // Color changes: detection takes them out before it searches, so a
        // pass with the built-in profiles costs 3 ms in a test build, where
        // one over as many letters costs 35 ms.
        let fill: [u8; 8192] = std::array::from_fn(|at| b"\x1b[0m"[at % 4]);
        let mut reads = reads_spending_the_scan_budget(&fill);
        reads.extend(std::iter::repeat_n(&b"eth0 rx 1024 tx 512\n"[..], 40));
        let prompt_read = reads.len() + 1;
        reads.extend(login);
        reads.extend(std::iter::repeat_n(&b"some line of text here\r\n"[..], 400));
        let sample_len_at =
            |read: usize| -> usize { reads[..read].iter().map(|bytes| bytes.len()).sum() };

        let (lengths, switches) = startup_detection_passes(
            crate::profiles::ProfileStore::builtin(),
            reads.iter().copied(),
        );

        // The passes before the prompt spent the budget, and the prompt came
        // 512 bytes or more after the last of them, and less than the 4 KiB
        // that get a pass anyway.
        let before_prompt: Vec<usize> = lengths
            .iter()
            .copied()
            .take_while(|&length| length < sample_len_at(prompt_read))
            .collect();
        assert!(before_prompt.iter().sum::<usize>() >= AUTO_DETECT_SCAN_BUDGET);
        let since_pass = sample_len_at(prompt_read) - before_prompt.last().expect("a pass");
        assert!(
            (AUTO_DETECT_PROMPT_INTERVAL..AUTO_DETECT_BYTE_INTERVAL).contains(&since_pass),
            "{since_pass}"
        );
        (prompt_read, switches)
    }

    // A Unix host that shows no distribution name is known by its shell
    // prompt alone, and only while the prompt ends its line: once a command
    // is typed after it, no later pass finds it. So a prompt-like ending
    // still asks for a pass when the budget is spent, and the host is
    // recognized at its prompt as before.
    #[test]
    fn unix_prompt_after_the_scan_budget_is_spent_selects_its_profile_at_the_prompt() {
        let (prompt_read, switches) = prompt_after_the_scan_budget_is_spent(&[
            b"\r\nalice@box:~$ ",
            b"ls\r\n",
            b"notes.txt  todo.txt\r\n",
            b"alice@box:~$ ",
            b"cat notes.txt\r\n",
        ]);

        assert_eq!(switches, [(prompt_read, "generic, linux-unix".to_string())]);
    }

    // The same for a device known by its prompt.
    #[test]
    fn cisco_prompt_after_the_scan_budget_is_spent_selects_its_profile_at_the_prompt() {
        let (prompt_read, switches) = prompt_after_the_scan_budget_is_spent(&[
            b"\r\nswitch#",
            b"show clock\r\n",
            b"12:00:00.000 UTC Mon Dec 21 2026\r\nswitch#",
        ]);

        assert_eq!(switches, [(prompt_read, "generic, cisco".to_string())]);
    }

    /// Hands the stream one of `reads` per read. Before the read whose
    /// number, counted from 1, an entry of `typed` names, the input read
    /// of that entry reaches the channel of typed keys.
    struct KeysThenRead<'a> {
        reads: std::iter::Enumerate<std::slice::Iter<'a, &'a [u8]>>,
        typed: &'a [(usize, &'a [u8])],
        keys: std::sync::mpsc::Sender<Vec<u8>>,
    }

    impl Read for KeysThenRead<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some((index, read)) = self.reads.next() else {
                return Ok(0);
            };
            for (before, input) in self.typed {
                if *before == index + 1 {
                    self.keys.send(input.to_vec()).expect("keys");
                }
            }
            buffer[..read.len()].copy_from_slice(read);
            Ok(read.len())
        }
    }

    /// What a wrapped command on a terminal makes the stream write for
    /// `reads` and the input reads of `typed`, with the profiles of `store`,
    /// and each profile switch with the number of the read it came in. The
    /// stream is given the channel of typed keys, as the command line gives
    /// it for a wrapped command, so the profiles follow the session.
    fn wrapped_session_writes(
        store: crate::profiles::ProfileStore,
        reads: &[&[u8]],
        typed: &[(usize, &[u8])],
    ) -> (Vec<u8>, Vec<(usize, String)>) {
        session_writes(store, reads, typed, true)
    }

    /// The same; without `follows`, as with `--no-dynamic-profile`: the
    /// profiles do not follow the session.
    fn session_writes(
        store: crate::profiles::ProfileStore,
        reads: &[&[u8]],
        typed: &[(usize, &[u8])],
        follows: bool,
    ) -> (Vec<u8>, Vec<(usize, String)>) {
        let config = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(config.path(), "rules: []\n").expect("empty overlay writes");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            force_rgb: true,
            no_dynamic_profile: !follows,
            ..Default::default()
        };
        let profile_names =
            crate::cli::profile_selection::select_profile_names_with_store(&options, &store, b"")
                .expect("profiles select");
        let session = super::HighlightSession::new(&options, store, true, profile_names)
            .expect("session builds");
        let input = super::InputSource {
            interactive: true,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: None,
            holdback: Some(std::sync::Arc::new(|| false)),
        };
        let trace_file = tempfile::NamedTempFile::new().expect("trace");
        let trace = super::IoTrace::open(Some(trace_file.path())).expect("trace opens");
        let (keys, typed_rx) = std::sync::mpsc::channel();
        let mut output = Vec::new();
        super::highlight_stream(
            KeysThenRead {
                reads: reads.iter().enumerate(),
                typed,
                keys,
            },
            &mut output,
            super::PreparedSession { session },
            input,
            None,
            trace,
            Some(typed_rx),
        )
        .expect("highlight_stream succeeds");

        let mut read = 0;
        let mut switches = Vec::new();
        let trace_text = std::fs::read_to_string(trace_file.path()).expect("read trace");
        for line in trace_text.lines() {
            let mut fields = line.split_whitespace();
            let _time = fields.next();
            match fields.next() {
                Some("OUT") => read += 1,
                Some("PROFILE") => {
                    let names: Vec<u8> = fields
                        .map(|hex| u8::from_str_radix(hex, 16).expect("hex byte"))
                        .collect();
                    switches.push((read, String::from_utf8(names).expect("profile names")));
                }
                _ => {}
            }
        }
        (output, switches)
    }

    /// The same with the built-in profiles and no typed key.
    fn first_output_writes(reads: &[&[u8]]) -> (Vec<u8>, Vec<(usize, String)>) {
        wrapped_session_writes(crate::profiles::ProfileStore::builtin(), reads, &[])
    }

    /// The first output of `bash --norc --noprofile -i` with `PS1='router# '`
    /// on macOS: readline's meta-key mode and the prompt, two writes.
    const FIRST_PROMPT: &[u8] = b"\x1b[?1034hrouter# ";
    const FIRST_PROMPT_COLORED: &str = "\x1b[?1034h\x1b[38;2;255;255;255mrouter# \x1b[39m";

    // A wrapped shell's first output is drawn the same whether its two
    // writes come in one read or in two.
    #[test]
    fn the_first_prompt_of_a_wrapped_shell_is_drawn_the_same_however_its_reads_are_cut() {
        let one = first_output_writes(&[FIRST_PROMPT]);
        let two = first_output_writes(&[&FIRST_PROMPT[..8], &FIRST_PROMPT[8..]]);

        assert_eq!(String::from_utf8_lossy(&one.0), FIRST_PROMPT_COLORED);
        assert_eq!(
            String::from_utf8_lossy(&two.0),
            FIRST_PROMPT_COLORED,
            "profile switches by read: {:?}",
            two.1
        );
    }

    // The default prompt of a root bash is the local shell's: it selects
    // no vendor and is drawn as it came, whichever read it comes in.
    #[test]
    fn the_default_prompt_of_a_root_bash_selects_no_vendor() {
        for prompt in [&b"sh-3.2# "[..], b"bash-5.2# "] {
            let stream = [&b"\x1b[?1034h"[..], prompt].concat();
            let one = first_output_writes(&[&stream]);
            let two = first_output_writes(&[&stream[..8], &stream[8..]]);

            for (output, switches) in [one, two] {
                assert_eq!(
                    String::from_utf8_lossy(&output),
                    String::from_utf8_lossy(&stream)
                );
                assert_eq!(switches, []);
            }
        }
    }

    /// What `output` shows. A space is the same on the screen inside a
    /// color and after it, and which of the two is written depends on
    /// where a read ends.
    fn shown(output: &[u8]) -> String {
        String::from_utf8_lossy(output).replace(" \x1b[39m", "\x1b[39m ")
    }

    // The same for every place a read can end, and for one byte per read.
    #[test]
    fn the_first_prompt_of_a_wrapped_shell_has_the_same_colors_wherever_a_read_ends() {
        for stream in [FIRST_PROMPT, b"hello\r\nrouter# "] {
            let one = shown(&first_output_writes(&[stream]).0);
            assert!(one.contains("\x1b[38;2;255;255;255mrouter#"), "{one:?}");
            for cut in 1..stream.len() {
                let two = first_output_writes(&[&stream[..cut], &stream[cut..]]);
                assert_eq!(shown(&two.0), one, "a read ends after byte {cut}");
            }
            let bytes: Vec<&[u8]> = stream.chunks(1).collect();
            assert_eq!(
                shown(&first_output_writes(&bytes).0),
                one,
                "one byte per read"
            );
        }
    }

    // A line of text in a read of its own does not end the start: the prompt
    // in the next read is still found at first sight.
    #[test]
    fn a_line_before_the_first_prompt_in_its_own_read_does_not_end_the_start() {
        let one = first_output_writes(&[b"hello\r\nrouter# "]);
        let two = first_output_writes(&[b"hello\r\n", b"router# "]);

        assert_eq!(one.1, [(1, "generic, cisco".to_string())]);
        assert_eq!(two.1, [(2, "generic, cisco".to_string())]);
        assert_eq!(
            String::from_utf8_lossy(&two.0),
            String::from_utf8_lossy(&one.0)
        );
    }

    /// The built-in profiles and a user profile that has a `detection` hint
    /// and nothing else to be found by.
    fn store_with_a_hint_only_profile() -> crate::profiles::ProfileStore {
        let mut store = crate::profiles::ProfileStore::builtin();
        store
            .try_insert_user_profile(
                "custom-router".to_string(),
                vec!["generic".to_string()],
                vec!["customos".to_string()],
                Vec::new(),
            )
            .expect("metadata within limits");
        store
    }

    // Where the profiles follow the session, a weak `detection` hint in a
    // read after the first selects nothing, with or without a typed key, as
    // before the start went on over later reads.
    #[test]
    fn a_hint_in_a_later_read_selects_nothing_where_the_profiles_follow_the_session() {
        let lines: [&[u8]; 2] = [b"welcome\r\n", b"CustomOS 1.0\r\n"];
        // The last line has no end: the pass at the end of input sees it.
        let cut_short: [&[u8]; 2] = [b"welcome\r\n", b"CustomOS 1.0"];

        for reads in [lines, cut_short] {
            let (_, switches) =
                wrapped_session_writes(store_with_a_hint_only_profile(), &reads, &[]);
            assert_eq!(switches, []);
            let (_, switches) =
                wrapped_session_writes(store_with_a_hint_only_profile(), &reads, &[(2, b"x")]);
            assert_eq!(switches, []);
        }
        // A hint word of a built-in profile is no different.
        let (_, switches) = first_output_writes(&[b"welcome\r\n", b"ios\r\n"]);
        assert_eq!(switches, []);
    }

    // In the first read a hint selects, as it did.
    #[test]
    fn a_hint_in_the_first_read_selects_where_the_profiles_follow_the_session() {
        let (_, switches) = wrapped_session_writes(
            store_with_a_hint_only_profile(),
            &[b"CustomOS 1.0\r\n", b"welcome\r\n"],
            &[],
        );

        assert_eq!(switches, [(1, "generic, custom-router".to_string())]);
    }

    // Where the profiles do not follow the session, a hint in a later read
    // selects, as it did: in a pass over the reads and at the end of input.
    #[test]
    fn a_hint_in_a_later_read_selects_where_the_profiles_do_not_follow_the_session() {
        for reads in [
            [&b"welcome\r\n"[..], b"CustomOS 1.0\r\n"],
            [&b"welcome\r\n"[..], b"CustomOS 1.0"],
        ] {
            let (_, switches) =
                session_writes(store_with_a_hint_only_profile(), &reads, &[], false);
            assert_eq!(switches, [(2, "generic, custom-router".to_string())]);
        }
    }

    /// `zsh -f` with PS1='user@host %1~ %# ' in a directory named `ios`, as
    /// it writes it: its mark for a line without an end, the prompt, a mode.
    fn local_prompt_with_a_hint_word() -> [Vec<u8>; 3] {
        [
            [
                &b"\x1b[1m\x1b[7m%\x1b[27m\x1b[1m\x1b[0m"[..],
                &[b' '; 99],
                b"\r \r",
            ]
            .concat(),
            b"\r\x1b[0m\x1b[27m\x1b[24m\x1b[Juser@host ios % ".to_vec(),
            b"\x1b[K\x1b[?2004h".to_vec(),
        ]
    }

    /// What the stream writes, and each profile switch, for that shell when
    /// its prompt comes after the first read, a device reached from it
    /// behind a wrapper (a single Fortinet prompt and no banner) and the
    /// way back to the shell.
    fn session_from_a_local_prompt_with_a_hint_word() -> (Vec<u8>, Vec<(usize, String)>) {
        let [mark, prompt, mode] = local_prompt_with_a_hint_word();
        let reads: [&[u8]; 11] = [
            &mark,
            &prompt,
            &mode,
            b"fw\r\n",
            b"FW-EDGE # ",
            b"show version\r\nport1 is up 192.0.2.1\r\nFW-EDGE # ",
            b"\r\nFW-EDGE # ",
            b"exit\r\nConnection to fw closed.\r\n",
            &mark,
            &prompt,
            &mode,
        ];
        let typed: [(usize, &[u8]); 4] = [
            (4, b"fw\r"),
            (6, b"show version\r"),
            (7, b"\r"),
            (8, b"exit\r"),
        ];
        wrapped_session_writes(crate::profiles::ProfileStore::builtin(), &reads, &typed)
    }

    // A hint word in the local shell's own prompt gives the session no
    // vendor to start from: the shell is taken for the local shell its
    // prompt has the shape of, and a device behind a wrapper is still found
    // from there. Before the start went on over later reads the session had
    // `generic` where it now has `generic, linux-unix`: nothing was selected
    // at the prompt, and the way back went to `generic`.
    #[test]
    fn a_hint_word_in_the_local_prompt_in_a_later_read_selects_no_vendor() {
        let (_, switches) = session_from_a_local_prompt_with_a_hint_word();

        assert_eq!(
            switches,
            [
                (2, "generic, linux-unix".to_string()),
                (5, "generic, fortinet".to_string()),
                (8, "generic, linux-unix".to_string()),
            ]
        );
    }

    // That session is drawn as it was before: the shell's own lines plain,
    // the device's lines in the colors of Fortinet.
    #[test]
    fn a_hint_word_in_the_local_prompt_in_a_later_read_leaves_the_session_drawn_as_it_was() {
        let (output, _) = session_from_a_local_prompt_with_a_hint_word();
        let shell = String::from_utf8(local_prompt_with_a_hint_word().concat()).expect("text");

        assert_eq!(
            String::from_utf8_lossy(&output),
            [
                shell.as_str(),
                "fw\r\n",
                "\x1b[38;2;255;255;255mFW-EDGE # \x1b[39mshow version\r\n",
                "\x1b[38;2;0;153;255mport1 \x1b[39mis \x1b[38;2;0;255;0mup ",
                "\x1b[38;2;0;255;255m192.0.2.1\r\n",
                "\x1b[38;2;255;255;255mFW-EDGE # \x1b[39m\r\n",
                "\x1b[38;2;255;255;255mFW-EDGE # \x1b[39mexit\r\n",
                "Connection to fw closed.\r\n",
                shell.as_str(),
            ]
            .concat()
        );
    }

    // A strong signal in a later read before any key selects its vendor at
    // first sight, and the vendor is the baseline: the line that closes a
    // connection takes nothing away.
    #[test]
    fn a_strong_signal_in_a_later_read_before_any_key_selects_the_baseline() {
        let (_, switches) = wrapped_session_writes(
            crate::profiles::ProfileStore::builtin(),
            &[
                b"\x1b[?1034h",
                b"Cisco Nexus Operating System (NX-OS) Software\r\n",
                b"sw1# ",
                b"exit\r\nConnection to sw1 closed.\r\n$ ",
            ],
            &[(4, b"exit\r")],
        );

        assert_eq!(switches, [(2, "generic, cisco".to_string())]);
    }

    // The start ends with the first profile found, whichever rule finds
    // it. A line that selects the local shell, in the first read or in a
    // later one, decides before a device prompt that follows it.
    #[test]
    fn a_profile_found_before_the_prompt_ends_the_start() {
        let line: &[u8] = b"To run a command as administrator, use sudo.\r\n";

        let first = first_output_writes(&[line, b"router# "]);
        let later = first_output_writes(&[b"\x1b[?1034h", line, b"router# "]);

        assert_eq!(first.1, [(1, "generic, linux-unix".to_string())]);
        assert_eq!(later.1, [(2, "generic, linux-unix".to_string())]);
        assert!(first.0.ends_with(b"router# "));
        assert!(later.0.ends_with(b"router# "));
    }

    // After the first prompt the session goes on the same, whichever read
    // the prompt came in: the profile found at the start is the baseline,
    // so the line that closes a connection does not take it away.
    #[test]
    fn a_session_goes_on_the_same_after_a_first_prompt_in_its_own_read() {
        for prompt in [&b"router# "[..], b"FW-EDGE # "] {
            let first = [&b"\x1b[?1034h"[..], prompt].concat();
            let second_prompt = [&b"12:00 UTC\r\n"[..], prompt].concat();
            let rest: [&[u8]; 6] = [
                b"show clock\r\n",
                &second_prompt,
                b"exit\r\n",
                b"Connection to sw1 closed.\r\n",
                b"Gi0/1 is up\r\n",
                b"$ ",
            ];
            let one_read: Vec<&[u8]> = [&first[..]].into_iter().chain(rest).collect();
            let two_reads: Vec<&[u8]> =
                [&first[..8], &first[8..]].into_iter().chain(rest).collect();

            let one = wrapped_session_writes(
                crate::profiles::ProfileStore::builtin(),
                &one_read,
                &[(2, b"show clock\r"), (4, b"exit\r")],
            );
            let two = wrapped_session_writes(
                crate::profiles::ProfileStore::builtin(),
                &two_reads,
                &[(3, b"show clock\r"), (5, b"exit\r")],
            );

            let names = |switches: &[(usize, String)]| -> Vec<String> {
                switches.iter().map(|(_, names)| names.clone()).collect()
            };
            assert_eq!(names(&one.1).len(), 1, "{:?}", one.1);
            assert_eq!(names(&two.1), names(&one.1));
            assert_eq!(
                String::from_utf8_lossy(&two.0),
                String::from_utf8_lossy(&one.0)
            );
        }
    }

    // What a terminal answers a program, and its focus changes, come the
    // way typed keys come. They do not end the start.
    #[test]
    fn a_report_of_the_terminal_before_the_first_prompt_does_not_end_the_start() {
        let reports: [(&str, &[u8]); 6] = [
            ("cursor position", b"\x1b[24;1R"),
            ("device attributes", b"\x1b[?62;22c"),
            ("background color, ST", b"\x1b]11;rgb:0000/0000/0000\x1b\\"),
            ("background color, BEL", b"\x1b]11;rgb:0000/0000/0000\x07"),
            ("focus in", b"\x1b[I"),
            ("focus out", b"\x1b[O"),
        ];
        for (name, report) in reports {
            let (output, switches) = wrapped_session_writes(
                crate::profiles::ProfileStore::builtin(),
                &[&FIRST_PROMPT[..8], &FIRST_PROMPT[8..]],
                &[(2, report)],
            );
            assert_eq!(switches, [(2, "generic, cisco".to_string())], "{name}");
            assert_eq!(
                String::from_utf8_lossy(&output),
                FIRST_PROMPT_COLORED,
                "{name}"
            );
        }
    }

    // A typed key ends the start: what comes after it is judged by the
    // session rule, which wants a prompt like this one twice, as before.
    #[test]
    fn a_key_typed_before_the_first_prompt_leaves_the_prompt_to_the_session_rule() {
        let plain = |reads: &[&[u8]], typed: &[(usize, &[u8])], case: &str| {
            let (output, switches) =
                wrapped_session_writes(crate::profiles::ProfileStore::builtin(), reads, typed);
            assert_eq!(switches, [], "{case}");
            // A colored prompt ends in the bytes that end its color.
            assert!(output.ends_with(b"router# "), "{case}");
        };
        let two: [&[u8]; 2] = [&FIRST_PROMPT[..8], &FIRST_PROMPT[8..]];
        plain(&two, &[(1, b"x")], "a key before the first output");
        plain(&two, &[(2, b"x")], "a key before the prompt");
        plain(&two, &[(2, b"\x1b[A")], "an arrow key before the prompt");
        plain(
            &two,
            &[(2, b"\x1b[24;1Rx")],
            "a report and a key in one input read",
        );
        plain(
            &[b"Password: ", b"\r\n", b"router# "],
            &[(2, b"secret\r")],
            "a password",
        );

        // The first read is judged at first sight, key or not, as before.
        let (output, switches) = wrapped_session_writes(
            crate::profiles::ProfileStore::builtin(),
            &[FIRST_PROMPT],
            &[(1, b"x")],
        );
        assert_eq!(switches, [(1, "generic, cisco".to_string())]);
        assert_eq!(String::from_utf8_lossy(&output), FIRST_PROMPT_COLORED);
    }

    // A profile that the session rule selects in the first read ends the
    // start. The prompt has a line feed inside a color control: the session
    // rule is handed the read without the control and sees a Fortinet
    // prompt, startup detection keeps the line feed and sees none. The
    // later passes of startup detection do not take the profile away; the
    // line that closes the connection does.
    #[test]
    fn a_profile_the_session_rule_selects_in_the_first_read_ends_the_start() {
        let (_, switches) = first_output_writes(&[
            b"FW-EDGE\x1b[1\nm # ",
            b"aaa\r\n",
            b"bbb\r\n",
            b"Gi0/1 is up\r\n",
            b"exit\r\nConnection to fw closed.\r\n",
            b"$ ",
        ]);

        assert_eq!(
            switches,
            [
                (1, "generic, fortinet".to_string()),
                (5, "generic".to_string())
            ]
        );
    }

    // A profile that the session rule selects first ends the start as
    // well: startup detection, which passes over the same output later,
    // does not add to it.
    #[test]
    fn a_profile_the_session_rule_selects_first_ends_the_start() {
        // No line ends, so each rule looks every 4096 bytes: the session
        // rule from the first byte, startup detection from the end of the
        // first read, which it has already searched.
        let filler = vec![b'x'; 3000];
        let banner = [&b" JUNOS 22.4R3 "[..], &[b'x'; 1200]].concat();
        let (_, switches) = wrapped_session_writes(
            crate::profiles::ProfileStore::builtin(),
            &[&filler, &banner, b"\r\nsw1# "],
            &[],
        );

        assert_eq!(switches, [(2, "generic, juniper".to_string())]);
    }

    // What ends the start of a session is any input read but one that
    // holds only whole reports of the terminal.
    #[test]
    fn only_whole_reports_of_the_terminal_are_not_typed_keys() {
        let reports: [(&str, &[u8]); 14] = [
            ("cursor position", b"\x1b[24;1R"),
            ("cursor position with the page", b"\x1b[?24;1;1R"),
            ("device attributes", b"\x1b[?62;22c"),
            ("secondary device attributes", b"\x1b[>0;276;0c"),
            ("status", b"\x1b[0n"),
            ("a mode", b"\x1b[?2026;2$y"),
            ("keyboard flags", b"\x1b[?1u"),
            ("window size", b"\x1b[8;24;80t"),
            ("background color, ST", b"\x1b]11;rgb:0000/0000/0000\x1b\\"),
            ("foreground color, BEL", b"\x1b]10;rgb:ffff/ffff/ffff\x07"),
            ("a capability", b"\x1bP1+r544e=787465726d\x1b\\"),
            ("focus in", b"\x1b[I"),
            ("focus out", b"\x1b[O"),
            ("two reports in one read", b"\x1b[I\x1b[24;1R"),
        ];
        for (name, report) in reports {
            assert!(super::holds_only_terminal_reports(report), "{name}");
        }

        let typed: [(&str, &[u8]); 19] = [
            ("a letter", b"x"),
            ("Enter", b"\r"),
            ("Ctrl-C", b"\x03"),
            ("Escape", b"\x1b"),
            ("Alt and a letter", b"\x1bx"),
            ("an arrow", b"\x1b[A"),
            ("an arrow in application mode", b"\x1bOA"),
            ("Delete", b"\x1b[3~"),
            ("Ctrl and an arrow", b"\x1b[1;5C"),
            ("F1 with Shift", b"\x1b[1;2P"),
            ("F3 in the older form of the keyboard protocol", b"\x1b[R"),
            ("Tab of the keypad with Ctrl", b"\x1b[1;5I"),
            ("a key in the keyboard protocol", b"\x1b[97u"),
            ("a paste", b"\x1b[200~ls\x1b[201~"),
            ("a mouse click", b"\x1b[<0;10;5M"),
            ("a report a read cut", b"\x1b[24;1"),
            ("a color answer a read cut", b"\x1b]11;rgb:0000"),
            ("a report, then a key", b"\x1b[24;1Rx"),
            ("a key, then a report", b"x\x1b[I"),
        ];
        for (name, input) in typed {
            assert!(!super::holds_only_terminal_reports(input), "{name}");
        }
    }
}

/// The read loop and the local command watch: the per-read foreground
/// sample, the waiting-prompt holdback, a key typed during it, and handoffs
/// in one read or split across reads. A real PTY carries the output, so the
/// holdback waits on a real descriptor; a scripted probe stands in for the
/// terminal's jobs.
#[cfg(test)]
mod watch_stream_tests {
    use std::collections::VecDeque;
    use std::io::Read;
    use std::sync::{Arc, Mutex, mpsc};

    use crate::profile_runtime::{Foreground, GroupState, TerminalProbe};

    #[derive(Default)]
    struct Probe {
        state: Mutex<(Foreground, bool)>,
        calls: std::sync::atomic::AtomicUsize,
        /// A job of the shell runs: the child listing finds it.
        job: std::sync::atomic::AtomicBool,
        listings: std::sync::atomic::AtomicUsize,
    }

    impl TerminalProbe for Probe {
        fn foreground(&self) -> Foreground {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.state.lock().expect("probe").0
        }

        fn group_state(&self, _group: i32) -> GroupState {
            if self.state.lock().expect("probe").1 {
                GroupState::Gone
            } else {
                GroupState::Live
            }
        }

        fn program_unchanged(&self) -> bool {
            true
        }

        fn shell_alone(&self) -> bool {
            self.listings
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            !self.job.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[derive(Clone)]
    enum Step {
        /// One read: the bytes the program wrote to its terminal.
        Out(&'static [u8]),
        /// Keys the user types; the read loop takes them with the next read.
        Keys(&'static [u8]),
        /// Who owns the terminal from now on, and whether the job is gone.
        Owner(Foreground, bool),
        /// The terminal stays quiet for the holdback: a holdback the read
        /// loop waits out ends here. Any other step comes before it ends.
        Quiet,
        /// Records how many times the terminal's owner was asked so far.
        Mark,
        /// Whether a job of the shell runs from now on.
        Job(bool),
        /// Records how many child listings were made so far.
        Listings,
    }

    /// The steps not yet taken, applied as the read loop reaches them: in
    /// its reads and in its holdback waits, on its own thread.
    struct Script {
        steps: VecDeque<Step>,
        probe: Arc<Probe>,
        keys: mpsc::Sender<Vec<u8>>,
        marks: Vec<usize>,
        listings: Vec<usize>,
    }

    impl Script {
        /// Takes the steps up to the next read or quiet holdback.
        fn advance(&mut self) {
            while let Some(step) = self.steps.front().cloned() {
                match step {
                    Step::Out(_) | Step::Quiet => return,
                    Step::Keys(bytes) => self.keys.send(bytes.to_vec()).expect("keys"),
                    Step::Owner(foreground, gone) => {
                        *self.probe.state.lock().expect("probe") = (foreground, gone);
                    }
                    Step::Mark => self
                        .marks
                        .push(self.probe.calls.load(std::sync::atomic::Ordering::Relaxed)),
                    Step::Job(running) => self
                        .probe
                        .job
                        .store(running, std::sync::atomic::Ordering::Relaxed),
                    Step::Listings => self.listings.push(
                        self.probe
                            .listings
                            .load(std::sync::atomic::Ordering::Relaxed),
                    ),
                }
                self.steps.pop_front();
            }
        }

        /// The holdback wait: quiet only where the script says so.
        fn quiet(&mut self) -> bool {
            self.advance();
            let quiet = matches!(self.steps.front(), Some(Step::Quiet));
            if quiet {
                self.steps.pop_front();
            }
            quiet
        }
    }

    /// Each read returns the next `Step::Out`; the end of the script ends
    /// the stream. A quiet time the loop is not waiting on passes while it
    /// reads.
    struct ScriptReader(Arc<Mutex<Script>>);

    impl Read for ScriptReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut script = self.0.lock().expect("script");
            loop {
                script.advance();
                match script.steps.pop_front() {
                    Some(Step::Out(bytes)) => {
                        assert!(bytes.len() <= buf.len(), "one step is one read");
                        buf[..bytes.len()].copy_from_slice(bytes);
                        return Ok(bytes.len());
                    }
                    Some(Step::Quiet) => {}
                    None => return Ok(0),
                    Some(_) => unreachable!("advance takes every other step"),
                }
            }
        }
    }

    /// Runs the steps and returns the trace in order: each output read and
    /// each profile switch.
    fn run(steps: &[Step]) -> Vec<(String, String)> {
        run_counting(steps).0
    }

    /// The same, with how many times the terminal's owner was asked.
    fn run_counting(steps: &[Step]) -> (Vec<(String, String)>, usize) {
        let (trace, calls, _) = run_marked(steps);
        (trace, calls)
    }

    /// The same, with the count at each `Step::Mark`. Every read and every
    /// holdback is one the steps name, so nothing depends on how fast a
    /// thread runs.
    fn run_marked(steps: &[Step]) -> (Vec<(String, String)>, usize, Vec<usize>) {
        let ran = run_all(steps);
        (ran.trace, ran.calls, ran.marks)
    }

    /// What a run gives back: the trace, the count of owner samples, and
    /// the counts at each `Step::Mark` and each `Step::Listings`.
    struct Ran {
        trace: Vec<(String, String)>,
        calls: usize,
        marks: Vec<usize>,
        listings: Vec<usize>,
    }

    fn run_all(steps: &[Step]) -> Ran {
        let probe = Arc::new(Probe::default());
        *probe.state.lock().expect("probe") = (Foreground::Shell, true);
        let (keys, keys_rx) = mpsc::channel();
        let script = Arc::new(Mutex::new(Script {
            steps: steps.iter().cloned().collect(),
            probe: Arc::clone(&probe),
            keys,
            marks: Vec::new(),
            listings: Vec::new(),
        }));

        let mut config = tempfile::NamedTempFile::new().expect("temp config");
        std::io::Write::write_all(&mut config, b"rules: []\n").expect("write temp config");
        let options = crate::cli::args::Options {
            config: Some(config.path().to_path_buf()),
            ..Default::default()
        };
        let session = super::HighlightSession::new(
            &options,
            crate::profiles::ProfileStore::builtin(),
            true,
            vec!["generic".to_string()],
        )
        .expect("session builds");
        let trace_file = tempfile::NamedTempFile::new().expect("trace");
        let trace = super::IoTrace::open(Some(trace_file.path())).expect("trace opens");
        let holdback = Arc::clone(&script);
        let input = super::InputSource {
            interactive: true,
            pty_fd: None,
            idle_fd: None,
            recent_input: None,
            terminal: Some(Arc::clone(&probe) as Arc<dyn TerminalProbe + Send + Sync>),
            holdback: Some(Arc::new(move || holdback.lock().expect("script").quiet())),
        };
        let mut output = Vec::new();
        super::highlight_stream(
            ScriptReader(Arc::clone(&script)),
            &mut output,
            super::PreparedSession { session },
            input,
            None,
            trace,
            Some(keys_rx),
        )
        .expect("stream runs");

        let marks = std::mem::take(&mut script.lock().expect("script").marks);
        let listings = std::mem::take(&mut script.lock().expect("script").listings);
        let calls = probe.calls.load(std::sync::atomic::Ordering::Relaxed);
        let trace = std::fs::read_to_string(trace_file.path())
            .expect("read trace")
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let _time = fields.next()?;
                let kind = fields.next()?.to_string();
                let bytes: Vec<u8> = fields
                    .map(|hex| u8::from_str_radix(hex, 16).unwrap_or(b'?'))
                    .collect();
                matches!(kind.as_str(), "OUT" | "PROFILE")
                    .then(|| (kind, String::from_utf8_lossy(&bytes).into_owned()))
            })
            .collect();
        Ran {
            trace,
            calls,
            marks,
            listings,
        }
    }

    const PROMPT: &[u8] = b"laptop% ";
    const LOG: &[u8] = b"Router#show clock\r\n12:00 UTC\r\nRouter#show version\r\nVersion 1\r\n";

    /// `cat long.log` typed at the prompt, its job printing a Cisco log.
    fn command_switching_to_cisco() -> Vec<Step> {
        vec![
            Step::Out(PROMPT),
            Step::Keys(b"cat long.log\r"),
            Step::Out(b"cat long.log\r\n"),
            Step::Owner(Foreground::Group(4242), false),
            Step::Out(LOG),
            Step::Out(LOG),
            Step::Out(LOG),
        ]
    }

    fn profiles(trace: &[(String, String)]) -> Vec<&str> {
        trace
            .iter()
            .filter(|(kind, _)| kind == "PROFILE")
            .map(|(_, text)| text.as_str())
            .collect()
    }

    /// The index of the first record matching, or `usize::MAX`.
    fn position(trace: &[(String, String)], kind: &str, text: &str) -> usize {
        trace
            .iter()
            .position(|(k, t)| k == kind && t.contains(text))
            .unwrap_or(usize::MAX)
    }

    #[test]
    fn the_prompt_quiet_for_the_holdback_ends_the_command_s_colors() {
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"\r\nlaptop% "),
            Step::Quiet,
            Step::Keys(b"p"),
            Step::Out(b"p"),
        ]);
        let trace = run(&steps);
        assert_eq!(profiles(&trace), ["generic, cisco", "generic"], "{trace:?}");
        let restore = trace
            .iter()
            .rposition(|(k, t)| k == "PROFILE" && t == "generic")
            .unwrap();
        assert!(restore > position(&trace, "OUT", "laptop% "), "{trace:?}");
        assert!(
            restore
                < trace
                    .iter()
                    .rposition(|(k, t)| k == "OUT" && t == "p")
                    .unwrap(),
            "{trace:?}"
        );
    }

    #[test]
    fn a_job_at_an_idle_prompt_is_listed_once_and_the_next_key_checks_again() {
        // Review 99 asked whether the quiet check repeats every holdback
        // while a job of the shell declines it at an idle prompt. It does
        // not: after a check the loop waits for the next read. Once the job
        // ends without a word, the colors come back at the next key, not by
        // themselves.
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Job(true),
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"\r\nlaptop% "),
        ]);
        steps.extend(std::iter::repeat_n(Step::Quiet, 40));
        steps.extend([Step::Listings, Step::Job(false)]);
        steps.extend(std::iter::repeat_n(Step::Quiet, 40));
        steps.extend([
            Step::Listings,
            Step::Keys(b"p"),
            Step::Out(b"p"),
            Step::Listings,
        ]);
        let Ran {
            trace, listings, ..
        } = run_all(&steps);
        assert_eq!(listings, [1, 1, 2], "{trace:?}");
        assert_eq!(profiles(&trace), ["generic, cisco", "generic"], "{trace:?}");
        let restore = trace
            .iter()
            .rposition(|(k, t)| k == "PROFILE" && t == "generic")
            .unwrap();
        let echo = trace
            .iter()
            .rposition(|(k, t)| k == "OUT" && t == "p")
            .unwrap();
        assert_eq!(restore, echo + 1, "restored with the key's read: {trace:?}");
    }

    #[test]
    fn a_key_typed_during_the_holdback_ends_them_before_its_echo_is_drawn() {
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"\r\nlaptop% "),
            Step::Keys(b"p"),
            Step::Out(b"p"),
        ]);
        let trace = run(&steps);
        assert_eq!(profiles(&trace), ["generic, cisco", "generic"], "{trace:?}");
        let restore = trace
            .iter()
            .rposition(|(k, t)| k == "PROFILE" && t == "generic")
            .unwrap();
        let echo = trace
            .iter()
            .rposition(|(k, t)| k == "OUT" && t == "p")
            .unwrap();
        // The switch belongs to the echo's own read: applied after that read
        // and before it is drawn.
        assert_eq!(restore, echo + 1, "{trace:?}");
    }

    #[test]
    fn a_whole_line_typed_at_the_prompt_in_one_read_ends_them_before_its_echo() {
        // A pasted line, or keys a busy terminal hands over together: its
        // first key asks for the check, and its Enter must not make it the
        // current command before the check is made.
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"\r\nlaptop% "),
            Step::Keys(b"echo hi\r"),
            Step::Out(b"echo hi\r\n"),
            Step::Out(b"hi\r\nlaptop% "),
        ]);
        let trace = run(&steps);
        assert_eq!(profiles(&trace), ["generic, cisco", "generic"], "{trace:?}");
        let restore = trace
            .iter()
            .rposition(|(k, t)| k == "PROFILE" && t == "generic")
            .unwrap();
        let echo = position(&trace, "OUT", "echo hi");
        assert_eq!(restore, echo + 1, "{trace:?}");
    }

    #[test]
    fn the_handoff_in_one_read_or_split_across_reads_ends_them_alike() {
        for tail in [
            &[Step::Out(b"Version 1\r\nlaptop% ")][..],
            &[Step::Out(b"\r\nlap"), Step::Out(b"top% ")][..],
        ] {
            let mut steps = command_switching_to_cisco();
            steps.push(Step::Owner(Foreground::Shell, true));
            steps.extend(tail.iter().cloned());
            steps.push(Step::Quiet);
            let trace = run(&steps);
            assert_eq!(profiles(&trace), ["generic, cisco", "generic"], "{trace:?}");
        }
    }

    #[test]
    fn a_live_job_printing_the_local_prompt_keeps_its_colors() {
        for owner in [Foreground::Group(4242), Foreground::Shell] {
            let mut steps = command_switching_to_cisco();
            // The job still owns the terminal, or the shell does while the
            // job is stopped: either way the job is not gone.
            steps.extend([
                Step::Owner(owner, false),
                Step::Out(b"\r\nlap"),
                Step::Out(b"top% "),
                Step::Quiet,
                Step::Keys(b"show version\r"),
                Step::Out(b"show version\r\nVersion 1\r\nlaptop% "),
                Step::Quiet,
            ]);
            let trace = run(&steps);
            assert_eq!(profiles(&trace), ["generic, cisco"], "{owner:?}: {trace:?}");
        }
    }

    #[test]
    fn the_sample_is_taken_per_read_not_at_the_check() {
        // The prompt's read was sampled while the job owned the terminal;
        // the shell owning it later does not make that read the shell's.
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Out(b"\r\nlaptop% "),
            Step::Owner(Foreground::Shell, true),
            Step::Quiet,
        ]);
        let trace = run(&steps);
        assert_eq!(profiles(&trace), ["generic, cisco"], "{trace:?}");
    }

    #[test]
    fn remote_sessions_are_left_to_frames_and_the_terminal_is_not_asked() {
        // ssh typed at the local prompt opens frames; leaving the nested
        // device is profile-leave's (the bracket, the parent prompt, the
        // echo of the next line), and no command is watched, so no ioctl
        // runs.
        let steps = [
            Step::Out(PROMPT),
            Step::Keys(b"ssh sw1\r"),
            Step::Out(b"ssh sw1\r\nCisco IOS Software\r\nsw1#"),
            Step::Keys(b"ssh sw2\r"),
            Step::Out(b"ssh sw2\r\n--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@sw2> "),
            Step::Keys(b"exit\r"),
            Step::Out(b"exit\r\n[Connection to sw2 closed by foreign host]\r\nsw1#"),
            Step::Quiet,
            Step::Keys(b"show clock\r"),
            Step::Out(b"show clock\r\n12:00\r\nsw1#"),
        ];
        let (trace, calls) = run_counting(&steps);
        assert_eq!(
            profiles(&trace),
            ["generic, cisco", "generic, juniper", "generic, cisco"],
            "{trace:?}"
        );
        assert_eq!(calls, 0, "{trace:?}");
    }

    #[test]
    fn typing_at_the_prompt_after_the_check_asks_nothing() {
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"\r\nlaptop% "),
            Step::Quiet,
            Step::Mark,
            Step::Keys(b"e"),
            Step::Out(b"e"),
            Step::Keys(b"c"),
            Step::Out(b"c"),
            Step::Keys(b"h"),
            Step::Out(b"h"),
            Step::Mark,
        ]);
        let (trace, calls, marks) = run_marked(&steps);
        assert_eq!(profiles(&trace), ["generic, cisco", "generic"], "{trace:?}");
        assert!(marks[0] > 0, "the command was watched: {marks:?}");
        assert_eq!(marks[0], marks[1], "{trace:?}");
        assert_eq!(calls, marks[1]);
    }

    #[test]
    fn a_device_left_with_exit_switches_back_once() {
        // An alias reaches the device, so no remote frame is opened and the
        // watch sees it. Its exit and the shell's prompt arrive together:
        // profile-leave decides first, the watch after, and the colors
        // change back once.
        let steps = [
            Step::Out(PROMPT),
            Step::Keys(b"sw\r"),
            Step::Out(b"sw\r\n"),
            Step::Owner(Foreground::Group(5151), false),
            Step::Out(b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlab@sw1> "),
            Step::Keys(b"exit\r"),
            Step::Out(b"exit\r\n"),
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"Connection to sw1 closed.\r\nlaptop% "),
            Step::Quiet,
            Step::Keys(b"e"),
            Step::Out(b"e"),
        ];
        let trace = run(&steps);
        assert_eq!(
            profiles(&trace),
            ["generic, juniper", "generic"],
            "{trace:?}"
        );
    }

    #[test]
    fn a_client_writing_from_the_shell_s_own_group_keeps_its_colors() {
        // `cat long.log; exec ssh match`: the client's banner and its prompt,
        // which is the local prompt, come while the shell's pid owns the
        // terminal. Its answer later is still drawn in its colors.
        let mut steps = command_switching_to_cisco();
        steps.extend([
            Step::Owner(Foreground::Shell, true),
            Step::Out(b"--- JUNOS 22.4R3 Kernel 64-bit\r\nlaptop% "),
            Step::Quiet,
            Step::Keys(b"show version\r"),
            Step::Out(b"show version\r\nHostname: sw1\r\nlaptop% "),
            Step::Quiet,
        ]);
        let trace = run(&steps);
        assert_eq!(
            profiles(&trace),
            ["generic, cisco", "generic, juniper"],
            "{trace:?}"
        );
    }

    #[test]
    fn the_probe_sees_an_exec_and_another_process_in_the_shell_s_group() {
        use std::io::{BufRead, Write};
        use std::process::Stdio;

        // A shell that starts a child in its own group and says so, then,
        // told to go on, becomes the same shell binary with other arguments
        // and says so. Each check waits for the shell's word, not for time.
        let mut shell = in_a_session_of_its_own(std::process::Command::new("/bin/sh").args([
            "-c",
            "sleep 30 & echo started; read x; exec /bin/sh -c 'echo replaced; read y'",
        ]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sh");
        let pid = libc::pid_t::try_from(shell.id()).expect("pid");
        let mut started = KillGroups(vec![pid]);
        let mut to_shell = shell.stdin.take().expect("stdin");
        let mut from_shell = std::io::BufReader::new(shell.stdout.take().expect("stdout"));
        let mut said = String::new();
        from_shell.read_line(&mut said).expect("read");
        assert_eq!(said, "started\n");
        let probe = super::PtyProbe::new(-1, pid);
        probe.note_output();
        assert!(probe.program_unchanged());
        assert!(!probe.shell_alone(), "sleep runs in the shell's group");
        writeln!(to_shell, "go").expect("go");
        said.clear();
        from_shell.read_line(&mut said).expect("read");
        assert_eq!(said, "replaced\n");
        assert!(!probe.program_unchanged(), "the same pid was exec'd");

        let mut alone = in_a_session_of_its_own(std::process::Command::new("/bin/sleep").arg("30"))
            .spawn()
            .expect("spawn sleep");
        let alone_pid = libc::pid_t::try_from(alone.id()).expect("pid");
        started.0.push(alone_pid);
        assert!(super::PtyProbe::new(-1, alone_pid).shell_alone());

        drop(started);
        for child in [&mut shell, &mut alone] {
            child.wait().expect("reap");
        }
    }

    /// Kills the groups a probe test started when it ends, also when an
    /// assertion fails.
    struct KillGroups(Vec<libc::pid_t>);

    impl Drop for KillGroups {
        fn drop(&mut self) {
            for group in &self.0 {
                // SAFETY: each group is one this test started.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
        }
    }

    /// A command started as the wrapped shell is: the leader of a session
    /// of its own.
    fn in_a_session_of_its_own(command: &mut std::process::Command) -> &mut std::process::Command {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory of the
        // parent; it runs in the child between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
        }
    }

    /// Design review 95, rule 7: the jobs a shell can bring forward are its
    /// children in its session. A stopped child, a child in a group of its
    /// own and a process left in the shell's own group keep it from being
    /// alone; a zombie child, a child in a session of its own, and a process
    /// whose parent has exited, in a group of its own as a prompt's helper
    /// is, do not.
    #[test]
    fn the_probe_counts_the_shell_s_living_children() {
        use std::io::{BufRead, Write};
        use std::process::Stdio;

        const SHELL: &str = r#"
import os, signal, sys, time
mode = sys.argv[1]
other = 0
if mode == "stopped":
    other = os.fork()
    if other == 0:
        os.kill(os.getpid(), signal.SIGSTOP)
        os._exit(0)
    os.waitpid(other, os.WUNTRACED)
elif mode == "grouped":
    # The child alone sets its group and says so: on macOS a parent that
    # sets it too, as a shell does, can be refused (EPERM) while the child
    # sets it, and this helper would end before it says "ready".
    r, w = os.pipe()
    other = os.fork()
    if other == 0:
        os.setpgid(0, 0)
        os.write(w, b"x")
        time.sleep(60)
        os._exit(0)
    os.read(r, 1)
elif mode == "zombie":
    other = os.fork()
    if other == 0:
        os._exit(0)
elif mode == "other_session":
    r, w = os.pipe()
    other = os.fork()
    if other == 0:
        os.setsid()
        os.write(w, b"x")
        time.sleep(60)
        os._exit(0)
    os.read(r, 1)
elif mode in ("helper", "own_group"):
    r, w = os.pipe()
    middle = os.fork()
    if middle == 0:
        if os.fork() == 0:
            if mode == "helper":
                os.setpgid(0, 0)
            os.write(w, str(os.getpid()).encode() + b"\n")
            time.sleep(60)
            os._exit(0)
        os._exit(0)
    other = int(os.fdopen(r).readline())
    os.waitpid(middle, 0)
print("ready", other, flush=True)
sys.stdin.readline()
"#;
        for (mode, alone) in [
            ("none", true),
            ("stopped", false),
            ("grouped", false),
            ("zombie", true),
            ("helper", true),
            ("own_group", false),
            // On a terminal of its own, as a zpty worker (zsh-async) is:
            // the shell cannot bring it forward on this one.
            ("other_session", true),
        ] {
            let mut shell = in_a_session_of_its_own(
                std::process::Command::new("python3").args(["-c", SHELL, mode]),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn python3");
            let pid = libc::pid_t::try_from(shell.id()).expect("pid");
            let mut started = KillGroups(vec![pid]);
            let mut said = String::new();
            std::io::BufReader::new(shell.stdout.take().expect("stdout"))
                .read_line(&mut said)
                .expect("read");
            let other: libc::pid_t = said
                .trim()
                .strip_prefix("ready ")
                .and_then(|other| other.parse().ok())
                .expect("ready and a pid");
            if other > 0 && mode != "own_group" {
                started.0.push(other);
            }
            if mode == "zombie" {
                // Counted once it is a zombie, not while it exits.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                loop {
                    let stat = std::process::Command::new("ps")
                        .args(["-o", "stat=", "-p", &other.to_string()])
                        .output()
                        .expect("ps");
                    if String::from_utf8_lossy(&stat.stdout)
                        .trim()
                        .starts_with('Z')
                    {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for the child to be a zombie"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            assert_eq!(super::PtyProbe::new(-1, pid).shell_alone(), alone, "{mode}");
            let _ = writeln!(shell.stdin.take().expect("stdin"));
            drop(started);
            shell.wait().expect("reap");
        }
        // A shell that cannot be found is never alone.
        assert!(!super::PtyProbe::new(-1, libc::pid_t::MAX).shell_alone());
    }

    /// Design review 85: the Linux listing for rule 7 must not answer
    /// "alone" without a complete listing.
    #[test]
    fn a_proc_entry_that_cannot_be_read_is_unknown() {
        let shell = "4242 (sh) S 4000 4242 4242 34816 4242 4194560".to_string();
        // A background job: the shell's child, a group of its own.
        let job = "4300 (sleep) S 4242 4300 4242 34816 4242 4194560".to_string();
        // A prompt's helper: its parent has exited.
        let helper = "4400 (zsh) S 1 4400 4242 34816 4242 4194560".to_string();
        let zombie = "4500 (sh) Z 4242 4500 4242 34816 4242 4194572".to_string();
        // A command name may hold spaces and parentheses.
        let named = "4600 (a) b (c) S 4242 4600 4242 34816 4242 4194560".to_string();
        assert_eq!(
            super::proc_relations(Ok(shell)),
            Some(Some((4000, 4242, 4242)))
        );
        assert_eq!(
            super::proc_relations(Ok(job)),
            Some(Some((4242, 4300, 4242)))
        );
        assert_eq!(
            super::proc_relations(Ok(helper)),
            Some(Some((1, 4400, 4242)))
        );
        assert_eq!(super::proc_relations(Ok(zombie)), Some(None));
        assert_eq!(
            super::proc_relations(Ok(named)),
            Some(Some((4242, 4600, 4242)))
        );
        // Gone since the listing: not a process any more.
        assert_eq!(
            super::proc_relations(Err(std::io::ErrorKind::NotFound.into())),
            Some(None)
        );
        // A process that is just ending answers ESRCH to the read: gone, as
        // NotFound is. Rust gives ESRCH no kind of its own (Uncategorized,
        // 1.85 included), so the raw code decides.
        assert_eq!(
            super::proc_relations(Err(std::io::Error::from_raw_os_error(libc::ESRCH))),
            Some(None)
        );
        // Unreadable, or not a stat line: unknown.
        assert_eq!(
            super::proc_relations(Err(std::io::ErrorKind::PermissionDenied.into())),
            None
        );
        for errno in [libc::EACCES, libc::EIO] {
            assert_eq!(
                super::proc_relations(Err(std::io::Error::from_raw_os_error(errno))),
                None,
                "errno {errno}"
            );
        }
        assert_eq!(super::proc_relations(Ok("garbage".to_string())), None);
        assert_eq!(
            super::proc_relations(Ok("4700 (sh) S 4242 4700 x".to_string())),
            None
        );
    }

    #[test]
    fn a_proc_mounted_with_hidepid_hides_the_listing() {
        for (mounts, hides) in [
            (
                "proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0\n",
                false,
            ),
            ("proc /proc proc rw,relatime,hidepid=0 0 0\n", false),
            ("proc /proc proc rw,relatime,hidepid=off 0 0\n", false),
            ("proc /proc proc rw,relatime,hidepid=2 0 0\n", true),
            ("proc /proc proc rw,relatime,hidepid=invisible 0 0\n", true),
            (
                "proc /proc proc rw,relatime,hidepid=noaccess,gid=4 0 0\n",
                true,
            ),
            // Another mount's options say nothing about /proc.
            (
                "proc /mnt/proc proc rw,hidepid=2 0 0\nproc /proc proc rw 0 0\n",
                false,
            ),
            // No /proc mount listed: unknown, so it hides.
            ("sysfs /sys sysfs rw 0 0\n", true),
        ] {
            assert_eq!(
                super::proc_mount_hides_processes(mounts),
                hides,
                "{mounts:?}"
            );
        }
    }
}
