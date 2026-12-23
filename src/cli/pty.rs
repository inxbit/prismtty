use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, SyncSender},
};
use std::thread;
use std::time::{Duration, Instant};

use is_terminal::IsTerminal;
use nix::libc;
use nix::sys::termios::{
    InputFlags, LocalFlags, OutputFlags, SetArg, Termios, tcgetattr, tcsetattr,
};
use portable_pty::{CommandBuilder, PtySize, SlavePty, native_pty_system};

use super::CliError;
use super::args::Options;
use super::profile_selection::dynamic_profile_enabled;
use super::runtime::{register_for_reload, reload_baseline, unregister_before_exit};
use super::stream::{InputSource, PreparedSession, PtyProbe, highlight_stream, prepare_session};
#[cfg(any(target_os = "macos", test))]
use super::stream::{PROGRAM_OUTPUT_HOLDBACK, provisional_eof_idle};
use super::trace::IoTrace;
use crate::terminal_text::{escape_untrusted, escape_untrusted_path};

const STRIPPED_ITERM_ENV: [&str; 6] = [
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
];
const PROFILE_INPUT_QUEUE_CAPACITY: usize = 1024;
/// How many bytes of recently forwarded input the highlight loop keeps to match
/// against buffered echo. A buffered token is small (≤512 bytes), so this only
/// needs to cover the tail of the latest input; older input is dropped.
const RECENT_INPUT_WINDOW: usize = 4096;
/// Maximum incomplete control-sequence bytes retained by local echo between
/// reads. Real keyboard CSI sequences are far smaller; the cap prevents a
/// marker-free sequence from growing and being rescanned without bound.
const MAX_LOCAL_ECHO_PENDING_BYTES: usize = 256;
/// Catchable asynchronous signals whose default disposition terminates a
/// macOS or Linux process. Rust deliberately ignores SIGPIPE, synchronous
/// fault/core signals cannot safely return to the faulting instruction for
/// deferred cleanup, and SIGKILL/SIGSTOP cannot be caught.
#[cfg(not(target_os = "linux"))]
const TERMINATING_SIGNALS: [libc::c_int; 11] = [
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGINT,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGALRM,
    libc::SIGVTALRM,
    libc::SIGPROF,
    libc::SIGXCPU,
    libc::SIGXFSZ,
];
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6",
        target_arch = "sparc",
        target_arch = "sparc64"
    ))
))]
const TERMINATING_SIGNALS: [libc::c_int; 14] = [
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGINT,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGALRM,
    libc::SIGVTALRM,
    libc::SIGPROF,
    libc::SIGXCPU,
    libc::SIGXFSZ,
    libc::SIGPWR,
    libc::SIGSTKFLT,
    libc::SIGIO,
];
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6",
        target_arch = "sparc",
        target_arch = "sparc64"
    )
))]
const TERMINATING_SIGNALS: [libc::c_int; 13] = [
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGINT,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGALRM,
    libc::SIGVTALRM,
    libc::SIGPROF,
    libc::SIGXCPU,
    libc::SIGXFSZ,
    libc::SIGPWR,
    libc::SIGIO,
];
const JOB_CONTROL_SIGNALS: [libc::c_int; 3] = [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU];
#[cfg(target_os = "macos")]
const FATAL_SIGNALS: [libc::c_int; 8] = [
    libc::SIGBUS,
    libc::SIGSEGV,
    libc::SIGABRT,
    libc::SIGTRAP,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGSYS,
    libc::SIGEMT,
];
#[cfg(not(target_os = "macos"))]
const FATAL_SIGNALS: [libc::c_int; 7] = [
    libc::SIGBUS,
    libc::SIGSEGV,
    libc::SIGABRT,
    libc::SIGTRAP,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGSYS,
];
#[cfg(target_os = "macos")]
const CONTINUE_HANDLER_SIGNALS: [libc::c_int; 0] = [];
#[cfg(not(target_os = "macos"))]
const CONTINUE_HANDLER_SIGNALS: [libc::c_int; 1] = [libc::SIGCONT];

fn spawn_thread(body: impl FnOnce() + Send + 'static) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().spawn(body)
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadStart {
    SessionSignalWatcher,
    InputWorker,
    ResizeWatcher,
    WatcherFailureDrain,
    StreamErrorDrain,
}

#[cfg(test)]
thread_local! {
    static THREAD_START_FAILURE: std::cell::Cell<Option<ThreadStart>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
static FAILED_THREAD_CHILD_PID: AtomicI32 = AtomicI32::new(-1);

#[cfg(test)]
fn fail_thread_start(start: ThreadStart) {
    THREAD_START_FAILURE.with(|failure| {
        assert!(
            failure.get().is_none(),
            "a thread-start failure is already armed"
        );
        failure.set(Some(start));
    });
    FAILED_THREAD_CHILD_PID.store(-1, Ordering::SeqCst);
}

#[cfg(test)]
fn spawn_thread_at(
    start: ThreadStart,
    body: impl FnOnce() + Send + 'static,
) -> io::Result<thread::JoinHandle<()>> {
    let fail = THREAD_START_FAILURE.with(|failure| {
        if failure.get() == Some(start) {
            failure.set(None);
            true
        } else {
            false
        }
    });
    if fail {
        FAILED_THREAD_CHILD_PID.store(FORWARD_CHILD_PID.load(Ordering::SeqCst), Ordering::SeqCst);
        return Err(io::Error::from_raw_os_error(libc::EAGAIN));
    }
    spawn_thread(body)
}

#[cfg(test)]
macro_rules! spawn_thread_at {
    ($start:ident, $body:expr) => {
        spawn_thread_at(ThreadStart::$start, $body)
    };
}

#[cfg(not(test))]
macro_rules! spawn_thread_at {
    ($start:ident, $body:expr) => {
        spawn_thread($body)
    };
}

/// Whether `signal` is a message for the wrapped command. SIGUSR1 and SIGUSR2
/// sent to prismtty go to the command it started, alone, and the session goes
/// on. Async-signal-safe.
fn is_message_signal(signal: libc::c_int) -> bool {
    signal == libc::SIGUSR1 || signal == libc::SIGUSR2
}

/// Whether `signal` ends the session: every caught terminating signal except
/// the two messages. Async-signal-safe.
fn is_end_signal(signal: libc::c_int) -> bool {
    !is_message_signal(signal) && TERMINATING_SIGNALS.contains(&signal)
}

/// How long the end of a session may take once the signal watcher has taken
/// an ending signal: the 1.4.0 teardown's two windows of `CHILD_EXIT_GRACE`.
/// The normal end that returns the command's own exit code must be over by
/// then too; past it, the end is abrupt.
const END_LIMIT: Duration = Duration::from_secs(4);

/// The ending signal (End) the handlers recorded, and whether a thread has
/// taken it. The watcher acts on it before any byte queued in the self-pipe:
/// the pipe only wakes the watcher, and its nonblocking write fails once a
/// burst of messages has filled it, while this state does not.
///
/// The handoff of an End, in one session:
///
/// 1. No End: nothing recorded. `SessionSignalWatcher::stop` gives the
///    signals back to their previous actions, except that on macOS a formerly
///    default SIGTSTP, SIGTTIN or SIGTTOU gets the post-session stop action;
///    from then on a signal takes the action installed by give-back.
/// 2. Recorded, not taken: the first `record` wins. If recorded before
///    `stop`'s final check, the watcher or `stop` takes it; `stop` may
///    already be giving dispositions back.
/// 3. Taken, not published: the watcher or `stop` won `take` and runs
///    `end_session_after_signal`. If give-back began, `stop` may need to
///    reinstall handlers before or after joining the watcher.
/// 4. Published: the outcome is under the reap lock and its status in
///    `PUBLISHED_LEADER_STATUS`. Who ends the process follows from it.
///
/// An End recorded before `stop`'s final check is taken by the watcher or by
/// `stop`. Give-back and any reinstallation each use one `sigaction` per
/// signal, so another signal can take the given-back action or the session
/// handler in between. The given-back action is normally the previous action,
/// with the macOS post-session stop exception above. SIGUSR1 and
/// SIGUSR2 are given back last, and never once an End is recorded (see
/// `MessageGate`). A
/// handler that records only after the final check has no taker; that End
/// does not change the session's otherwise determined result.
struct PendingEnd {
    signal: AtomicI32,
    taken: AtomicBool,
}

impl PendingEnd {
    const fn new() -> Self {
        Self {
            signal: AtomicI32::new(0),
            taken: AtomicBool::new(false),
        }
    }

    /// Async-signal-safe: called from signal handlers.
    fn record(&self, signal: libc::c_int) {
        let _recorded = self
            .signal
            .compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
        #[cfg(test)]
        if _recorded.is_ok() {
            pause_after_the_record_for_test();
        }
    }

    fn get(&self) -> Option<libc::c_int> {
        let signal = self.signal.load(Ordering::SeqCst);
        (signal != 0).then_some(signal)
    }

    /// The recorded End, for the one thread that takes it.
    fn take(&self) -> Option<libc::c_int> {
        let signal = self.get()?;
        self.taken
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| signal)
    }

    fn clear(&self) {
        self.taken.store(false, Ordering::SeqCst);
        self.signal.store(0, Ordering::SeqCst);
    }
}

static PENDING_END: PendingEnd = PendingEnd::new();

/// Test only: an ending signal whose handler runs at the watcher's shutdown
/// wake, after its last loop check, as one can arrive while the session stops.
#[cfg(test)]
static END_TO_RECORD_AT_STOP: AtomicI32 = AtomicI32::new(0);

#[cfg(test)]
fn record_end_at_stop_for_test() {
    let signal = END_TO_RECORD_AT_STOP.swap(0, Ordering::SeqCst);
    if signal != 0 {
        restore_raw_mode_for_signal(signal, std::ptr::null_mut(), std::ptr::null_mut());
    }
}

/// Test only: when armed, holds the next End at the entry of its path, before
/// it does anything, as a slow step can, until released (for ten seconds at
/// most).
#[cfg(test)]
struct TestThreadPause {
    armed: std::sync::atomic::AtomicBool,
    entered: std::sync::atomic::AtomicBool,
    released: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
static END_ENTRY_PAUSE: TestThreadPause = TestThreadPause {
    armed: std::sync::atomic::AtomicBool::new(false),
    entered: std::sync::atomic::AtomicBool::new(false),
    released: std::sync::atomic::AtomicBool::new(false),
};

/// Test only: holds teardown after its original child-exit grace and before
/// the final waitability check, until released (for ten seconds at most).
#[cfg(test)]
static CHILD_EXIT_GRACE_PAUSE: TestThreadPause = TestThreadPause {
    armed: std::sync::atomic::AtomicBool::new(false),
    entered: std::sync::atomic::AtomicBool::new(false),
    released: std::sync::atomic::AtomicBool::new(false),
};

/// Test hook: while set, every run of the handler for SIGUSR1 or SIGUSR2
/// lasts about 200 microseconds, so that any flood of them outruns it, as a
/// fast enough flood does on a 4-CPU Linux runner.
#[cfg(test)]
static SLOW_MESSAGE_HANDLER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test only, async-signal-safe: the monotonic clock in nanoseconds.
#[cfg(test)]
fn now_ns_for_test() -> i128 {
    // SAFETY: timespec is a plain C struct that clock_gettime fills; clock_gettime is
    // async-signal-safe.
    let mut now = unsafe { mem::zeroed::<libc::timespec>() };
    // SAFETY: `now` is valid for writes for the call.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
    }
    i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec)
}

/// Async-signal-safe: it reads an atomic and the monotonic clock.
#[cfg(test)]
fn slow_message_handler_for_test(signal: libc::c_int) {
    if is_message_signal(signal) && SLOW_MESSAGE_HANDLER.load(Ordering::Relaxed) {
        let start = now_ns_for_test();
        while now_ns_for_test() - start < 200_000 {}
    }
}

/// Test only: the points in the handler of an End where a probe can hold it.
#[cfg(test)]
#[derive(Clone, Copy)]
enum EndHandlerPoint {
    BeforeTheGate = 1,
    AfterTheGate = 2,
}

/// Test only: when `at` names an `EndHandlerPoint`, holds the next handler
/// of an End that reaches it until released (for ten seconds at most).
/// `waited` tells that a handler waited at the gate.
#[cfg(test)]
struct EndHandlerPause {
    at: AtomicU8,
    held: AtomicBool,
    released: AtomicBool,
    waited: AtomicBool,
}

#[cfg(test)]
static END_HANDLER_PAUSE: EndHandlerPause = EndHandlerPause {
    at: AtomicU8::new(0),
    held: AtomicBool::new(false),
    released: AtomicBool::new(false),
    waited: AtomicBool::new(false),
};

/// Async-signal-safe: atomics and the monotonic clock.
#[cfg(test)]
fn pause_end_handler_for_test(point: EndHandlerPoint) {
    hold_for_test(&END_HANDLER_PAUSE, point as u8);
}

/// Test only: when `at` is 1, holds the next record of an End just after
/// it, until released (for ten seconds at most).
#[cfg(test)]
static RECORD_PAUSE: EndHandlerPause = EndHandlerPause {
    at: AtomicU8::new(0),
    held: AtomicBool::new(false),
    released: AtomicBool::new(false),
    waited: AtomicBool::new(false),
};

#[cfg(test)]
fn pause_after_the_record_for_test() {
    hold_for_test(&RECORD_PAUSE, 1);
}

/// Test only: when `at` is 1, holds the next handler of an End just past
/// the gate and any late catch, before the record, as `END_HANDLER_PAUSE`
/// does at `AfterTheGate`, but armed apart from it, so that one handler can
/// be held both before and after the gate.
#[cfg(test)]
static GATE_EXIT_PAUSE: EndHandlerPause = EndHandlerPause {
    at: AtomicU8::new(0),
    held: AtomicBool::new(false),
    released: AtomicBool::new(false),
    waited: AtomicBool::new(false),
};

/// Test only: how many actions `catch_the_messages_again` put back.
#[cfg(test)]
static LATE_CATCHES_FOR_TEST: AtomicUsize = AtomicUsize::new(0);

/// Test only: how many SIGUSR1 the handler wrote to the self-pipe, to be
/// passed on.
#[cfg(test)]
static USR1_PASSED_ON_FOR_TEST: AtomicUsize = AtomicUsize::new(0);

/// Async-signal-safe: atomics and the monotonic clock.
#[cfg(test)]
fn hold_for_test(pause: &EndHandlerPause, at: u8) {
    if pause
        .at
        .compare_exchange(at, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        pause.held.store(true, Ordering::SeqCst);
        let start = now_ns_for_test();
        while !pause.released.load(Ordering::SeqCst) && now_ns_for_test() - start < 10_000_000_000 {
            std::hint::spin_loop();
        }
    }
}

/// Keeps the give-back of SIGUSR1 and SIGUSR2 and the record of an End
/// apart, so that the two are never given back to their earlier actions once
/// an End is recorded. The first to pass the gate decides: the give-back,
/// which then gives them back, or the handler of an End, after which they
/// are not given back. A handler that comes while they are being given back
/// waits for that (two `sigaction` calls); it, and one that comes after,
/// puts prismtty's handler back on those the session caught before it
/// records its End. The thread that gives them back keeps the session
/// signals blocked meanwhile, so that no handler waits on that thread.
struct MessageGate {
    state: AtomicU8,
}

impl MessageGate {
    const CAUGHT: u8 = 0;
    const GIVING_BACK: u8 = 1;
    const GIVEN_BACK: u8 = 2;
    const ENDING: u8 = 3;

    const fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::CAUGHT),
        }
    }

    fn reset(&self) {
        self.state.store(Self::CAUGHT, Ordering::SeqCst);
    }

    /// In the handler, before it records an End. Returns whether the
    /// messages were given back before this End came. Async-signal-safe.
    fn pass_before_an_end(&self) -> bool {
        if self
            .state
            .compare_exchange(
                Self::CAUGHT,
                Self::ENDING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
        {
            return false;
        }
        loop {
            let state = self.state.load(Ordering::SeqCst);
            if state != Self::GIVING_BACK {
                return state == Self::GIVEN_BACK;
            }
            #[cfg(test)]
            END_HANDLER_PAUSE.waited.store(true, Ordering::SeqCst);
            std::hint::spin_loop();
        }
    }

    /// Runs `give_back` unless an End passed the gate first, and returns
    /// whether it ran. The session signals must be blocked on this thread.
    fn give_back_unless_an_end(&self, give_back: impl FnOnce()) -> bool {
        let gate = self.state.compare_exchange(
            Self::CAUGHT,
            Self::GIVING_BACK,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        if gate.is_err() {
            return false;
        }
        give_back();
        self.state.store(Self::GIVEN_BACK, Ordering::SeqCst);
        true
    }
}

static MESSAGE_GATE: MessageGate = MessageGate::new();

/// Whether this session caught SIGUSR1 (first) and SIGUSR2 (second) with
/// prismtty's handler. The handler of a late End puts the handler back on
/// those alone (`catch_the_messages_again`), never on one the caller had set
/// to SIG_IGN, which the session left alone. Set by
/// `SessionSignalWatcher::start` as it installs the handler, before any End
/// of the session can be recorded; cleared only there, before that.
static MESSAGES_CAUGHT: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

#[cfg(test)]
fn pause_thread_for_test(pause: &TestThreadPause) {
    if pause.armed.swap(false, Ordering::SeqCst) {
        pause.entered.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(10);
        while !pause.released.load(Ordering::SeqCst) && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
fn pause_at_end_entry_for_test() {
    pause_thread_for_test(&END_ENTRY_PAUSE);
}

#[cfg(test)]
fn pause_after_child_exit_grace_for_test() {
    pause_thread_for_test(&CHILD_EXIT_GRACE_PAUSE);
}

const RAW_SIGNAL_STOP_BYTE: u8 = 0;
const RESIZE_STOP_BYTE: u8 = b'q';
const RESIZE_WAKE_BYTE: u8 = b'r';

static RAW_MODE_SIGNAL_PIPE: SignalPipeSlot = SignalPipeSlot::new();
static RESIZE_SIGNAL_PIPE: SignalPipeSlot = SignalPipeSlot::new();
static FATAL_PATH_OWNED: AtomicBool = AtomicBool::new(false);
static FATAL_PATH_STUCK: AtomicBool = AtomicBool::new(false);
static FATAL_SNAPSHOT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static FATAL_RAW_MODE: FatalRawModeSlot = FatalRawModeSlot::new();
static PREVIOUS_SIGBUS_ACTION: SavedSignalActionSlot = SavedSignalActionSlot::new();
static PREVIOUS_SIGSEGV_ACTION: SavedSignalActionSlot = SavedSignalActionSlot::new();

/// How long `SignalPipeSlot::disarm` waits for an in-flight signal handler to
/// finish its write before giving up and leaking the descriptor instead of
/// closing it out from under the handler.
const SIGNAL_PIPE_DISARM_LIMIT: Duration = Duration::from_secs(1);

/// The write end of a self-pipe shared with an async signal handler.
///
/// The handler runs `notify`: it announces itself in `in_flight`, loads the
/// descriptor, writes one byte, and leaves. `disarm` publishes `-1` and then
/// waits for `in_flight` to drain before the caller closes the descriptor, so a
/// handler that loaded the descriptor just before it was withdrawn can never
/// write into a descriptor number that has since been reused. Everything the
/// handler touches is an atomic or `write(2)`, all async-signal-safe.
struct SignalPipeSlot {
    write_fd: AtomicI32,
    in_flight: AtomicUsize,
}

impl SignalPipeSlot {
    const fn new() -> Self {
        Self {
            write_fd: AtomicI32::new(-1),
            in_flight: AtomicUsize::new(0),
        }
    }

    fn arm(&self, write_fd: RawFd) {
        self.write_fd.store(write_fd, Ordering::SeqCst);
    }

    /// Async-signal-safe: called from signal handlers.
    fn notify(&self, byte: u8) {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let write_fd = self.write_fd.load(Ordering::SeqCst);
        if write_fd >= 0 {
            write_signal_byte(write_fd, byte);
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Withdraws the descriptor from handlers and returns once no handler can
    /// still be writing to it, so the caller may close it. Returns `false` if a
    /// handler stayed in flight past the limit; the caller must then leak the
    /// descriptor rather than close it. A stalled handler's eventual write on
    /// the leaked end (whose reader has gone) fails with EPIPE, which is
    /// harmless because the Rust runtime ignores SIGPIPE.
    fn disarm(&self) -> bool {
        self.disarm_within(SIGNAL_PIPE_DISARM_LIMIT)
    }

    fn disarm_within(&self, limit: Duration) -> bool {
        self.write_fd.store(-1, Ordering::SeqCst);
        let deadline = Instant::now() + limit;
        while self.in_flight.load(Ordering::SeqCst) != 0 {
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
        true
    }
}

/// The saved terminal attributes available to a fatal-signal handler.
///
/// The handler announces itself before it reads the snapshot. `disarm` first
/// withdraws the descriptor and then waits for announced readers, so normal
/// job-control transitions can replace the snapshot without racing a handler.
/// Everything the handler touches is an atomic or an async-signal-safe termios
/// call.
struct FatalRawModeSlot {
    stdin_fd: AtomicI32,
    snapshot_id: AtomicU64,
    in_flight: AtomicUsize,
    original: UnsafeCell<mem::MaybeUninit<libc::termios>>,
}

// SAFETY: `original` is written only while `stdin_fd` is negative and after
// every handler announced in `in_flight` has left. Handlers read it only after
// loading a nonnegative descriptor between their in-flight increments.
unsafe impl Sync for FatalRawModeSlot {}

impl FatalRawModeSlot {
    const fn new() -> Self {
        Self {
            stdin_fd: AtomicI32::new(-1),
            snapshot_id: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            original: UnsafeCell::new(mem::MaybeUninit::uninit()),
        }
    }

    fn arm(&self, terminal: &RawModeState) -> bool {
        if self.stdin_fd.load(Ordering::SeqCst) == terminal.stdin_fd
            && self.snapshot_id.load(Ordering::SeqCst) == terminal.fatal_snapshot_id
        {
            // The one process-wide owner is publishing the same immutable
            // snapshot again. Leave it continuously available to handlers.
            return false;
        }
        // Replacing an already published snapshot is an explicit operation:
        // withdraw it and wait for any handler that observed it before the
        // single fatal-path owner writes and publishes the new one.
        self.disarm();
        // SAFETY: the slot is unpublished and no announced handler remains.
        unsafe {
            (*self.original.get()).write(terminal.original);
        }
        self.snapshot_id
            .store(terminal.fatal_snapshot_id, Ordering::SeqCst);
        self.stdin_fd.store(terminal.stdin_fd, Ordering::SeqCst);
        true
    }

    fn disarm(&self) {
        self.stdin_fd.store(-1, Ordering::SeqCst);
        while self.in_flight.load(Ordering::SeqCst) != 0 {
            thread::yield_now();
        }
        self.snapshot_id.store(0, Ordering::SeqCst);
    }

    /// Async-signal-safe: called only from the fatal-signal handler.
    fn restore(&self) {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let stdin_fd = self.stdin_fd.load(Ordering::SeqCst);
        if stdin_fd >= 0 && owns_terminal(stdin_fd) != Some(false) {
            // SAFETY: a published slot has an initialized snapshot, and
            // `in_flight` prevents normal code from overwriting it here.
            let original = unsafe { &*(*self.original.get()).as_ptr() };
            // SAFETY: the descriptor and termios snapshot stay valid for the
            // process lifetime. tcsetattr is async-signal-safe.
            unsafe {
                libc::tcsetattr(stdin_fd, libc::TCSANOW, original);
            }
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One immutable signal action read by a fatal handler without a lock.
/// Withdraw-before-wait makes it safe to replace between in-process sessions.
struct SavedSignalActionSlot {
    ready: AtomicBool,
    in_flight: AtomicUsize,
    action: UnsafeCell<mem::MaybeUninit<libc::sigaction>>,
}

// SAFETY: `action` is published only after initialization. `withdraw` makes
// it unavailable and waits for every announced reader before a later write.
unsafe impl Sync for SavedSignalActionSlot {}

impl SavedSignalActionSlot {
    const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            action: UnsafeCell::new(mem::MaybeUninit::uninit()),
        }
    }

    /// Concurrent outside changes to the SIGBUS or SIGSEGV disposition are
    /// not supported: a delayed earlier handler entry may then see a later
    /// predecessor, and a saved outside handler must stay loaded for as long
    /// as such an entry can still run.
    fn publish(&self, action: libc::sigaction) {
        let mut already_published = false;
        self.with_action(|current| {
            already_published = signal_actions_equal(current, &action);
        });
        if already_published {
            return;
        }
        self.withdraw();
        // SAFETY: the slot is unavailable and no announced reader remains.
        unsafe {
            (*self.action.get()).write(action);
        }
        self.ready.store(true, Ordering::SeqCst);
    }

    fn withdraw(&self) {
        self.ready.store(false, Ordering::SeqCst);
        while self.in_flight.load(Ordering::SeqCst) != 0 {
            thread::yield_now();
        }
    }

    /// Async-signal-safe while `call` is async-signal-safe.
    fn with_action(&self, call: impl FnOnce(&libc::sigaction)) {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        if self.ready.load(Ordering::SeqCst) {
            // SAFETY: a ready slot is initialized and remains immutable until
            // this announced reader leaves.
            call(unsafe { &*(*self.action.get()).as_ptr() });
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

fn signal_actions_equal(left: &libc::sigaction, right: &libc::sigaction) -> bool {
    left.sa_sigaction == right.sa_sigaction
        && left.sa_flags == right.sa_flags
        && (1..=64).all(|signal| {
            // SAFETY: both masks came from initialized sigaction structures.
            unsafe {
                libc::sigismember(&left.sa_mask, signal)
                    == libc::sigismember(&right.sa_mask, signal)
            }
        })
}
static FORWARD_CHILD_PID: AtomicI32 = AtomicI32::new(0);
/// Serializes signal forwarding with reaping the wrapped child, and holds
/// what became of it. Whoever reaps the child writes that here under this
/// lock, in the same critical section as the reap and before it clears
/// `FORWARD_CHILD_PID`, so whoever takes the lock next sees the reap and its
/// result together. `set_forward_child_pid` resets it when the next child is
/// registered.
static FORWARD_CHILD_LOCK: Mutex<ReapState> = Mutex::new(ReapState::Unreaped);

/// What became of the registered child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapState {
    Unreaped,
    /// The main thread reaped it, with this raw wait status.
    Reaped(libc::c_int),
    /// The signal watcher ended the session after an ending signal.
    Ended(EndOutcome),
}

/// How the signal watcher ended a session. It is published once, under the
/// reap lock in the critical section of the watcher's reap, and never changes;
/// the watcher and the main thread both take the final exit from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EndOutcome {
    /// The ending signal prismtty was sent.
    signal: libc::c_int,
    /// The command's raw wait status, when it was reaped.
    leader_status: Option<libc::c_int>,
    /// When the end must be over: `END_LIMIT` after the watcher took the
    /// signal.
    deadline: Instant,
    /// Who ends the process.
    owner: EndOwner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndOwner {
    /// The command exited by itself: the main thread finishes the normal end
    /// and exits with the command's code, unless the deadline passes first.
    NormalEnd,
    /// The watcher ends the process at once, as 1.4.0 did.
    Watcher,
}

impl EndOutcome {
    /// The status of an abrupt end: 128 plus the signal prismtty was sent.
    fn abrupt_code(&self) -> u8 {
        128u8.saturating_add(self.signal as u8)
    }

    /// How the child ended, for the main thread's reap.
    fn child_exit(&self) -> ChildExit {
        ChildExit {
            code: self
                .leader_status
                .map_or_else(|| self.abrupt_code(), exit_code_from_wait),
            wait_status: self.leader_status,
        }
    }
}

/// When no late hangup was sent, the command exited by itself when its reaped
/// status is an ordinary exit: prismtty's SIGKILL can only leave WIFSIGNALED.
/// The normal end is left to the main thread only when it is bounded, that is
/// when the limit's watchdog runs.
fn end_owner(leader_status: Option<libc::c_int>, normal_end_bounded: bool) -> EndOwner {
    match leader_status {
        Some(status) if normal_end_bounded && libc::WIFEXITED(status) => EndOwner::NormalEnd,
        _ => EndOwner::Watcher,
    }
}

fn forward_child_lock() -> std::sync::MutexGuard<'static, ReapState> {
    FORWARD_CHILD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The outcome the signal watcher published, if it ended the session.
fn published_end_outcome() -> Option<EndOutcome> {
    match *forward_child_lock() {
        ReapState::Ended(outcome) => Some(outcome),
        _ => None,
    }
}

/// Registers the wrapped child for signal forwarding. What was published for
/// an earlier child belongs to that child, so it is dropped here.
fn set_forward_child_pid(pid: libc::pid_t) {
    let mut reap_state = forward_child_lock();
    *reap_state = ReapState::Unreaped;
    PUBLISHED_LEADER_STATUS.store(0, Ordering::SeqCst);
    FORWARD_CHILD_PID.store(pid, Ordering::SeqCst);
}

/// Maps a raw process exit code to a process exit byte, clamping codes above
/// 255 instead of truncating them (so e.g. 256 stays non-zero rather than
/// wrapping to a misleading success).
fn exit_code_byte(raw: u32) -> u8 {
    u8::try_from(raw).unwrap_or(u8::MAX)
}

/// Maps a reaped child's raw `waitpid` status to a process exit byte: a normal
/// exit preserves its (clamped) code, and a signal death reports
/// `128 + signal` (the shell convention) instead of a misleading generic code.
/// The status is decoded as the kernel wrote it, so a signal number with no
/// name here (the Linux real-time signals) is reported like any other.
fn exit_code_from_wait(status: libc::c_int) -> u8 {
    if libc::WIFEXITED(status) {
        exit_code_byte(libc::WEXITSTATUS(status) as u32)
    } else if libc::WIFSIGNALED(status) {
        128u8.saturating_add(libc::WTERMSIG(status) as u8)
    } else {
        1
    }
}

/// Waits until the child can be reaped and returns waitid's `si_code` for it.
/// That is normally an exit (`CLD_EXITED`, `CLD_KILLED`, `CLD_DUMPED`), but a
/// child that made prismtty its tracer is also reported when it stops
/// (`CLD_TRAPPED`), and it is still alive then.
fn wait_for_child_exit_without_reaping(pid: libc::pid_t) -> io::Result<libc::c_int> {
    loop {
        // SAFETY: siginfo_t is a plain C struct; all-zero bytes are a valid value that waitid
        // overwrites.
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        // SAFETY: `info` is a valid, exclusively borrowed siginfo_t for the call; WNOWAIT leaves
        // the child reapable.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(info.si_code);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn child_exit_is_waitable(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        // SAFETY: siginfo_t is a plain C struct; all-zero bytes are a valid value that waitid
        // overwrites.
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        // SAFETY: `info` is a valid, exclusively borrowed siginfo_t for the call; WNOWAIT leaves
        // the child reapable.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if result == 0 {
            // SAFETY: waitid returned 0, so `info` is populated (WNOHANG zeroes si_pid when nothing
            // changed) and readable.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Closes the parent's PTY slave on a thread of its own once the wrapped
/// child has exited. On macOS the last close of a slave waits up to 0.6 s for
/// the master to read the output still queued and then discards it, so
/// closing it on the thread that reads the master after a short command has
/// already exited would discard all of that command's output. While the
/// parent holds the slave, the child's exit there waits for its output to be
/// read instead, and this close then runs while the read loop drains the
/// master. The slave is closed at once when the child's pid is unknown, the
/// wait fails or no thread can be started.
///
/// Where the child's exit can end the session early (see
/// [`child_exit_notice`]), it also returns the notice through which the
/// waiter reports that exit, after it has closed the slave.
///
/// `own` is the slave descriptor of a session with no terminal on stdin (see
/// [`SlaveProbe`]). It holds the slave open in the place of `slave` from here
/// on and is closed wherever `slave` would be. `slave` itself is closed at
/// once, which is not the last close of the slave while `own` is open.
fn close_slave_after_child_exit(
    slave: Box<dyn SlavePty + Send>,
    pid: Option<u32>,
    own: Option<Arc<SlaveProbe>>,
) -> Option<Arc<ChildExitNotice>> {
    let own = own.map(SlaveProbeCloser);
    let slave = match own {
        Some(_) => {
            drop(slave);
            None
        }
        None => Some(slave),
    };
    let Some(pid) = pid else {
        drop(slave);
        return None;
    };
    let notice = child_exit_notice();
    // A failed spawn drops the closure, the slave and the reporter with it,
    // and a reporter dropped before the wait reports the exit as unknown.
    let mut reporter = notice.clone().map(|notice| ChildExitReporter {
        notice,
        exited: false,
    });
    let _ = thread::Builder::new().spawn(move || {
        let exit = wait_for_child_exit_without_reaping(pid as libc::pid_t);
        drop(own);
        drop(slave);
        if let Some(reporter) = reporter.as_mut() {
            reporter.exited = match exit {
                Ok(si_code) => child_has_exited(si_code),
                // Reaped before this wait began: the signal watcher took it
                // after an ending signal. It has exited all the same.
                Err(error) => error.raw_os_error() == Some(libc::ECHILD),
            };
        }
    });
    notice
}

/// Whether the read loop needs a notice of the child's exit, and if so the
/// notice that carries it from the waiter.
///
/// On Linux a PTY is not hung up when its session leader exits: a background
/// job the command left behind keeps the slave open, and reading the master
/// to EOF would keep the session (raw mode, no exit status) until that job
/// closes it. With the notice the read loop learns of the exit and ends once
/// a poll of the master shows nothing left queued. That needs two kernel
/// fixes: from Linux 4.7 (commit 0f40fbbcc34e) a poll of the master first
/// lets the kernel hand over output still on its way from the slave, so the
/// command's last bytes cannot look absent; from Linux 4.12 (commit
/// 77dae6134440) a flush on the slave no longer removes bytes the master has
/// already reported readable, so the read that follows such a poll cannot
/// block on a background job. Older kernels, a release that cannot be
/// parsed, and WSL1 (which reports 4.4) keep reading to EOF.
///
/// The early end also assumes the PTY's ordinary line discipline (N_TTY),
/// which hands written output to the master at once. A command that puts its
/// terminal into another discipline that can hold written output back (such
/// as N_HDLC with output stopped) can lose bytes it wrote successfully.
///
/// macOS revokes the terminal when the session leader exits, so EOF arrives
/// at once there. The notice distinguishes that final EOF from the transient
/// EOF produced when a living child revokes and reopens its terminal.
#[cfg(target_os = "linux")]
fn child_exit_notice() -> Option<Arc<ChildExitNotice>> {
    kernel_release()
        .is_some_and(|release| pty_drain_is_reliable(&release))
        .then(Default::default)
}

#[cfg(target_os = "macos")]
fn child_exit_notice() -> Option<Arc<ChildExitNotice>> {
    Some(Default::default())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn child_exit_notice() -> Option<Arc<ChildExitNotice>> {
    None
}

/// Hands the report of the child's exit from the waiter to the pipe the
/// read loop polls. The waiter starts with the child, but the pipe is only
/// made once everything else the session needs is open, since it is the
/// first thing to go without when descriptors run short; either may come
/// first, and whichever comes second writes the byte, once.
#[derive(Default)]
struct ChildExitNotice {
    state: Mutex<ChildExitState>,
}

#[derive(Default)]
enum ChildExitState {
    /// Neither the exit nor the pipe yet.
    #[default]
    Waiting,
    /// The child has exited; the pipe is not there yet.
    Exited,
    /// The wait ended without a real exit; the pipe is not there yet.
    Unknown,
    /// The pipe's write end, waiting for the exit.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", test)),
        allow(dead_code)
    )]
    Writer(OwnedFd),
    /// Settled: the byte was written, or the write end closed without one.
    Done,
}

impl ChildExitNotice {
    /// The waiter's report: whether the child really exited.
    fn report(&self, exited: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = match mem::take(&mut *state) {
            ChildExitState::Waiting if exited => ChildExitState::Exited,
            ChildExitState::Waiting => ChildExitState::Unknown,
            ChildExitState::Writer(exit_write) => {
                if exited {
                    write_exit_byte(exit_write);
                }
                ChildExitState::Done
            }
            settled => settled,
        };
    }

    /// Gives the notice the pipe's write end, to write to now if the child
    /// has already exited, or once it does. A write end that comes after an
    /// unknown end of the wait is closed without a byte.
    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    fn install(&self, exit_write: OwnedFd) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = match mem::take(&mut *state) {
            ChildExitState::Waiting => ChildExitState::Writer(exit_write),
            ChildExitState::Exited => {
                write_exit_byte(exit_write);
                ChildExitState::Done
            }
            _ => ChildExitState::Done,
        };
    }
}

/// The waiter's side of a [`ChildExitNotice`]. It reports when it is
/// dropped, so a waiter thread that never ran reports an unknown end.
struct ChildExitReporter {
    notice: Arc<ChildExitNotice>,
    exited: bool,
}

impl Drop for ChildExitReporter {
    fn drop(&mut self) {
        self.notice.report(self.exited);
    }
}

/// Writes the one byte that reports the child's exit and closes the pipe.
fn write_exit_byte(exit_write: OwnedFd) {
    let mut exit_write = std::fs::File::from(exit_write);
    loop {
        // An unread pipe end that is already closed only fails the write.
        match exit_write.write(&[1]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}

/// Whether a waitid `si_code` reports the end of the process: a normal exit,
/// death by a signal, or death by a signal with a core dump. waitid also
/// reports a child that made prismtty its tracer when it stops, and that
/// child is alive.
fn child_has_exited(si_code: libc::c_int) -> bool {
    matches!(
        si_code,
        libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
    )
}

/// The running kernel's release, as `uname -r` prints it.
#[cfg(target_os = "linux")]
fn kernel_release() -> Option<String> {
    // SAFETY: utsname is a plain C struct of byte arrays; all-zero bytes are a
    // valid value that uname overwrites.
    let mut name = unsafe { mem::zeroed::<libc::utsname>() };
    // SAFETY: `name` is a valid, exclusively borrowed utsname for the call.
    if unsafe { libc::uname(&mut name) } != 0 {
        return None;
    }
    // SAFETY: uname filled `release` with a NUL-terminated string that lives
    // as long as `name`.
    let release = unsafe { std::ffi::CStr::from_ptr(name.release.as_ptr()) };
    Some(release.to_string_lossy().into_owned())
}

/// Whether a Linux kernel release (`6.8.0-110-generic`) is 4.12 or newer, the
/// first release with both fixes [`child_exit_notice`] needs. A release that
/// does not start with `major.minor` counts as older.
#[cfg(any(target_os = "linux", test))]
fn pty_drain_is_reliable(release: &str) -> bool {
    let mut parts = release.splitn(2, '.');
    let major = parts.next().unwrap_or_default();
    let minor_digits = parts
        .next()
        .unwrap_or_default()
        .split(|character: char| !character.is_ascii_digit())
        .next()
        .unwrap_or_default();
    if major.is_empty() || !major.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match (major.parse::<u64>(), minor_digits.parse::<u64>()) {
        (Ok(major), Ok(minor)) => (major, minor) >= (4, 12),
        _ => false,
    }
}

/// How many bytes the reader still returns once it has seen the child exit:
/// what the PTY has queued then (about 20 KiB at most on Linux 6.8) and
/// whatever a leftover background job adds while it is read. The limit only
/// ends a session whose leftover job never stops writing.
#[cfg(any(target_os = "linux", test))]
const CHILD_EXIT_READ_LIMIT: usize = 1024 * 1024;

/// What a poll of the PTY master reported.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
enum MasterReadiness {
    /// Output to read, with or without a hangup behind it.
    Data,
    /// Every slave descriptor is closed and nothing is left to read. A
    /// blocking read is not safe here: a process that opens the slave again
    /// before it starts would make it wait for that process.
    HungUp,
    /// Nothing to read yet.
    Quiet,
    /// The descriptor is invalid or reported an error.
    Failed,
}

#[cfg(any(target_os = "linux", test))]
fn master_readiness(revents: libc::c_short) -> MasterReadiness {
    if revents & libc::POLLNVAL != 0 {
        MasterReadiness::Failed
    } else if revents & libc::POLLIN != 0 {
        MasterReadiness::Data
    } else if revents & libc::POLLERR != 0 {
        MasterReadiness::Failed
    } else if revents & libc::POLLHUP != 0 {
        MasterReadiness::HungUp
    } else {
        MasterReadiness::Quiet
    }
}

/// Polls `fds` for input and returns each one's `revents`, retrying a poll a
/// signal interrupted.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn poll_input<const N: usize>(
    fds: [RawFd; N],
    timeout_ms: libc::c_int,
) -> io::Result<[libc::c_short; N]> {
    let mut poll_fds = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: `poll_fds` is a valid, exclusively borrowed array of N
        // initialized entries and the count passed matches it.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) };
        if ready >= 0 {
            return Ok(poll_fds.map(|poll_fd| poll_fd.revents));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn master_poll_failed() -> io::Error {
    io::Error::other("polling the PTY master failed")
}

/// Reads the PTY master like the plain reader until the wrapped child has
/// exited, and after that only what the PTY still has queued, so the session
/// ends with the child even while something else keeps the slave open (see
/// [`child_exit_notice`]). `master` is the descriptor `inner` reads, polled
/// as well. The child's exit arrives as one byte on `exit_read`; a pipe
/// closed without a byte leaves plain reads to EOF.
#[cfg(any(target_os = "linux", test))]
struct ChildExitReader<R, E = std::fs::File> {
    inner: R,
    master: RawFd,
    exit_read: Option<E>,
    /// Bytes still to return once the exit is seen; `None` until then.
    remaining: Option<usize>,
    exit_seen: Arc<AtomicBool>,
}

#[cfg(any(target_os = "linux", test))]
impl<R: Read, E: Read + AsRawFd> ChildExitReader<R, E> {
    fn new(inner: R, master: RawFd, exit_read: E, exit_seen: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            master,
            exit_read: Some(exit_read),
            remaining: None,
            exit_seen,
        }
    }

    /// One read once the exit is seen: what is queued now, never more than
    /// the bytes still allowed, and the end once nothing is queued.
    fn read_queued(&mut self, buf: &mut [u8], remaining: usize) -> io::Result<usize> {
        let [master] = poll_input([self.master], 0)?;
        match master_readiness(master) {
            MasterReadiness::Data => {
                let limit = buf.len().min(remaining);
                let read = self.inner.read(&mut buf[..limit])?;
                self.remaining = Some(if read == 0 { 0 } else { remaining - read });
                Ok(read)
            }
            MasterReadiness::HungUp | MasterReadiness::Quiet => {
                self.remaining = Some(0);
                Ok(0)
            }
            MasterReadiness::Failed => Err(master_poll_failed()),
        }
    }
}

/// Reads the one byte of the exit pipe: true for the byte, false for a pipe
/// closed without one.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn read_exit_byte(exit_read: &mut impl Read) -> io::Result<bool> {
    let mut byte = [0_u8; 1];
    loop {
        match exit_read.read(&mut byte) {
            Ok(read) => return Ok(read == 1),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Delay between reads after a macOS PTY master returns EOF while its child is
/// still alive. A revoked master can return EOF continuously until the child
/// reopens the slave, so an immediate retry would spin a CPU.
#[cfg(any(target_os = "macos", test))]
const TRANSIENT_EOF_RETRY_MS: libc::c_int = 20;

/// Keeps a transient macOS PTY EOF below the stream layer. The exit pipe is
/// written only after the child has exited; until then a zero-byte master read
/// waits before trying again. Keeping that EOF here preserves the highlighter,
/// detector and incomplete-control-sequence state for output after a reopen.
#[cfg(any(target_os = "macos", test))]
struct TransientEofReader<R, E = std::fs::File> {
    inner: R,
    exit_read: E,
    /// Whether data was returned since the last idle report. The stream gets
    /// one idle turn per quiet episode, like one quiet check on a terminal
    /// that is not revoked; a stream that never received data gets none.
    data_since_idle: bool,
    provisional_eof_started: Option<Instant>,
}

#[cfg(any(target_os = "macos", test))]
impl<R, E> TransientEofReader<R, E> {
    fn new(inner: R, exit_read: E) -> Self {
        Self {
            inner,
            exit_read,
            data_since_idle: false,
            provisional_eof_started: None,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl<R: Read, E: Read + AsRawFd> Read for TransientEofReader<R, E> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let read = self.inner.read(buf)?;
            if read != 0 {
                self.data_since_idle = true;
                self.provisional_eof_started = None;
                return Ok(read);
            }
            let timeout_ms = if self.data_since_idle {
                let started = self
                    .provisional_eof_started
                    .get_or_insert_with(Instant::now);
                let remaining = PROGRAM_OUTPUT_HOLDBACK.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    self.data_since_idle = false;
                    self.provisional_eof_started = None;
                    return Err(provisional_eof_idle());
                }
                let remaining_ms = libc::c_int::try_from(remaining.as_micros().div_ceil(1000))
                    .unwrap_or(libc::c_int::MAX);
                remaining_ms.min(TRANSIENT_EOF_RETRY_MS)
            } else {
                TRANSIENT_EOF_RETRY_MS
            };
            let [exit] = poll_input([self.exit_read.as_raw_fd()], timeout_ms)?;
            if exit != 0 {
                // A byte means a real child exit. A pipe closed without one
                // means the waiter could not establish the exit; preserve the
                // old EOF behavior rather than waiting without an end notice.
                let _ = read_exit_byte(&mut self.exit_read)?;
                return Ok(0);
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
impl<R: Read, E: Read + AsRawFd> Read for ChildExitReader<R, E> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(remaining) = self.remaining {
                if remaining == 0 {
                    return Ok(0);
                }
                return self.read_queued(buf, remaining);
            }
            let Some(exit_read) = self.exit_read.as_mut() else {
                return self.inner.read(buf);
            };
            let [master, exit] = poll_input([self.master, exit_read.as_raw_fd()], -1)?;
            if exit != 0 {
                // The exit is taken first even when the same poll also shows
                // output: that output is then read, and counted, as queued.
                // A master that looked empty in this poll is polled again
                // before the end, since the child's last write may have
                // landed after it.
                if read_exit_byte(exit_read)? {
                    self.remaining = Some(CHILD_EXIT_READ_LIMIT);
                    self.exit_seen.store(true, Ordering::Release);
                } else {
                    self.exit_read = None;
                }
                continue;
            }
            match master_readiness(master) {
                MasterReadiness::Data => return self.inner.read(buf),
                MasterReadiness::HungUp => {
                    self.remaining = Some(0);
                    return Ok(0);
                }
                MasterReadiness::Quiet => {}
                MasterReadiness::Failed => return Err(master_poll_failed()),
            }
        }
    }
}

/// The PTY master read as portable-pty's reader reads it, where EIO (every
/// slave descriptor closed) is the end, from a descriptor of its own that the
/// read loop, and on Linux [`ChildExitReader`], can also poll.
struct MasterFile(std::fs::File);

impl Read for MasterFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(0),
            result => result,
        }
    }
}

/// The reader of the PTY master and the descriptor it reads: a duplicate of
/// the master of its own, which costs the same one descriptor as
/// portable-pty's reader. Off the terminal the read loop polls it to draw a
/// held tail once the output is quiet; on Linux with a [`ChildExitNotice`],
/// [`ChildExitReader`] polls it to end at the child's exit.
fn master_reader(
    master: &dyn portable_pty::MasterPty,
) -> anyhow::Result<(Box<dyn Read + Send>, RawFd)> {
    let file = std::fs::File::from(dup_master_fd(master)?);
    let fd = file.as_raw_fd();
    Ok((Box::new(MasterFile(file)), fd))
}

/// Puts [`ChildExitReader`] in front of the master reader so that the session
/// ends at the child's exit, and tells the session so that it stops holding
/// back output for the child once it has exited. It runs after everything
/// else the session needs is open, and the pipe is all it adds: without one
/// (no descriptors left, or no notice) the reader reads to EOF as before.
///
/// The pipe's read end is returned as well, for a reader in front that waits
/// on its own and must stop waiting when the child exits (see
/// [`EndOfInputReader`]).
#[cfg(target_os = "linux")]
fn end_reads_at_child_exit(
    reader: Box<dyn Read + Send>,
    master: RawFd,
    child_exit: Option<Arc<ChildExitNotice>>,
    prepared: &mut PreparedSession<'_>,
) -> (Box<dyn Read + Send>, Option<Arc<std::fs::File>>) {
    let Some(child_exit) = child_exit else {
        return (reader, None);
    };
    let Ok((exit_read, exit_write)) = pipe_fds() else {
        return (reader, None);
    };
    // SAFETY: both descriptors were just created by pipe_fds and nothing else
    // owns them.
    let (exit_read, exit_write) = unsafe {
        (
            OwnedFd::from_raw_fd(exit_read),
            OwnedFd::from_raw_fd(exit_write),
        )
    };
    child_exit.install(exit_write);
    let exit_read = Arc::new(std::fs::File::from(exit_read));
    let exit_seen = Arc::new(AtomicBool::new(false));
    prepared.end_holdback_at_child_exit(Arc::clone(&exit_seen));
    (
        Box::new(ChildExitReader::new(
            reader,
            master,
            Arc::clone(&exit_read),
            exit_seen,
        )),
        Some(exit_read),
    )
}

/// macOS can report EOF once when a living child revokes its terminal, then
/// deliver output after the child reopens it. Keep reading until the existing
/// child waiter reports the real exit, with a delay between zero-byte reads.
#[cfg(target_os = "macos")]
fn end_reads_at_child_exit(
    reader: Box<dyn Read + Send>,
    _master: RawFd,
    child_exit: Option<Arc<ChildExitNotice>>,
    _prepared: &mut PreparedSession<'_>,
) -> (Box<dyn Read + Send>, Option<Arc<std::fs::File>>) {
    let Some(child_exit) = child_exit else {
        return (reader, None);
    };
    let Ok((exit_read, exit_write)) = pipe_fds() else {
        return (reader, None);
    };
    // SAFETY: both descriptors were just created by pipe_fds and nothing else
    // owns them.
    let (exit_read, exit_write) = unsafe {
        (
            OwnedFd::from_raw_fd(exit_read),
            OwnedFd::from_raw_fd(exit_write),
        )
    };
    child_exit.install(exit_write);
    let exit_read = Arc::new(std::fs::File::from(exit_read));
    (
        Box::new(TransientEofReader::new(reader, Arc::clone(&exit_read))),
        Some(exit_read),
    )
}

/// Other terminals end the session at EOF, so their readers stay unchanged.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn end_reads_at_child_exit(
    reader: Box<dyn Read + Send>,
    _master: RawFd,
    _child_exit: Option<Arc<ChildExitNotice>>,
    _prepared: &mut PreparedSession<'_>,
) -> (Box<dyn Read + Send>, Option<Arc<std::fs::File>>) {
    (reader, None)
}

/// How the wrapped child ended: the exit byte prismtty reports for it, and
/// the raw wait status when prismtty reaped it with waitpid.
struct ChildExit {
    code: u8,
    wait_status: Option<libc::c_int>,
}

/// Whether a raw wait status says the process was killed by SIGINT.
fn killed_by_sigint(wait_status: Option<libc::c_int>) -> bool {
    wait_status
        .is_some_and(|status| libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGINT)
}

/// Reaps the wrapped child and returns how it ended. Waits without reaping
/// first so the process-group id remains signalable while the PTY read loop is
/// ending, then serializes the final reap with signal forwarding. This closes
/// the otherwise orphan-prone gap between PTY EOF and child exit.
fn reap_child(
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
) -> Result<ChildExit, CliError> {
    if let Some(pid) = child.process_id() {
        let pid = pid as libc::pid_t;
        // This wait fails with ECHILD when the signal watcher reaped the
        // child first; the outcome it published says how the child ended.
        let waited = wait_for_child_exit_without_reaping(pid);
        let mut reap_state = forward_child_lock();
        if let ReapState::Ended(outcome) = *reap_state {
            return Ok(outcome.child_exit());
        }
        waited?;
        let mut status: libc::c_int = 0;
        // SAFETY: `status` is a valid, exclusively borrowed c_int for the call.
        let reaped = if unsafe { libc::waitpid(pid, &mut status, 0) } == -1 {
            Err(io::Error::last_os_error())
        } else {
            *reap_state = ReapState::Reaped(status);
            Ok(ChildExit {
                code: exit_code_from_wait(status),
                wait_status: Some(status),
            })
        };
        FORWARD_CHILD_PID.store(0, Ordering::SeqCst);
        return Ok(reaped?);
    }
    let status = child.wait()?;
    Ok(ChildExit {
        code: exit_code_byte(status.exit_code()),
        wait_status: None,
    })
}

/// Grace period between the polite SIGHUP and the SIGKILL escalation when the
/// wrapped child must be terminated on a failure path.
const CHILD_EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long a shell gets to pass a late hangup to jobs outside its process
/// group before the existing SIGKILL escalation. This time comes out of the
/// bounded reap window, not the original exit grace.
const HANGUP_EXIT_GRACE: Duration = Duration::from_millis(300);

struct GroupEnd {
    leader_status: Option<libc::c_int>,
    hangup_sent: bool,
}

/// If the leader is waitable, kills what remains in its group before reaping
/// it and returns the result. ECHILD is also a completed result; another
/// error, or a leader that is still running, leaves the caller waiting.
fn reap_waitable_process_group_leader(
    pid: libc::pid_t,
    status: &mut libc::c_int,
    hangup_sent: bool,
) -> Option<GroupEnd> {
    match child_exit_is_waitable(pid) {
        Ok(true) => {
            // Keep the leader waitable until the final group signal so its
            // process-group id cannot be reused while descendants remain.
            // SAFETY: kill has no memory-safety preconditions; the leader is still unreaped, so
            // its group id has not been reused.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            // SAFETY: `status` is a valid, exclusively borrowed c_int for the call.
            let reaped = unsafe { libc::waitpid(pid, status, 0) } == pid;
            Some(GroupEnd {
                leader_status: reaped.then_some(*status),
                hangup_sent,
            })
        }
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => Some(GroupEnd {
            leader_status: None,
            hangup_sent,
        }),
        Ok(false) | Err(_) => None,
    }
}

/// Terminates and reaps the wrapped child on a failure path without risking a
/// hang. Signals go to the child's process group (it is a PTY session leader,
/// so its pgid equals its pid), escalating from SIGHUP — which the child may
/// ignore — to SIGKILL. Every wait is bounded: a child blocked writing to an
/// undrained PTY sits in uninterruptible sleep (macOS), where even SIGKILL is
/// not acted on, and an unbounded reap would wedge the whole session. If the
/// child still cannot be reaped, give up; the process is exiting and init
/// will reap the remains.
fn terminate_and_reap_child(child: &mut Box<dyn portable_pty::Child + Send + Sync>) {
    let Some(pid) = child.process_id() else {
        let _ = child.try_wait();
        return;
    };
    terminate_and_reap_process_group(pid as libc::pid_t, libc::SIGHUP, Instant::now() + END_LIMIT);
}

/// Returns the leader's raw wait status when this call reaped it, and whether
/// it sent a late hangup. The leader has `CHILD_EXIT_GRACE` to exit, never
/// past `deadline`. If it is still running after a signal other than SIGHUP,
/// its group then gets a short hangup grace so a shell can hang up its other
/// jobs. What remains is killed and the leader is reaped until `deadline`.
fn terminate_and_reap_process_group(
    pid: libc::pid_t,
    initial_signal: libc::c_int,
    deadline: Instant,
) -> GroupEnd {
    // SAFETY: kill has no memory-safety preconditions; `pid` is the wrapped session leader, so
    // `-pid` is its process group.
    unsafe {
        libc::kill(-pid, initial_signal);
    }
    let mut status: libc::c_int = 0;
    let grace_end = (Instant::now() + CHILD_EXIT_GRACE).min(deadline);
    while Instant::now() < grace_end {
        if let Some(group_end) = reap_waitable_process_group_leader(pid, &mut status, false) {
            return group_end;
        }
        thread::sleep(Duration::from_millis(20));
    }

    #[cfg(test)]
    pause_after_child_exit_grace_for_test();
    if let Some(group_end) = reap_waitable_process_group_leader(pid, &mut status, false) {
        return group_end;
    }

    let hangup_sent = initial_signal != libc::SIGHUP
        // SAFETY: kill has no memory-safety preconditions; the leader is still unreaped, so
        // its group id has not been reused.
        && unsafe { libc::kill(-pid, libc::SIGHUP) } == 0;
    if hangup_sent {
        let hangup_end = (Instant::now() + HANGUP_EXIT_GRACE).min(deadline);
        while Instant::now() < hangup_end {
            if let Some(group_end) =
                reap_waitable_process_group_leader(pid, &mut status, hangup_sent)
            {
                return group_end;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    // SAFETY: kill has no memory-safety preconditions; the group id and pid belong to the still-
    // unreaped wrapped child.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
    while Instant::now() < deadline {
        // SAFETY: `status` is a valid, exclusively borrowed c_int for the call.
        match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
            0 => thread::sleep(Duration::from_millis(20)),
            reaped if reaped == pid => {
                return GroupEnd {
                    leader_status: Some(status),
                    hangup_sent,
                };
            }
            _ if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) => break,
            _ => thread::sleep(Duration::from_millis(20)),
        }
    }
    GroupEnd {
        leader_status: None,
        hangup_sent,
    }
}

/// Claims failure-path cleanup under the same lock used by signal forwarding.
/// A signal watcher either wins the lock and owns termination, or waits until
/// this path has reaped the child and cleared the registered pid. A child
/// that was already reaped is left alone: its group was torn down then, and
/// its group id may since belong to other processes.
fn terminate_and_reap_registered_child(child: &mut Box<dyn portable_pty::Child + Send + Sync>) {
    let reap_state = forward_child_lock();
    if *reap_state != ReapState::Unreaped {
        return;
    }
    FORWARD_CHILD_PID.store(0, Ordering::SeqCst);
    terminate_and_reap_child(child);
    drop(reap_state);
}

/// Passes a fallible post-spawn setup step through; on failure, terminates and
/// reaps the just-spawned child so an early error cannot orphan it or hang on
/// a child that ignores SIGHUP.
fn cleanup_child_on_err<T, E>(
    result: Result<T, E>,
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
) -> Result<T, E> {
    if result.is_err() {
        terminate_and_reap_registered_child(child);
    }
    result
}

/// Forwards a signal received by prismtty to the wrapped child's process group
/// so a `kill` of prismtty reaches the child instead of orphaning it. The child
/// is a PTY session leader, so its process-group id equals its pid.
fn forward_signal_to_child(signal: u8) {
    let _guard = forward_child_lock();
    let pid = FORWARD_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill has no memory-safety preconditions; `pid` was read under
        // `forward_child_lock`, which serializes it with reaping.
        unsafe {
            libc::kill(-pid, libc::c_int::from(signal));
        }
    }
}

fn process_group_exists(pid: libc::pid_t) -> bool {
    // SAFETY: kill with signal 0 has no memory-safety preconditions and only checks that the group
    // exists.
    if unsafe { libc::kill(-pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Passes a message signal to the command prismtty started, and to nothing
/// else in its group, while that command is registered and not yet reaped.
fn forward_message_to_command(signal: libc::c_int) {
    let _guard = forward_child_lock();
    let pid = FORWARD_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill has no memory-safety preconditions; `pid` was read under
        // `forward_child_lock`, which serializes it with reaping.
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

/// Forwards an ending signal to the wrapped PTY process group, allows a
/// bounded graceful exit, then kills any signal-immune descendants and reaps
/// the process-group leader, as 1.4.0 did, all by `deadline`. Publishes the
/// outcome in the same critical section as the reap, and returns it. The
/// leader's status is the one this reap took, or the one `reap_child` left
/// when the main thread reaped the leader first, in which case no group
/// signal is sent.
fn end_registered_child(
    signal: libc::c_int,
    deadline: Instant,
    normal_end_bounded: bool,
) -> EndOutcome {
    let mut reap_state = forward_child_lock();
    let pid = FORWARD_CHILD_PID.load(Ordering::SeqCst);
    let group_end = if pid > 0 {
        FORWARD_CHILD_PID.store(0, Ordering::SeqCst);
        terminate_and_reap_process_group(pid, signal, deadline)
    } else if let ReapState::Reaped(status) = *reap_state {
        GroupEnd {
            leader_status: Some(status),
            hangup_sent: false,
        }
    } else {
        GroupEnd {
            leader_status: None,
            hangup_sent: false,
        }
    };
    let owner = if group_end.hangup_sent {
        EndOwner::Watcher
    } else {
        end_owner(group_end.leader_status, normal_end_bounded)
    };
    let outcome = EndOutcome {
        signal,
        leader_status: group_end.leader_status,
        deadline,
        owner,
    };
    publish_end_outcome(&mut reap_state, outcome);
    outcome
}

/// Publishes the watcher's outcome, under the reap lock that `reap_state`
/// holds. The command's status goes out first in `PUBLISHED_LEADER_STATUS`,
/// which the limit's watchdog reads without that lock.
fn publish_end_outcome(reap_state: &mut ReapState, outcome: EndOutcome) {
    PUBLISHED_LEADER_STATUS.store(
        encode_published_status(outcome.leader_status),
        Ordering::SeqCst,
    );
    *reap_state = ReapState::Ended(outcome);
}

/// What the limit's watchdog needs of the published outcome, which is all
/// `end_abruptly` decides from besides the signal the watchdog already has:
/// the command's raw wait status, or that the command was not collected.
/// It is one value, written once by `publish_end_outcome` before the outcome
/// under the reap lock, so a watcher delayed while it still holds that lock
/// cannot keep it from the watchdog. 0 until then; `set_forward_child_pid`
/// clears it for the next child.
static PUBLISHED_LEADER_STATUS: AtomicU64 = AtomicU64::new(0);
const STATUS_PUBLISHED: u64 = 1 << 63;
const STATUS_COLLECTED: u64 = 1 << 62;

fn encode_published_status(leader_status: Option<libc::c_int>) -> u64 {
    STATUS_PUBLISHED | leader_status.map_or(0, |status| STATUS_COLLECTED | u64::from(status as u32))
}

/// The command's status as the watcher published it: `None` before it did,
/// `Some(None)` when it could not collect the command.
fn published_leader_status() -> Option<Option<libc::c_int>> {
    published_leader_status_from(PUBLISHED_LEADER_STATUS.load(Ordering::SeqCst))
}

fn published_leader_status_from(value: u64) -> Option<Option<libc::c_int>> {
    (value & STATUS_PUBLISHED != 0)
        .then(|| (value & STATUS_COLLECTED != 0).then_some(value as u32 as libc::c_int))
}

/// Who ends the process once the watcher has taken an ending signal: the main
/// thread after a normal end, or an abrupt exit from the watcher or the
/// limit's watchdog. Only the first claim counts.
static EXIT_CLAIM: AtomicI32 = AtomicI32::new(0);
const EXIT_AFTER_NORMAL_END: i32 = 1;
const EXIT_ABRUPTLY: i32 = 2;

fn claim_exit(by: i32) -> bool {
    EXIT_CLAIM
        .compare_exchange(0, by, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Waits for the thread that claimed the exit to end the process.
fn wait_for_the_claimed_exit() -> ! {
    loop {
        thread::park();
    }
}

/// Starts one deadline thread. Its monotonic deadline keeps advancing during
/// a process-wide SIGSTOP, but the thread cannot act until the process resumes;
/// it fires then if the deadline already passed.
fn start_deadline_watchdog(
    name: &'static str,
    deadline: Instant,
    at_deadline: impl FnOnce() + Send + 'static,
) -> bool {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            loop {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                thread::sleep(deadline - now);
            }
            at_deadline();
        })
        .is_ok()
}

/// Bounds the end of a session from outside every thread that can block in
/// it: at `deadline`, unless the main thread has claimed the exit, the
/// process ends abruptly (see `end_at_deadline`). Returns false when its
/// thread cannot be started; the end is then abrupt at once.
fn start_end_watchdog(signal: libc::c_int, deadline: Instant, sigint_left_default: bool) -> bool {
    start_deadline_watchdog("end limit", deadline, move || {
        end_at_deadline(signal, sigint_left_default);
    })
}

/// The source watcher failure path has twice the ordinary signal deadline.
/// It covers a spawn crossing, stream return, terminal restore, child cleanup,
/// or watcher join that does not finish before that wall-clock deadline. The
/// watchdog itself cannot run while the whole process is stopped.
const WATCHER_FAILURE_LIMIT: Duration = Duration::from_secs(8);
#[cfg(test)]
static WATCHER_FAILURE_LIMIT_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static STALL_BEFORE_WATCHER_FAILURE_RESTORE: AtomicBool = AtomicBool::new(false);

struct WatcherFailureRecord {
    kind: io::ErrorKind,
    source: String,
    restore: Option<String>,
}

struct WatcherFailureState {
    started: AtomicBool,
    record: Mutex<Option<WatcherFailureRecord>>,
    complete: AtomicBool,
}

impl WatcherFailureState {
    fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
            record: Mutex::new(None),
            complete: AtomicBool::new(false),
        }
    }

    fn failed(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    fn begin(self: &Arc<Self>, error: io::Error) {
        let limit = WATCHER_FAILURE_LIMIT;
        #[cfg(test)]
        let limit = {
            let milliseconds = WATCHER_FAILURE_LIMIT_MS.load(Ordering::SeqCst);
            if milliseconds == 0 {
                limit
            } else {
                Duration::from_millis(milliseconds)
            }
        };
        self.begin_with_limit(error, limit);
    }

    fn begin_with_limit(self: &Arc<Self>, error: io::Error, limit: Duration) {
        if self
            .started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        *self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(WatcherFailureRecord {
            kind: error.kind(),
            source: error.to_string(),
            restore: None,
        });
        let state = Arc::clone(self);
        let deadline = Instant::now() + limit;
        if !start_deadline_watchdog("signal watcher limit", deadline, move || {
            if !state.complete.load(Ordering::SeqCst) {
                // SAFETY: this is the last resort for a cleanup path that did
                // not return; _exit deliberately skips all destructors.
                unsafe { libc::_exit(1) }
            }
        }) {
            // Do not enter a potentially unbounded restore without its limit.
            // SAFETY: _exit never returns.
            unsafe { libc::_exit(1) }
        }
    }

    fn add_restore_error(&self, error: &io::Error) {
        if let Some(record) = self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            record.restore = Some(error.to_string());
        }
    }

    fn error(&self) -> Option<io::Error> {
        self.record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|record| {
                let message = record.restore.as_ref().map_or_else(
                    || record.source.clone(),
                    |restore| {
                        format!(
                            "{}; terminal restoration also failed: {restore}",
                            record.source
                        )
                    },
                );
                io::Error::new(record.kind, message)
            })
    }

    fn mark_complete(&self) {
        self.complete.store(true, Ordering::SeqCst);
    }
}

/// The limit's end, at the deadline. It ends the way the command's status
/// that the watcher published decides, as `end_abruptly` does for the
/// watcher, so a SIGINT that killed the command still ends prismtty by
/// SIGINT; it reads that status without the reap lock. When the watcher has
/// published nothing by the deadline (it has not collected the command, or
/// collected it only an instant before and not yet published), the end is
/// 128 plus `signal`.
fn end_at_deadline(signal: libc::c_int, sigint_left_default: bool) {
    let outcome = EndOutcome {
        signal,
        leader_status: published_leader_status().flatten(),
        deadline: Instant::now(),
        owner: EndOwner::Watcher,
    };
    end_abruptly(&outcome, sigint_left_default);
}

/// Ends the process at once after an ending signal, as 1.4.0 did. SIGINT that
/// killed the command it was forwarded to (Ctrl-C with stdin redirected,
/// `kill -INT`) ends prismtty the same way; anything else exits with 128 plus
/// the signal prismtty was sent, whatever the command then died from.
fn end_abruptly(outcome: &EndOutcome, sigint_left_default: bool) -> ! {
    if !claim_exit(EXIT_ABRUPTLY) {
        wait_for_the_claimed_exit();
    }
    // This runs on the watcher, the limit's or the stopping thread, not in a
    // signal handler.
    unregister_before_exit();
    if outcome.signal == libc::SIGINT
        && sigint_left_default
        && killed_by_sigint(outcome.leader_status)
    {
        die_from_signal(libc::SIGINT);
    }
    // SAFETY: _exit never returns and skips destructors by design: the terminal was restored,
    // the child reaped or given up on, and the pid file removed above.
    unsafe { libc::_exit(128 + outcome.signal) }
}

/// Once an End is recorded, SIGUSR1 and SIGUSR2 are no longer passed on,
/// and a thread that runs the handler for one of them blocks both for itself
/// from then on, through the mask it resumes with: it takes no more of them
/// unless it puts back a mask it saved earlier (`restore_terminal_attrs`,
/// `SessionSignalMask`), and then one more of each. Without this, a flood of
/// them that outran the handler kept the thread it landed on (the main
/// thread, which finishes the session) running the handler, so the normal
/// end never went on and the limit ended it with 128 plus the signal; and the
/// watcher could not take the End while it waited for the reap lock that
/// thread held.
///
/// Their actions are not changed for this: on macOS, an action changed while
/// one of them is being delivered on another thread can be read by the kernel
/// after it chose to deliver it, and SIG_IGN read there makes it call address
/// 1, a crash. Blocked, they stay pending until the process exits; they are
/// never given back once an End is recorded (see `MessageGate`).
/// Async-signal-safe: `sigaddset` on the context the kernel gave the handler.
fn block_messages_on_return(context: *mut libc::c_void) {
    if let Some(mask) = resumed_mask(context) {
        // SAFETY: `mask` points into the context the kernel passed to this handler, valid until
        // the handler returns; sigaddset is async-signal-safe.
        unsafe {
            libc::sigaddset(mask, libc::SIGUSR1);
            libc::sigaddset(mask, libc::SIGUSR2);
        }
    }
}

/// The mask that the thread a handler interrupted resumes with, in the
/// context passed to an SA_SIGINFO handler.
#[cfg(target_os = "macos")]
fn resumed_mask(context: *mut libc::c_void) -> Option<*mut libc::sigset_t> {
    /// The head of Darwin's `struct __darwin_ucontext`
    /// (`sys/_types/_ucontext.h`), the same on arm64 and x86_64; the libc
    /// crate has no `ucontext_t` for Apple targets.
    #[repr(C)]
    struct UcontextHead {
        _onstack: libc::c_int,
        uc_sigmask: libc::sigset_t,
    }
    let head = context.cast::<UcontextHead>();
    // SAFETY: a non-null context from the kernel starts with this head.
    (!head.is_null()).then(|| unsafe { std::ptr::addr_of_mut!((*head).uc_sigmask) })
}

/// The mask that the thread a handler interrupted resumes with, in the
/// context passed to an SA_SIGINFO handler.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn resumed_mask(context: *mut libc::c_void) -> Option<*mut libc::sigset_t> {
    let context = context.cast::<libc::ucontext_t>();
    // SAFETY: a non-null context from the kernel is a ucontext_t.
    (!context.is_null()).then(|| unsafe { std::ptr::addr_of_mut!((*context).uc_sigmask) })
}

/// Elsewhere (Linux on other architectures, Android, other systems) the
/// layout has not been run here: the messages are then still not passed on
/// after an End, but each one is taken.
#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
fn resumed_mask(_context: *mut libc::c_void) -> Option<*mut libc::sigset_t> {
    None
}

/// The watcher's side of an ending signal. The limit is armed first, before
/// anything here that can block; then the terminal is restored and the group
/// torn down as in 1.4.0. A command that exited by itself leaves the rest of
/// the end to the main thread; anything else ends the process here.
fn end_session_after_signal(
    signal: libc::c_int,
    raw_mode_state: &Mutex<RawModeLifecycle>,
    sigint_left_default: bool,
) {
    #[cfg(test)]
    pause_at_end_entry_for_test();
    let deadline = Instant::now() + END_LIMIT;
    let bounded = start_end_watchdog(signal, deadline, sigint_left_default);
    if let Err(error) = terminate_raw_mode_from_signal_state(raw_mode_state) {
        warn(format_args!(
            "prismtty: could not restore terminal before exit: {error}"
        ));
    }
    let outcome = end_registered_child(signal, deadline, bounded);
    if outcome.owner == EndOwner::Watcher {
        end_abruptly(&outcome, sigint_left_default);
    }
}

/// How the process ends after the watcher took an ending signal, decided by
/// the main thread from the one published outcome once the watcher has been
/// joined. `normal_end` is the command's code when the normal end completed.
/// The main thread claims the exit only after its last step that can block,
/// and when it loses the claim the watchdog is ending the process.
fn exit_after_end_signal(outcome: &EndOutcome, normal_end: Option<u8>) -> ExitCode {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let (claim, code) = match normal_end {
        Some(code) if outcome.owner == EndOwner::NormalEnd && Instant::now() < outcome.deadline => {
            (EXIT_AFTER_NORMAL_END, code)
        }
        _ => (EXIT_ABRUPTLY, outcome.abrupt_code()),
    };
    if !claim_exit(claim) {
        wait_for_the_claimed_exit();
    }
    ExitCode::from(code)
}

fn wake_main_loop_after_input_failure() {
    let _guard = forward_child_lock();
    let pid = FORWARD_CHILD_PID.load(Ordering::SeqCst);
    if pid <= 0 {
        return;
    }
    // SAFETY: kill has no memory-safety preconditions; `pid` was read under `forward_child_lock`,
    // which serializes it with reaping.
    unsafe {
        libc::kill(-pid, libc::SIGHUP);
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline && process_group_exists(pid) {
        thread::sleep(Duration::from_millis(10));
    }
    if process_group_exists(pid) {
        // SAFETY: kill has no memory-safety preconditions; `pid` was read under
        // `forward_child_lock`, which serializes it with reaping.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn record_input_worker_failure(
    state: &Mutex<Option<io::Error>>,
    error: io::Error,
    wake_session: impl FnOnce(),
) {
    let mut stored = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if stored.is_none() {
        *stored = Some(error);
    }
    drop(stored);
    wake_session();
}

fn run_input_worker(
    state: &Mutex<Option<io::Error>>,
    body: impl FnOnce() -> io::Result<()>,
    wake_session: impl FnOnce(),
) {
    let error = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_) => io::Error::other("input forwarding thread stopped unexpectedly (panic)"),
    };
    record_input_worker_failure(state, error, wake_session);
}

fn take_input_worker_failure(state: &Mutex<Option<io::Error>>) -> Option<io::Error> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn with_terminal_restored_for_job_control(
    restore: impl FnOnce() -> io::Result<()>,
    suspend: impl FnOnce(),
    reapply: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    restore()?;
    suspend();
    reapply()
}

/// Prints a diagnostic to stderr. Unlike `eprintln!` it never panics, so an
/// unwritable stderr (EIO once the controlling terminal hangs up) cannot
/// abort cleanup or kill the signal watcher before it reaps the child.
fn warn(args: std::fmt::Arguments<'_>) {
    super::diagnostic(args);
}

/// Runs `body`, catching a panic so it surfaces as a clear diagnostic instead
/// of silently killing a detached worker thread (which could otherwise leave
/// the session wedged with no error). Returns `false` if `body` panicked.
fn run_supervised(name: &str, body: impl FnOnce()) -> bool {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_ok() {
        return true;
    }
    warn(format_args!(
        "prismtty: the {name} thread stopped unexpectedly (panic)"
    ));
    false
}

/// Spawns a worker thread whose body is run under [`run_supervised`].
fn spawn_supervised(
    name: &'static str,
    body: impl FnOnce() + Send + 'static,
) -> io::Result<thread::JoinHandle<()>> {
    spawn_thread_at!(ResizeWatcher, move || {
        run_supervised(name, body);
    })
}

/// How a wrapped session ends, decided once everything it opened is closed.
enum SessionEnd {
    /// Exit with this status byte.
    Exit(u8),
    /// The command was killed by SIGINT: end the same way.
    Interrupted,
}

pub(super) fn run_command(options: Options, command: Vec<OsString>) -> Result<ExitCode, CliError> {
    // Read before prismtty blocks or handles any signal, so this is the
    // caller's choice and not prismtty's own.
    let sigint_left_default = caller_left_sigint_default();
    let session = run_session(options, command, sigint_left_default);
    // Read once the signal watcher has been joined: when it took an ending
    // signal, its outcome decides how this process ends. A session that
    // failed after that ends abruptly, without an error message, as 1.4.0's
    // watcher ended it.
    if let Some(outcome) = published_end_outcome() {
        let normal_end = match session {
            Ok(SessionEnd::Exit(code)) => Some(code),
            _ => None,
        };
        return Ok(exit_after_end_signal(&outcome, normal_end));
    }
    match session? {
        SessionEnd::Exit(code) => Ok(ExitCode::from(code)),
        SessionEnd::Interrupted => {
            // The session's locals are dropped: the terminal is restored, the
            // pid file removed and the trace closed. What remains buffered is
            // written before the signal ends the process.
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            die_from_signal(libc::SIGINT)
        }
    }
}

fn run_session(
    options: Options,
    command: Vec<OsString>,
    sigint_left_default: bool,
) -> Result<SessionEnd, CliError> {
    // Listed before prismtty opens anything of its own, so these are the
    // descriptors the caller handed over (`cmd 3<file`), which the command
    // inherits as it would without the wrapper.
    let caller_fds = inherited_fds();
    let command_name = command[0].clone();
    let command_args = command[1..].to_vec();
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(current_pty_size())?;
    let interactive = io::stdin().is_terminal();
    // Output on a terminal is watched live even when stdin is redirected
    // (`ptty cmd </dev/null`), so it gets the interactive highlighter and the
    // holdback flush, as stdin mode does when stdout is a terminal. Raw mode,
    // stdin forwarding and dynamic profiles stay keyed to `interactive`.
    let output_on_terminal = io::stdout().is_terminal();
    let live_output = interactive || output_on_terminal;
    let plain_output = output_is_saved_as_written(interactive, output_on_terminal);
    // Taken before the config is read, so a reload asked for while it is read
    // or while the command starts is still taken.
    let reload_baseline = reload_baseline();
    // Configuration validation runs before the child exists, so a typo in a
    // flag or a broken config never runs part of the command.
    let mut prepared = prepare_session(&options, live_output)?;
    let trace = IoTrace::open(options.trace_io.as_deref())?;

    let program = cwd_relative_program(command_name);
    let mut builder = CommandBuilder::new(&program);
    let cwd = child_working_directory();
    if let Some(error) = unusable_script_interpreter(&program, cwd.as_deref()) {
        return Err(error);
    }
    if let Some(cwd) = &cwd {
        builder.cwd(cwd);
    }
    for arg in command_args {
        builder.arg(arg);
    }
    apply_iterm_shell_integration_guard(&mut builder, interactive, parent_terminal_is_iterm());

    if interactive {
        configure_child_pty(&*pair.master, plain_output)?;
    } else {
        queue_end_of_input(&*pair.master)?;
        if plain_output {
            pass_child_output_through(&*pair.master)?;
        }
    }

    let mut signal_mask = SessionSignalMask::block()?;
    let mut terminal_session = TerminalSession::start(interactive, sigint_left_default)?;
    // The watcher can fail after startup but before either spawn path. There
    // is no child to clean yet; stop joins the watcher and returns its cause.
    terminal_session.check_before_spawn()?;
    let child_result = if interactive && pair.master.tty_name().is_none() {
        // The slave cannot be opened by name (seen with musl in a chroot
        // without /proc), so portable-pty spawns the command from its own
        // slave descriptor. Where it can list /dev/fd it closes every
        // descriptor above stderr in the child: the caller's do not reach
        // the command, and with std's exec-error pipe closed an execve
        // failure aborts the child. Where it cannot, it closes none.
        pair.slave
            .spawn_command(builder.clone())
            .map_err(|source| CliError::Spawn {
                code: spawn_failure_exit_code(&program, cwd.as_deref()),
                source: fallback_spawn_error(source, &builder),
            })
    } else {
        spawn_with_pty_slave(&builder, &*pair.master, interactive, &caller_fds)
    };
    let mut child = match child_result {
        Ok(child) => child,
        Err(error) => {
            if terminal_session.watcher_failed() {
                return Err(terminal_session.stop_after_watcher_failure().into());
            }
            return Err(error);
        }
    };
    // Nothing forwards keys into the PTY of a session with no terminal on
    // stdin, so the command gets the end of input there for the whole
    // session (see `give_end_of_input_again`), which takes a slave
    // descriptor that can be asked whether input waits. Where that is not
    // done, the session keeps the slave portable-pty opened.
    let end_of_input = if !interactive && cfg!(any(target_os = "linux", target_os = "macos")) {
        SlaveProbe::open(&*pair.master)
    } else {
        None
    };
    let child_exit =
        close_slave_after_child_exit(pair.slave, child.process_id(), end_of_input.clone());
    set_forward_child_pid(child.process_id().map(|pid| pid as i32).unwrap_or(0));
    if terminal_session.watcher_failed() {
        return Err(cleanup_child_after_watcher_failure(
            &mut terminal_session,
            &mut child,
        ));
    }
    cleanup_child_on_err(signal_mask.restore(), &mut child)?;

    let (profile_input_tx, profile_input_rx) = if dynamic_profile_enabled(&options, interactive) {
        let (tx, rx) = mpsc::sync_channel(PROFILE_INPUT_QUEUE_CAPACITY);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // An owned dup of the wrapped PTY master fd, kept for the whole session. The
    // read loop polls it (idle detection). Duping keeps that use independent of
    // the resize watcher (which owns the master itself), so a resize-thread exit
    // cannot close the descriptor out from under the read loop.
    let pty_fd_owned = if live_output {
        Some(cleanup_child_on_err(
            dup_master_fd(&*pair.master),
            &mut child,
        )?)
    } else {
        None
    };

    // Records bytes forwarded to the child so the highlight loop can recognise
    // their echo: it surfaces a buffered trailing token on idle only when the
    // token is a byte-for-byte suffix of this recent input, never a
    // speculatively-buffered token of program output. The buffer is scoped to
    // the in-progress line (cleared on submit/abort) and is never emitted to the
    // screen, so a non-echoed secret is never drawn even if it is briefly held.
    let recent_input = Arc::new(Mutex::new(Vec::new()));
    let input_worker_failure = Arc::new(Mutex::new(None));
    if interactive {
        let mut writer = cleanup_child_on_err(stdin_forward_writer(&*pair.master), &mut child)?;
        let trace = trace.clone();
        let local_echo = options.local_echo;
        let recent_input = Arc::clone(&recent_input);
        let input_worker_failure = Arc::clone(&input_worker_failure);
        cleanup_child_on_err(
            spawn_thread_at!(InputWorker, move || {
                run_input_worker(
                    &input_worker_failure,
                    || {
                        let stdin = io::stdin();
                        let mut stdin = WaitWhenWouldBlock {
                            inner: stdin.lock(),
                            fd: libc::STDIN_FILENO,
                        };
                        forward_stdin_to_pty(
                            &mut stdin,
                            &mut writer,
                            local_echo,
                            trace,
                            profile_input_tx,
                            &recent_input,
                        )
                    },
                    wake_main_loop_after_input_failure,
                );
            }),
            &mut child,
        )?;
    }

    let (reader, reader_fd) = cleanup_child_on_err(master_reader(&*pair.master), &mut child)?;
    let mut resize_watcher =
        cleanup_child_on_err(PtyResizeWatcher::start(pair.master), &mut child)?;
    let (reader, exit_read) = end_reads_at_child_exit(reader, reader_fd, child_exit, &mut prepared);
    let mut reader = give_end_of_input_again(reader, reader_fd, exit_read, end_of_input);
    // Live reload is optional. Register only after the session and wrapped
    // command have every file they need, so a tight limit disables reload
    // instead of preventing the command from starting.
    let reload_watcher = register_for_reload(reload_baseline);
    // Off the terminal the read loop polls the descriptor it reads, so that
    // drawing a held tail once the output is quiet costs no descriptor.
    let idle_fd = Some(pty_fd_owned.as_ref().map_or(reader_fd, AsRawFd::as_raw_fd));
    // Without a terminal on stdin nothing reaches the child through prismtty,
    // so there is no echo to wait for, and the highlight color must close
    // before each wait as in stdin mode (see `flush_before_wait`).
    let pty_fd = idle_fd.filter(|_| interactive);

    let mut stdout = WaitWhenWouldBlock {
        inner: io::stdout(),
        fd: libc::STDOUT_FILENO,
    };
    let stream_result = highlight_stream(
        &mut reader,
        &mut stdout,
        prepared,
        InputSource {
            interactive: live_output,
            pty_fd,
            idle_fd,
            recent_input: Some(recent_input),
            terminal: idle_fd
                .filter(|_| live_output)
                .zip(
                    child
                        .process_id()
                        .and_then(|pid| libc::pid_t::try_from(pid).ok()),
                )
                .map(|(master_fd, shell_pid)| {
                    Arc::new(PtyProbe::new(master_fd, shell_pid))
                        as Arc<dyn crate::profile_runtime::TerminalProbe + Send + Sync>
                }),
            holdback: None,
        },
        reload_watcher,
        trace,
        profile_input_rx,
    );

    resize_watcher.stop();
    if terminal_session.watcher_failed() {
        let _ = spawn_thread_at!(WatcherFailureDrain, move || {
            let mut sink = [0u8; 4096];
            while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
        });
        return Err(cleanup_child_after_watcher_failure(
            &mut terminal_session,
            &mut child,
        ));
    }
    // Reap the child on every exit path. If the stream errored the child may
    // still be running, so terminate it first — escalating past SIGHUP, which
    // the child may ignore — to avoid blocking forever on the reap. Drain the
    // master while doing so: with the read loop gone, a child blocked writing
    // to the full PTY is uninterruptible and cannot act on any signal until
    // its write completes.
    let exit = if stream_result.is_err() {
        let _ = spawn_thread_at!(StreamErrorDrain, move || {
            let mut sink = [0u8; 4096];
            while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
        });
        terminate_and_reap_registered_child(&mut child);
        Ok(ChildExit {
            code: 1,
            wait_status: None,
        })
    } else {
        reap_child(&mut child)
    };
    let input_worker_failure = take_input_worker_failure(&input_worker_failure);
    let watcher_failure = terminal_session.stop();
    if let Some(error) = watcher_failure {
        return Err(error.into());
    }
    if let Some(error) = input_worker_failure {
        return Err(error.into());
    }
    stream_result?;
    let exit = exit?;
    // A shell stops a loop after Ctrl-C only when the job it waited for was
    // killed by SIGINT, so prismtty ends that way when its command did. Not
    // when the caller ignored or blocked SIGINT: it chose that this process
    // does not die from it.
    if sigint_left_default && killed_by_sigint(exit.wait_status) {
        return Ok(SessionEnd::Interrupted);
    }
    Ok(SessionEnd::Exit(exit.code))
}

/// The directory to start the wrapped command in: the caller's, whenever the
/// child can enter it. portable-pty starts the child in $HOME when it is given
/// no directory, or one it cannot stat. `.` still names the caller's directory
/// when it was deleted (getcwd fails) or an ancestor cannot be searched; the
/// child then stays there, as exec would leave it, and a relative path fails
/// instead of acting on $HOME. Only a directory the user cannot search at all
/// (`sudo -u postgres prismtty psql` from a private home, where getcwd still
/// works on Linux but chdir fails) falls back to $HOME, with a warning, so the
/// command still starts.
fn child_working_directory() -> Option<PathBuf> {
    let enterable = |dir: &Path| dir.is_dir() && is_executable(dir);
    match std::env::current_dir() {
        Ok(dir) if enterable(&dir) => Some(dir),
        _ if enterable(Path::new(".")) => Some(PathBuf::from(".")),
        _ => {
            warn(format_args!(
                "prismtty: cannot enter the current directory; running the command in $HOME"
            ));
            None
        }
    }
}

/// Prefixes a relative program path with a directory part (`bin/tool`) with
/// `./`. Like execvp, a name containing `/` is resolved against the working
/// directory, but portable-pty only does that for `./` and `../` paths and
/// searches PATH for anything else.
fn cwd_relative_program(program: OsString) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, Path};

    let path = Path::new(&program);
    let explicit = matches!(
        path.components().next(),
        Some(Component::CurDir | Component::ParentDir)
    );
    if path.is_relative() && !explicit && program.as_bytes().contains(&b'/') {
        let mut prefixed = OsString::from("./");
        prefixed.push(&program);
        prefixed
    } else {
        program
    }
}

/// Exit code for a wrapped command that could not be spawned, following the
/// shell convention: 127 when nothing by that name exists, 126 when it exists
/// but is a directory or is not executable. A name that resolves to an
/// executable failed for some other reason and keeps the generic 1.
fn spawn_failure_exit_code(program: &OsStr, cwd: Option<&Path>) -> u8 {
    let mut exists = false;
    for candidate in program_candidates(program, cwd) {
        let Ok(metadata) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_dir() && is_executable(&candidate) {
            return 1;
        }
        exists = true;
    }
    if exists { 126 } else { 127 }
}

/// The paths execvp would try for `program`, in order: the name itself
/// against `cwd` when it contains `/`, otherwise each PATH entry.
fn program_candidates(program: &OsStr, cwd: Option<&Path>) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let cwd = cwd.unwrap_or(Path::new(""));
    if program.is_empty() {
        Vec::new()
    } else if program.as_bytes().contains(&b'/') {
        vec![cwd.join(program)]
    } else {
        std::env::var_os("PATH")
            .map(|path| {
                std::env::split_paths(&path)
                    .map(|dir| cwd.join(dir).join(program))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// How a kernel reads the `#!` line of a script. It reads the start of the
/// file into a buffer, zero-filled past the end of a shorter file, skips
/// blanks (space, tab) after `#!`, and ends the interpreter name at a blank,
/// a NUL or the end of the line.
struct ShebangSyntax {
    /// How much of the file every version of the kernel reads.
    buffer_bytes: usize,
    /// The bytes that end the line.
    line_ends: &'static [u8],
    /// Whether a line with no end in the buffer still names an interpreter
    /// when a blank follows the name, which only cuts off its arguments.
    /// Otherwise the kernel reports ENOEXEC, and execvp runs the file with
    /// /bin/sh.
    names_in_unended_line: bool,
}

/// Linux, `load_script` in fs/binfmt_script.c: the newline search (strnchr)
/// stops at a NUL, so the line of a short file with no newline ends where the
/// file does. `#` is part of the name. The buffer is BINPRM_BUF_SIZE, 256
/// bytes since Linux 5.1 but 128 before, where a name that does not end in
/// it is ENOEXEC (5.0, 4.x stable) or cut off there (older kernels). Reading
/// 128 bytes leaves such a name to the spawn on every version.
const LINUX_SHEBANG: ShebangSyntax = ShebangSyntax {
    buffer_bytes: 128,
    line_ends: b"\n\0",
    names_in_unended_line: true,
};

/// macOS, `exec_shell_imgact` in XNU's bsd/kern/kern_exec.c: the buffer is
/// IMG_SHSIZE, and `#` ends the line as a newline does. A NUL ends neither,
/// so a short file with no newline is ENOEXEC.
const XNU_SHEBANG: ShebangSyntax = ShebangSyntax {
    buffer_bytes: 512,
    line_ends: b"\n#",
    names_in_unended_line: false,
};

/// The `#!` syntax of the kernel prismtty runs on, where it is known.
const KERNEL_SHEBANG: Option<ShebangSyntax> =
    if cfg!(any(target_os = "linux", target_os = "android")) {
        Some(LINUX_SHEBANG)
    } else if cfg!(target_vendor = "apple") {
        Some(XNU_SHEBANG)
    } else {
        None
    };

/// The interpreter a kernel with `syntax` runs for a file that starts with
/// `start`, or None when it runs none: not a script, no name, or ENOEXEC.
fn script_interpreter(start: &[u8], syntax: &ShebangSyntax) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut buffer = start[..start.len().min(syntax.buffer_bytes)].to_vec();
    buffer.resize(syntax.buffer_bytes, 0);
    let line = buffer.strip_prefix(b"#!")?;
    let (line, ended) = match line.iter().position(|byte| syntax.line_ends.contains(byte)) {
        Some(end) => (&line[..end], true),
        None if syntax.names_in_unended_line => (line, false),
        None => return None,
    };
    let is_blank = |byte: &u8| matches!(byte, b' ' | b'\t');
    let name = &line[line.iter().position(|byte| !is_blank(byte))?..];
    let name = match name.iter().position(|byte| is_blank(byte) || *byte == 0) {
        Some(end) => &name[..end],
        // The buffer may have cut the name off: ENOEXEC.
        None if !ended => return None,
        None => name,
    };
    (!name.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(name)))
}

/// Checks the `#!` interpreter of a script before it is spawned. A script
/// whose interpreter cannot be executed only fails in execve, after the fork,
/// where the spawn can report no more than the errno: ENOENT reads as if the
/// script itself were missing. This names the interpreter instead. It also
/// covers the spawn by portable-pty when the slave has no name, which closes
/// std's exec-error pipe in the child where it can list /dev/fd, so the child
/// would abort with "fatal runtime error" instead. The line is parsed as the
/// kernel does, so a CRLF script names `/bin/sh\r`. Whatever the kernel would
/// not reject for certain is left to the spawn: an empty name, a relative one
/// when the child's directory is not known, and every script on a kernel
/// whose syntax is not known here.
fn unusable_script_interpreter(program: &OsStr, cwd: Option<&Path>) -> Option<CliError> {
    let syntax = KERNEL_SHEBANG?;
    let script = program_candidates(program, cwd)
        .into_iter()
        .find(|candidate| !candidate.is_dir() && is_executable(candidate))?;
    // Opening an executable FIFO for reading would wait for a writer.
    if !script.is_file() {
        return None;
    }
    let mut start = Vec::new();
    std::fs::File::open(&script)
        .ok()?
        .take(syntax.buffer_bytes as u64)
        .read_to_end(&mut start)
        .ok()?;
    let interpreter = script_interpreter(&start, &syntax)?;
    // A relative interpreter is found from the child's directory, which is
    // $HOME, not known here, when the caller's cannot be entered.
    let interpreter_path = match cwd {
        Some(cwd) => cwd.join(&interpreter),
        None if interpreter.is_absolute() => interpreter.clone(),
        None => return None,
    };
    let code = match std::fs::metadata(&interpreter_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => 127,
        Err(_) => 126,
        Ok(metadata) if metadata.is_dir() || !is_executable(&interpreter_path) => 126,
        Ok(_) => return None,
    };
    Some(CliError::Spawn {
        code,
        source: anyhow::anyhow!(
            "Unable to spawn {} because of a bad interpreter {:?}",
            escape_untrusted_path(&script),
            interpreter
        ),
    })
}

/// Spawns the wrapped command with the PTY slave as its stdout, stderr and
/// controlling terminal, and as its stdin when `interactive`. Otherwise the
/// child reads the caller's stdin itself, so every read sees what
/// `cmd < file` would: the data of a pipe or file, then end of input, however
/// often it reads. This mirrors portable-pty's spawn: the program is resolved
/// against the same directory and PATH (`resolve_program` says where its
/// messages differ), the environment is the builder's, and the child starts
/// as a session leader with default signal dispositions and an empty signal
/// mask.
///
/// Unlike portable-pty, which closes every descriptor above stderr it finds
/// in /dev/fd in the child, this keeps the ones in `caller_fds` (sorted, as
/// `inherited_fds` lists them) for the command, as a shell does, and marks
/// any other that would survive the exec close-on-exec. That marking also
/// needs a readable /dev/fd; where there is none, nothing is marked, and
/// what prismtty opens itself still closes at the exec because it is opened
/// close-on-exec. None is closed, so std's exec-error pipe keeps working and
/// an execve failure is reported instead of aborting the child.
fn spawn_with_pty_slave(
    builder: &CommandBuilder,
    master: &dyn portable_pty::MasterPty,
    interactive: bool,
    caller_fds: &[RawFd],
) -> Result<Box<dyn portable_pty::Child + Send + Sync>, CliError> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let argv = builder.get_argv();
    let dir = start_dir(builder);
    let program = resolve_program(&argv[0], &dir).map_err(|source| CliError::Spawn {
        code: spawn_failure_exit_code(&argv[0], Some(&dir)),
        source,
    })?;
    let tty_name = master
        .tty_name()
        .ok_or_else(|| io::Error::other("PTY slave name is unavailable"))?;
    // O_NOCTTY: a session leader without a controlling terminal would
    // otherwise take this one, and the child could no longer claim it.
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(tty_name)?;
    // What prismtty opens itself is close-on-exec, so this is expected to be
    // empty; it keeps a descriptor some library left inheritable out of the
    // command.
    let own_fds: Vec<RawFd> = inherited_fds()
        .into_iter()
        .filter(|fd| caller_fds.binary_search(fd).is_err())
        .collect();
    // SAFETY: sigset_t is a plain C type; sigemptyset below initializes it before it is used.
    let mut empty_mask = unsafe { mem::zeroed::<libc::sigset_t>() };
    // SAFETY: `empty_mask` is a valid, exclusively borrowed sigset_t.
    unsafe {
        libc::sigemptyset(&mut empty_mask);
    }

    let stdin = if interactive {
        Stdio::from(slave.try_clone()?)
    } else {
        Stdio::inherit()
    };
    let mut command = Command::new(&program);
    command
        .arg0(&argv[0])
        .args(&argv[1..])
        .current_dir(&dir)
        .stdin(stdin)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    command.env_clear();
    for key in builder_env_keys(builder) {
        if let Some(value) = builder.get_env(&key) {
            command.env(&key, value);
        }
    }
    // SAFETY: the closure runs in the forked child before exec. It only calls
    // async-signal-safe functions (signal, sigprocmask, setsid, ioctl, fcntl)
    // and allocates nothing: the mask and the descriptor list were prepared
    // before the fork.
    unsafe {
        command.pre_exec(move || {
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            libc::sigprocmask(libc::SIG_SETMASK, &empty_mask, std::ptr::null_mut());
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            // stdout is the PTY slave.
            if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            for &fd in &own_fds {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                    let error = io::Error::last_os_error();
                    // A descriptor closed since it was listed is no leak.
                    if error.raw_os_error() != Some(libc::EBADF) {
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
    }
    let child = command.spawn().map_err(|error| {
        // std enters `dir` in the child before the exec and reports a failure
        // there as the spawn's. Only the $HOME fallback can be a directory the
        // child cannot enter, and then the program is not to blame.
        if !(dir.is_dir() && is_executable(&dir)) {
            return CliError::Spawn {
                code: 1,
                source: anyhow::anyhow!(
                    "Unable to enter {} to spawn {}: {error}",
                    escape_untrusted_path(&dir),
                    escape_untrusted_path(&program)
                ),
            };
        }
        CliError::Spawn {
            code: exec_failure_exit_code(&error),
            source: anyhow::anyhow!(
                "Unable to spawn {}: {error}",
                escape_untrusted_path(&program)
            ),
        }
    })?;
    Ok(Box::new(child))
}

/// The error of the fallback spawn, made after portable-pty's `spawn_command`
/// failed. portable-pty writes each path in its message as it is. When the
/// program does not resolve, the error is the main path's for it
/// (`resolve_program`, with the same inputs), which escapes each path and
/// keeps each reason on a line of its own. When it resolves, portable-pty
/// failed for another reason or resolved it otherwise, and its message is
/// escaped as a whole, since a line feed in a path cannot be told from one
/// of its own.
fn fallback_spawn_error(source: anyhow::Error, builder: &CommandBuilder) -> anyhow::Error {
    match resolve_program(&builder.get_argv()[0], &start_dir(builder)) {
        Err(error) => error,
        Ok(_) => anyhow::anyhow!(escape_untrusted(&source.to_string())),
    }
}

/// Where the child starts: the builder's directory when it is one, else the
/// home directory, as portable-pty chooses it.
fn start_dir(builder: &CommandBuilder) -> PathBuf {
    builder
        .get_cwd()
        .map(Path::new)
        .filter(|dir| dir.is_dir())
        .map_or_else(|| home_dir(builder), Path::to_path_buf)
}

/// Where the child starts when it has no usable directory. See
/// `choose_home_dir`.
fn home_dir(builder: &CommandBuilder) -> PathBuf {
    choose_home_dir(builder.get_env("HOME"), passwd_home)
}

/// $HOME as it is whenever it is UTF-8, as portable-pty takes it, so an
/// empty, relative or missing one is tried and fails to be entered. Else the
/// user's home directory in the passwd database, as it is even when it is
/// not UTF-8 (portable-pty fails the spawn there). Else, when the lookup
/// fails or finds no entry or an empty home, `/`, as the lookup prismtty
/// used before (dirs-sys) did.
fn choose_home_dir(
    home: Option<&OsStr>,
    passwd_home: impl FnOnce() -> io::Result<Option<OsString>>,
) -> PathBuf {
    if let Some(home) = home.and_then(OsStr::to_str) {
        return PathBuf::from(home);
    }
    match passwd_home() {
        Ok(Some(dir)) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("/"),
    }
}

/// The user's home directory in the passwd database, looked up as dirs-sys
/// does: one getpwuid_r with a buffer of _SC_GETPW_R_SIZE_MAX bytes, or 512
/// when that is not known. A home too long for the buffer fails the lookup.
/// None when there is no entry or the entry has no home field.
fn passwd_home() -> io::Result<Option<OsString>> {
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: sysconf has no memory-safety preconditions.
    let size = match unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) } {
        n if n < 0 => 512,
        n => n as usize,
    };
    let mut buffer = vec![0 as libc::c_char; size];
    // SAFETY: passwd is a plain C struct; getpwuid_r fills it before it is read.
    let mut entry = unsafe { mem::zeroed::<libc::passwd>() };
    let mut found = std::ptr::null_mut();
    // SAFETY: `entry`, `buffer` and `found` are valid and exclusively borrowed
    // for the call, and the length passed is the buffer's own.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if found.is_null() || entry.pw_dir.is_null() {
        return Ok(None);
    }
    // SAFETY: the lookup succeeded, so pw_dir points to a NUL-terminated
    // string in `buffer`, which is still alive.
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    Ok(Some(OsStr::from_bytes(dir.to_bytes()).to_owned()))
}

/// The names of every variable the builder's environment can hold: the
/// process's own, SHELL, which the builder sets when it is unset, and the
/// ones set on the builder (the iTerm guard's). The builder lists only
/// UTF-8 entries, so the guard's copies of the parent's values are named
/// here as well. Each is looked up in the builder, so a removed variable
/// stays out and a value that is not UTF-8 passes as it is, as in
/// portable-pty's spawn.
fn builder_env_keys(builder: &CommandBuilder) -> Vec<OsString> {
    let mut keys: Vec<OsString> = std::env::vars_os().map(|(key, _)| key).collect();
    keys.push(OsString::from("SHELL"));
    keys.extend(
        builder
            .iter_extra_env_as_str()
            .map(|(key, _)| OsString::from(key)),
    );
    keys.extend(STRIPPED_ITERM_ENV.map(|key| OsString::from(format!("PRISMTTY_PARENT_{key}"))));
    keys
}

/// Resolves the program as portable-pty's spawn does: a name with a `/`
/// against `dir`, any other name in each PATH entry. The messages are its
/// own, except for an absolute path that is missing or not executable, which
/// reads as a relative one does (portable-pty says "doesn't exist on the
/// filesystem" and adds the errno), and an empty name, for which portable-pty
/// also lists each PATH entry as a directory.
fn resolve_program(program: &OsStr, dir: &Path) -> anyhow::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    if program.as_bytes().contains(&b'/') {
        let path = dir.join(program);
        if path.is_dir() {
            anyhow::bail!(
                "Unable to spawn {} because it is a directory",
                escape_untrusted_path(&path)
            );
        }
        if is_executable(&path) {
            return Ok(path);
        }
        if path.exists() {
            anyhow::bail!(
                "Unable to spawn {} because it is not executable",
                escape_untrusted_path(&path)
            );
        }
        anyhow::bail!(
            "Unable to spawn {} because it does not exist",
            escape_untrusted_path(&path)
        );
    }
    let mut errors = Vec::new();
    for candidate in program_candidates(program, Some(dir)) {
        if candidate.is_dir() {
            errors.push(format!(
                "{} exists but is a directory",
                escape_untrusted_path(&candidate)
            ));
        } else if is_executable(&candidate) {
            return Ok(candidate);
        } else if candidate.exists() {
            errors.push(format!(
                "{} exists but is not executable",
                escape_untrusted_path(&candidate)
            ));
        }
    }
    errors.push(match std::env::var_os("PATH") {
        Some(path) => format!("No viable candidates found in PATH {path:?}"),
        None => "Unable to resolve the PATH".to_owned(),
    });
    anyhow::bail!(
        "Unable to spawn {} because:\n{}",
        escape_untrusted_path(Path::new(program)),
        errors.join(".\n")
    )
}

/// Exit code for a resolved command whose execve failed, as a shell reports
/// it: 127 when a file it needs does not exist (a script's interpreter, a
/// program's loader), 126 when it cannot be executed. Anything else, such as
/// the child failing to take the PTY, keeps the generic 1.
fn exec_failure_exit_code(error: &io::Error) -> u8 {
    match error.raw_os_error() {
        Some(libc::ENOENT) => 127,
        Some(
            libc::EACCES
            | libc::ENOEXEC
            | libc::EISDIR
            | libc::ENOTDIR
            | libc::ELOOP
            | libc::ENAMETOOLONG
            | libc::ETXTBSY
            | libc::E2BIG,
        ) => 126,
        // A program built for another CPU type.
        #[cfg(target_vendor = "apple")]
        Some(libc::EBADARCH) => 126,
        _ => 1,
    }
}

/// Descriptors above stderr that would survive an exec, in ascending order.
/// Like portable-pty, this lists /dev/fd, and finds nothing where that cannot
/// be read. Listing allocates, so it runs before the fork.
fn inherited_fds() -> Vec<RawFd> {
    let Ok(entries) = std::fs::read_dir("/dev/fd") else {
        return Vec::new();
    };
    let mut fds: Vec<RawFd> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .filter(|&fd| fd > 2)
        .filter(|&fd| {
            // SAFETY: F_GETFD takes no pointer argument; an invalid `fd` reports EBADF instead of
            // touching memory.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            flags >= 0 && flags & libc::FD_CLOEXEC == 0
        })
        .collect();
    fds.sort_unstable();
    fds
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

fn parent_terminal_is_iterm() -> bool {
    std::env::var_os("ITERM_SESSION_ID").is_some()
        || std::env::var_os("TERM_PROGRAM").as_deref() == Some(OsStr::new("iTerm.app"))
        || std::env::var_os("LC_TERMINAL").as_deref() == Some(OsStr::new("iTerm.app"))
}

fn apply_iterm_shell_integration_guard(
    builder: &mut CommandBuilder,
    interactive: bool,
    iterm_parent: bool,
) {
    if !interactive || !iterm_parent {
        return;
    }

    for key in STRIPPED_ITERM_ENV {
        if let Some(value) = builder
            .get_env(key)
            .map(OsString::from)
            .or_else(|| std::env::var_os(key))
        {
            builder.env(format!("PRISMTTY_PARENT_{key}"), value);
        }
        builder.env_remove(key);
    }

    // iTerm shell-integration scripts key off the original names. The
    // PRISMTTY_PARENT_* copies keep user dotfile context without re-enabling
    // nested integration marks in the child shell.
    builder.env("ITERM_SHELL_INTEGRATION_INSTALLED", "prismtty");
    builder.env("ITERM2_SQUELCH_MARK", "1");
    builder.env("PRISMTTY_NESTED_ITERM", "1");
}

#[cfg(unix)]
fn configure_child_pty(
    master: &dyn portable_pty::MasterPty,
    plain_output: bool,
) -> Result<(), CliError> {
    let stdin = io::stdin();
    let source = tcgetattr(stdin.as_fd())?;
    let Some(tty_name) = master.tty_name() else {
        // Seen with musl in a chroot without /proc: the PTY works but its
        // name cannot be found. The master reaches the same settings.
        if plain_output {
            pass_child_output_through(master)?;
        }
        return Ok(());
    };
    // O_NOCTTY: a session leader without a controlling terminal would
    // otherwise take this one, and the child could no longer claim it.
    let slave_tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(tty_name)?;
    let mut termios = source;
    normalize_child_pty_termios(&mut termios);
    if plain_output {
        // See `pass_child_output_through`. The flags copied from the terminal
        // can also ask for tabs as spaces, so the whole step goes.
        termios.output_flags.remove(OutputFlags::OPOST);
    }
    tcsetattr(slave_tty.as_fd(), SetArg::TCSANOW, &termios)?;
    Ok(())
}

/// Whether the command's PTY should start without the kernel's output
/// conversions, so that prismtty's output has the line ends the command
/// wrote. A new PTY puts a CR in front of every LF, which a raw terminal on
/// the other side needs and a saved file does not.
///
/// Not when the keyboard is on a terminal and the output goes into a pipe.
/// That terminal is raw for the whole session, and the pipe usually leads
/// back to it (`ptty ssh host | tee log`). The command's PTY is then the only
/// place that knows whether a LF means a new line or, for a full-screen
/// program that turned the conversion off, one row down; converting anywhere
/// else draws one of the two wrong.
fn output_is_saved_as_written(interactive: bool, output_on_terminal: bool) -> bool {
    !output_on_terminal && (!interactive || stdout_is_regular_file())
}

/// Through std's metadata and not `libc::fstat`: on a 32-bit glibc build the
/// plain call fails with EOVERFLOW for a file of 2 GiB or more, and a log
/// would change from LF to CR LF line ends when it grew past that size.
fn stdout_is_regular_file() -> bool {
    io::stdout()
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| std::fs::File::from(fd).metadata())
        .is_ok_and(|metadata| metadata.is_file())
}

/// Turns off the kernel's output conversions on the child's PTY (see
/// `output_is_saved_as_written`). The command can still turn them back on
/// itself.
fn pass_child_output_through(master: &dyn portable_pty::MasterPty) -> io::Result<()> {
    let pty = stdin_forward_writer(master)?;
    let fd = pty.as_raw_fd();
    let mut attrs = terminal_attrs(fd)?;
    attrs.c_oflag &= !libc::OPOST;
    set_terminal_attrs_retrying_eintr(fd, &attrs)
}

/// Queues an end of input on the child's PTY when there is no terminal to
/// forward from. The child reads the caller's stdin itself then, but the PTY
/// is still its controlling terminal, so a first reader of /dev/tty (a
/// password prompt) sees EOF instead of blocking forever. Only VEOF is sent,
/// before the child exists: a newline would read as an extra empty line, and
/// echo is off for the write because macOS echoes VEOF as `^D`.
///
/// That one end of input is gone once it is read, or once the terminal's
/// input is flushed, which prompt code does before it reads.
/// [`EndOfInputReader`] gives it again from then on.
fn queue_end_of_input(master: &dyn portable_pty::MasterPty) -> io::Result<()> {
    let mut pty = stdin_forward_writer(master)?;
    let fd = pty.as_raw_fd();
    let attrs = terminal_attrs(fd)?;
    let eof = attrs.c_cc[libc::VEOF];
    if eof == 0 {
        return Ok(());
    }
    let mut quiet = attrs;
    quiet.c_lflag &= !libc::ECHO;
    set_terminal_attrs_retrying_eintr(fd, &quiet)?;
    let written = pty.write_all(&[eof]);
    set_terminal_attrs_retrying_eintr(fd, &attrs)?;
    written
}

/// The parent's descriptor of the slave side of the command's PTY in a
/// session with no terminal on stdin. portable-pty gives no access to the
/// descriptor of the slave it opened, so such a session opens the slave once
/// more, by name, and keeps this descriptor in its place: the waiter of
/// [`close_slave_after_child_exit`] closes it, for the reasons given there,
/// and until then the read loop asks it whether input is waiting for the
/// command (see [`give_end_of_input_if_missing`]). On Linux the master
/// cannot be asked.
struct SlaveProbe {
    /// None once the waiter has closed: the child has exited or cannot be
    /// waited for.
    slave: Mutex<Option<std::fs::File>>,
}

impl SlaveProbe {
    /// Opens the slave of `master` by name, as [`spawn_with_pty_slave`] does.
    /// None leaves the session with the slave portable-pty opened.
    fn open(master: &dyn portable_pty::MasterPty) -> Option<Arc<Self>> {
        // O_NOCTTY: see `spawn_with_pty_slave`.
        let slave = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY)
            .open(master.tty_name()?)
            .ok()?;
        Some(Arc::new(Self {
            slave: Mutex::new(Some(slave)),
        }))
    }

    fn slave(&self) -> std::sync::MutexGuard<'_, Option<std::fs::File>> {
        self.slave
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Closes the descriptor, on the calling thread, and for good.
    fn close(&self) {
        let slave = self.slave().take();
        drop(slave);
    }

    /// Gives the command the end of input if it is missing. False once the
    /// waiter has closed: there is no command to give it to any more.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn give_end_of_input_if_missing(&self, master: RawFd) -> bool {
        match &*self.slave() {
            Some(slave) => {
                give_end_of_input_if_missing(master, slave.as_raw_fd());
                true
            }
            None => false,
        }
    }
}

/// The waiter's side of a [`SlaveProbe`]. It closes when it is dropped, so a
/// waiter that never ran closes as well.
struct SlaveProbeCloser(Arc<SlaveProbe>);

impl Drop for SlaveProbeCloser {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Gives the command the end of input when none is waiting for it, without
/// blocking. Nothing here is an error to report: whatever fails leaves the
/// command where it was before.
///
/// Missing means that the PTY hands whole lines to a reader (ICANON), where
/// VEOF ends the input, and that a poll of `slave` shows nothing to read. An
/// end of input given before and not read yet shows as input there, so each
/// read gets one and no second one queues up behind it. In raw mode VEOF is
/// a key, and a program that waits for a key there (a pager, an editor)
/// cannot be given an end of input: it waits until the session is ended.
///
/// The command may change the mode between the test and the write. No mode
/// is written back here, so its change stands. What remains: a program that
/// enters raw mode without flushing reads the end of input that waits as a
/// key. The one queued at the start could do that once in a session. Now one
/// waits again by then, so it happens once for each such read: a program
/// that switches to raw mode for each key reads a stray control character
/// each time.
///
/// On macOS a command that went to raw mode and back has the kernel retype
/// what waited (PENDIN) at the next poll or read of the slave, with echo.
/// The poll of `slave` here would be that poll and would put `^D` into the
/// output. So the retype is done first, in an EXTPROC window of its own and
/// only while one is pending (see [`retype_without_echo`]): a command that
/// never changes its mode never meets that window. In raw mode nothing is
/// given and the slave is not polled at all. Two echoes remain. The command
/// can go to raw mode and back between the reading of the mode and the
/// poll. And a command that reads after its own switch back, before the
/// next test here, does the retype itself, as it did with the end of input
/// queued at the start.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn give_end_of_input_if_missing(master: RawFd, slave: RawFd) {
    // macOS: after the command went to raw mode and back, the kernel retypes
    // what waited in the raw queue at the next poll or read of the slave
    // (PENDIN), with echo. The poll below would be that poll.
    #[cfg(target_os = "macos")]
    if !retype_without_echo(master, slave) {
        return;
    }
    // Input that waits, a hangup or a failed poll: nothing to give.
    if !matches!(poll_input([slave], 0), Ok([0])) {
        return;
    }
    let Ok(attrs) = terminal_attrs(master) else {
        return;
    };
    let eof = [attrs.c_cc[libc::VEOF]];
    if attrs.c_lflag & libc::ICANON == 0 || eof[0] == libc::_POSIX_VDISABLE {
        return;
    }
    // The write must not block. Nothing else writes to the master of a
    // session with no terminal on stdin, so there the master takes the byte.
    // A test holds this guard on macOS with the master of a second PTY whose
    // input queue is full.
    let mut writable = libc::pollfd {
        fd: master,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `writable` is a valid, exclusively borrowed pollfd and the count matches.
    if unsafe { libc::poll(&mut writable, 1, 0) } != 1 || writable.revents & libc::POLLOUT == 0 {
        return;
    }
    // macOS echoes VEOF as `^D` and two backspaces while ECHO is set. The
    // mode is the command's by now: switching ECHO off and back on here
    // could undo a mode the command sets in between. TIOCEXT changes one
    // flag only, EXTPROC, which the slave side cannot change: while it is
    // set the line discipline echoes nothing and VEOF still ends the input.
    // ECHO as read above is not consulted: prompt code switches it back on
    // after its read, and that can fall between the reading and this write.
    #[cfg(target_os = "macos")]
    let sets_extproc = attrs.c_lflag & libc::EXTPROC == 0;
    #[cfg(target_os = "macos")]
    if sets_extproc && !set_external_processing(master, true) {
        return;
    }
    // SAFETY: `eof` is valid for a read of the one byte that is written.
    let _ = unsafe { libc::write(master, eof.as_ptr().cast(), eof.len()) };
    #[cfg(target_os = "macos")]
    if sets_extproc {
        set_external_processing(master, false);
    }
}

/// Lets the kernel retype pending input (PENDIN) inside an EXTPROC window,
/// where the retype is not echoed. False when there is nothing to give and
/// the slave must not be polled: in raw mode, or when the mode cannot be
/// read.
#[cfg(target_os = "macos")]
fn retype_without_echo(master: RawFd, slave: RawFd) -> bool {
    let Ok(attrs) = terminal_attrs(master) else {
        return false;
    };
    // Raw mode: nothing is given there, and a poll of the slave just after
    // the command's switch back would be the retype, with echo.
    if attrs.c_lflag & libc::ICANON == 0 {
        return false;
    }
    let pending = attrs.c_lflag & libc::PENDIN != 0 && attrs.c_lflag & libc::EXTPROC == 0;
    if pending && set_external_processing(master, true) {
        let _ = poll_input([slave], 0);
        set_external_processing(master, false);
    }
    true
}

/// Sets or clears EXTPROC on the PTY of `master`, and says whether it did.
#[cfg(target_os = "macos")]
fn set_external_processing(master: RawFd, on: bool) -> bool {
    let on = libc::c_int::from(on);
    // SAFETY: TIOCEXT reads one c_int through the pointer, which is valid
    // for the call.
    unsafe { libc::ioctl(master, libc::TIOCEXT, &on) == 0 }
}

/// How long [`EndOfInputReader`] waits on a quiet PTY before it tests for a
/// missing end of input a second time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const END_OF_INPUT_FIRST_WAIT_MS: libc::c_int = 100;
/// Its longest wait. Each wait is twice the one before while the PTY stays
/// quiet, so a command that says nothing for long costs one test a second.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const END_OF_INPUT_LONGEST_WAIT_MS: libc::c_int = 1000;

/// Reads the PTY master of a session with no terminal on stdin and, before
/// each read, gives the command the end of input again where it is missing
/// (see [`give_end_of_input_if_missing`]). It tests once the output so far
/// has been handled and no more is waiting, since a prompt writes its text
/// around its flush, and again after each wait while the PTY stays quiet,
/// for a reader that flushed after its last output.
///
/// `master` is the descriptor `inner` reads. `exit` is the pipe that reports
/// the child's exit, where there is one, so that no wait delays the end of
/// the session. Once the waiter has closed the slave, the reads are those of
/// `inner` alone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct EndOfInputReader<R> {
    inner: R,
    master: RawFd,
    exit: Option<Arc<std::fs::File>>,
    slave: Arc<SlaveProbe>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<R: Read> Read for EndOfInputReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // poll takes no notice of a negative descriptor.
        let exit = self.exit.as_ref().map_or(-1, |exit| exit.as_raw_fd());
        let mut wait_ms = 0;
        loop {
            // Output, the child's exit or a failed poll: the read is `inner`'s.
            let quiet = matches!(poll_input([self.master, exit], wait_ms), Ok([0, 0]));
            if !quiet || !self.slave.give_end_of_input_if_missing(self.master) {
                return self.inner.read(buf);
            }
            wait_ms = match wait_ms {
                0 => END_OF_INPUT_FIRST_WAIT_MS,
                wait_ms => (wait_ms * 2).min(END_OF_INPUT_LONGEST_WAIT_MS),
            };
        }
    }
}

/// Puts [`EndOfInputReader`] in front of the master reader of a session with
/// no terminal on stdin (`slave` is its descriptor of the PTY's slave).
/// Without one, the command has the one end of input queued before it
/// started, as before.
///
/// Linux and macOS only. Linux does not echo VEOF, and macOS can be kept
/// from it (see [`give_end_of_input_if_missing`]); elsewhere the echo would
/// reach the output.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn give_end_of_input_again(
    reader: Box<dyn Read + Send>,
    master: RawFd,
    exit: Option<Arc<std::fs::File>>,
    slave: Option<Arc<SlaveProbe>>,
) -> Box<dyn Read + Send> {
    match slave {
        Some(slave) => Box::new(EndOfInputReader {
            inner: reader,
            master,
            exit,
            slave,
        }),
        None => reader,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn give_end_of_input_again(
    reader: Box<dyn Read + Send>,
    _master: RawFd,
    _exit: Option<Arc<std::fs::File>>,
    _slave: Option<Arc<SlaveProbe>>,
) -> Box<dyn Read + Send> {
    reader
}

fn normalize_child_pty_termios(termios: &mut Termios) {
    let (local, input, output) = normalize_child_pty_flags(
        termios.local_flags,
        termios.input_flags,
        termios.output_flags,
    );
    termios.local_flags = local;
    termios.input_flags = input;
    termios.output_flags = output;
}

fn normalize_child_pty_flags(
    mut local: LocalFlags,
    mut input: InputFlags,
    mut output: OutputFlags,
) -> (LocalFlags, InputFlags, OutputFlags) {
    local.insert(
        LocalFlags::ECHO
            | LocalFlags::ECHOE
            | LocalFlags::ECHOK
            | LocalFlags::ICANON
            | LocalFlags::ISIG
            | LocalFlags::IEXTEN,
    );
    input.insert(InputFlags::ICRNL);
    output.insert(OutputFlags::OPOST);
    (local, input, output)
}

/// Reads from or writes to `inner`, waiting for `fd` to become ready whenever
/// the call reports `WouldBlock`. A terminal's open file description is
/// shared by every process on it, and usually by prismtty's stdin and stdout
/// too, so another program can leave or set `O_NONBLOCK` on them; an empty
/// non-blocking read, or an output queue the terminal has not drained yet, is
/// not an I/O failure. Clearing the flag instead would change it for those
/// programs too, and miss it being set again mid-session.
pub(super) struct WaitWhenWouldBlock<T> {
    pub(super) inner: T,
    pub(super) fd: RawFd,
}

impl<R: Read> Read for WaitWhenWouldBlock<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        retry_when_would_block(self.fd, libc::POLLIN, || self.inner.read(buf))
    }
}

// A write that fails took none of `buf`, as `Write` requires and std's
// buffered stdout keeps, so it can be retried as it is.
impl<W: Write> Write for WaitWhenWouldBlock<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        retry_when_would_block(self.fd, libc::POLLOUT, || self.inner.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        retry_when_would_block(self.fd, libc::POLLOUT, || self.inner.flush())
    }
}

fn retry_when_would_block<T>(
    fd: RawFd,
    events: libc::c_short,
    mut call: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        match call() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_until_ready(fd, events)?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

fn wait_until_ready(fd: RawFd, events: libc::c_short) -> io::Result<()> {
    let mut poll_fd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
        if unsafe { libc::poll(&mut poll_fd, 1, -1) } >= 0 {
            // The requested event, POLLHUP and POLLERR all mean the next call
            // does not report WouldBlock again: it transfers data, sees end of
            // input or returns the error.
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn forward_stdin_to_pty<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    local_echo: bool,
    trace: IoTrace,
    profile_input: Option<SyncSender<Vec<u8>>>,
    recent_input: &Mutex<Vec<u8>>,
) -> io::Result<()> {
    let mut buffer = [0_u8; 1024];
    let mut echo_state = LocalEchoState {
        reads_utf8: crate::highlight::terminal_reads_utf8(),
        ..LocalEchoState::default()
    };
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        let input = &buffer[..read];
        trace.log("IN", input);
        if let Some(sender) = &profile_input {
            let _ = sender.try_send(input.to_vec());
        }
        // Record before the PTY write so an immediate line-discipline echo cannot
        // outrun the highlight loop's suffix match. The match runs on the read-loop
        // thread and `write_all` may block, so this is a cross-thread pre-write
        // window; it is idle-gated and only ever surfaces the child's own output.
        record_recent_input(recent_input, input);
        if let Err(error) = writer.write_all(input).and_then(|()| writer.flush()) {
            // EIO on the master means every slave descriptor is closed: the
            // wrapped child has exited and the read loop is already at EOF.
            // Input that arrived after that point (a paste ending in `exit`,
            // fast typing) is not an input failure; the child's own exit
            // status must be reported.
            if error.raw_os_error() == Some(libc::EIO) {
                return Ok(());
            }
            return Err(error);
        }

        if local_echo {
            let echo = echo_state.push(input);
            if !echo.is_empty() {
                let mut stdout = WaitWhenWouldBlock {
                    inner: io::stdout().lock(),
                    fd: libc::STDOUT_FILENO,
                };
                stdout.write_all(&echo)?;
                stdout.flush()?;
            }
        }
    }
}

/// Records forwarded input for the highlight loop's echo matching.
///
/// Appends `input`, then scopes the buffer to the in-progress line: everything up
/// to and including the last line-break/abort byte is dropped, so a line that is
/// submitted (CR/LF), interrupted (Ctrl-C), EOF'd (Ctrl-D), killed (Ctrl-U),
/// suspended (Ctrl-Z), or quit (Ctrl-\) does not linger. The retained tail is
/// bounded by [`RECENT_INPUT_WINDOW`]. This buffer is only ever compared against
/// the child's echoed output and is never emitted, so a non-echoed secret (e.g. a
/// password) is never drawn even while it is briefly held. Backspace and
/// word-erase are not normalised out — such bytes may remain until the next
/// break/abort byte, a window overflow, or a successful flush clears them.
fn record_recent_input(recent_input: &Mutex<Vec<u8>>, input: &[u8]) {
    fn is_line_break(byte: &u8) -> bool {
        matches!(byte, b'\r' | b'\n' | 0x03 | 0x04 | 0x15 | 0x1a | 0x1c)
    }
    let mut recent = recent_input
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    recent.extend_from_slice(input);
    if let Some(idx) = recent.iter().rposition(is_line_break) {
        recent.drain(..=idx);
    }
    let overflow = recent.len().saturating_sub(RECENT_INPUT_WINDOW);
    if overflow > 0 {
        recent.drain(..overflow);
    }
}

/// The writer the stdin forwarder sends input through: a plain dup of the
/// PTY master. portable-pty's own writer writes a newline and VEOF into the
/// PTY when dropped, which would submit a partial line the user never entered
/// (and can log out a remote shell) whenever forwarding ends.
fn stdin_forward_writer(master: &dyn portable_pty::MasterPty) -> io::Result<std::fs::File> {
    dup_master_fd(master).map(std::fs::File::from)
}

fn dup_master_fd(master: &dyn portable_pty::MasterPty) -> io::Result<OwnedFd> {
    let fd = master.as_raw_fd().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "PTY master file descriptor is unavailable",
        )
    })?;
    // SAFETY: `fd` is the live PTY master descriptor. F_DUPFD_CLOEXEC returns a
    // fresh close-on-exec descriptor that `OwnedFd` takes sole ownership of and
    // closes on drop.
    let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `duped` is a newly-created descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

#[cfg(test)]
fn local_echo_bytes(input: &[u8]) -> Vec<u8> {
    LocalEchoState::default().push(input)
}

#[derive(Default)]
struct LocalEchoState {
    pending: Vec<u8>,
    /// Whether the terminal reads UTF-8: there a C1 control is `C2 80` to
    /// `C2 9F`, elsewhere a byte from 80 to 9F.
    reads_utf8: bool,
    /// The `C2` bytes read but not yet echoed, where the terminal reads
    /// UTF-8. They wait, across reads and keys and controls that echo
    /// nothing, for the next byte that is echoed: one from 80 to 9F makes a
    /// C1 control with the last of them, which is not echoed; in front of
    /// anything else they are echoed as they came.
    held_c2: usize,
}

impl LocalEchoState {
    fn push(&mut self, input: &[u8]) -> Vec<u8> {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(input);
        let mut output = Vec::new();
        let mut idx = 0;

        while idx < bytes.len() {
            match local_echo_step(&bytes, idx, self.reads_utf8, self.held_c2 > 0) {
                LocalEchoStep::Echo(0xc2) if self.reads_utf8 => {
                    self.held_c2 += 1;
                    idx += 1;
                }
                LocalEchoStep::Echo(byte) => {
                    self.echo_held_c2(&mut output);
                    output.push(byte);
                    idx += 1;
                }
                LocalEchoStep::Backspace => {
                    self.echo_held_c2(&mut output);
                    output.extend_from_slice(b"\x08 \x08");
                    idx += 1;
                }
                LocalEchoStep::Newline => {
                    self.echo_held_c2(&mut output);
                    output.extend_from_slice(b"\r\n");
                    idx += 1;
                }
                LocalEchoStep::Skip(next_idx) => idx = next_idx,
                LocalEchoStep::Control(next_idx) => {
                    // The last `C2` held in front of a C1 control is its
                    // first byte.
                    self.held_c2 = self.held_c2.saturating_sub(1);
                    idx = next_idx;
                }
                LocalEchoStep::Incomplete => {
                    let incomplete = &bytes[idx..];
                    if incomplete.len() <= MAX_LOCAL_ECHO_PENDING_BYTES {
                        self.pending.extend_from_slice(incomplete);
                    } else if (0x80..=0x9f).contains(&incomplete[0]) {
                        // A C1 control dropped whole takes its `C2` along.
                        self.held_c2 = self.held_c2.saturating_sub(1);
                    }
                    break;
                }
            }
        }

        output
    }

    fn echo_held_c2(&mut self, output: &mut Vec<u8>) {
        output.extend(std::iter::repeat_n(0xc2, mem::take(&mut self.held_c2)));
    }
}

enum LocalEchoStep {
    Echo(u8),
    Backspace,
    Newline,
    Skip(usize),
    /// A C1 control, skipped up to the index.
    Control(usize),
    Incomplete,
}

/// A byte from 80 to 9F is a C1 control where the terminal reads 8-bit
/// bytes, skipped alone: in UTF-8 text typed there it is part of a
/// character, and the keys after it are still typed. Where the terminal
/// reads UTF-8 it is one only `after_c2`, after a held `C2`.
fn local_echo_step(input: &[u8], idx: usize, reads_utf8: bool, after_c2: bool) -> LocalEchoStep {
    match input[idx] {
        0x08 | 0x7f => LocalEchoStep::Backspace,
        b'\r' | b'\n' => LocalEchoStep::Newline,
        0x1b => local_echo_escape_step(input, idx),
        byte if byte.is_ascii_control() => LocalEchoStep::Skip(idx + 1),
        0x80..=0x9f if !reads_utf8 => LocalEchoStep::Control(idx + 1),
        code @ 0x80..=0x9f if after_c2 => local_echo_c1_step(input, code, idx + 1),
        byte => LocalEchoStep::Echo(byte),
    }
}

/// A C1 control `C2 80` to `C2 9F` whose second byte ends before `body`,
/// handled as its 7-bit form is: CSI (`9B`) is skipped through its final
/// byte or up to a byte that cannot be part of it, SS3 (`8F`) with one final
/// byte, and any other control only as far as its second byte.
fn local_echo_c1_step(input: &[u8], code: u8, body: usize) -> LocalEchoStep {
    match code {
        0x9b => local_echo_csi_end(input, body)
            .map_or(LocalEchoStep::Incomplete, LocalEchoStep::Control),
        0x8f => match input.get(body) {
            None => LocalEchoStep::Incomplete,
            Some(0x40..=0x7e) => LocalEchoStep::Control(body + 1),
            Some(_) => LocalEchoStep::Control(body),
        },
        _ => LocalEchoStep::Control(body),
    }
}

/// Where the skip of a CSI whose parameters start at `body` ends, once the
/// byte that ends it has been read. Only its parameter and intermediate
/// bytes, 20 to 3F, are skipped, and its final byte, 40 to 7E, with them.
/// Any other byte (a C0 control, DEL, a byte from 80 up) cannot be part of a
/// CSI: the skip ends in front of it and it is handled as typed, so Enter
/// and the text after it, which the device receives, are echoed.
fn local_echo_csi_end(input: &[u8], body: usize) -> Option<usize> {
    let mut end = body;
    while end < input.len() && (0x20..=0x3f).contains(&input[end]) {
        end += 1;
    }
    let ends_it = *input.get(end)?;
    Some(if (0x40..=0x7e).contains(&ends_it) {
        end + 1
    } else {
        end
    })
}

fn local_echo_escape_step(input: &[u8], idx: usize) -> LocalEchoStep {
    let Some(next) = input.get(idx + 1) else {
        return LocalEchoStep::Incomplete;
    };
    // SS3: an arrow or function key in application mode, `ESC O` plus one
    // final byte. Anything else after `ESC O` is not a key: the `O` and what
    // follows are handled as typed.
    if *next == b'O' {
        return match input.get(idx + 2) {
            None => LocalEchoStep::Incomplete,
            Some(0x40..=0x7e) => LocalEchoStep::Skip(idx + 3),
            Some(_) => LocalEchoStep::Skip(idx + 1),
        };
    }
    if *next != b'[' {
        return LocalEchoStep::Skip(idx + 1);
    }
    local_echo_csi_end(input, idx + 2).map_or(LocalEchoStep::Incomplete, LocalEchoStep::Skip)
}

struct SessionSignalMask {
    previous: libc::sigset_t,
    active: bool,
}

impl SessionSignalMask {
    fn block() -> io::Result<Self> {
        // SAFETY: sigset_t is a plain C type; sigemptyset below initializes it before it is used.
        let mut blocked = unsafe { mem::zeroed::<libc::sigset_t>() };
        // SAFETY: sigset_t is a plain C type; pthread_sigmask writes it before it is read.
        let mut previous = unsafe { mem::zeroed::<libc::sigset_t>() };
        // SAFETY: `blocked` is a valid, exclusively borrowed sigset_t for both calls.
        unsafe {
            libc::sigemptyset(&mut blocked);
            for signal in TERMINATING_SIGNALS.into_iter().chain(JOB_CONTROL_SIGNALS) {
                libc::sigaddset(&mut blocked, signal);
            }
        }
        // SAFETY: both sets are valid for the call; the returned mask is kept in `previous` and
        // reinstated by `restore`.
        let result = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(Self {
            previous,
            active: true,
        })
    }

    fn restore(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        // SAFETY: `self.previous` was written by pthread_sigmask in `block`; a null old-set pointer
        // is permitted.
        let result = unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut())
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        self.active = false;
        Ok(())
    }
}

impl Drop for SessionSignalMask {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[derive(Clone, Copy)]
struct RawModeState {
    stdin_fd: RawFd,
    original: libc::termios,
    raw: libc::termios,
    /// Whether this session owns the process-wide last-chance fatal restore.
    fatal_restore: bool,
    /// Identifies the exact immutable snapshot published to the fatal slot.
    fatal_snapshot_id: u64,
    /// Set when the snapshot was taken while another job owned the terminal:
    /// `original` is then that job's mode and is read again once this process
    /// reaches the foreground.
    snapshot_stale: bool,
}

enum RawModeLifecycle {
    Inactive,
    Active(RawModeState),
    Suspended(RawModeState),
    /// A failed restore retains the active snapshot so ordinary cleanup can
    /// try once more. The state changes before the restore call, so no later
    /// continue can put raw mode back after termination starts.
    Terminating(Option<RawModeState>),
}

impl RawModeLifecycle {
    /// Applies raw attributes only while startup is still active. The caller
    /// holds the lifecycle mutex across both this transition and `apply`, so a
    /// terminating signal cannot restore cooked mode and then lose a race to
    /// a late raw-mode activation.
    /// `apply` returns the state it applied, or `None` when the process is a
    /// background job; raw mode then waits for the resume that brings it to
    /// the foreground.
    fn activate_with(
        &mut self,
        terminal: RawModeState,
        apply: impl FnOnce(&RawModeState) -> io::Result<Option<RawModeState>>,
    ) -> io::Result<bool> {
        match self {
            Self::Inactive => {
                *self = match apply(&terminal)? {
                    Some(active) => Self::Active(active),
                    None => Self::Suspended(RawModeState {
                        snapshot_stale: true,
                        ..terminal
                    }),
                };
                Ok(true)
            }
            Self::Terminating(_) => Ok(false),
            Self::Active(_) | Self::Suspended(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "raw terminal mode is already active",
            )),
        }
    }

    /// Marks termination before restoring attributes. `restore` runs while
    /// the lifecycle mutex is held, preventing activation or job-control
    /// reapplication from racing after cooked mode has been restored.
    fn begin_termination_with(
        &mut self,
        restore: impl FnOnce(Option<&RawModeState>) -> io::Result<()>,
    ) -> io::Result<()> {
        let active = match *self {
            Self::Active(terminal) => Some(terminal),
            Self::Terminating(terminal) => terminal,
            Self::Inactive | Self::Suspended(_) => None,
        };
        *self = Self::Terminating(active);
        restore(active.as_ref())?;
        if let Self::Terminating(saved) = self {
            *saved = None;
        }
        Ok(())
    }

    fn suspend_with(
        &mut self,
        restore: impl FnOnce(&RawModeState) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Self::Active(terminal) = *self {
            restore(&terminal)?;
            *self = Self::Suspended(terminal);
        }
        Ok(())
    }

    /// Applies raw mode again once the process has been continued. A stop by
    /// SIGSTOP cannot be caught and skips `suspend_with`, so the state can
    /// still be active while the job-control shell has put its own mode back
    /// on the terminal. A continued background job only gives up raw mode.
    fn reassert_with(
        &mut self,
        apply: impl FnOnce(&RawModeState) -> io::Result<Option<RawModeState>>,
    ) -> io::Result<()> {
        match *self {
            Self::Active(terminal) => {
                if apply(&terminal)?.is_none() {
                    *self = Self::Suspended(terminal);
                }
                Ok(())
            }
            Self::Suspended(_) => self.resume_with(apply),
            Self::Inactive | Self::Terminating(_) => Ok(()),
        }
    }

    /// Stays suspended when `apply` returns `None`, as for `activate_with`.
    fn resume_with(
        &mut self,
        apply: impl FnOnce(&RawModeState) -> io::Result<Option<RawModeState>>,
    ) -> io::Result<()> {
        if let Self::Suspended(terminal) = *self {
            if let Some(active) = apply(&terminal)? {
                *self = Self::Active(active);
            }
        }
        Ok(())
    }
}

type SharedRawModeState = Arc<Mutex<RawModeLifecycle>>;

struct RawModeGuard {
    state: SharedRawModeState,
}

/// Restores only the saved terminal mode when PrismTTY cannot run its normal
/// bounded cleanup. SIGBUS and SIGSEGV chain Rust's stack-overflow handler;
/// every installed action then ends by the signal's default disposition.
struct FatalSignalGuard {
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

/// Exclusive process-wide ownership of the fatal handlers and their two
/// lock-free slots. A second in-process session still runs, but does not
/// replace or withdraw the first session's fatal path.
struct FatalPathOwner;

impl FatalPathOwner {
    fn try_acquire() -> Option<Self> {
        FATAL_PATH_OWNED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for FatalPathOwner {
    fn drop(&mut self) {
        // The signal actions are withdrawn before this owner is released by
        // TerminalSession::stop. These are defensive final withdrawals for
        // setup errors and failed cooked-mode retries.
        FATAL_RAW_MODE.disarm();
        if FATAL_PATH_STUCK.load(Ordering::SeqCst) {
            // A PrismTTY action may still be installed; keep the ownership
            // claim so another session cannot replace its saved predecessor.
            return;
        }
        FATAL_PATH_OWNED.store(false, Ordering::SeqCst);
    }
}

impl FatalSignalGuard {
    fn start(interactive: bool) -> io::Result<Self> {
        let mut previous = Vec::new();
        for signal in FATAL_SIGNALS {
            let stack_fault = signal == libc::SIGBUS || signal == libc::SIGSEGV;
            if !interactive && !stack_fault {
                continue;
            }
            let current = match signal_action(signal) {
                Ok(current) => current,
                Err(error) => {
                    restore_fatal_signal_handlers(&mut previous);
                    return Err(error);
                }
            };
            if current.sa_sigaction == libc::SIG_IGN
                || (!stack_fault && current.sa_sigaction != libc::SIG_DFL)
            {
                continue;
            }
            if stack_fault {
                remember_previous_stack_fault_action(signal, current);
            }
            #[cfg(test)]
            fatal_query_hook_for_test(signal);
            match install_fatal_signal_handler(signal) {
                Ok(action) => {
                    // The installing sigaction, not the earlier query, is the
                    // authority on what was replaced. This also makes a
                    // second installation fail closed instead of chaining
                    // PrismTTY's handler to itself.
                    if is_fatal_signal_handler(&action) {
                        FATAL_PATH_STUCK.store(true, Ordering::SeqCst);
                        let _ = restore_signal_action(signal, &action);
                        restore_fatal_signal_handlers(&mut previous);
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "fatal signal handler is already installed",
                        ));
                    }
                    if action.sa_sigaction == libc::SIG_IGN
                        || (!stack_fault && action.sa_sigaction != libc::SIG_DFL)
                    {
                        if stack_fault && !signal_actions_equal(&action, &current) {
                            remember_previous_stack_fault_action(signal, action);
                        }
                        if let Err(error) = restore_signal_action(signal, &action) {
                            FATAL_PATH_STUCK.store(true, Ordering::SeqCst);
                            restore_fatal_signal_handlers(&mut previous);
                            return Err(error);
                        }
                        continue;
                    }
                    if stack_fault && !signal_actions_equal(&action, &current) {
                        remember_previous_stack_fault_action(signal, action);
                    }
                    previous.push((signal, action));
                }
                Err(error) => {
                    restore_fatal_signal_handlers(&mut previous);
                    return Err(error);
                }
            }
        }
        Ok(Self { previous })
    }
}

fn is_fatal_signal_handler(action: &libc::sigaction) -> bool {
    action.sa_sigaction == restore_raw_mode_for_fatal_signal as *const () as libc::sighandler_t
}

fn restore_signal_action(signal: libc::c_int, action: &libc::sigaction) -> io::Result<()> {
    // SAFETY: `action` was returned by sigaction for this signal and remains
    // valid for the duration of the call.
    if unsafe { libc::sigaction(signal, action, std::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
static FATAL_QUERY_HOOK: Mutex<Option<fn(libc::c_int)>> = Mutex::new(None);

#[cfg(test)]
fn fatal_query_hook_for_test(signal: libc::c_int) {
    let hook = *FATAL_QUERY_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(hook) = hook {
        hook(signal);
    }
}

impl Drop for FatalSignalGuard {
    fn drop(&mut self) {
        restore_fatal_signal_handlers(&mut self.previous);
    }
}

fn restore_fatal_signal_handlers(handlers: &mut Vec<(libc::c_int, libc::sigaction)>) {
    let mut failed = Vec::new();
    for (signal, previous) in handlers.drain(..) {
        if restore_signal_action(signal, &previous).is_err() {
            failed.push((signal, previous));
        }
    }
    *handlers = failed;
    if !handlers.is_empty() {
        // A handler may still name PrismTTY, so no later session may become a
        // second owner and replace its saved predecessor.
        FATAL_PATH_STUCK.store(true, Ordering::SeqCst);
    }
}

impl RawModeGuard {
    fn enable(state: SharedRawModeState, fatal_restore: bool) -> Result<Self, CliError> {
        let stdin = io::stdin();
        let terminal = raw_mode_state_for(stdin.as_fd().as_raw_fd(), fatal_restore)?;
        let activated = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .activate_with(terminal, apply_raw_mode_in_foreground)?;
        if !activated {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "terminal session terminated during raw-mode startup",
            )
            .into());
        }
        Ok(Self { state })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Err(error) = terminate_raw_mode_from_signal_state(&self.state) {
            warn(format_args!(
                "prismtty: could not restore terminal during cleanup: {error}"
            ));
        }
    }
}

extern "C" fn restore_raw_mode_for_fatal_signal(
    signal: libc::c_int,
    info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    let errno = nix::errno::Errno::last_raw();
    FATAL_RAW_MODE.restore();
    nix::errno::Errno::set_raw(errno);
    if signal == libc::SIGBUS || signal == libc::SIGSEGV {
        call_previous_stack_fault_handler(signal, info, context);
    }
    finish_fatal_signal(signal);
}

fn previous_stack_fault_action(signal: libc::c_int) -> &'static SavedSignalActionSlot {
    if signal == libc::SIGBUS {
        &PREVIOUS_SIGBUS_ACTION
    } else {
        debug_assert_eq!(signal, libc::SIGSEGV);
        &PREVIOUS_SIGSEGV_ACTION
    }
}

fn remember_previous_stack_fault_action(signal: libc::c_int, action: libc::sigaction) {
    previous_stack_fault_action(signal).publish(action);
}

fn call_previous_stack_fault_handler(
    signal: libc::c_int,
    info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    previous_stack_fault_action(signal).with_action(|action| {
        let handler = action.sa_sigaction;
        if handler == libc::SIG_DFL || handler == libc::SIG_IGN {
            return;
        }
        #[cfg(target_os = "linux")]
        abort_by_default_action();
        if action.sa_flags & libc::SA_SIGINFO != 0 {
            // Rust's stack-overflow action uses SA_SIGINFO | SA_ONSTACK, an
            // empty mask and no SA_RESETHAND, so direct chaining here keeps
            // its relevant semantics. Arbitrary embedding handlers are not
            // supported: their sa_mask, SA_RESETHAND and nonlocal control
            // flow are not reproduced by this direct call.
            // SAFETY: SA_SIGINFO means the saved address has this
            // three-argument signal-handler ABI. The kernel supplied `info`
            // and `context`.
            let handler: unsafe extern "C" fn(
                libc::c_int,
                *mut libc::siginfo_t,
                *mut libc::c_void,
            ) = unsafe { mem::transmute(handler) };
            // SAFETY: the saved handler accepts the kernel-supplied arguments
            // by the ABI checked above.
            unsafe {
                handler(signal, info, context);
            }
        } else {
            // SAFETY: without SA_SIGINFO the saved address has the
            // one-argument signal-handler ABI.
            let handler: unsafe extern "C" fn(libc::c_int) = unsafe { mem::transmute(handler) };
            // SAFETY: the saved handler accepts the signal by the ABI checked
            // above.
            unsafe {
                handler(signal);
            }
        }
    });
}

/// Rust's stack-overflow handler prints its report and calls abort. With
/// PrismTTY's action on SIGABRT, the kernel puts that signal's frame on the
/// alternate stack below the stack fault's frame and both handlers' frames.
/// The standard library sizes that stack as max(SIGSTKSZ, AT_MINSIGSTKSZ),
/// on x86_64 8192 bytes wherever AT_MINSIGSTKSZ is smaller; where a frame is
/// large but still below that (AT_MINSIGSTKSZ 3632), the second frame does
/// not fit and Linux ends the process by SIGSEGV instead. This handler has
/// already tried the terminal restore, so SIGABRT gets its default action
/// back first. That gives up the SIGABRT handler's second try, which could
/// still restore when the first found the snapshot withdrawn during a
/// raw-mode resume. A disposition PrismTTY did not install is left alone. If
/// sigaction fails, the action stays as it was. This runs on the alternate
/// stack before Rust's report, so it uses one action value to stay small.
#[cfg(target_os = "linux")]
fn abort_by_default_action() {
    // SAFETY: sigaction and sigemptyset are async-signal-safe, and `action`
    // is a valid, initialized local for every call.
    unsafe {
        let mut action = mem::zeroed::<libc::sigaction>();
        if libc::sigaction(libc::SIGABRT, std::ptr::null(), &mut action) == 0
            && is_fatal_signal_handler(&action)
        {
            action.sa_sigaction = libc::SIG_DFL;
            action.sa_flags = 0;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGABRT, &action, std::ptr::null_mut());
        }
    }
}

fn finish_fatal_signal(signal: libc::c_int) {
    // Put the default disposition back first, then queue the signal to this
    // same thread. Because the delivered signal is blocked until sigreturn,
    // the default action runs before the interrupted instruction can resume.
    // SAFETY: every operation below is async-signal-safe on macOS and Linux.
    unsafe {
        let mut default = mem::zeroed::<libc::sigaction>();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut default.sa_mask);
        if libc::sigaction(signal, &default, std::ptr::null_mut()) != 0
            && libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR
        {
            // With PrismTTY's disposition still installed, another delivery
            // can only recurse. No remaining async-signal-safe operation can
            // preserve a signal wait status, so this is the last-resort stop.
            libc::_exit(128 + signal);
        }
        if libc::pthread_kill(libc::pthread_self(), signal) != 0
            && libc::kill(libc::getpid(), signal) != 0
        {
            // The default disposition is installed, but neither delivery API
            // could queue it. Avoid returning to application code.
            libc::_exit(128 + signal);
        }
    }
}

extern "C" fn restore_raw_mode_for_signal(
    signal: libc::c_int,
    _info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    // Put back on return: the code this signal interrupted may read errno
    // next, and the write below can set it.
    let errno = nix::errno::Errno::last_raw();
    #[cfg(test)]
    slow_message_handler_for_test(signal);
    if is_message_signal(signal) && PENDING_END.get().is_some() {
        // Not passed on once an End is recorded; and this thread takes no
        // more of them, whichever thread takes the End.
        block_messages_on_return(context);
    } else {
        if is_end_signal(signal) {
            #[cfg(test)]
            pause_end_handler_for_test(EndHandlerPoint::BeforeTheGate);
            if MESSAGE_GATE.pass_before_an_end() {
                // Given back just before this End: those the session caught
                // are caught again first, so that from the record on none of
                // them has its earlier action (unless that sigaction fails).
                catch_the_messages_again();
            }
            #[cfg(test)]
            pause_end_handler_for_test(EndHandlerPoint::AfterTheGate);
            #[cfg(test)]
            hold_for_test(&GATE_EXIT_PAUSE, 1);
            PENDING_END.record(signal);
        }
        #[cfg(test)]
        if signal == libc::SIGUSR1 {
            USR1_PASSED_ON_FOR_TEST.fetch_add(1, Ordering::SeqCst);
        }
        RAW_MODE_SIGNAL_PIPE.notify(signal as u8);
    }
    nix::errno::Errno::set_raw(errno);
}

/// Puts prismtty's handler back on SIGUSR1 and SIGUSR2, from the handler of
/// an End that came just after they were given back: on those the session
/// caught (`MESSAGES_CAUGHT`), never on one the caller had set to SIG_IGN. A
/// handler, never SIG_IGN or SIG_DFL: a delivery the kernel chose before this
/// write takes either the earlier action or this handler, never address 1
/// (see `block_messages_on_return`). A write that fails leaves that message
/// its earlier action. Async-signal-safe: atomic loads, and one sigaction
/// each with the struct built on the stack.
fn catch_the_messages_again() {
    for (signal, caught) in [libc::SIGUSR1, libc::SIGUSR2]
        .into_iter()
        .zip(&MESSAGES_CAUGHT)
    {
        if !caught.load(Ordering::SeqCst) {
            continue;
        }
        let _ = install_session_handler(signal);
        #[cfg(test)]
        LATE_CATCHES_FOR_TEST.fetch_add(1, Ordering::SeqCst);
    }
}

fn terminate_raw_mode_from_signal_state(state: &Mutex<RawModeLifecycle>) -> io::Result<()> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .begin_termination_with(|active| {
            if let Some(active) = active {
                restore_cooked_mode_in_foreground(active)?;
            }
            Ok(())
        })
}

fn suspend_raw_mode_from_signal_state(state: &Mutex<RawModeLifecycle>) -> io::Result<()> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .suspend_with(restore_cooked_mode_in_foreground)
}

/// Restores the mode saved before raw mode unless this process is a
/// background job, which leaves the mode to the job that owns the terminal;
/// restoring would overwrite that job's settings. An uncatchable SIGSTOP
/// leaves the state active while the shell takes the terminal back, so this
/// also guards a termination that arrives before the continue.
fn restore_cooked_mode_in_foreground(active: &RawModeState) -> io::Result<()> {
    if owns_terminal(active.stdin_fd) == Some(false) {
        if active.fatal_restore {
            FATAL_RAW_MODE.disarm();
        }
        return Ok(());
    }
    restore_terminal_attrs(active.stdin_fd, &active.original)?;
    if active.fatal_restore {
        FATAL_RAW_MODE.disarm();
    }
    Ok(())
}

fn reapply_raw_mode_from_signal_state(state: &Mutex<RawModeLifecycle>) -> io::Result<()> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .resume_with(apply_raw_mode_in_foreground)
}

fn reassert_raw_mode_from_signal_state(state: &Mutex<RawModeLifecycle>) -> io::Result<()> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reassert_with(apply_raw_mode_in_foreground)
}

fn raw_mode_state_for(stdin_fd: RawFd, fatal_restore: bool) -> io::Result<RawModeState> {
    let original = terminal_attrs(stdin_fd)?;
    let mut raw = original;
    // SAFETY: `raw` is a valid termios copied from tcgetattr; cfmakeraw only rewrites its
    // fields.
    unsafe {
        libc::cfmakeraw(&mut raw);
    }
    Ok(RawModeState {
        stdin_fd,
        original,
        raw,
        fatal_restore,
        fatal_snapshot_id: if fatal_restore {
            FATAL_SNAPSHOT_SEQUENCE.fetch_add(1, Ordering::SeqCst)
        } else {
            0
        },
        snapshot_stale: false,
    })
}

/// Applies raw mode unless this process is a background job, which returns
/// `None` and leaves the terminal to its foreground job. The signal masks in
/// force here hold SIGTTOU, so the kernel would not refuse the write itself.
fn apply_raw_mode_in_foreground(terminal: &RawModeState) -> io::Result<Option<RawModeState>> {
    apply_raw_mode_in_foreground_with(terminal, set_terminal_attrs_retrying_eintr)
}

fn apply_raw_mode_in_foreground_with(
    terminal: &RawModeState,
    set_attrs: impl FnOnce(RawFd, &libc::termios) -> io::Result<()>,
) -> io::Result<Option<RawModeState>> {
    if owns_terminal(terminal.stdin_fd) == Some(false) {
        if terminal.fatal_restore {
            FATAL_RAW_MODE.disarm();
        }
        return Ok(None);
    }
    let terminal = if terminal.snapshot_stale {
        raw_mode_state_for(terminal.stdin_fd, terminal.fatal_restore)?
    } else {
        *terminal
    };
    let published = terminal.fatal_restore && FATAL_RAW_MODE.arm(&terminal);
    if let Err(error) = set_attrs(terminal.stdin_fd, &terminal.raw) {
        if published {
            FATAL_RAW_MODE.disarm();
        }
        return Err(error);
    }
    Ok(Some(terminal))
}

fn set_terminal_attrs_retrying_eintr(fd: RawFd, attrs: &libc::termios) -> io::Result<()> {
    loop {
        // SAFETY: `attrs` is a valid termios and `fd` is a terminal descriptor the caller keeps
        // open for the call.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, attrs) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Restores cooked attributes while blocking SIGTTOU in the calling thread.
/// A background wrapper must be able to restore its terminal before stopping;
/// otherwise `tcsetattr` recursively queues SIGTTOU and never reaches SIGSTOP.
fn restore_terminal_attrs(fd: RawFd, attrs: &libc::termios) -> io::Result<()> {
    // SAFETY: sigset_t is a plain C type; sigemptyset below initializes it before it is used.
    let mut blocked = unsafe { mem::zeroed::<libc::sigset_t>() };
    // SAFETY: sigset_t is a plain C type; pthread_sigmask writes it before it is read.
    let mut previous = unsafe { mem::zeroed::<libc::sigset_t>() };
    // SAFETY: `blocked` is a valid, exclusively borrowed sigset_t for both calls.
    unsafe {
        libc::sigemptyset(&mut blocked);
        libc::sigaddset(&mut blocked, libc::SIGTTOU);
    }
    // SAFETY: both sets are valid for the call; the previous mask is reinstated below.
    let block_result = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous) };
    if block_result != 0 {
        return Err(io::Error::from_raw_os_error(block_result));
    }
    let result = set_terminal_attrs_retrying_eintr(fd, attrs);
    let restore_result =
        // SAFETY: `previous` was written by the pthread_sigmask call above; a null old-set pointer
        // is permitted.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()) };
    if result.is_ok() && restore_result != 0 {
        return Err(io::Error::from_raw_os_error(restore_result));
    }
    result
}

fn terminal_attrs(fd: RawFd) -> io::Result<libc::termios> {
    // SAFETY: termios is a plain C struct; tcgetattr fills it before it is read.
    let mut attrs = unsafe { mem::zeroed::<libc::termios>() };
    // SAFETY: `attrs` is a valid, exclusively borrowed termios for the call.
    if unsafe { libc::tcgetattr(fd, &mut attrs) } == 0 {
        Ok(attrs)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionSignalItem {
    PipeByte(u8),
    // Only the macOS kqueue source and the tests produce this item.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    Continue,
}

#[derive(Debug)]
enum SessionSignalBatch {
    Items(Vec<SessionSignalItem>),
    PipeEnd,
    Failure(io::Error),
}

trait SessionSignalSource {
    fn wait(&mut self) -> SessionSignalBatch;
    fn read_fd(&self) -> RawFd;
}

#[cfg(test)]
static SIGNAL_SOURCE_WAIT_FAILURE: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static SIGNAL_SOURCE_WAIT_PAUSE_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static SIGNAL_SOURCE_WAIT_PAUSE_ENTERED: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static SIGNAL_SOURCE_WAIT_PAUSE_RELEASED: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static DIRECT_CONTINUE_COUNT: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static SIGNAL_THREAD_SETUP_FDS: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

#[cfg(test)]
fn injected_signal_source_wait_failure() -> Option<SessionSignalBatch> {
    SIGNAL_SOURCE_WAIT_FAILURE
        .swap(false, Ordering::SeqCst)
        .then(|| SessionSignalBatch::Failure(io::Error::other("injected source wait failure")))
}

#[cfg(test)]
fn pause_signal_source_wait_for_test() {
    if !SIGNAL_SOURCE_WAIT_PAUSE_ARMED.swap(false, Ordering::SeqCst) {
        return;
    }
    SIGNAL_SOURCE_WAIT_PAUSE_ENTERED.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !SIGNAL_SOURCE_WAIT_PAUSE_RELEASED.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::yield_now();
    }
}

#[cfg(any(not(target_os = "macos"), test))]
struct PipeSessionSignalSource {
    read_fd: RawFd,
}

#[cfg(any(not(target_os = "macos"), test))]
impl PipeSessionSignalSource {
    fn new(read_fd: RawFd) -> Self {
        Self { read_fd }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
impl SessionSignalSource for PipeSessionSignalSource {
    fn wait(&mut self) -> SessionSignalBatch {
        #[cfg(test)]
        {
            pause_signal_source_wait_for_test();
            if let Some(failure) = injected_signal_source_wait_failure() {
                return failure;
            }
        }
        match read_signal_bytes_once(self.read_fd) {
            Ok(SignalPipeRead::Bytes(bytes)) => SessionSignalBatch::Items(
                bytes.into_iter().map(SessionSignalItem::PipeByte).collect(),
            ),
            Ok(SignalPipeRead::WouldBlock) => SessionSignalBatch::Items(Vec::new()),
            Ok(SignalPipeRead::End) => SessionSignalBatch::PipeEnd,
            Err(error) => SessionSignalBatch::Failure(error),
        }
    }

    fn read_fd(&self) -> RawFd {
        self.read_fd
    }
}

#[cfg(any(not(target_os = "macos"), test))]
impl Drop for PipeSessionSignalSource {
    fn drop(&mut self) {
        close_fd(self.read_fd);
        self.read_fd = -1;
    }
}

#[cfg(target_os = "macos")]
struct KqueueSessionSignalSource {
    read_fd: RawFd,
    queue_fd: RawFd,
}

#[cfg(all(target_os = "macos", test))]
static SIGNAL_SOURCE_SETUP_FAILURE: AtomicU8 = AtomicU8::new(0);
#[cfg(all(target_os = "macos", test))]
static SIGNAL_SOURCE_SETUP_FDS: [AtomicI32; 3] =
    [AtomicI32::new(-1), AtomicI32::new(-1), AtomicI32::new(-1)];
#[cfg(all(target_os = "macos", test))]
static SIGNAL_HANDLER_SETUP_FAILURE: AtomicI32 = AtomicI32::new(0);

#[cfg(target_os = "macos")]
fn injected_signal_source_setup_failure(step: u8) -> io::Result<()> {
    #[cfg(test)]
    if SIGNAL_SOURCE_SETUP_FAILURE.load(Ordering::SeqCst) == step {
        return Err(io::Error::other("injected signal source setup failure"));
    }
    let _ = step;
    Ok(())
}

#[cfg(target_os = "macos")]
impl KqueueSessionSignalSource {
    fn new(read_fd: RawFd) -> io::Result<Self> {
        injected_signal_source_setup_failure(1)?;
        set_fd_nonblocking(read_fd)?;
        injected_signal_source_setup_failure(2)?;
        // SAFETY: kqueue takes no arguments and returns a new descriptor.
        let queue_fd = unsafe { libc::kqueue() };
        if queue_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(test)]
        SIGNAL_SOURCE_SETUP_FDS[2].store(queue_fd, Ordering::SeqCst);
        let setup = (|| {
            set_fd_cloexec(queue_fd)?;
            injected_signal_source_setup_failure(3)?;
            register_kqueue_filter(queue_fd, read_fd as usize, libc::EVFILT_READ)?;
            injected_signal_source_setup_failure(4)?;
            register_kqueue_filter(queue_fd, libc::SIGCONT as usize, libc::EVFILT_SIGNAL)?;
            Ok(())
        })();
        if let Err(error) = setup {
            close_fd(queue_fd);
            return Err(error);
        }
        Ok(Self { read_fd, queue_fd })
    }
}

#[cfg(target_os = "macos")]
impl SessionSignalSource for KqueueSessionSignalSource {
    fn wait(&mut self) -> SessionSignalBatch {
        #[cfg(test)]
        {
            pause_signal_source_wait_for_test();
            if let Some(failure) = injected_signal_source_wait_failure() {
                return failure;
            }
        }
        let mut events = [
            // SAFETY: kevent is a plain C struct filled by kevent(2).
            unsafe { mem::zeroed::<libc::kevent>() },
            // SAFETY: kevent is a plain C struct filled by kevent(2).
            unsafe { mem::zeroed::<libc::kevent>() },
        ];
        let count = loop {
            // SAFETY: `events` has room for two results; no change list or
            // timeout is supplied, so this is a blocking wait.
            let count = unsafe {
                libc::kevent(
                    self.queue_fd,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    std::ptr::null(),
                )
            };
            if count >= 0 {
                break count as usize;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return SessionSignalBatch::Failure(error);
            }
        };
        macos_signal_batch(&events[..count], self.read_fd)
    }

    fn read_fd(&self) -> RawFd {
        self.read_fd
    }
}

#[cfg(target_os = "macos")]
impl Drop for KqueueSessionSignalSource {
    fn drop(&mut self) {
        close_fd(self.queue_fd);
        close_fd(self.read_fd);
        self.queue_fd = -1;
        self.read_fd = -1;
    }
}

#[cfg(target_os = "macos")]
fn register_kqueue_filter(queue_fd: RawFd, ident: usize, filter: i16) -> io::Result<()> {
    // SAFETY: kevent is a plain C struct whose fields are initialized below.
    let mut change = unsafe { mem::zeroed::<libc::kevent>() };
    change.ident = ident;
    change.filter = filter;
    change.flags = libc::EV_ADD | libc::EV_ENABLE;
    // SAFETY: `change` is one initialized registration; no output list or
    // timeout is supplied.
    if unsafe {
        libc::kevent(
            queue_fd,
            &change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn macos_signal_batch(events: &[libc::kevent], read_fd: RawFd) -> SessionSignalBatch {
    let mut pipe_ready = false;
    let mut continue_ready = false;
    for event in events {
        let flags = event.flags;
        let filter = event.filter;
        let ident = event.ident;
        let data = event.data;
        if flags & libc::EV_ERROR != 0 {
            let error = if data > 0 {
                io::Error::from_raw_os_error(data as libc::c_int)
            } else {
                io::Error::other("kqueue reported EV_ERROR without an error number")
            };
            return SessionSignalBatch::Failure(error);
        }
        if filter == libc::EVFILT_READ && ident == read_fd as usize {
            pipe_ready = true;
        } else if filter == libc::EVFILT_SIGNAL && ident == libc::SIGCONT as usize {
            if data <= 0 {
                return SessionSignalBatch::Failure(io::Error::other(
                    "kqueue reported SIGCONT without a positive count",
                ));
            }
            continue_ready = true;
        } else {
            return SessionSignalBatch::Failure(io::Error::other(format!(
                "kqueue reported an unexpected signal-watcher event: filter={filter} ident={ident}"
            )));
        }
    }

    let mut items = Vec::new();
    if pipe_ready {
        // EV_EOF is advisory: queued bytes can accompany it. Only the read
        // result decides whether this turn contains bytes or pipe end.
        match read_signal_bytes_once(read_fd) {
            Ok(SignalPipeRead::Bytes(bytes)) => {
                items.extend(bytes.into_iter().map(SessionSignalItem::PipeByte))
            }
            Ok(SignalPipeRead::WouldBlock) => {}
            Ok(SignalPipeRead::End) => return SessionSignalBatch::PipeEnd,
            Err(error) => return SessionSignalBatch::Failure(error),
        }
    }
    if continue_ready {
        items.push(SessionSignalItem::Continue);
    }
    SessionSignalBatch::Items(items)
}

#[cfg(target_os = "macos")]
type PlatformSessionSignalSource = KqueueSessionSignalSource;
#[cfg(not(target_os = "macos"))]
type PlatformSessionSignalSource = PipeSessionSignalSource;

#[cfg(target_os = "macos")]
fn platform_session_signal_source(read_fd: RawFd) -> io::Result<PlatformSessionSignalSource> {
    KqueueSessionSignalSource::new(read_fd)
}

#[cfg(not(target_os = "macos"))]
fn platform_session_signal_source(read_fd: RawFd) -> io::Result<PlatformSessionSignalSource> {
    Ok(PipeSessionSignalSource::new(read_fd))
}

struct SessionSignalWatcher {
    write_fd: RawFd,
    thread: Option<thread::JoinHandle<()>>,
    previous_signal_handlers: Vec<(libc::c_int, libc::sigaction)>,
    raw_mode_state: SharedRawModeState,
    shutdown: Arc<AtomicBool>,
    failure: Arc<WatcherFailureState>,
    defer_failure_completion: bool,
    sigint_left_default: bool,
}

impl SessionSignalWatcher {
    fn start(raw_mode_state: SharedRawModeState, sigint_left_default: bool) -> io::Result<Self> {
        ensure_child_is_reapable()?;
        PENDING_END.clear();
        MESSAGE_GATE.reset();
        for caught in &MESSAGES_CAUGHT {
            caught.store(false, Ordering::SeqCst);
        }
        let (read_fd, write_fd) = pipe_fds()?;
        #[cfg(test)]
        {
            SIGNAL_THREAD_SETUP_FDS[0].store(read_fd, Ordering::SeqCst);
            SIGNAL_THREAD_SETUP_FDS[1].store(write_fd, Ordering::SeqCst);
        }
        #[cfg(all(target_os = "macos", test))]
        {
            SIGNAL_SOURCE_SETUP_FDS[0].store(read_fd, Ordering::SeqCst);
            SIGNAL_SOURCE_SETUP_FDS[1].store(write_fd, Ordering::SeqCst);
            SIGNAL_SOURCE_SETUP_FDS[2].store(-1, Ordering::SeqCst);
        }
        if let Err(error) = set_fd_nonblocking(write_fd) {
            close_fd(read_fd);
            close_fd(write_fd);
            return Err(error);
        }
        let source = match platform_session_signal_source(read_fd) {
            Ok(source) => source,
            Err(error) => {
                close_fd(read_fd);
                close_fd(write_fd);
                return Err(error);
            }
        };
        RAW_MODE_SIGNAL_PIPE.arm(write_fd);
        let mut previous_signal_handlers = Vec::new();
        for signal in TERMINATING_SIGNALS
            .into_iter()
            .chain(JOB_CONTROL_SIGNALS)
            .chain(CONTINUE_HANDLER_SIGNALS)
        {
            if signal_is_ignored(signal) {
                // Keep a disposition the caller chose (`nohup`, or `cmd &` in a
                // non-interactive shell) instead of acting on the signal.
                continue;
            }
            match install_session_handler_for_setup(signal) {
                Ok(previous) => {
                    if is_message_signal(signal) {
                        MESSAGES_CAUGHT[usize::from(signal == libc::SIGUSR2)]
                            .store(true, Ordering::SeqCst);
                    }
                    previous_signal_handlers.push((signal, previous));
                }
                Err(error) => {
                    restore_signal_handlers_exactly(&previous_signal_handlers);
                    drop(source);
                    if RAW_MODE_SIGNAL_PIPE.disarm() {
                        close_fd(write_fd);
                    }
                    return Err(error);
                }
            }
        }
        let thread_state = Arc::clone(&raw_mode_state);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let failure = Arc::new(WatcherFailureState::new());
        let thread_failure = Arc::clone(&failure);
        let thread = match spawn_thread_at!(SessionSignalWatcher, move || {
            run_session_signal_watcher(
                source,
                &thread_shutdown,
                &thread_state,
                sigint_left_default,
                &thread_failure,
            );
        }) {
            Ok(thread) => thread,
            Err(error) => {
                restore_signal_handlers_exactly(&previous_signal_handlers);
                if RAW_MODE_SIGNAL_PIPE.disarm() {
                    close_fd(write_fd);
                }
                return Err(error);
            }
        };
        Ok(Self {
            write_fd,
            thread: Some(thread),
            previous_signal_handlers,
            raw_mode_state,
            shutdown,
            failure,
            defer_failure_completion: false,
            sigint_left_default,
        })
    }

    fn failed(&self) -> bool {
        self.failure.failed()
    }

    fn failure_error(&self) -> Option<io::Error> {
        self.failure.error()
    }

    fn stop_inner(&mut self) -> Option<io::Error> {
        // This is the shutdown ordering point. A stop already selected by the
        // watcher may still cross into terminal restoration or SIGSTOP.
        self.shutdown.store(true, Ordering::SeqCst);
        if let Err(error) = terminate_raw_mode_from_signal_state(&self.raw_mode_state) {
            warn(format_args!(
                "prismtty: could not restore terminal during cleanup: {error}"
            ));
        }
        // See `PendingEnd` for the handoff. With an End recorded (taken or
        // not, published or not) the process is on its way out: its signals
        // stay caught, SIGUSR1 and SIGUSR2 no longer passed on (see
        // `block_messages_on_return`), so a second SIGTERM or a late SIGUSR1
        // cannot kill it by signal before it has removed its pid file and
        // returned its status. With none, the signals are given back first,
        // as in 1.4.1.
        let handlers = mem::take(&mut self.previous_signal_handlers);
        let mut given_back = false;
        if PENDING_END.get().is_none() {
            given_back = give_back_signal_handlers(&handlers);
            if !given_back || PENDING_END.get().is_some() {
                // An End came while they were being given back.
                catch_signals_again(&handlers, given_back);
                given_back = false;
            }
        }
        // Wait out any handler that is mid-write before the descriptor is
        // closed (or leak it if one stalls).
        let closable = RAW_MODE_SIGNAL_PIPE.disarm();
        let mut joined = false;
        if self.write_fd >= 0 {
            if let Err(error) = write_shutdown_wake(self.write_fd) {
                if error.raw_os_error() == Some(libc::EPIPE) {
                    // Shutdown or an End can let the source finish and close
                    // its reader before this wake is written. A normal join
                    // confirms that the closed reader completed the wake.
                    // The join is bounded because the source drop that ends
                    // `handle_session_signals` alone closes the reader. On a
                    // normal return nothing follows it; after a source error
                    // or panic, `failure.begin` arms the last resort first.
                    if let Some(thread) = self.thread.take() {
                        if thread.join().is_err() {
                            self.failure.begin(io::Error::other(WATCHER_PANIC_MESSAGE));
                        }
                        joined = true;
                    } else {
                        self.failure.begin(error);
                    }
                } else {
                    self.failure.begin(error);
                }
            }
            #[cfg(test)]
            record_end_at_stop_for_test();
            if closable {
                close_fd(self.write_fd);
            }
            self.write_fd = -1;
        }
        if !joined {
            let Some(thread) = self.thread.take() else {
                return self.failure.error();
            };
            let _ = thread.join();
        }
        // An End that a handler recorded and the watcher did not take (it
        // came after the watcher's last check) is taken here, on the stopping
        // thread: the session is ending, its command has been reaped or given
        // up on, and that decides the status as for any end.
        if PENDING_END.get().is_some() {
            if given_back {
                catch_signals_again(&handlers, true);
            }
            if let Some(signal) = PENDING_END.take() {
                end_session_after_signal(signal, &self.raw_mode_state, self.sigint_left_default);
            }
        }
        self.failure.error()
    }

    fn stop(&mut self) -> Option<io::Error> {
        let error = self.stop_inner();
        self.failure.mark_complete();
        error
    }

    fn stop_before_raw_guard(&mut self) -> Option<io::Error> {
        self.defer_failure_completion = true;
        self.stop_inner()
    }
}

impl Drop for SessionSignalWatcher {
    fn drop(&mut self) {
        let _ = self.stop_inner();
        if !self.defer_failure_completion {
            self.failure.mark_complete();
        }
    }
}

/// Puts prismtty's handler back on the signals in `handlers`, once an End
/// came while they were being given back (it is recorded, or its handler
/// passed `MESSAGE_GATE` first). SIGUSR1 and SIGUSR2 too only when
/// `messages_given_back`: an End that came after they were given back would
/// otherwise leave them at their earlier actions, a default one ending the
/// process. When they were not given back, their actions are left alone.
/// This puts a handler on them, never SIG_IGN or SIG_DFL.
fn catch_signals_again(handlers: &[(libc::c_int, libc::sigaction)], messages_given_back: bool) {
    for (signal, _) in handlers {
        if messages_given_back || !is_message_signal(*signal) {
            let _ = install_session_handler(*signal);
        }
    }
}

/// Owns signal supervision and raw mode as one ordered lifecycle. The signal
/// watcher is installed before raw mode is entered, and is always stopped and
/// joined before the shared termios state is released.
struct TerminalSession {
    signal_watcher: Option<SessionSignalWatcher>,
    raw_mode: Option<RawModeGuard>,
    fatal_signals: Option<FatalSignalGuard>,
    fatal_owner: Option<FatalPathOwner>,
}

impl TerminalSession {
    fn start(interactive: bool, sigint_left_default: bool) -> Result<Self, CliError> {
        // Acquire before any fatal slot is published or fatal action is
        // installed. The command-line program has one session; an embedding
        // with overlap leaves the later session without last-chance restore.
        let fatal_owner = FatalPathOwner::try_acquire();
        // Install the fatal actions before the watcher thread exists. A
        // thread that is already inside the earlier SIGBUS or SIGSEGV handler
        // puts the default action back when it returns; started later, the
        // watcher cannot do that over PrismTTY's action once raw mode is on.
        let fatal_signals = if fatal_owner.is_some() {
            Some(FatalSignalGuard::start(interactive)?)
        } else {
            None
        };
        let raw_mode_state = Arc::new(Mutex::new(RawModeLifecycle::Inactive));
        let mut signal_watcher =
            SessionSignalWatcher::start(Arc::clone(&raw_mode_state), sigint_left_default)?;
        let raw_mode = if interactive {
            match RawModeGuard::enable(raw_mode_state, fatal_owner.is_some()) {
                Ok(raw_mode) => Some(raw_mode),
                Err(error) => {
                    drop(fatal_signals);
                    if let Some(watcher_error) = signal_watcher.stop() {
                        return Err(watcher_error.into());
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        Ok(Self {
            signal_watcher: Some(signal_watcher),
            raw_mode,
            fatal_signals,
            fatal_owner,
        })
    }

    fn watcher_failed(&self) -> bool {
        self.signal_watcher
            .as_ref()
            .is_some_and(SessionSignalWatcher::failed)
    }

    fn watcher_error(&self) -> Option<io::Error> {
        self.signal_watcher
            .as_ref()
            .and_then(SessionSignalWatcher::failure_error)
    }

    fn check_before_spawn(&mut self) -> Result<(), CliError> {
        if self.watcher_failed() {
            return Err(self.stop_after_watcher_failure().into());
        }
        Ok(())
    }

    fn stop(&mut self) -> Option<io::Error> {
        let mut error = None;
        let mut failure = None;
        if let Some(mut signal_watcher) = self.signal_watcher.take() {
            failure = Some(Arc::clone(&signal_watcher.failure));
            error = signal_watcher.stop_before_raw_guard();
        }
        drop(self.raw_mode.take());
        drop(self.fatal_signals.take());
        drop(self.fatal_owner.take());
        if let Some(failure) = failure {
            // Failure paths with a registered child perform their bounded
            // cleanup before this call. The watcher is joined and the raw
            // guard has made its final cooked-mode retry now.
            failure.mark_complete();
        }
        error
    }

    fn stop_after_watcher_failure(&mut self) -> io::Error {
        let observed = self.watcher_error();
        self.stop().or(observed).unwrap_or_else(|| {
            io::Error::other("signal watcher failed without recording its error")
        })
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn cleanup_child_after_watcher_failure(
    terminal_session: &mut TerminalSession,
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
) -> CliError {
    let observed = terminal_session
        .watcher_error()
        .unwrap_or_else(|| io::Error::other("signal watcher failed without recording its error"));
    let cleanup_error = cleanup_child_on_err::<(), _>(Err(observed), child)
        .expect_err("an injected watcher error cannot become success");
    terminal_session.stop().unwrap_or(cleanup_error).into()
}

const WATCHER_PANIC_MESSAGE: &str = "signal watcher stopped unexpectedly (panic)";

fn handle_session_signals(
    mut source: impl SessionSignalSource,
    shutdown: &AtomicBool,
    raw_mode_state: &SharedRawModeState,
    sigint_left_default: bool,
) -> io::Result<()> {
    handle_session_signal_source(
        &mut source,
        &PENDING_END,
        shutdown,
        || process_direct_continue(raw_mode_state),
        || {
            if in_session_leaders_process_group() && !in_the_background_of_its_terminal() {
                // Nothing in the session could continue this group, and no
                // terminal sends the signal again: the request is discarded,
                // as the kernel discards it when the signal has its default
                // action.
                return Ok(());
            }
            with_terminal_restored_for_job_control(
                || suspend_raw_mode_from_signal_state(raw_mode_state),
                || {
                    forward_signal_to_child(libc::SIGSTOP as u8);
                    // SAFETY: raise has no memory-safety preconditions; SIGSTOP cannot be
                    // caught and raw mode was restored just before.
                    unsafe {
                        // Target the calling thread so Linux delivers the
                        // stop before this worker can continue and reapply
                        // raw mode. A process-directed kill may return
                        // while SIGSTOP is still pending.
                        libc::raise(libc::SIGSTOP);
                    }
                    forward_signal_to_child(libc::SIGCONT as u8);
                },
                || reapply_raw_mode_from_signal_state(raw_mode_state),
            )
        },
        forward_message_to_command,
        |signal| end_session_after_signal(signal, raw_mode_state, sigint_left_default),
    )
}

fn run_session_signal_watcher(
    source: impl SessionSignalSource,
    shutdown: &AtomicBool,
    raw_mode_state: &SharedRawModeState,
    sigint_left_default: bool,
    failure: &Arc<WatcherFailureState>,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_session_signals(source, shutdown, raw_mode_state, sigint_left_default)
    }));
    let error = match result {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_) => io::Error::other(WATCHER_PANIC_MESSAGE),
    };
    failure.begin(error);
    #[cfg(test)]
    if STALL_BEFORE_WATCHER_FAILURE_RESTORE.swap(false, Ordering::SeqCst) {
        thread::sleep(Duration::from_secs(5));
    }
    if let Err(error) = terminate_raw_mode_from_signal_state(raw_mode_state) {
        failure.add_restore_error(&error);
    }
    wake_main_loop_after_input_failure();
}

/// Acts on source items until an End or the independent shutdown flag wins.
/// The stop byte remains a wake hint and a test fixture, not the shutdown
/// protocol. An ending signal recorded in `pending_end` outranks every queued
/// item: `end_session` takes it, and the watcher stops once that returns (the
/// main thread then finishes the session). A message queued behind it is not
/// delivered. `forward_message` passes on SIGUSR1 and SIGUSR2, and
/// `stop_for_job_control` performs one supervised stop and returns once the
/// wrapper has been continued, or returns at once when it discards the
/// request (see `in_session_leaders_process_group` and
/// `in_the_background_of_its_terminal`).
#[cfg(test)]
fn handle_session_signals_with(
    read_fd: RawFd,
    pending_end: &PendingEnd,
    raw_mode_state: &Mutex<RawModeLifecycle>,
    mut stop_for_job_control: impl FnMut() -> io::Result<()>,
    mut forward_message: impl FnMut(libc::c_int),
    mut end_session: impl FnMut(libc::c_int),
) {
    let mut source = PipeSessionSignalSource::new(read_fd);
    let shutdown = AtomicBool::new(false);
    let _ = handle_session_signal_source(
        &mut source,
        pending_end,
        &shutdown,
        || process_direct_continue(raw_mode_state),
        &mut stop_for_job_control,
        &mut forward_message,
        &mut end_session,
    );
}

fn handle_session_signal_source(
    source: &mut impl SessionSignalSource,
    pending_end: &PendingEnd,
    shutdown: &AtomicBool,
    mut direct_continue: impl FnMut(),
    mut stop_for_job_control: impl FnMut() -> io::Result<()>,
    mut forward_message: impl FnMut(libc::c_int),
    mut end_session: impl FnMut(libc::c_int),
) -> io::Result<()> {
    let mut pending = VecDeque::new();
    let mut resumed_at = None;
    loop {
        if pending_end.get().is_some() {
            // Taken here, or already by another thread, which then ends
            // the session.
            if let Some(signal) = pending_end.take() {
                end_session(signal);
            }
            break;
        }
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Some(item) = pending.pop_front() else {
            let batch = source.wait();
            // A signal or shutdown can arrive while the source blocks. End
            // outranks shutdown, and both outrank anything just returned.
            if pending_end.get().is_some() {
                if let Some(signal) = pending_end.take() {
                    end_session(signal);
                }
                break;
            }
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            match batch {
                SessionSignalBatch::Items(items) => {
                    pending.extend(items);
                    continue;
                }
                SessionSignalBatch::PipeEnd => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "signal pipe ended during an active session",
                    ));
                }
                SessionSignalBatch::Failure(error) => return Err(error),
            }
        };
        // This load is the ordering point for the item. Shutdown recorded
        // after it does not cancel work already selected here.
        if pending_end.get().is_some() {
            if let Some(signal) = pending_end.take() {
                end_session(signal);
            }
            break;
        }
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let SessionSignalItem::PipeByte(signal) = item else {
            direct_continue();
            continue;
        };
        if signal == RAW_SIGNAL_STOP_BYTE {
            #[cfg(test)]
            record_end_at_stop_for_test();
            break;
        }
        let signal = libc::c_int::from(signal);
        if is_end_signal(signal) {
            // The handler recorded it before it wrote this byte; a byte that
            // came alone counts all the same.
            pending_end.record(signal);
            continue;
        }
        if is_message_signal(signal) {
            forward_message(signal);
            continue;
        }
        if signal == libc::SIGCONT {
            direct_continue();
            continue;
        }
        if JOB_CONTROL_SIGNALS.contains(&signal) {
            if is_stale_stop_request(signal, resumed_at, || {
                owns_terminal(libc::STDIN_FILENO) == Some(true)
            }) {
                continue;
            }
            if let Err(error) = stop_for_job_control() {
                warn(format_args!(
                    "prismtty: job-control terminal transition failed: {error}"
                ));
            }
            // A resize while stopped signalled the shell, which owned the
            // terminal then, so check the size again.
            RESIZE_SIGNAL_PIPE.notify(RESIZE_WAKE_BYTE);
            // Stop requests queued before the resume were satisfied by this
            // stop, just as SIGCONT discards pending stop signals. Replaying
            // them would stop the wrapper again right after `fg`: a
            // background read of the terminal raises SIGTTIN each time it
            // restarts, queueing a burst of them.
            pending.extend(
                ready_signal_bytes(source.read_fd())
                    .into_iter()
                    .map(SessionSignalItem::PipeByte),
            );
            pending.retain(|item| {
                !matches!(
                    item,
                    SessionSignalItem::PipeByte(byte)
                        if JOB_CONTROL_SIGNALS.contains(&libc::c_int::from(*byte))
                )
            });
            resumed_at = Some(Instant::now());
        }
    }
    Ok(())
}

fn process_direct_continue(raw_mode_state: &Mutex<RawModeLifecycle>) {
    #[cfg(test)]
    DIRECT_CONTINUE_COUNT.fetch_add(1, Ordering::SeqCst);
    if let Err(error) = reassert_raw_mode_from_signal_state(raw_mode_state) {
        warn(format_args!(
            "prismtty: could not reapply raw terminal mode: {error}"
        ));
    }
    RESIZE_SIGNAL_PIPE.notify(RESIZE_WAKE_BYTE);
}

/// How long after a job-control resume a SIGTTIN or SIGTTOU that reaches the
/// watcher while the wrapper is in the foreground is still taken as stale.
const STALE_STOP_WINDOW: Duration = Duration::from_secs(1);

/// The kernel raises SIGTTIN and SIGTTOU only for terminal I/O from the
/// background. One that reaches the watcher in the foreground shortly after a
/// resume was queued by a handler the stop interrupted mid-way, which only
/// finishes once the wrapper is continued; it is not a new request.
fn is_stale_stop_request(
    signal: libc::c_int,
    resumed_at: Option<Instant>,
    in_foreground: impl FnOnce() -> bool,
) -> bool {
    signal != libc::SIGTSTP
        && resumed_at.is_some_and(|at| at.elapsed() < STALE_STOP_WINDOW)
        && in_foreground()
}

/// Whether this process is in the process group of its session's leader: it
/// leads the session itself (a terminal window, tmux, ssh or a container
/// started it directly), or the leader runs it without job control. The
/// leader's parent is outside the session. When every other member of the
/// group descends from the leader without leaving the group, no member has a
/// parent in another group of the session: the group is orphaned. The kernel
/// discards a SIGTSTP, SIGTTIN or SIGTTOU with its default action for an
/// orphaned group, because nothing in the session could continue it, and a
/// stop by SIGSTOP, which is never discarded, would freeze the session. A
/// job-control shell puts each job in a group of its own, so a job that can
/// be continued is never in this group.
///
/// The group is not always orphaned: a process can be in it and have its
/// parent in another group of the session. bash 3.2 starts the process of a
/// process substitution in a pipeline that way (`cat <(ptty cmd) | cat`): in
/// the shell's own group, as a child of the pipeline. A process cannot tell
/// that from its own ids. `in_the_background_of_its_terminal` covers it
/// where the kernel keeps sending stop signals; in the foreground such a
/// process still discards a stop. A group that became orphaned later,
/// because its shell died, is not recognized either.
fn in_session_leaders_process_group() -> bool {
    // SAFETY: getpgrp and getsid have no memory-safety preconditions; both
    // only query the calling process.
    let (group, session) = unsafe { (libc::getpgrp(), libc::getsid(0)) };
    names_the_session_leaders_group(group, session)
}

/// Whether `group` and `session`, as `getpgrp` and `getsid(0)` gave them,
/// name the process group of the session's leader. Only known ids are
/// compared: Linux gives 0 for a group or a session whose leader is outside
/// the caller's PID namespace (a sandbox that makes a new one without a new
/// session), so two zeros are two unknowns and not a match, and the caller
/// may well be a job of a shell that can continue it. A failed call gives -1.
fn names_the_session_leaders_group(group: libc::pid_t, session: libc::pid_t) -> bool {
    group > 0 && group == session
}

/// Whether this process is in the background of its controlling terminal:
/// stdin, stdout or stderr is that terminal, and another process group is
/// its foreground job. A process there can be in the leader's group and
/// have a parent that could continue it (see
/// `in_session_leaders_process_group`). The kernel then does not take the
/// group as orphaned: it answers a read of the terminal, a change of its
/// settings, and a write under `stty tostop`, with SIGTTIN or SIGTTOU, and
/// does so again each time the interrupted call restarts. A discard would
/// turn that into a busy loop, so the wrapper stops there, as a plain
/// program does. In an orphaned group the call fails with EIO instead, and
/// no stop signal comes from the terminal.
fn in_the_background_of_its_terminal() -> bool {
    [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO]
        .into_iter()
        .any(|fd| owns_terminal(fd) == Some(false))
}

/// Whether this process group is the foreground job of the terminal on `fd`,
/// or `None` when that cannot be told: `fd` is not this process's controlling
/// terminal, or the terminal has no foreground job. macOS goes on naming a
/// foreground job whose processes have all ended: that is `Some(false)`
/// here, not `None`.
fn owns_terminal(fd: RawFd) -> Option<bool> {
    // SAFETY: tcgetpgrp and getpgrp have no memory-safety preconditions.
    let (foreground, own) = unsafe { (libc::tcgetpgrp(fd), libc::getpgrp()) };
    (foreground > 0).then_some(foreground == own)
}

fn current_pty_size() -> PtySize {
    let stdout = io::stdout();
    if let Some(size) = pty_size_from_fd(stdout.as_fd()) {
        return size;
    }

    let stdin = io::stdin();
    fallback_pty_size(pty_size_from_fd(stdin.as_fd()))
}

/// The height and width of the terminal PrismTTY writes to, 0 for one that
/// is not known.
pub(super) fn output_terminal_size() -> (u16, u16) {
    pty_size_from_fd(io::stdout().as_fd()).map_or((0, 0), |size| (size.rows, size.cols))
}

fn fallback_pty_size(size: Option<PtySize>) -> PtySize {
    size.unwrap_or_default()
}

fn pty_size_from_fd(fd: BorrowedFd<'_>) -> Option<PtySize> {
    // SAFETY: winsize is a plain C struct; the ioctl fills it before it is read.
    let mut winsize: libc::winsize = unsafe { mem::zeroed() };
    // SAFETY: TIOCGWINSZ takes a pointer to a winsize; `winsize` is valid and exclusively borrowed
    // and `fd` is a live borrowed descriptor.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &mut winsize) };
    if result != 0 || winsize.ws_row == 0 || winsize.ws_col == 0 {
        return None;
    }

    Some(PtySize {
        rows: winsize.ws_row,
        cols: winsize.ws_col,
        pixel_width: winsize.ws_xpixel,
        pixel_height: winsize.ws_ypixel,
    })
}

struct PtyResizeWatcher {
    write_fd: RawFd,
    thread: Option<thread::JoinHandle<()>>,
    previous_signal_handler: libc::sigaction,
}

#[cfg(test)]
static RESIZE_THREAD_SETUP_FDS: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

fn give_back_resize_signal_handler(previous_signal_handler: &libc::sigaction) {
    let previous = previous_signal_handler.sa_sigaction;
    if !cfg!(target_os = "macos") || (previous != libc::SIG_DFL && previous != libc::SIG_IGN) {
        restore_signal_handler(libc::SIGWINCH, previous_signal_handler);
    }
}

impl PtyResizeWatcher {
    fn start(master: Box<dyn portable_pty::MasterPty + Send>) -> io::Result<Self> {
        let (read_fd, write_fd) = pipe_fds()?;
        #[cfg(test)]
        {
            RESIZE_THREAD_SETUP_FDS[0].store(read_fd, Ordering::SeqCst);
            RESIZE_THREAD_SETUP_FDS[1].store(write_fd, Ordering::SeqCst);
        }
        if let Err(error) = set_fd_nonblocking(write_fd) {
            close_fd(read_fd);
            close_fd(write_fd);
            return Err(error);
        }
        RESIZE_SIGNAL_PIPE.arm(write_fd);
        let notify: extern "C" fn(libc::c_int) = notify_resize_for_signal;
        let previous_signal_handler = match install_signal_handler(
            libc::SIGWINCH,
            notify as libc::sighandler_t,
            libc::SA_RESTART,
        ) {
            Ok(previous) => previous,
            Err(error) => {
                close_fd(read_fd);
                if RESIZE_SIGNAL_PIPE.disarm() {
                    close_fd(write_fd);
                }
                return Err(error);
            }
        };
        // SAFETY: read_fd was just created by pipe_fds and ownership moves into the closure. If
        // the thread cannot start, dropping that closure closes the descriptor.
        let read_fd = unsafe { OwnedFd::from_raw_fd(read_fd) };
        let thread = match spawn_supervised("resize watcher", move || {
            resize_pty_on_signals(master, read_fd)
        }) {
            Ok(thread) => thread,
            Err(error) => {
                give_back_resize_signal_handler(&previous_signal_handler);
                if RESIZE_SIGNAL_PIPE.disarm() {
                    close_fd(write_fd);
                }
                return Err(error);
            }
        };
        Ok(Self {
            write_fd,
            thread: Some(thread),
            previous_signal_handler,
        })
    }

    /// Gives SIGWINCH back to its earlier action, except on macOS when that
    /// action is SIG_DFL or SIG_IGN. There the kernel can act on an action
    /// written while a SIGWINCH is being delivered on another thread, after
    /// it chose to deliver it: SIG_DFL read then ends the process by
    /// SIGWINCH, and SIG_IGN makes it call address 1. So prismtty's handler
    /// stays; once its pipe is disarmed below it writes nothing, and does
    /// what SIGWINCH's default does. An earlier handler is written back:
    /// a handler replacing a handler is safe.
    fn stop(&mut self) {
        give_back_resize_signal_handler(&self.previous_signal_handler);
        // From the disarm on, a run of the handler that starts writes
        // nothing, whether the earlier action was given back or the handler
        // stays; wait out any run that is mid-write before the descriptor is
        // closed (or leak it if one stalls).
        let closable = RESIZE_SIGNAL_PIPE.disarm();
        if self.write_fd >= 0 {
            write_signal_byte(self.write_fd, RESIZE_STOP_BYTE);
            if closable {
                close_fd(self.write_fd);
            }
            self.write_fd = -1;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for PtyResizeWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

extern "C" fn notify_resize_for_signal(_signal: libc::c_int) {
    // Put back on return: the code this signal interrupted may read errno
    // next, and the write below can set it.
    let errno = nix::errno::Errno::last_raw();
    RESIZE_SIGNAL_PIPE.notify(RESIZE_WAKE_BYTE);
    nix::errno::Errno::set_raw(errno);
}

fn resize_pty_on_signals(master: Box<dyn portable_pty::MasterPty + Send>, read_fd: OwnedFd) {
    let mut last_size = start_pty_size_sync(&*master, current_pty_size());
    while let Some(bytes) = read_signal_bytes(read_fd.as_raw_fd()) {
        if bytes.contains(&RESIZE_STOP_BYTE) {
            break;
        }
        last_size = sync_pty_size(&*master, last_size, current_pty_size());
    }
}

/// Compares against the PTY's own size rather than the outer terminal's: a
/// resize made after the PTY was opened, before the SIGWINCH handler was
/// installed, would otherwise never reach it.
fn start_pty_size_sync(master: &dyn portable_pty::MasterPty, outer_size: PtySize) -> PtySize {
    let pty_size = master.get_size().unwrap_or_default();
    sync_pty_size(master, pty_size, outer_size)
}

/// Gives the PTY the outer terminal's size when it differs from the size the
/// PTY was last given, and returns the size it was given now.
fn sync_pty_size(
    master: &dyn portable_pty::MasterPty,
    last_size: PtySize,
    outer_size: PtySize,
) -> PtySize {
    if outer_size != last_size {
        let _ = master.resize(outer_size);
    }
    outer_size
}

/// Creates a close-on-exec pipe. The signal self-pipe exists before the
/// wrapped command is spawned, and portable-pty's /dev/fd scan, the only other
/// thing that keeps it out of the child, does nothing when /proc is missing.
/// macOS has no pipe2, so the flag is set afterwards; the only fork is the
/// spawn on this same thread, so no child can inherit the ends in between.
pub(super) fn pipe_fds() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid array of two c_int that pipe fills on success.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        if let Err(error) = set_fd_cloexec(fd) {
            close_fd(fds[0]);
            close_fd(fds[1]);
            return Err(error);
        }
    }
    Ok((fds[0], fds[1]))
}

fn set_fd_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_GETFD takes no pointer argument; an invalid `fd` reports EBADF instead of touching
    // memory.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFD takes an integer flags argument.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn set_fd_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_GETFL takes no pointer argument; an invalid `fd` reports EBADF instead of touching
    // memory.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFL takes an integer flags argument.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

enum SignalPipeRead {
    Bytes(Vec<u8>),
    WouldBlock,
    End,
}

fn read_signal_bytes_once(read_fd: RawFd) -> io::Result<SignalPipeRead> {
    let mut buffer = [0_u8; 64];
    loop {
        // SAFETY: `buffer` is valid for writes of `buffer.len()` bytes for the call and `read_fd`
        // is our own pipe end.
        let read = unsafe {
            libc::read(
                read_fd,
                buffer.as_mut_ptr().cast::<libc::c_void>(),
                buffer.len(),
            )
        };
        if read > 0 {
            return Ok(SignalPipeRead::Bytes(buffer[..read as usize].to_vec()));
        }
        if read == 0 {
            return Ok(SignalPipeRead::End);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) => return Ok(SignalPipeRead::WouldBlock),
            _ => return Err(error),
        }
    }
}

fn read_signal_bytes_result(read_fd: RawFd) -> io::Result<Option<Vec<u8>>> {
    match read_signal_bytes_once(read_fd)? {
        SignalPipeRead::Bytes(bytes) => Ok(Some(bytes)),
        SignalPipeRead::End | SignalPipeRead::WouldBlock => Ok(None),
    }
}

fn read_signal_bytes(read_fd: RawFd) -> Option<Vec<u8>> {
    read_signal_bytes_result(read_fd).ok().flatten()
}

/// Reads whatever is already queued in the signal pipe without waiting. The
/// pass limit keeps a burst that is still being written from pinning the
/// thread.
fn ready_signal_bytes(read_fd: RawFd) -> Vec<u8> {
    let mut bytes = Vec::new();
    for _ in 0..1024 {
        let mut poll_fd = libc::pollfd {
            fd: read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
        if unsafe { libc::poll(&mut poll_fd, 1, 0) } <= 0 || poll_fd.revents & libc::POLLIN == 0 {
            break;
        }
        match read_signal_bytes(read_fd) {
            Some(read) => bytes.extend(read),
            None => break,
        }
    }
    bytes
}

fn write_signal_byte(write_fd: RawFd, byte: u8) {
    let bytes = [byte];
    // SAFETY: `bytes` is valid for reads of `bytes.len()`; write is async-signal-safe and
    // `write_fd` is our nonblocking pipe end.
    unsafe {
        libc::write(write_fd, bytes.as_ptr().cast::<libc::c_void>(), bytes.len());
    }
}

/// Wakes the watcher after shutdown is recorded. This is ordinary thread
/// code, so an interrupted write is retried. The signal handler deliberately
/// keeps its one-shot write instead.
fn write_shutdown_wake(write_fd: RawFd) -> io::Result<()> {
    let byte = [RAW_SIGNAL_STOP_BYTE];
    loop {
        // SAFETY: `byte` is valid for one-byte reads and `write_fd` is the
        // session's nonblocking pipe writer.
        let written = unsafe { libc::write(write_fd, byte.as_ptr().cast(), byte.len()) };
        if written == 1 {
            return Ok(());
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "signal watcher shutdown write returned zero",
            ));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(()),
            _ => return Err(error),
        }
    }
}

fn close_fd(fd: RawFd) {
    if fd >= 0 {
        // SAFETY: `fd` is a descriptor this module opened and owns, and it is not used after this
        // call.
        unsafe {
            libc::close(fd);
        }
    }
}

/// Puts SIGCHLD back to its default disposition when it was inherited as
/// ignored (or with SA_NOCLDWAIT). Either makes the kernel reap the wrapped
/// child itself, so waiting for it fails with ECHILD and its exit status is
/// lost. prismtty never handles SIGCHLD, and portable-pty already resets it
/// for the child, so nothing else sees the change.
fn ensure_child_is_reapable() -> io::Result<()> {
    // SAFETY: sigaction is a plain C struct; the sigaction call fills it before it is read.
    let mut current = unsafe { mem::zeroed::<libc::sigaction>() };
    // SAFETY: a null new-action pointer only queries the disposition; `current` is valid for the
    // call.
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut current) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if current.sa_sigaction != libc::SIG_IGN && current.sa_flags & libc::SA_NOCLDWAIT == 0 {
        return Ok(());
    }
    // SAFETY: sigaction is a plain C struct; all-zero is SIG_DFL with no flags, and the mask is
    // initialized below.
    let mut default = unsafe { mem::zeroed::<libc::sigaction>() };
    default.sa_sigaction = libc::SIG_DFL;
    // SAFETY: `default.sa_mask` is a valid, exclusively borrowed sigset_t.
    unsafe {
        libc::sigemptyset(&mut default.sa_mask);
    }
    // SAFETY: `default` is a valid action for the call; a null old-action pointer is permitted.
    if unsafe { libc::sigaction(libc::SIGCHLD, &default, std::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether the caller left SIGINT at its default action and unblocked, as a
/// shell starts a foreground command. A caller that ignored it (`cmd &` in a
/// script), blocked it, or catches it with a handler of its own (a program
/// that runs prismtty in process) chose what SIGINT does to this process.
fn caller_left_sigint_default() -> bool {
    // SAFETY: sigset_t is a plain C type; pthread_sigmask writes it before it is read.
    let mut blocked = unsafe { mem::zeroed::<libc::sigset_t>() };
    // SAFETY: a null new-set pointer only queries the calling thread's mask into `blocked`.
    let queried =
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut blocked) } == 0;
    // SAFETY: `blocked` was written by pthread_sigmask above.
    let unblocked = queried && unsafe { libc::sigismember(&blocked, libc::SIGINT) } == 0;
    // SAFETY: sigaction is a plain C struct; the sigaction call fills it before it is read.
    let mut current = unsafe { mem::zeroed::<libc::sigaction>() };
    // SAFETY: a null new-action pointer only queries the disposition into `current`.
    let queried = unsafe { libc::sigaction(libc::SIGINT, std::ptr::null(), &mut current) } == 0;
    unblocked && queried && current.sa_sigaction == libc::SIG_DFL
}

/// Ends prismtty by `signal`'s default action, as the wrapped command ended,
/// so whoever waits for prismtty sees the wait status it would have seen for
/// the command. Only for a signal the caller left at its default action and
/// unblocked, once prismtty has cleaned up. The signal is raised on the
/// calling thread and unblocked there, which delivers it before
/// pthread_sigmask returns; a process-directed kill could instead be taken by
/// another thread while this one went on. Should that return, prismtty exits
/// with 128 plus the signal, the status it reported before.
fn die_from_signal(signal: libc::c_int) -> ! {
    // SAFETY: sigaction and sigset_t are plain C types, initialized before use; every call takes
    // valid pointers to these locals, and _exit never returns.
    unsafe {
        let mut default = mem::zeroed::<libc::sigaction>();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut default.sa_mask);
        libc::sigaction(signal, &default, std::ptr::null_mut());
        let mut only = mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut only);
        libc::sigaddset(&mut only, signal);
        libc::raise(signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &only, std::ptr::null_mut());
        libc::_exit(128 + signal)
    }
}

/// True when `signal` is currently ignored, for example inherited as ignored
/// from `nohup`.
fn signal_is_ignored(signal: libc::c_int) -> bool {
    // SAFETY: sigaction is a plain C struct; the sigaction call fills it before it is read.
    let mut current = unsafe { mem::zeroed::<libc::sigaction>() };
    // SAFETY: a null new-action pointer only queries the disposition; `current` is valid for the
    // call.
    let queried = unsafe { libc::sigaction(signal, std::ptr::null(), &mut current) } == 0;
    queried && current.sa_sigaction == libc::SIG_IGN
}

fn signal_action(signal: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: sigaction is a plain C struct; the query fills `current` before
    // it is returned.
    let mut current = unsafe { mem::zeroed::<libc::sigaction>() };
    // SAFETY: a null new-action pointer only queries the disposition.
    if unsafe { libc::sigaction(signal, std::ptr::null(), &mut current) } == 0 {
        Ok(current)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Puts prismtty's handler for the session signals on `signal`, with the
/// context it needs (SA_SIGINFO, see `block_messages_on_return`), and
/// returns the action it replaced.
fn install_session_handler(signal: libc::c_int) -> io::Result<libc::sigaction> {
    let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
        restore_raw_mode_for_signal;
    install_signal_handler(
        signal,
        handler as libc::sighandler_t,
        libc::SA_RESTART | libc::SA_SIGINFO,
    )
}

fn install_session_handler_for_setup(signal: libc::c_int) -> io::Result<libc::sigaction> {
    #[cfg(all(target_os = "macos", test))]
    if SIGNAL_HANDLER_SETUP_FAILURE.load(Ordering::SeqCst) == signal {
        return Err(io::Error::other("injected signal handler setup failure"));
    }
    install_session_handler(signal)
}

fn install_fatal_signal_handler(signal: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: sigaction is a plain C struct; the fields used are initialized
    // below.
    let mut action = unsafe { mem::zeroed::<libc::sigaction>() };
    // SAFETY: sigaction is a plain C struct and fills `previous` before it is
    // returned.
    let mut previous = unsafe { mem::zeroed::<libc::sigaction>() };
    action.sa_sigaction = restore_raw_mode_for_fatal_signal as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    // Block the whole fatal set while the one immutable snapshot is read and
    // restored. The handler changes the delivered signal to its default
    // disposition only after that restoration.
    // SAFETY: `action.sa_mask` is a valid, exclusively borrowed sigset_t.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for blocked in FATAL_SIGNALS {
            libc::sigaddset(&mut action.sa_mask, blocked);
        }
        // The foreground-owner check and tcsetattr are separate operations.
        // If ownership changes between them, block the job-control signal the
        // terminal write would otherwise raise in this handler.
        libc::sigaddset(&mut action.sa_mask, libc::SIGTTOU);
    }
    // SAFETY: the handler has the SA_SIGINFO ABI and lives for the process;
    // both action structures are valid for the call.
    if unsafe { libc::sigaction(signal, &action, &mut previous) } == 0 {
        Ok(previous)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `handler` is the address of an `extern "C"` function that lives for the
/// whole process and takes the arguments `flags` asks for (SA_SIGINFO or
/// not).
fn install_signal_handler(
    signal: libc::c_int,
    handler: libc::sighandler_t,
    flags: libc::c_int,
) -> io::Result<libc::sigaction> {
    // SAFETY: sigaction is a plain C struct; the fields used are set below and the rest stay zero.
    let mut action = unsafe { mem::zeroed::<libc::sigaction>() };
    // SAFETY: sigaction is a plain C struct; the sigaction call fills it before it is returned.
    let mut previous = unsafe { mem::zeroed::<libc::sigaction>() };
    action.sa_sigaction = handler;
    action.sa_flags = flags;
    // SAFETY: `action.sa_mask` is a valid, exclusively borrowed sigset_t.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
    }
    // SAFETY: `handler` is an `extern "C"` function for these `flags` that lives for the whole
    // process; `action` and `previous` are valid for the call.
    if unsafe { libc::sigaction(signal, &action, &mut previous) } == 0 {
        Ok(previous)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Restores setup changes exactly. Setup runs before raw mode or a child, so
/// the session-end tail substitution must not leave a handler behind here.
fn restore_signal_handlers_exactly(handlers: &[(libc::c_int, libc::sigaction)]) {
    for (signal, previous) in handlers {
        restore_signal_handler(*signal, previous);
    }
}

/// Gives the signals in `handlers` back to their earlier actions, SIGUSR1
/// and SIGUSR2 last and only if no End passed `MESSAGE_GATE` first. Returns
/// whether all of them were given back. On macOS, a stop signal whose earlier
/// action was SIG_DFL gets a small stop tail instead of a handler-to-default
/// swap while another thread may already be entering the handler.
fn give_back_signal_handlers(handlers: &[(libc::c_int, libc::sigaction)]) -> bool {
    #[cfg(test)]
    give_back_step_for_test(GiveBackStep::Begin);
    let (messages, others): (Vec<_>, Vec<_>) = handlers
        .iter()
        .partition(|(signal, _)| is_message_signal(*signal));
    let give_back = |handlers: Vec<&(libc::c_int, libc::sigaction)>| {
        for (signal, previous) in handlers {
            if cfg!(target_os = "macos")
                && previous.sa_sigaction == libc::SIG_DFL
                && JOB_CONTROL_SIGNALS.contains(signal)
            {
                let handler: extern "C" fn(libc::c_int) = stop_after_the_session;
                let _ = install_signal_handler(
                    *signal,
                    handler as libc::sighandler_t,
                    libc::SA_RESTART,
                );
            } else {
                restore_signal_handler(*signal, previous);
            }
            #[cfg(test)]
            give_back_step_for_test(GiveBackStep::GivenBack(*signal));
        }
    };
    give_back(others);
    // None to give back: the caller did not catch them, or this is a
    // second stop.
    let given_back = messages.is_empty()
        || match SessionSignalMask::block() {
            Ok(_blocked) => MESSAGE_GATE.give_back_unless_an_end(|| {
                #[cfg(test)]
                give_back_step_for_test(GiveBackStep::Gated);
                give_back(messages);
            }),
            Err(error) => {
                warn(format_args!(
                    "prismtty: could not give SIGUSR1 and SIGUSR2 back: {error}"
                ));
                false
            }
        };
    #[cfg(test)]
    give_back_step_for_test(GiveBackStep::Done);
    given_back
}

/// The macOS tail left on a formerly-default SIGTSTP, SIGTTIN, or SIGTTOU.
/// It intentionally reports SIGSTOP, and unlike the kernel defaults it can
/// stop an orphaned group and can stop repeatedly. It also remains caught for
/// an in-process caller and across a later fork until exec.
///
/// Async-signal-safe: it reads and restores thread-local errno and calls only
/// raise(SIGSTOP), which POSIX specifies as async-signal-safe. It allocates,
/// locks, and formats nothing.
extern "C" fn stop_after_the_session(_signal: libc::c_int) {
    let errno = nix::errno::Errno::last_raw();
    // SAFETY: raise is async-signal-safe and SIGSTOP cannot be caught.
    unsafe {
        libc::raise(libc::SIGSTOP);
    }
    nix::errno::Errno::set_raw(errno);
}

/// Test only: the points of a give-back where a probe can act.
#[cfg(test)]
#[derive(Clone, Copy)]
enum GiveBackStep {
    /// Before the first signal is given back.
    Begin,
    /// Once the gate let SIGUSR1 and SIGUSR2 be given back, before they are.
    Gated,
    /// Just after this signal was given back.
    GivenBack(libc::c_int),
    /// After the give-back.
    Done,
}

#[cfg(test)]
static GIVE_BACK_HOOK: Mutex<Option<fn(GiveBackStep)>> = Mutex::new(None);

#[cfg(test)]
fn give_back_step_for_test(step: GiveBackStep) {
    let hook = *GIVE_BACK_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(hook) = hook {
        hook(step);
    }
}

fn restore_signal_handler(signal: libc::c_int, previous: &libc::sigaction) {
    // SAFETY: `previous` was returned by sigaction in `install_signal_handler`; a null old-action
    // pointer is permitted.
    unsafe {
        libc::sigaction(signal, previous, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::os::fd::RawFd;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::{Duration, Instant};

    use nix::libc;
    use nix::sys::termios::{InputFlags, LocalFlags, OutputFlags, Termios};

    #[cfg(target_os = "macos")]
    fn same_raw_terminal_mode(left: libc::termios, right: libc::termios) -> bool {
        let libc::termios {
            c_iflag: left_iflag,
            c_oflag: left_oflag,
            c_cflag: left_cflag,
            c_lflag: left_lflag,
            c_cc: left_cc,
            c_ispeed: left_ispeed,
            c_ospeed: left_ospeed,
        } = left;
        let libc::termios {
            c_iflag: right_iflag,
            c_oflag: right_oflag,
            c_cflag: right_cflag,
            c_lflag: right_lflag,
            c_cc: right_cc,
            c_ispeed: right_ispeed,
            c_ospeed: right_ospeed,
        } = right;

        left_iflag == right_iflag
            && left_oflag == right_oflag
            && left_cflag == right_cflag
            && left_lflag & !libc::PENDIN == right_lflag & !libc::PENDIN
            && left_cc == right_cc
            && left_ispeed == right_ispeed
            && left_ospeed == right_ospeed
    }

    /// The macOS kernel sets transient PENDIN when canonical mode is restored and clears it on input.
    fn same_terminal_mode(left: &Termios, right: &Termios) -> bool {
        #[cfg(target_os = "macos")]
        {
            same_raw_terminal_mode(left.clone().into(), right.clone().into())
        }
        #[cfg(not(target_os = "macos"))]
        {
            left == right
        }
    }

    struct InjectedSignalSource {
        batches: VecDeque<super::SessionSignalBatch>,
        read_fd: RawFd,
    }

    impl InjectedSignalSource {
        fn new(batches: impl IntoIterator<Item = super::SessionSignalBatch>) -> Self {
            Self {
                batches: batches.into_iter().collect(),
                read_fd: -1,
            }
        }
    }

    impl super::SessionSignalSource for InjectedSignalSource {
        fn wait(&mut self) -> super::SessionSignalBatch {
            self.batches.pop_front().unwrap_or_else(|| {
                super::SessionSignalBatch::Items(vec![super::SessionSignalItem::PipeByte(
                    super::RAW_SIGNAL_STOP_BYTE,
                )])
            })
        }

        fn read_fd(&self) -> RawFd {
            self.read_fd
        }
    }

    #[cfg(target_os = "macos")]
    fn kevent_for_test(filter: i16, ident: usize, flags: u16, data: isize) -> libc::kevent {
        // SAFETY: kevent is a plain C struct initialized field by field.
        let mut event = unsafe { std::mem::zeroed::<libc::kevent>() };
        event.filter = filter;
        event.ident = ident;
        event.flags = flags;
        event.data = data;
        event
    }

    /// A source whose waits run the macOS kqueue adapter on the listed event
    /// arrays, one per wait, and log each wait. Past the list it returns the
    /// stop byte, which ends the loop.
    #[cfg(target_os = "macos")]
    struct KeventSource<'a> {
        waits: VecDeque<Vec<libc::kevent>>,
        read_fd: RawFd,
        log: &'a std::cell::RefCell<Vec<&'static str>>,
    }

    #[cfg(target_os = "macos")]
    impl super::SessionSignalSource for KeventSource<'_> {
        fn wait(&mut self) -> super::SessionSignalBatch {
            self.log.borrow_mut().push("wait");
            match self.waits.pop_front() {
                Some(events) => super::macos_signal_batch(&events, self.read_fd),
                None => super::SessionSignalBatch::Items(vec![super::SessionSignalItem::PipeByte(
                    super::RAW_SIGNAL_STOP_BYTE,
                )]),
            }
        }

        fn read_fd(&self) -> RawFd {
            self.read_fd
        }
    }

    #[test]
    fn stdin_reader_waits_through_would_block_instead_of_failing() {
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;

        let (read_fd, write_fd) = super::pipe_fds().expect("pipe");
        super::set_fd_nonblocking(read_fd).expect("nonblocking read end");
        // SAFETY: both descriptors were just created by pipe and are owned only here.
        let (reader, mut writer) = unsafe {
            (
                std::fs::File::from_raw_fd(read_fd),
                std::fs::File::from_raw_fd(write_fd),
            )
        };
        let feeder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            writer.write_all(b"hello").expect("write pipe");
        });
        let mut stdin = super::WaitWhenWouldBlock {
            inner: reader,
            fd: read_fd,
        };
        let mut buffer = [0_u8; 16];
        let read = stdin.read(&mut buffer).expect("read waits for data");
        assert_eq!(&buffer[..read], b"hello");
        feeder.join().expect("feeder");
        assert_eq!(
            stdin
                .read(&mut buffer)
                .expect("end of input once the writer closes"),
            0
        );
    }

    // stdout shares the terminal's file description with stdin, so it can be
    // non-blocking too, and a burst of output then fills the terminal's queue.
    #[test]
    fn stdout_writer_waits_through_would_block_instead_of_failing() {
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;

        let (read_fd, write_fd) = super::pipe_fds().expect("pipe");
        super::set_fd_nonblocking(write_fd).expect("nonblocking write end");
        // SAFETY: both descriptors were just created by pipe and are owned only here.
        let (mut reader, writer) = unsafe {
            (
                std::fs::File::from_raw_fd(read_fd),
                std::fs::File::from_raw_fd(write_fd),
            )
        };
        let mut stdout = super::WaitWhenWouldBlock {
            inner: writer,
            fd: write_fd,
        };
        let mut queued = 0;
        loop {
            match stdout.inner.write(&[b'x'; 4096]) {
                Ok(written) => queued += written,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill pipe: {error}"),
            }
        }
        let drainer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut drained = Vec::new();
            reader.read_to_end(&mut drained).expect("drain pipe");
            drained
        });
        stdout.write_all(b"hello").expect("write waits for room");
        stdout.flush().expect("flush");
        drop(stdout);
        let drained = drainer.join().expect("drainer");
        assert_eq!(drained.len(), queued + 5);
        assert!(drained.ends_with(b"hello"));
    }

    #[test]
    fn supervised_run_catches_a_panicking_body() {
        assert!(super::run_supervised("test-thread", || {}));
        assert!(!super::run_supervised("test-thread", || panic!(
            "intentional test panic"
        )));
    }

    // AUDIT L15: a child killed by a signal must report 128+signal, not a
    // misleading generic code (portable-pty's ExitStatus reports 1 and drops
    // the signal number, so we reap with waitpid and map the raw status).
    #[test]
    fn exit_code_from_wait_maps_signal_deaths_to_128_plus_signal() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let raw_status = |script: &str| {
            let mut command = std::process::Command::new("sh");
            command.arg("-c").arg(script);
            // SAFETY: the closure runs in the forked child before exec and only calls
            // async-signal-safe functions on a stack-local signal set. A signal the test runner
            // inherited as ignored or blocked must not keep sh alive.
            unsafe {
                command.pre_exec(|| {
                    let mut set = std::mem::zeroed::<libc::sigset_t>();
                    libc::sigemptyset(&mut set);
                    #[cfg(target_os = "linux")]
                    let signals = [libc::SIGTERM, 64];
                    #[cfg(not(target_os = "linux"))]
                    let signals = [libc::SIGTERM];
                    for signal in signals {
                        libc::sigaddset(&mut set, signal);
                        libc::signal(signal, libc::SIG_DFL);
                    }
                    libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                    Ok(())
                });
            }
            command.status().expect("run sh").into_raw()
        };
        assert_eq!(super::exit_code_from_wait(raw_status("exit 0")), 0);
        assert_eq!(super::exit_code_from_wait(raw_status("exit 42")), 42);
        assert_eq!(super::exit_code_from_wait(raw_status("kill -TERM $$")), 143);
        assert_eq!(super::exit_code_from_wait(raw_status("kill -KILL $$")), 137);
        #[cfg(target_os = "linux")]
        assert_eq!(super::exit_code_from_wait(raw_status("kill -64 $$")), 192);
    }

    #[test]
    fn only_a_death_by_sigint_counts_as_killed_by_sigint() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let raw_status = |script: &str| {
            let mut command = std::process::Command::new("sh");
            command.arg("-c").arg(script);
            // SAFETY: the closure runs in the forked child before exec and only calls
            // async-signal-safe functions on a stack-local signal set. A SIGINT the test runner
            // inherited as ignored or blocked must not keep sh alive.
            unsafe {
                command.pre_exec(|| {
                    let mut sigint = std::mem::zeroed::<libc::sigset_t>();
                    libc::sigemptyset(&mut sigint);
                    libc::sigaddset(&mut sigint, libc::SIGINT);
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::sigprocmask(libc::SIG_UNBLOCK, &sigint, std::ptr::null_mut());
                    Ok(())
                });
            }
            command.status().expect("run sh").into_raw()
        };
        assert!(super::killed_by_sigint(Some(raw_status("kill -INT $$"))));
        assert!(!super::killed_by_sigint(Some(raw_status("kill -TERM $$"))));
        assert!(!super::killed_by_sigint(Some(raw_status("exit 130"))));
        assert!(!super::killed_by_sigint(None));
    }

    /// Set, to `<probe>:<state>`, in a copy of this test binary that a test
    /// starts to run one probe in a process of its own: the probes change
    /// process-wide state that tests running in parallel threads would see.
    const PROBE: &str = "PRISMTTY_UNIT_TEST_PROBE";

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn notify_is_valid_token(token: libc::c_int) -> bool;
    }

    fn settle_fork_handlers() {
        #[cfg(target_os = "macos")]
        {
            static SETTLED: std::sync::Once = std::sync::Once::new();
            SETTLED.call_once(|| {
                // SAFETY: this harmless query initializes libnotify on a
                // normal thread before a multithreaded test process forks.
                unsafe {
                    let _ = notify_is_valid_token(0);
                }
            });
        }
    }

    /// The state a probe was started for, or `None` when it runs as an
    /// ordinary test of the suite, where it does nothing.
    fn probe_state(probe: &str) -> Option<String> {
        std::env::var(PROBE)
            .ok()?
            .strip_prefix(&format!("{probe}:"))
            .map(str::to_owned)
    }

    /// Runs the probe test `probe` alone in a copy of this test binary, for
    /// `state`, and returns what it printed.
    fn run_probe(probe: &str, state: &str) -> String {
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        settle_fork_handlers();
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "--exact",
                &format!("{module}::{probe}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{probe}:{state}"));
        let output = command.output().expect("run the probe");
        let printed = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && printed.contains("1 passed"),
            "probe {probe} for {state}: {output:?}"
        );
        printed
    }

    /// Runs a probe with a foreground controlling terminal and returns its
    /// real wait status, captured terminal output, and complete-mode restore.
    #[allow(
        clippy::zombie_processes,
        reason = "the raw waitpid below reaps the child and preserves its signal status"
    )]
    fn run_raw_fatal_probe_for(
        probe: &str,
        state: &str,
    ) -> (std::process::ExitStatus, Vec<u8>, bool, bool) {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt;

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("open probe PTY");
        let tty_path = pair.master.tty_name().expect("probe PTY name");
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(tty_path)
            .expect("open probe terminal");
        let original = nix::sys::termios::tcgetattr(&tty).expect("probe original mode");
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "--exact",
                &format!("{module}::{probe}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{probe}:{state}"))
            .stdin(tty.try_clone().expect("probe stdin"))
            .stdout(tty.try_clone().expect("probe stdout"))
            .stderr(tty.try_clone().expect("probe stderr"));
        // SAFETY: this runs after fork and before exec. It calls only
        // async-signal-safe functions with stack-local initialized values.
        unsafe {
            command.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut signals = std::mem::zeroed::<libc::sigset_t>();
                libc::sigemptyset(&mut signals);
                for signal in super::FATAL_SIGNALS {
                    libc::sigaddset(&mut signals, signal);
                    libc::signal(signal, libc::SIG_DFL);
                }
                libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
                Ok(())
            });
        }
        settle_fork_handlers();
        let child = command.spawn().expect("spawn fatal probe");
        let child_pid = child.id() as libc::pid_t;
        drop(pair.slave);
        let master_fd = pair.master.as_raw_fd().expect("probe master fd");
        super::set_fd_nonblocking(master_fd).expect("nonblocking probe master");
        let mut output = Vec::new();
        let drain_output = |output: &mut Vec<u8>| {
            let mut buffer = [0_u8; 4096];
            loop {
                // SAFETY: `buffer` is valid for writes and the master remains open.
                let read =
                    unsafe { libc::read(master_fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                if read > 0 {
                    output.extend_from_slice(&buffer[..read as usize]);
                    continue;
                }
                if read == 0 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if matches!(error.raw_os_error(), Some(libc::EAGAIN) | Some(libc::EIO)) {
                    break;
                }
                panic!("read fatal probe output: {error}");
            }
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut timed_out = false;
        let raw_status = loop {
            drain_output(&mut output);
            let mut status = 0;
            // SAFETY: `child_pid` is the exact unreaped child this test owns;
            // `status` is valid for the call.
            let waited = unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) };
            if waited == child_pid {
                break status;
            }
            assert_eq!(
                waited,
                0,
                "waitpid fatal probe: {}",
                std::io::Error::last_os_error()
            );
            if Instant::now() >= deadline {
                timed_out = true;
                // SAFETY: this is the exact child started above and it has not
                // been reaped, so its pid cannot have been reused.
                assert_eq!(unsafe { libc::kill(child_pid, libc::SIGKILL) }, 0);
                let kill_deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    // SAFETY: as above, this exact child remains unreaped.
                    let waited = unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) };
                    if waited == child_pid {
                        break;
                    }
                    assert_eq!(waited, 0, "waitpid killed fatal probe");
                    assert!(
                        Instant::now() < kill_deadline,
                        "fatal probe resisted SIGKILL"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                break status;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(raw_status);
        drain_output(&mut output);
        #[cfg(target_os = "macos")]
        let final_mode = {
            // macOS revokes the slave when its session leader dies, but the
            // master shares and retains the terminal settings.
            // SAFETY: `master_fd` remains open for this borrowed call.
            let master = unsafe { std::os::fd::BorrowedFd::borrow_raw(master_fd) };
            nix::sys::termios::tcgetattr(master).expect("probe final mode")
        };
        #[cfg(not(target_os = "macos"))]
        let final_mode = nix::sys::termios::tcgetattr(&tty).expect("probe final mode");
        let restored = same_terminal_mode(&final_mode, &original);
        (status, output, restored, timed_out)
    }

    fn run_raw_fatal_probe(probe: &str) -> (std::process::ExitStatus, Vec<u8>, bool, bool) {
        run_raw_fatal_probe_for(probe, "run")
    }

    #[test]
    fn real_abort_restores_the_terminal() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        let probe = "real_abort_restores_the_terminal";
        if probe_state(probe).is_some() {
            let _session = super::TerminalSession::start(true, false).expect("start raw session");
            println!("READY");
            std::io::stdout().flush().expect("flush READY");
            std::process::abort();
        }

        let (status, output, restored, timed_out) = run_raw_fatal_probe(probe);
        assert!(!timed_out, "abort probe timed out: {output:?}");
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{output:?}");
        assert!(restored, "abort left the terminal raw: {output:?}");
    }

    #[test]
    fn rust_stack_overflow_reports_and_restores_the_terminal() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        let probe = "rust_stack_overflow_reports_and_restores_the_terminal";
        if probe_state(probe).is_some() {
            #[allow(unconditional_recursion)]
            #[inline(never)]
            fn overflow(depth: usize) -> usize {
                let padding = [0_u8; 1024];
                std::hint::black_box(&padding);
                overflow(depth.wrapping_add(1)).wrapping_add(usize::from(padding[depth & 1023]))
            }

            let _session = super::TerminalSession::start(true, false).expect("start raw session");
            println!("READY");
            std::io::stdout().flush().expect("flush READY");
            let thread = std::thread::Builder::new()
                .name("overflow-probe".to_owned())
                .stack_size(64 * 1024)
                .spawn(|| overflow(0))
                .expect("spawn overflow thread");
            let _ = thread.join();
            panic!("stack-overflow probe survived");
        }

        let (status, output, restored, timed_out) = run_raw_fatal_probe(probe);
        assert!(!timed_out, "stack-overflow probe timed out: {output:?}");
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{output:?}");
        assert!(
            output
                .windows(b"has overflowed its stack".len())
                .any(|window| window == b"has overflowed its stack"),
            "Rust stack-overflow report missing: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(restored, "stack overflow left the terminal raw: {output:?}");
    }

    // A stack overflow is handled on the thread's alternate signal stack, and
    // so is a caught SIGABRT raised from that handler, in a second signal
    // frame below the first. The standard library sizes that stack from the
    // processor (max(SIGSTKSZ, AT_MINSIGSTKSZ)), so this probe makes the size
    // the variable: its overflow thread first puts in an alternate stack of
    // `size` bytes over a guard page, mapped as the standard library maps its
    // own. The test raises the size from MINSIGSTKSZ in steps of 256 bytes to
    // the first one at which Rust's report is printed, and goes on for 3072
    // bytes past it. From 1024 bytes past that first size on, every size must
    // end by SIGABRT with the terminal restored. The first four may still end
    // by SIGSEGV after the report, likely because abort() itself runs out of
    // the stack there, which no SIGABRT action changes; the standard library
    // never gives a thread a stack that small. How far that reaches depends
    // on the Rust version's own report and abort code, so the margin is
    // generous. When SIGABRT takes a second frame, SIGSEGV after the report
    // reached at least 2048 bytes past the first report in the runs measured,
    // so those four sizes cannot hide it.
    #[cfg(target_os = "linux")]
    #[test]
    fn stack_overflow_report_ends_in_sigabrt_on_small_alternate_stacks() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        const REJECTED: &str = "ALTERNATE STACK REJECTED";
        const SETUP_FAILED: &str = "ALTERNATE STACK SETUP FAILED";
        let probe = "stack_overflow_report_ends_in_sigabrt_on_small_alternate_stacks";
        if let Some(size) = probe_state(probe) {
            #[allow(unconditional_recursion)]
            #[inline(never)]
            fn overflow(depth: usize) -> usize {
                let padding = [0_u8; 1024];
                std::hint::black_box(&padding);
                overflow(depth.wrapping_add(1)).wrapping_add(usize::from(padding[depth & 1023]))
            }

            let size: usize = size.parse().expect("alternate stack size");
            let session = super::TerminalSession::start(true, false).expect("start raw session");
            println!("READY");
            std::io::stdout().flush().expect("flush READY");
            // No core file for the many crashes of this test: a core_pattern
            // pipe may ignore the RLIMIT_CORE of 0 that the probe runner sets.
            // The terminal restore and Rust's report read no /proc file.
            // SAFETY: PR_SET_DUMPABLE takes one integer argument and changes
            // only whether this process may be dumped or traced.
            let undumpable = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong) };
            assert_eq!(undumpable, 0, "make the probe undumpable");
            let thread = std::thread::Builder::new()
                .name("overflow-probe".to_owned())
                .stack_size(64 * 1024)
                .spawn(move || {
                    // SAFETY: sysconf has no preconditions.
                    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
                    // SAFETY: a new private anonymous mapping, never unmapped,
                    // so the stack outlives every handler that runs on it.
                    let base = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            page + size,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                            -1,
                            0,
                        )
                    };
                    if base == libc::MAP_FAILED {
                        let error = std::io::Error::last_os_error();
                        return Err(format!("{SETUP_FAILED}: map: {error}"));
                    }
                    // SAFETY: the first page of the mapping above is the guard.
                    if unsafe { libc::mprotect(base, page, libc::PROT_NONE) } != 0 {
                        let error = std::io::Error::last_os_error();
                        return Err(format!("{SETUP_FAILED}: guard: {error}"));
                    }
                    // SAFETY: stack_t is a plain C struct; the fields used are
                    // set below and the rest stay zero.
                    let mut stack = unsafe { std::mem::zeroed::<libc::stack_t>() };
                    // SAFETY: the mapping holds `page + size` bytes.
                    stack.ss_sp = unsafe { base.cast::<u8>().add(page) }.cast();
                    stack.ss_size = size;
                    // SAFETY: `stack` names the mapping above, and this thread
                    // is not running on an alternate stack.
                    if unsafe { libc::sigaltstack(&stack, std::ptr::null_mut()) } != 0 {
                        let error = std::io::Error::last_os_error();
                        return Err(format!("{REJECTED}: {error}"));
                    }
                    Ok(overflow(0))
                })
                .expect("spawn overflow thread");
            let Ok(Err(line)) = thread.join() else {
                panic!("stack-overflow probe survived");
            };
            drop(session);
            println!("{line}");
            assert!(line.starts_with(REJECTED), "{line}");
            return;
        }

        let contains = |output: &[u8], text: &str| {
            output
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        };
        // SAFETY: getauxval has no preconditions; it returns 0 for an entry
        // the kernel does not supply.
        let minimum = unsafe { libc::getauxval(libc::AT_MINSIGSTKSZ) } as usize;
        let last = 3 * minimum.max(libc::MINSIGSTKSZ) + 4096;
        let mut table = format!(
            "alternate stack sizes from {} by 256 to the first report (sought up to \
             {last}) and 3072 past it, AT_MINSIGSTKSZ {minimum}\n\
             {:>6}  {:<6}  {:<6}  {:<8}  {:<8}\n",
            libc::MINSIGSTKSZ,
            "size",
            "report",
            "abort",
            "end",
            "restored"
        );
        let mut details = String::new();
        let mut first_report: Option<usize> = None;
        let mut failed = 0;
        let mut size = libc::MINSIGSTKSZ;
        while first_report.map_or(size <= last, |first| size <= first + 3072) {
            let (status, output, restored, timed_out) =
                run_raw_fatal_probe_for(probe, &size.to_string());
            let yes_no = |value: bool| if value { "yes" } else { "no" };
            if status.success() && contains(&output, REJECTED) {
                table.push_str(&format!(
                    "{size:>6}  {:<6}  {:<6}  {:<8}  {:<8}\n",
                    "-", "-", "rejected", "-"
                ));
                size += 256;
                continue;
            }
            let report = contains(&output, "has overflowed its stack");
            if report && first_report.is_none() {
                first_report = Some(size);
            }
            let end = match (timed_out, status.signal()) {
                (true, _) => "timeout".to_owned(),
                (false, Some(libc::SIGABRT)) => "SIGABRT".to_owned(),
                (false, Some(libc::SIGSEGV)) => "SIGSEGV".to_owned(),
                (false, Some(libc::SIGBUS)) => "SIGBUS".to_owned(),
                (false, Some(signal)) => format!("signal {signal}"),
                (false, None) => format!("exit {}", status.code().unwrap_or(-1)),
            };
            let signal = if timed_out { None } else { status.signal() };
            let holds = match first_report {
                None => signal.is_some(),
                Some(first) if size < first + 1024 => {
                    matches!(signal, Some(libc::SIGABRT | libc::SIGSEGV)) && restored
                }
                Some(_) => signal == Some(libc::SIGABRT) && restored,
            };
            table.push_str(&format!(
                "{size:>6}  {:<6}  {:<6}  {end:<8}  {:<8}{}\n",
                yes_no(report),
                yes_no(contains(&output, "fatal runtime error")),
                yes_no(restored),
                if holds { "" } else { "  FAIL" }
            ));
            if !holds {
                failed += 1;
                details.push_str(&format!("{size}: {:?}\n", String::from_utf8_lossy(&output)));
            }
            size += 256;
        }
        assert!(
            failed == 0 && first_report.is_some(),
            "{failed} sizes failed, first report at {first_report:?} (from 1024 bytes \
             past it every size must end by SIGABRT with the terminal restored; the \
             first four may end by SIGSEGV)\n\
             {table}{details}"
        );
        println!("{table}");
    }

    fn saved_stack_action_is_not_fatal(signal: libc::c_int) -> bool {
        let mut safe = false;
        super::previous_stack_fault_action(signal).with_action(|action| {
            safe = !super::is_fatal_signal_handler(action);
        });
        safe
    }

    #[test]
    fn overlapping_sessions_restore_fatal_dispositions_in_both_drop_orders() {
        let probe = "overlapping_sessions_restore_fatal_dispositions_in_both_drop_orders";
        let Some(order) = probe_state(probe) else {
            run_probe(probe, "owner-first");
            run_probe(probe, "nonowner-first");
            return;
        };

        let before: Vec<_> = super::FATAL_SIGNALS
            .into_iter()
            .map(|signal| {
                (
                    signal,
                    super::signal_action(signal).expect("initial action"),
                )
            })
            .collect();
        let first = super::TerminalSession::start(false, false).expect("first session");
        let second = super::TerminalSession::start(false, false).expect("second session");
        assert!(first.fatal_owner.is_some() && first.fatal_signals.is_some());
        assert!(second.fatal_owner.is_none() && second.fatal_signals.is_none());
        for signal in [libc::SIGBUS, libc::SIGSEGV] {
            let installed = super::signal_action(signal).expect("installed action");
            assert!(super::is_fatal_signal_handler(&installed));
            // SAFETY: the installed action has an initialized mask.
            let blocks_sigttou = unsafe { libc::sigismember(&installed.sa_mask, libc::SIGTTOU) };
            assert_eq!(blocks_sigttou, 1);
            assert!(saved_stack_action_is_not_fatal(signal));
        }

        if order == "owner-first" {
            drop(first);
            drop(second);
        } else {
            assert_eq!(order, "nonowner-first");
            drop(second);
            drop(first);
        }

        for (signal, expected) in before {
            let actual = super::signal_action(signal).expect("restored action");
            assert!(
                super::signal_actions_equal(&actual, &expected),
                "signal {signal} disposition changed"
            );
        }
    }

    extern "C" fn raced_stack_fault_handler(_signal: libc::c_int) {}

    fn saved_stack_action_matches(signal: libc::c_int, expected: &libc::sigaction) -> bool {
        let mut matches = false;
        super::previous_stack_fault_action(signal).with_action(|action| {
            matches = super::signal_actions_equal(action, expected);
        });
        matches
    }

    fn replace_bus_action_after_query(signal: libc::c_int) {
        let queried = super::signal_action(signal).expect("queried signal action");
        assert!(
            saved_stack_action_matches(signal, &queried),
            "queried action was not published before installing signal {signal}"
        );
        if signal != libc::SIGBUS {
            return;
        }
        super::install_signal_handler(
            signal,
            raced_stack_fault_handler as *const () as libc::sighandler_t,
            libc::SA_RESTART,
        )
        .expect("replace queried action");
    }

    #[test]
    fn fatal_install_saves_the_action_returned_by_sigaction() {
        let probe = "fatal_install_saves_the_action_returned_by_sigaction";
        let Some(state) = probe_state(probe) else {
            run_probe(probe, "raced");
            run_probe(probe, "ignored");
            return;
        };

        let original = super::signal_action(libc::SIGBUS).expect("initial SIGBUS action");
        if state == "ignored" {
            // SAFETY: sigaction is a plain C struct whose used fields and mask
            // are initialized below.
            let mut ignored = unsafe { std::mem::zeroed::<libc::sigaction>() };
            ignored.sa_sigaction = libc::SIG_IGN;
            // SAFETY: the mask is valid and exclusively borrowed.
            unsafe {
                libc::sigemptyset(&mut ignored.sa_mask);
            }
            super::restore_signal_action(libc::SIGBUS, &ignored).expect("ignore SIGBUS");
            assert!(!super::PREVIOUS_SIGBUS_ACTION.ready.load(Ordering::SeqCst));
            let guard = super::FatalSignalGuard::start(false).expect("fatal guard");
            assert!(!super::PREVIOUS_SIGBUS_ACTION.ready.load(Ordering::SeqCst));
            drop(guard);
            assert!(!super::PREVIOUS_SIGBUS_ACTION.ready.load(Ordering::SeqCst));
            super::restore_signal_action(libc::SIGBUS, &original).expect("restore original SIGBUS");
            return;
        }
        assert_eq!(state, "raced");

        *super::FATAL_QUERY_HOOK.lock().unwrap() = Some(replace_bus_action_after_query);
        let guard = super::FatalSignalGuard::start(false).expect("fatal guard");
        let mut raced = None;
        super::PREVIOUS_SIGBUS_ACTION.with_action(|action| raced = Some(*action));
        let raced = raced.expect("raced SIGBUS action was published");
        assert_eq!(
            raced.sa_sigaction,
            raced_stack_fault_handler as *const () as libc::sighandler_t
        );
        assert!(saved_stack_action_matches(libc::SIGBUS, &raced));
        drop(guard);
        assert!(saved_stack_action_matches(libc::SIGBUS, &raced));

        let second = super::FatalSignalGuard::start(false).expect("second fatal guard");
        assert!(saved_stack_action_matches(libc::SIGBUS, &raced));
        drop(second);
        assert!(saved_stack_action_matches(libc::SIGBUS, &raced));
        *super::FATAL_QUERY_HOOK.lock().unwrap() = None;

        let restored = super::signal_action(libc::SIGBUS).expect("restored SIGBUS action");
        assert!(super::signal_actions_equal(&restored, &raced));
        super::restore_signal_action(libc::SIGBUS, &original).expect("restore original SIGBUS");
    }

    static TERM_ACTION_BEFORE_SESSION: Mutex<Option<libc::sigaction>> = Mutex::new(None);
    static FATAL_INSTALLS_SEEN: AtomicBool = AtomicBool::new(false);
    static WATCHER_SEEN_AT_FATAL_INSTALL: AtomicBool = AtomicBool::new(false);

    /// The watcher installs its SIGTERM action when it starts, so a changed
    /// SIGTERM action at a fatal install means the watcher came first.
    fn note_watcher_at_fatal_install(_signal: libc::c_int) {
        let before = TERM_ACTION_BEFORE_SESSION
            .lock()
            .unwrap()
            .expect("SIGTERM action recorded");
        let now = super::signal_action(libc::SIGTERM).expect("SIGTERM action");
        FATAL_INSTALLS_SEEN.store(true, Ordering::SeqCst);
        if !super::signal_actions_equal(&now, &before) {
            WATCHER_SEEN_AT_FATAL_INSTALL.store(true, Ordering::SeqCst);
        }
    }

    // A thread already inside the earlier SIGBUS or SIGSEGV handler puts the
    // default action back when it returns. The watcher thread must therefore
    // not exist yet when PrismTTY's fatal actions are installed.
    #[test]
    fn fatal_actions_are_installed_before_the_signal_watcher_starts() {
        let probe = "fatal_actions_are_installed_before_the_signal_watcher_starts";
        if probe_state(probe).is_none() {
            run_probe(probe, "run");
            return;
        }

        let before = super::signal_action(libc::SIGTERM).expect("initial SIGTERM action");
        *TERM_ACTION_BEFORE_SESSION.lock().unwrap() = Some(before);
        *super::FATAL_QUERY_HOOK.lock().unwrap() = Some(note_watcher_at_fatal_install);
        let session = super::TerminalSession::start(false, false).expect("session starts");
        *super::FATAL_QUERY_HOOK.lock().unwrap() = None;

        assert!(
            FATAL_INSTALLS_SEEN.load(Ordering::SeqCst),
            "no fatal action was installed"
        );
        let during = super::signal_action(libc::SIGTERM).expect("session SIGTERM action");
        assert!(
            !super::signal_actions_equal(&during, &before),
            "the watcher did not install its SIGTERM action, so this test cannot see it"
        );
        assert!(
            !WATCHER_SEEN_AT_FATAL_INSTALL.load(Ordering::SeqCst),
            "the signal watcher started before the fatal actions were installed"
        );
        drop(session);
    }

    #[test]
    fn fatal_slot_replaces_snapshots_and_owner_clears_failed_retries() {
        let probe = "fatal_slot_replaces_snapshots_and_owner_clears_failed_retries";
        if probe_state(probe).is_none() {
            run_probe(probe, "run");
            return;
        }

        let owner = super::FatalPathOwner::try_acquire().expect("fatal owner");
        // SAFETY: termios is a plain C struct and is only inspected here.
        let mut first_original = unsafe { std::mem::zeroed::<libc::termios>() };
        first_original.c_lflag = 1;
        let first = super::RawModeState {
            stdin_fd: 123,
            original: first_original,
            raw: first_original,
            fatal_restore: true,
            fatal_snapshot_id: 1,
            snapshot_stale: false,
        };
        assert!(super::FATAL_RAW_MODE.arm(&first));
        let mut second = first;
        second.original.c_lflag = 2;
        second.fatal_snapshot_id = 2;
        assert!(super::FATAL_RAW_MODE.arm(&second));
        // SAFETY: the slot is published and this normal thread is its sole
        // owner, so the initialized immutable snapshot can be inspected.
        let stored = unsafe { &*(*super::FATAL_RAW_MODE.original.get()).as_ptr() };
        assert_eq!(stored.c_lflag, 2, "already-armed slot retained stale data");

        let state = Arc::new(Mutex::new(super::RawModeLifecycle::Active(second)));
        assert!(super::terminate_raw_mode_from_signal_state(&state).is_err());
        drop(super::RawModeGuard {
            state: Arc::clone(&state),
        });
        assert_eq!(super::FATAL_RAW_MODE.stdin_fd.load(Ordering::SeqCst), 123);
        drop(owner);
        assert_eq!(super::FATAL_RAW_MODE.stdin_fd.load(Ordering::SeqCst), -1);
    }

    #[test]
    fn failed_active_reassert_keeps_fatal_snapshot_armed() {
        let probe = "failed_active_reassert_keeps_fatal_snapshot_armed";
        if probe_state(probe).is_none() {
            run_probe(probe, "run");
            return;
        }

        let owner = super::FatalPathOwner::try_acquire().expect("fatal owner");
        // SAFETY: termios is a plain C struct. The invalid descriptor makes
        // tcsetattr fail without applying it.
        let attrs = unsafe { std::mem::zeroed::<libc::termios>() };
        let terminal = super::RawModeState {
            stdin_fd: 123,
            original: attrs,
            raw: attrs,
            fatal_restore: true,
            fatal_snapshot_id: 3,
            snapshot_stale: false,
        };
        assert!(super::FATAL_RAW_MODE.arm(&terminal));
        let mut lifecycle = super::RawModeLifecycle::Active(terminal);
        let error = lifecycle
            .reassert_with(super::apply_raw_mode_in_foreground)
            .expect_err("invalid terminal must fail");
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
        assert!(matches!(lifecycle, super::RawModeLifecycle::Active(_)));
        assert_eq!(super::FATAL_RAW_MODE.stdin_fd.load(Ordering::SeqCst), 123);
        drop(owner);
    }

    #[test]
    fn failed_suspended_resume_withdraws_its_new_fatal_snapshot() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        let probe = "failed_suspended_resume_withdraws_its_new_fatal_snapshot";
        if probe_state(probe).is_none() {
            run_probe(probe, "run");
            return;
        }

        let owner = super::FatalPathOwner::try_acquire().expect("fatal owner");
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("open probe PTY");
        let tty_path = pair.master.tty_name().expect("probe PTY name");
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(tty_path)
            .expect("open probe terminal");
        let mut terminal =
            super::raw_mode_state_for(tty.as_raw_fd(), true).expect("stale raw state");
        terminal.snapshot_stale = true;
        let mut lifecycle = super::RawModeLifecycle::Suspended(terminal);

        let error = lifecycle
            .resume_with(|terminal| {
                super::apply_raw_mode_in_foreground_with(terminal, |_, _| {
                    Err(std::io::Error::other("injected raw write failure"))
                })
            })
            .expect_err("raw write must fail");

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(matches!(lifecycle, super::RawModeLifecycle::Suspended(_)));
        assert_eq!(super::FATAL_RAW_MODE.stdin_fd.load(Ordering::SeqCst), -1);
        drop(owner);
    }

    #[test]
    fn instruction_faults_restore_the_terminal_without_looping() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        let probe = "instruction_faults_restore_the_terminal_without_looping";
        if let Some(state) = probe_state(probe) {
            let _session = super::TerminalSession::start(true, false).expect("start raw session");
            println!("READY {state}");
            std::io::stdout().flush().expect("flush READY");
            let fault = std::thread::Builder::new()
                .name("fault-probe".to_owned())
                .spawn(move || {
                    // SAFETY: each instruction deliberately terminates this
                    // isolated child under the handler being tested.
                    unsafe {
                        match state.as_str() {
                            "segv" => trigger_segv_instruction(),
                            "ill" => trigger_illegal_instruction(),
                            "fpe" => trigger_fpe_instruction_or_send(),
                            _ => panic!("unknown fault probe {state}"),
                        }
                    }
                })
                .expect("spawn fault thread");
            if fault.join().is_ok() {
                panic!("fault probe survived");
            }
        }

        for (state, signal) in [
            ("segv", libc::SIGSEGV),
            ("ill", libc::SIGILL),
            ("fpe", libc::SIGFPE),
        ] {
            let (status, output, restored, timed_out) = run_raw_fatal_probe_for(probe, state);
            assert!(!timed_out, "{state} probe looped or timed out: {output:?}");
            assert_eq!(status.signal(), Some(signal), "{state}: {output:?}");
            assert!(restored, "{state} left the terminal raw: {output:?}");
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn trigger_segv_instruction() -> ! {
        // SAFETY: this isolated child deliberately writes address zero.
        unsafe {
            std::arch::asm!(
                "str xzr, [{address}]",
                address = in(reg) 0_usize,
                options(noreturn)
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn trigger_segv_instruction() -> ! {
        // SAFETY: this isolated child deliberately writes address zero.
        unsafe {
            std::arch::asm!("mov byte ptr [0], 0", options(noreturn));
        }
    }

    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    unsafe fn trigger_segv_instruction() -> ! {
        // No inline instruction probe is provided for this test architecture.
        unsafe {
            libc::raise(libc::SIGSEGV);
            libc::_exit(1);
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn trigger_illegal_instruction() -> ! {
        // SAFETY: UDF is permanently undefined and deliberately faults here.
        unsafe {
            std::arch::asm!("udf #0", options(noreturn));
        }
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn trigger_illegal_instruction() -> ! {
        // SAFETY: UD2 is permanently undefined and deliberately faults here.
        unsafe {
            std::arch::asm!("ud2", options(noreturn));
        }
    }

    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    unsafe fn trigger_illegal_instruction() -> ! {
        unsafe {
            libc::raise(libc::SIGILL);
            libc::_exit(1);
        }
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn trigger_fpe_instruction_or_send() -> ! {
        // SAFETY: unsigned division by zero deliberately raises SIGFPE.
        unsafe {
            std::arch::asm!(
                "div rcx",
                in("rax") 1_usize,
                in("rdx") 0_usize,
                in("rcx") 0_usize,
                options(nostack, noreturn),
            );
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    unsafe fn trigger_fpe_instruction_or_send() -> ! {
        // AArch64 integer division by zero does not trap. This branch tests
        // the sent/ambiguous same-thread path instead of claiming a real FPE.
        // SAFETY: this isolated child deliberately sends itself SIGFPE, then
        // exits if the signal unexpectedly returns.
        unsafe {
            libc::raise(libc::SIGFPE);
            libc::_exit(1);
        }
    }

    /// Some developer machines run security tooling that continues a freshly
    /// executed process when it stops (see `POST_EXEC_SETTLE` in
    /// tests/pty_signals.rs; measured here up to about half a second after
    /// the start). A probe that stops itself waits this long first, so that
    /// only its parent continues it.
    #[cfg(target_os = "macos")]
    const PROBE_STOP_SETTLE: Duration = Duration::from_millis(2000);

    /// macOS can report a stop that a process raised itself a moment before
    /// the process is suspended, and a continue sent in that moment can be
    /// lost: the process then stays suspended until another continue. The
    /// parent sends its one continue only after this wait.
    #[cfg(target_os = "macos")]
    const OBSERVED_STOP_SETTLE: Duration = Duration::from_millis(50);

    /// How many times in all `judged_probe_run` starts a probe when a run
    /// was not judged: the probe got past its stop though its
    /// parent had not seen the stop and had sent no continue, so something
    /// else continued it (the tooling of `PROBE_STOP_SETTLE`, late) between
    /// two looks of the parent.
    #[cfg(target_os = "macos")]
    const PROBE_RUNS: u32 = 3;

    /// The exit code of a probe that never finishes, once it is past its
    /// stop and has waited for its parent in vain.
    #[cfg(target_os = "macos")]
    const PROBE_GAVE_UP: libc::c_int = 77;

    #[cfg(target_os = "macos")]
    static CAUGHT_SIGCONT_COUNT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    #[cfg(target_os = "macos")]
    extern "C" fn count_caught_sigcont(_signal: libc::c_int) {
        CAUGHT_SIGCONT_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sigcont_exec_action_probe() {
        if probe_state("sigcont_exec_action_probe").is_none() {
            return;
        }
        println!(
            "exec ignored={}",
            signal_action_for_test(libc::SIGCONT) == libc::SIG_IGN
        );
    }

    /// Starts `sigcont_exec_action_probe` as a wrapped command, through the
    /// spawn path a session uses, and returns what it printed.
    #[cfg(target_os = "macos")]
    fn run_exec_action_probe_as_wrapped_command() -> String {
        use std::io::Read;

        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let mut builder =
            portable_pty::CommandBuilder::new(std::env::current_exe().expect("test binary"));
        builder.args([
            "--exact",
            &format!("{module}::sigcont_exec_action_probe"),
            "--nocapture",
            "--test-threads=1",
        ]);
        builder.env(PROBE, "sigcont_exec_action_probe:inherited");
        builder.cwd("/");
        let mut child =
            super::spawn_with_pty_slave(&builder, &*pair.master, false, &[]).expect("spawn");
        let mut reader = pair.master.try_clone_reader().expect("command output");
        let reported = |output: &[u8]| {
            [&b"exec ignored=true"[..], b"exec ignored=false"]
                .iter()
                .any(|line| output.windows(line.len()).any(|window| window == *line))
        };
        // The slave stays open here until the report is read, so the
        // command's exit cannot discard output not yet read (macOS discards
        // it at the last close of the slave). After that the reads end when
        // the command exits: the master then reads zero.
        let mut slave = Some(pair.slave);
        let mut output = Vec::new();
        let mut buffer = [0; 1024];
        // The parent of the probe that calls this allows it 5 s, so a hang
        // fails here first, with what the command printed.
        let limit = Duration::from_secs(2);
        let until = Instant::now() + limit;
        let master_fd = pair.master.as_raw_fd().expect("PTY master fd");
        loop {
            if slave.is_some() && reported(&output) {
                drop(slave.take());
            }
            let mut poll_fd = libc::pollfd {
                fd: master_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let left = until.saturating_duration_since(Instant::now());
            // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, left.as_millis() as libc::c_int) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            if ready <= 0 {
                break;
            }
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => output.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        while child
            .try_wait()
            .expect("poll the wrapped command")
            .is_none()
        {
            if Instant::now() >= until {
                // SAFETY: the target is the exact command started above, not
                // yet reaped. The probe ends with the panic below, and the
                // killed command with it.
                unsafe {
                    libc::kill(
                        child.process_id().expect("command pid") as libc::pid_t,
                        libc::SIGKILL,
                    );
                }
                panic!(
                    "the wrapped command did not end within {limit:?}; it printed {:?}",
                    String::from_utf8_lossy(&output)
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        String::from_utf8_lossy(&output).into_owned()
    }

    /// Runs a real session, with SIGCONT ignored as a caller can leave it,
    /// whose command is this test binary running `sigcont_exec_action_probe`.
    /// The session passes on what the command prints. Its stdin is /dev/null,
    /// or for the state "terminal" a PTY this probe opens, which makes the
    /// session interactive.
    #[cfg(target_os = "macos")]
    #[test]
    fn sigcont_ignored_session_probe() {
        use std::os::fd::AsRawFd;

        let Some(state) = probe_state("sigcont_ignored_session_probe") else {
            return;
        };
        let scratch = tempfile::tempdir().expect("probe scratch directory");
        let config = scratch.path().join("config.yml");
        std::fs::write(&config, "rules: []\n").expect("empty config");
        let outer_pty = if state == "terminal" {
            Some(setup_thread_failure_terminal().0)
        } else {
            let null = std::fs::File::open("/dev/null").expect("open /dev/null");
            // SAFETY: this isolated probe replaces its own stdin.
            let replaced = unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) };
            assert_eq!(replaced, 0);
            None
        };
        // SAFETY: this isolated probe ignores SIGCONT as a caller can, and
        // sets the variables before any thread reads them. The session
        // registers in its own runtime directory.
        unsafe {
            libc::signal(libc::SIGCONT, libc::SIG_IGN);
            std::env::set_var(PROBE, "sigcont_exec_action_probe:inherited");
            std::env::set_var("PRISMTTY_RUNTIME_DIR", scratch.path().join("runtime"));
        }
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let result = super::run_session(
            super::Options {
                no_auto_detect: true,
                config: Some(config),
                ..super::Options::default()
            },
            vec![
                std::env::current_exe()
                    .expect("test binary")
                    .into_os_string(),
                "--exact".into(),
                format!("{module}::sigcont_exec_action_probe").into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            true,
        );
        println!("session_ok={}", result.is_ok());
        // Closing the master would hang up this probe's controlling terminal
        // before the test harness can report success.
        std::mem::forget(outer_pty);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_ignored_sigcont_reaches_the_command_of_a_session() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "sigcont_ignored_session_probe",
            "ignored",
            Duration::from_secs(10),
        );
        assert!(!timed_out && status.success(), "{status:?} {printed}");
        assert!(
            printed.contains("exec ignored=true") && printed.contains("session_ok=true"),
            "{printed}"
        );
    }

    /// As above for an interactive session: stdin is a terminal, so the
    /// command is started on the interactive path.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_ignored_sigcont_reaches_the_command_of_a_session_on_a_terminal() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "sigcont_ignored_session_probe",
            "terminal",
            Duration::from_secs(10),
        );
        assert!(!timed_out && status.success(), "{status:?} {printed}");
        assert!(
            printed.contains("exec ignored=true") && printed.contains("session_ok=true"),
            "{printed}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sigcont_disposition_probe() {
        let Some(state) = probe_state("sigcont_disposition_probe") else {
            return;
        };
        std::thread::sleep(PROBE_STOP_SETTLE);
        CAUGHT_SIGCONT_COUNT.store(0, Ordering::SeqCst);
        super::DIRECT_CONTINUE_COUNT.store(0, Ordering::SeqCst);
        let action = match state.as_str() {
            "default" => libc::SIG_DFL,
            "ignored" => libc::SIG_IGN,
            "caught" => count_caught_sigcont as *const () as libc::sighandler_t,
            _ => panic!("unknown disposition"),
        };
        // SAFETY: the caught action is an extern C handler that only updates
        // an atomic; the local mask is initialized before use.
        unsafe {
            libc::signal(libc::SIGCONT, action);
            let mut unblocked = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut unblocked);
            libc::sigaddset(&mut unblocked, libc::SIGCONT);
            libc::sigaddset(&mut unblocked, libc::SIGTSTP);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &unblocked, std::ptr::null_mut());
        }
        let before = signal_action_for_test(libc::SIGCONT);
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let mut watcher = super::SessionSignalWatcher::start(raw_mode, true).expect("watcher");
        let during = signal_action_for_test(libc::SIGCONT);
        let saved_continue = watcher
            .previous_signal_handlers
            .iter()
            .any(|(signal, _)| *signal == libc::SIGCONT);

        // SAFETY: the target is this probe process. The running continue is
        // followed by a supervised stop; the parent sends one continue only
        // after it observes this process stopped.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGCONT);
        }
        assert!(
            holds_within(Duration::from_secs(2), || {
                super::DIRECT_CONTINUE_COUNT.load(Ordering::SeqCst) >= 1
            }),
            "watcher did not observe the running continue"
        );
        // kqueue reports a continue without waiting for a caught handler,
        // and the system can give the signal to another thread, so the
        // watcher can count first. A caught probe waits for its handler
        // before each sample; the parent checks the counts.
        let caught = state == "caught";
        if caught {
            holds_within(Duration::from_secs(2), || {
                CAUGHT_SIGCONT_COUNT.load(Ordering::SeqCst) >= 1
            });
        }
        let running_count = CAUGHT_SIGCONT_COUNT.load(Ordering::SeqCst);
        // SAFETY: target is this probe process and the watcher catches SIGTSTP.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGTSTP);
        }
        assert!(
            holds_within(Duration::from_secs(2), || {
                super::DIRECT_CONTINUE_COUNT.load(Ordering::SeqCst) >= 2
            }),
            "watcher did not observe the post-stop continue"
        );
        if caught {
            holds_within(Duration::from_secs(2), || {
                CAUGHT_SIGCONT_COUNT.load(Ordering::SeqCst) >= 2
            });
        }
        let resumed_count = CAUGHT_SIGCONT_COUNT.load(Ordering::SeqCst);
        // The command is started during the session through the session's
        // spawn path, so a reset of SIGCONT there is seen too.
        let exec_ignored = state != "ignored"
            || run_exec_action_probe_as_wrapped_command().contains("exec ignored=true");
        let _ = watcher.stop();
        let after = signal_action_for_test(libc::SIGCONT);

        println!(
            "unchanged={} saved={saved_continue} running={running_count} resumed={resumed_count} exec_ignored={exec_ignored}",
            before == action && during == action && after == action
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sigcont_stopped_probe_that_never_finishes() {
        if probe_state("sigcont_stopped_probe_that_never_finishes").is_none() {
            return;
        }
        std::thread::sleep(PROBE_STOP_SETTLE);
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(2));
            // SAFETY: this test-only last resort prevents a red-run child
            // from surviving an unbounded parent helper.
            unsafe { libc::_exit(PROBE_GAVE_UP) }
        });
        // SAFETY: the parent helper observes this exact child stop and sends
        // one continue before applying its completion deadline.
        unsafe {
            libc::raise(libc::SIGSTOP);
        }
        loop {
            std::thread::park();
        }
    }

    /// Runs `probe`, which stops itself, continues it once it is seen
    /// stopped, and returns what it printed. A run in which something else
    /// continued the probe before this parent saw it stopped is not judged
    /// and is made again with a new probe (see `judged_probe_run`).
    #[cfg(target_os = "macos")]
    fn run_stopped_sigcont_probe(probe: &str, state: &str, finish_limit: Duration) -> String {
        judged_probe_run(state, || {
            stopped_sigcont_probe_run(probe, state, finish_limit)
        })
    }

    /// Makes `run` until it is judged, `PROBE_RUNS` times in all, and returns
    /// its result: a result always comes from a run whose stop the parent
    /// saw.
    #[cfg(target_os = "macos")]
    fn judged_probe_run<T>(state: &str, mut run: impl FnMut() -> Option<T>) -> T {
        for attempt in 1..=PROBE_RUNS {
            if let Some(result) = run() {
                return result;
            }
            eprintln!(
                "probe {state}: run {attempt} of {PROBE_RUNS} is not judged: the probe got past \
                 its stop before its parent saw the stop or sent a continue"
            );
        }
        panic!(
            "probe {state}: something other than its parent continued the probe in each of \
             {PROBE_RUNS} runs before the parent saw it stopped, so none of them is a verdict"
        );
    }

    /// One run of `run_stopped_sigcont_probe`: what the probe printed, or
    /// `None` when the run is not judged.
    #[cfg(target_os = "macos")]
    #[allow(
        clippy::zombie_processes,
        reason = "the raw waitpid that saw the probe end has reaped it"
    )]
    fn stopped_sigcont_probe_run(
        probe: &str,
        state: &str,
        finish_limit: Duration,
    ) -> Option<String> {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::os::unix::process::ExitStatusExt;
        use std::process::Stdio;

        fn drain(pipe: &mut impl Read, output: &mut Vec<u8>) {
            let mut bytes = [0_u8; 4096];
            loop {
                match pipe.read(&mut bytes) {
                    Ok(0) => return,
                    Ok(read) => output.extend_from_slice(&bytes[..read]),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => panic!("read probe output: {error}"),
                }
            }
        }

        fn reap_after_kill(
            child: &mut std::process::Child,
            stdout: &mut impl Read,
            stderr: &mut impl Read,
            stdout_bytes: &mut Vec<u8>,
            stderr_bytes: &mut Vec<u8>,
        ) -> Option<std::process::ExitStatus> {
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                drain(stdout, stdout_bytes);
                drain(stderr, stderr_bytes);
                if let Some(status) = child.try_wait().expect("poll killed disposition probe") {
                    drain(stdout, stdout_bytes);
                    drain(stderr, stderr_bytes);
                    return Some(status);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!("{module}::{probe}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{probe}:{state}"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A group of its own, as a job has: in the group of a session's
            // leader, where a runner without job control starts the tests,
            // the probe's supervised stop would be discarded.
            .process_group(0)
            .spawn()
            .expect("run disposition probe");
        let mut stdout = child.stdout.take().expect("probe stdout");
        let mut stderr = child.stderr.take().expect("probe stderr");
        super::set_fd_nonblocking(stdout.as_raw_fd()).expect("nonblocking probe stdout");
        super::set_fd_nonblocking(stderr.as_raw_fd()).expect("nonblocking probe stderr");
        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        let pid = child.id() as libc::pid_t;
        // The probe sleeps `PROBE_STOP_SETTLE` before anything else.
        let deadline = Instant::now() + PROBE_STOP_SETTLE + Duration::from_secs(5);
        let mut stopped = false;
        let mut ended_before_stop = None;
        while Instant::now() < deadline {
            drain(&mut stdout, &mut stdout_bytes);
            drain(&mut stderr, &mut stderr_bytes);
            let mut status = 0;
            // SAFETY: status is valid and pid is the exact child started above.
            let waited =
                unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
            if waited == pid {
                if libc::WIFSTOPPED(status) {
                    stopped = true;
                    break;
                }
                ended_before_stop = Some(status);
                break;
            }
            assert!(
                waited >= 0,
                "waitpid failed: {}",
                std::io::Error::last_os_error()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(status) = ended_before_stop {
            drain(&mut stdout, &mut stdout_bytes);
            drain(&mut stderr, &mut stderr_bytes);
            // A probe gets past its stop only when it is continued, and
            // ends this way only past its stop. This parent saw no stop and
            // sent no continue, so something else ended the stop between
            // two of its looks. A probe that fails on its own (it did not
            // stop, so nothing continued it) ends with another status.
            if libc::WIFEXITED(status) && matches!(libc::WEXITSTATUS(status), 0 | PROBE_GAVE_UP) {
                return None;
            }
            panic!(
                "probe {state} ended before its supervised stop: status={ended_before_stop:?} stdout={} stderr={}",
                String::from_utf8_lossy(&stdout_bytes),
                String::from_utf8_lossy(&stderr_bytes)
            );
        } else if stopped {
            std::thread::sleep(OBSERVED_STOP_SETTLE);
            // SAFETY: pid is the exact stopped child and this is the one
            // supported continue sent after observed stopped status.
            unsafe {
                libc::kill(pid, libc::SIGCONT);
            }
        } else {
            // SAFETY: exact owned child cleanup. Continue first so a stopped
            // process can take the uncatchable signal.
            unsafe {
                libc::kill(pid, libc::SIGCONT);
                libc::kill(pid, libc::SIGKILL);
            }
            let status = reap_after_kill(
                &mut child,
                &mut stdout,
                &mut stderr,
                &mut stdout_bytes,
                &mut stderr_bytes,
            );
            panic!(
                "probe {state} did not reach its supervised stop: status={status:?} stdout={} stderr={}",
                String::from_utf8_lossy(&stdout_bytes),
                String::from_utf8_lossy(&stderr_bytes)
            );
        }

        let finish_deadline = Instant::now() + finish_limit;
        let mut timed_out = false;
        let status = loop {
            drain(&mut stdout, &mut stdout_bytes);
            drain(&mut stderr, &mut stderr_bytes);
            if let Some(status) = child.try_wait().expect("poll disposition probe") {
                break Some(status);
            }
            if Instant::now() >= finish_deadline {
                timed_out = true;
                // SAFETY: exact owned child cleanup. Continue first in case a
                // faulty probe stopped again before its deadline.
                unsafe {
                    libc::kill(pid, libc::SIGCONT);
                    libc::kill(pid, libc::SIGKILL);
                }
                break reap_after_kill(
                    &mut child,
                    &mut stdout,
                    &mut stderr,
                    &mut stdout_bytes,
                    &mut stderr_bytes,
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        drain(&mut stdout, &mut stdout_bytes);
        drain(&mut stderr, &mut stderr_bytes);
        let printed = String::from_utf8_lossy(&stdout_bytes).into_owned();
        if timed_out {
            panic!(
                "probe {state} did not finish within {finish_limit:?}: status={status:?} stdout={printed} stderr={}",
                String::from_utf8_lossy(&stderr_bytes)
            );
        }
        let status = status.expect("completed probe was not reaped");
        assert!(
            status.success() && status.signal().is_none(),
            "probe {state}: status={status:?} stdout={printed} stderr={}",
            String::from_utf8_lossy(&stderr_bytes)
        );
        Some(printed)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sigcont_dispositions_stay_unchanged_and_ignore_reaches_exec() {
        for state in ["default", "ignored", "caught"] {
            let printed = run_stopped_sigcont_probe(
                "sigcont_disposition_probe",
                state,
                Duration::from_secs(5),
            );
            assert!(
                printed.contains("unchanged=true saved=false")
                    && printed.contains("exec_ignored=true"),
                "{state}: {printed}"
            );
            if state == "caught" {
                assert!(
                    printed.contains("running=1 resumed=2"),
                    "caught handler did not run for both continues: {printed}"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stopped_sigcont_probe_fails_within_its_completion_limit() {
        // The time is that of the judged run alone: a run that is not judged
        // lasts until its probe gives up.
        let (panic, elapsed) = judged_probe_run("parked", || {
            let started = Instant::now();
            let result = std::panic::catch_unwind(|| {
                stopped_sigcont_probe_run(
                    "sigcont_stopped_probe_that_never_finishes",
                    "parked",
                    Duration::from_millis(200),
                )
            });
            match result {
                Ok(None) => None,
                Ok(Some(printed)) => {
                    panic!("non-finishing probe unexpectedly succeeded: {printed}")
                }
                Err(panic) => Some((panic, started.elapsed())),
            }
        });
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("non-string panic");
        assert!(
            message.contains("did not finish within 200ms"),
            "wrong bounded failure: {message}"
        );
        assert!(
            elapsed < PROBE_STOP_SETTLE + Duration::from_secs(1),
            "probe completion limit was not enforced: {elapsed:?}"
        );
    }

    #[cfg(target_os = "macos")]
    extern "C" fn caught_job_control_for_test(_signal: libc::c_int) {}

    #[cfg(target_os = "macos")]
    #[test]
    fn stop_tail_actions_probe() {
        let Some(state) = probe_state("stop_tail_actions_probe") else {
            return;
        };
        let action = match state.as_str() {
            "default" => libc::SIG_DFL,
            "ignored" => libc::SIG_IGN,
            "caught" => caught_job_control_for_test as *const () as libc::sighandler_t,
            _ => panic!("unknown action state"),
        };
        // SAFETY: the caught handler is an extern C no-op and all signals are
        // changed before the watcher starts its thread.
        unsafe {
            for signal in super::JOB_CONTROL_SIGNALS
                .into_iter()
                .chain([libc::SIGCONT])
            {
                libc::signal(signal, action);
            }
        }
        let mut watcher = super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        )
        .expect("watcher");
        let _ = watcher.stop();

        let stop_actions: Vec<_> = super::JOB_CONTROL_SIGNALS
            .map(signal_action_and_flags_for_test)
            .into_iter()
            .collect();
        let continue_action = signal_action_and_flags_for_test(libc::SIGCONT);
        let stops_ok = if state == "default" {
            stop_actions.iter().all(|(handler, flags)| {
                *handler == super::stop_after_the_session as *const () as libc::sighandler_t
                    && flags & libc::SA_RESTART != 0
                    && flags & libc::SA_NODEFER == 0
            })
        } else {
            stop_actions.iter().all(|(handler, _)| *handler == action)
        };
        println!(
            "stops_ok={stops_ok} continue_unchanged={}",
            continue_action.0 == action
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_default_stop_actions_get_only_the_three_stop_tails() {
        for state in ["default", "ignored", "caught"] {
            let printed = run_probe("stop_tail_actions_probe", state);
            assert!(
                printed.contains("stops_ok=true continue_unchanged=true"),
                "{state}: {printed}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn signal_action_and_flags_for_test(signal: libc::c_int) -> (usize, libc::c_int) {
        // SAFETY: sigaction fills the plain C struct for a query-only call.
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        // SAFETY: null new action queries only; `action` is valid for output.
        let result = unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) };
        assert_eq!(result, 0);
        (action.sa_sigaction, action.sa_flags)
    }

    extern "C" fn sigint_caught_by_the_probe(_: libc::c_int) {}

    /// Sets SIGINT for its whole process as `state` says and prints whether
    /// that counts as left at its default.
    #[test]
    fn sigint_policy_probe() {
        let Some(state) = probe_state("sigint_policy_probe") else {
            return;
        };
        // SAFETY: sigaction and sigset_t are plain C types, initialized before use; every call
        // takes valid pointers to these locals, and the handler is an `extern "C" fn(c_int)`
        // that lives for the whole process. Only this probe runs in this process.
        unsafe {
            let mut sigint = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut sigint);
            libc::sigaddset(&mut sigint, libc::SIGINT);
            let mut action = std::mem::zeroed::<libc::sigaction>();
            libc::sigemptyset(&mut action.sa_mask);
            let caught: extern "C" fn(libc::c_int) = sigint_caught_by_the_probe;
            let (handler, how) = match state.as_str() {
                "default" => (libc::SIG_DFL, libc::SIG_UNBLOCK),
                "ignored" => (libc::SIG_IGN, libc::SIG_UNBLOCK),
                "caught" => (caught as libc::sighandler_t, libc::SIG_UNBLOCK),
                "blocked" => (libc::SIG_DFL, libc::SIG_BLOCK),
                other => panic!("unknown SIGINT state {other}"),
            };
            action.sa_sigaction = handler;
            libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
            libc::pthread_sigmask(how, &sigint, std::ptr::null_mut());
        }
        println!("left-default={}", super::caller_left_sigint_default());
    }

    // A program that embeds prismtty and catches SIGINT itself chose what
    // SIGINT does, as one that ignores or blocks it did. SIGINT's action is
    // process-wide, so each state is set in a process of its own.
    #[test]
    fn sigint_counts_as_left_default_only_at_its_default_action_and_unblocked() {
        for (state, left_default) in [
            ("default", true),
            ("ignored", false),
            ("caught", false),
            ("blocked", false),
        ] {
            let printed = run_probe("sigint_policy_probe", state);
            assert!(
                printed.contains(&format!("left-default={left_default}")),
                "SIGINT {state}: {printed}"
            );
        }
    }

    /// Publishes an earlier child's death by SIGINT, registers the next child
    /// and prints what is published then.
    #[test]
    fn registration_probe() {
        if probe_state("registration_probe").is_none() {
            return;
        }
        *super::forward_child_lock() = super::ReapState::Reaped(libc::SIGINT);
        super::set_forward_child_pid(0);
        println!("published={:?}", *super::forward_child_lock());
    }

    // The status a reap published belongs to that child. Registering the next
    // child must drop it, or a second session in one process could take an
    // earlier session's SIGINT death for its own. The status slot is
    // process-wide and other tests publish to it, so the steps run in a
    // process of their own.
    #[test]
    fn registering_a_child_drops_the_status_published_for_the_last_one() {
        assert!(super::killed_by_sigint(Some(libc::SIGINT)));
        let printed = run_probe("registration_probe", "after an earlier session");
        assert!(printed.contains("published=Unreaped"), "{printed}");
    }

    // AUDIT G5: exit codes above 255 must clamp, not wrap to a misleading 0.
    #[test]
    fn exit_code_byte_clamps_codes_above_255() {
        assert_eq!(super::exit_code_byte(0), 0);
        assert_eq!(super::exit_code_byte(1), 1);
        assert_eq!(super::exit_code_byte(255), 255);
        assert_eq!(super::exit_code_byte(256), 255);
        assert_eq!(super::exit_code_byte(u32::MAX), 255);
    }

    #[test]
    fn relative_program_paths_with_a_directory_resolve_against_the_cwd() {
        use std::ffi::OsString;

        assert_eq!(
            super::cwd_relative_program(OsString::from("bin/tool")),
            OsString::from("./bin/tool")
        );
        for unchanged in ["tool", "./tool", "../bin/tool", "/usr/bin/tool", ""] {
            assert_eq!(
                super::cwd_relative_program(OsString::from(unchanged)),
                OsString::from(unchanged)
            );
        }
    }

    #[test]
    fn home_dir_takes_a_utf8_home_else_a_usable_passwd_home_else_the_root() {
        use std::ffi::{OsStr, OsString};
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

        let choose = |home: Option<&[u8]>, passwd: std::io::Result<Option<&[u8]>>| {
            super::choose_home_dir(home.map(OsStr::from_bytes), || {
                passwd.map(|dir| dir.map(|dir| OsStr::from_bytes(dir).to_owned()))
            })
        };
        let path = |bytes: &[u8]| PathBuf::from(OsString::from(OsStr::from_bytes(bytes)));
        let failed = || Err(std::io::Error::from_raw_os_error(libc::ERANGE));

        // HOME as it is whenever it is UTF-8, even when it cannot be entered.
        assert_eq!(choose(Some(b"/home/u"), Ok(Some(b"/p"))), path(b"/home/u"));
        assert_eq!(choose(Some(b""), Ok(Some(b"/p"))), path(b""));
        assert_eq!(choose(Some(b"rel"), Ok(Some(b"/p"))), path(b"rel"));
        // Otherwise the passwd home, as it is.
        assert_eq!(choose(Some(b"/home-\xff"), Ok(Some(b"/p"))), path(b"/p"));
        assert_eq!(choose(None, Ok(Some(b"/p-\xff"))), path(b"/p-\xff"));
        // No usable passwd home: no entry or no home field, an empty one, or a
        // failed lookup (a home too long for the buffer).
        assert_eq!(choose(None, Ok(None)), path(b"/"));
        assert_eq!(choose(None, Ok(Some(b""))), path(b"/"));
        assert_eq!(choose(None, failed()), path(b"/"));
        assert_eq!(choose(Some(b"/home-\xff"), failed()), path(b"/"));
    }

    #[test]
    fn spawn_failures_map_to_shell_exit_codes() {
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp directory");
        let script = dir.path().join("script.sh");
        std::fs::write(&script, "#!/bin/sh\n").expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
            .expect("script is not executable");
        let cwd = Some(dir.path());

        assert_eq!(super::spawn_failure_exit_code(OsStr::new(""), cwd), 127);
        assert_eq!(
            super::spawn_failure_exit_code(OsStr::new("./missing"), cwd),
            127
        );
        assert_eq!(
            super::spawn_failure_exit_code(OsStr::new("./script.sh"), cwd),
            126
        );
        assert_eq!(super::spawn_failure_exit_code(OsStr::new("./"), cwd), 126);
        // A program that resolves to an executable failed for another reason.
        assert_eq!(
            super::spawn_failure_exit_code(OsStr::new("/bin/sh"), cwd),
            1
        );
    }

    // The fallback spawn, taken when the PTY slave has no name, cannot be
    // reached here, but portable-pty's error can: it writes a name it does
    // not find as it is, so a line feed in it would start a second
    // `prismtty:` line. The fallback reports such a program as the main path
    // does, with the name escaped and each reason on a line of its own.
    #[test]
    fn a_fallback_spawn_that_finds_no_program_fails_as_the_main_path_does() {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("open PTY");
        let mut builder = portable_pty::CommandBuilder::new("no-such\nprog");
        builder.env("PATH", "/usr/bin:/bin");
        // portable-pty fails in its PATH search, before it forks.
        let Err(source) = pair.slave.spawn_command(builder.clone()) else {
            panic!("a program named no-such LF prog started");
        };
        assert_eq!(
            source.to_string(),
            "Unable to spawn no-such\nprog because:\nNo viable candidates found in PATH \"/usr/bin:/bin\""
        );

        let message = super::fallback_spawn_error(source, &builder).to_string();
        assert_eq!(
            message.lines().next(),
            Some("Unable to spawn no-such\\nprog because:")
        );
        assert_eq!(message.lines().count(), 2, "{message}");
        let main_path = super::resolve_program(
            std::ffi::OsStr::new("no-such\nprog"),
            &super::start_dir(&builder),
        )
        .expect_err("no program has that name");
        assert_eq!(message, main_path.to_string());
    }

    // When the program resolves, portable-pty failed for another reason, and
    // its message is escaped as a whole: one line.
    #[test]
    fn a_fallback_spawn_that_fails_another_way_escapes_the_whole_message() {
        let builder = portable_pty::CommandBuilder::new("/bin/sh");
        let source = anyhow::anyhow!("Unable to spawn /bin/sh:\nprismtty: forged");
        assert_eq!(
            super::fallback_spawn_error(source, &builder).to_string(),
            "Unable to spawn /bin/sh:\\nprismtty: forged"
        );
    }

    // The kernel ends a `#!` interpreter name only at a blank or the line end,
    // so a CRLF script names `/bin/sh\r`, which does not exist.
    #[test]
    fn scripts_with_unusable_interpreters_map_to_shell_exit_codes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp directory");
        let write = |name: &str, body: &str, mode: u32| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write file");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set mode");
            path
        };
        write("crlf.sh", "#!/bin/sh\r\necho ran\r\n", 0o755);
        write("missing.sh", "#!/nonexistent/interp -x\necho ran\n", 0o755);
        let interp = write("interp", "#!/bin/sh\n", 0o644);
        write(
            "noexec.sh",
            &format!("#!{}\necho ran\n", interp.display()),
            0o755,
        );
        write("dir.sh", "#!/\necho ran\n", 0o755);
        write("ok.sh", "#! \t/bin/sh -e\necho ran\n", 0o755);
        write("plain.sh", "echo ran\n", 0o755);
        write("unterminated.sh", &format!("#!/{}", "a".repeat(300)), 0o755);
        write("short.sh", "#!/nonexistent/interp", 0o755);
        write("hash.sh", "#!/bin/sh#x\necho ran\n", 0o755);
        let long_name = format!("/nonexistent/{}", "a".repeat(150));
        write("long.sh", &format!("#!{long_name}\necho ran\n"), 0o755);
        let cwd = Some(dir.path());

        let code =
            |program: &str| match super::unusable_script_interpreter(OsStr::new(program), cwd) {
                Some(super::CliError::Spawn { code, source }) => {
                    assert!(
                        source.to_string().contains("bad interpreter"),
                        "{program}: {source}"
                    );
                    Some(code)
                }
                Some(other) => panic!("{program}: unexpected error {other}"),
                None => None,
            };
        assert_eq!(code("./crlf.sh"), Some(127));
        assert_eq!(code("./missing.sh"), Some(127));
        assert_eq!(code("./noexec.sh"), Some(126));
        assert_eq!(code("./dir.sh"), Some(126));
        assert_eq!(code("./ok.sh"), None);
        assert_eq!(code("./plain.sh"), None);
        // A first line with no end in the bytes the kernel reads is left to
        // execve, which reports ENOEXEC and lets execvp try /bin/sh.
        assert_eq!(code("./unterminated.sh"), None);
        // Linux ends the line of a short file with no newline at its end, and
        // `#` is part of the name, but a name past 128 bytes runs differently
        // by kernel version. macOS ends the line at `#`, reports ENOEXEC for a
        // line with no end at all, and reads 512 bytes on every version.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(code("./short.sh"), Some(127));
            assert_eq!(code("./hash.sh"), Some(127));
            assert_eq!(code("./long.sh"), None);
        }
        #[cfg(target_vendor = "apple")]
        {
            assert_eq!(code("./short.sh"), None);
            assert_eq!(code("./hash.sh"), None);
            assert_eq!(code("./long.sh"), Some(127));
        }
        // Nothing to check: spawn reports these itself.
        assert_eq!(code("./absent.sh"), None);
        assert_eq!(code("./interp"), None);
        let fifo = std::ffi::CString::new(dir.path().join("fifo").into_os_string().into_vec())
            .expect("FIFO path");
        // SAFETY: `fifo` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o700) }, 0, "mkfifo");
        assert_eq!(code("./fifo"), None);
    }

    // When the child falls back to $HOME, a relative interpreter is found from
    // there, so it cannot be checked from prismtty's directory.
    #[test]
    fn relative_interpreter_is_not_checked_when_the_child_directory_is_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp directory");
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("script is executable");
            path
        };
        let relative = write("relative.sh", "#!prismtty-no-such-interp\necho ran\n");
        let absolute = write("absolute.sh", "#!/nonexistent/interp\necho ran\n");
        let check = super::unusable_script_interpreter;

        assert!(check(relative.as_os_str(), Some(dir.path())).is_some());
        assert!(check(relative.as_os_str(), None).is_none());
        assert!(check(absolute.as_os_str(), None).is_some());
    }

    fn interpreter(start: &[u8], syntax: &super::ShebangSyntax) -> Option<String> {
        super::script_interpreter(start, syntax).map(|path| path.display().to_string())
    }

    // fs/binfmt_script.c: a 128-byte buffer before Linux 5.1; the line ends at
    // a newline or a NUL; only a blank or a NUL ends the name; with no line
    // end in the buffer, a name followed by a blank still runs.
    #[test]
    fn linux_shebang_syntax_matches_binfmt_script() {
        let linux = |start: &[u8]| interpreter(start, &super::LINUX_SHEBANG);
        let long = |name_bytes: usize, rest: &str| {
            format!("#!/{}{rest}", "a".repeat(name_bytes - 1)).into_bytes()
        };

        assert_eq!(linux(b"#!/bin/sh\necho ran\n").as_deref(), Some("/bin/sh"));
        assert_eq!(linux(b"#! \t/bin/sh -e\n").as_deref(), Some("/bin/sh"));
        assert_eq!(linux(b"#!/bin/sh\r\n").as_deref(), Some("/bin/sh\r"));
        assert_eq!(linux(b"#!/bin/sh#x\n").as_deref(), Some("/bin/sh#x"));
        assert_eq!(linux(b"#!/bin/sh\0x\n").as_deref(), Some("/bin/sh"));
        // A short file with no newline ends its line at its end.
        assert_eq!(linux(b"#!/missing").as_deref(), Some("/missing"));
        assert_eq!(linux(b"#!/missing  ").as_deref(), Some("/missing"));
        // No line end in the buffer: the blank after the name must be in it.
        let name = format!("/{}", "a".repeat(124));
        assert_eq!(linux(&long(125, "\n")).as_deref(), Some(name.as_str()));
        assert_eq!(linux(&long(125, " -x\n")).as_deref(), Some(name.as_str()));
        assert_eq!(linux(&long(126, " -x\n")), None);
        // Linux 5.1 reads 256 bytes and runs this name, but earlier kernels
        // report ENOEXEC or cut it off.
        assert_eq!(linux(&long(126, "\n")), None);
        assert_eq!(linux(&long(300, "\n")), None);
        assert_eq!(
            linux(format!("#!/missing {}", "a".repeat(300)).as_bytes()).as_deref(),
            Some("/missing")
        );
        // No name, or not a script: nothing to check.
        assert_eq!(linux(b"#!"), None);
        assert_eq!(linux(b"#!\n/bin/sh\n"), None);
        assert_eq!(linux(b"#! \t \n"), None);
        assert_eq!(linux(format!("#!{}", " ".repeat(300)).as_bytes()), None);
        assert_eq!(linux(b"echo ran\n"), None);
        assert_eq!(linux(b"#"), None);
        assert_eq!(linux(b""), None);
    }

    // XNU exec_shell_imgact: a 512-byte buffer; the line ends at a newline or
    // `#`, and a line with no end in the buffer is ENOEXEC, so a short file
    // with no newline runs with /bin/sh through execvp.
    #[test]
    fn xnu_shebang_syntax_matches_exec_shell_imgact() {
        let xnu = |start: &[u8]| interpreter(start, &super::XNU_SHEBANG);

        assert_eq!(xnu(b"#!/bin/sh\necho ran\n").as_deref(), Some("/bin/sh"));
        assert_eq!(xnu(b"#! \t/bin/sh -e\n").as_deref(), Some("/bin/sh"));
        assert_eq!(xnu(b"#!/bin/sh\r\n").as_deref(), Some("/bin/sh\r"));
        assert_eq!(xnu(b"#!/bin/sh#x\n").as_deref(), Some("/bin/sh"));
        assert_eq!(xnu(b"#!/bin/sh -x #y\n").as_deref(), Some("/bin/sh"));
        assert_eq!(xnu(b"#!/bin/sh\0x\n").as_deref(), Some("/bin/sh"));
        assert_eq!(xnu(b"#!/missing"), None);
        assert_eq!(xnu(b"#!/missing\0\0\n").as_deref(), Some("/missing"));
        // The line end must be in the buffer.
        let name = format!("/{}", "a".repeat(508));
        assert_eq!(
            xnu(format!("#!{name}\n").as_bytes()).as_deref(),
            Some(name.as_str())
        );
        assert_eq!(xnu(format!("#!{name}a\n").as_bytes()), None);
        assert_eq!(
            xnu(format!("#!/missing {}", "a".repeat(600)).as_bytes()),
            None
        );
        // No name, or not a script: nothing to check.
        assert_eq!(xnu(b"#!#\n"), None);
        assert_eq!(xnu(b"#! \t#/bin/sh\n"), None);
        assert_eq!(xnu(b"#!\n/bin/sh\n"), None);
        assert_eq!(xnu(b"#!\0/bin/sh\n"), None);
        assert_eq!(xnu(b"echo ran\n"), None);
    }

    #[test]
    fn child_pty_flags_enable_echo_and_canonical_input() {
        let local = LocalFlags::empty();
        let input = InputFlags::empty();
        let output = OutputFlags::empty();

        let (local, input, output) = super::normalize_child_pty_flags(local, input, output);

        assert!(local.contains(LocalFlags::ECHO));
        assert!(local.contains(LocalFlags::ECHOE));
        assert!(local.contains(LocalFlags::ECHOK));
        assert!(local.contains(LocalFlags::ICANON));
        assert!(local.contains(LocalFlags::ISIG));
        assert!(local.contains(LocalFlags::IEXTEN));
        assert!(input.contains(InputFlags::ICRNL));
        assert!(output.contains(OutputFlags::OPOST));
    }

    #[test]
    fn local_echo_bytes_echo_printable_enter_and_backspace() {
        assert_eq!(
            super::local_echo_bytes(b"show\x7f route\r\x1b[A"),
            b"show\x08 \x08 route\r\n"
        );
    }

    #[test]
    fn local_echo_state_buffers_split_escape_sequences() {
        let mut echo = super::LocalEchoState::default();

        assert!(echo.push(b"\x1b").is_empty());
        assert!(echo.push(b"[A").is_empty());
        assert_eq!(echo.push(b"show\r"), b"show\r\n");
    }

    // In application cursor-key mode an arrow or function key arrives as SS3
    // (`ESC O A`, `ESC O P`). Its final byte is part of the key, not text.
    #[test]
    fn local_echo_skips_ss3_keys_whole_even_when_split() {
        assert_eq!(super::local_echo_bytes(b"a\x1bOAb\x1bOPc"), b"abc");

        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(b"\x1bO").is_empty());
        assert_eq!(echo.push(b"Ax"), b"x");

        // Only a final byte completes the key. Escape, `O`, Enter typed one
        // after the other must still echo the line break.
        assert_eq!(super::local_echo_bytes(b"x\x1bO\ry\r"), b"xO\r\ny\r\n");
    }

    #[test]
    fn local_echo_state_bounds_incomplete_csi_and_recovers() {
        let mut echo = super::LocalEchoState::default();
        let mut incomplete = b"\x1b[".to_vec();
        incomplete.resize(super::MAX_LOCAL_ECHO_PENDING_BYTES, b'1');

        assert!(echo.push(&incomplete).is_empty());
        assert_eq!(
            echo.pending.len(),
            super::MAX_LOCAL_ECHO_PENDING_BYTES,
            "pending CSI is retained up to the documented limit"
        );
        assert!(echo.push(b"1").is_empty());
        assert!(
            echo.pending.is_empty(),
            "the first byte beyond the limit resets the incomplete CSI"
        );
        assert_eq!(
            echo.push(b"show"),
            b"show",
            "printable input after recovery is echoed normally"
        );
    }

    #[test]
    fn local_echo_state_does_not_retain_oversized_marker_free_input() {
        let mut echo = super::LocalEchoState::default();
        let input = vec![b'1'; super::MAX_LOCAL_ECHO_PENDING_BYTES * 8];
        let mut csi = b"\x1b[".to_vec();
        csi.extend_from_slice(&input);

        assert!(echo.push(&csi).is_empty());
        assert!(
            echo.pending.len() <= super::MAX_LOCAL_ECHO_PENDING_BYTES,
            "retained local-echo state must stay bounded"
        );
    }

    fn utf8_local_echo() -> super::LocalEchoState {
        super::LocalEchoState {
            reads_utf8: true,
            ..super::LocalEchoState::default()
        }
    }

    // Where the terminal reads UTF-8, `C2 80` to `C2 9F` is a C1 control. It
    // is not echoed, and what follows it is handled as after its 7-bit form:
    // a CSI is skipped through its final byte, an SS3 with one final byte,
    // and any other control is only its introducer.
    #[test]
    fn local_echo_skips_c1_controls_in_their_utf8_form() {
        for (typed, echoed) in [
            (&b"a\xc2\x9b31mb"[..], &b"ab"[..]),
            (b"a\xc2\x9d0;T\x07b", b"a0;Tb"),
            (b"a\xc2\x85b", b"ab"),
            (b"a\xc2\x8fAb", b"ab"),
            (b"a\xc2\x8f\rb", b"a\r\nb"),
            // Text is echoed as it came: U+00A9, U+00DB, U+201B, U+1F600,
            // and a byte from 80 to 9F that no `C2` starts, which such a
            // terminal does not read as a control.
            (
                b"\xc2\xa9\xc3\x9b\xe2\x80\x9b\xf0\x9f\x98\x80",
                b"\xc2\xa9\xc3\x9b\xe2\x80\x9b\xf0\x9f\x98\x80",
            ),
            (b"a\x9bb", b"a\x9bb"),
        ] {
            assert_eq!(utf8_local_echo().push(typed), echoed, "{typed:02x?}");
        }
    }

    // A `C2` waits for the next byte that is echoed: one from 80 to 9F makes
    // the two a C1 control, also in the next read or after keys and controls
    // that echo nothing; in front of anything else the `C2` is echoed once,
    // as it came.
    #[test]
    fn local_echo_holds_a_c2_until_the_next_echoed_byte() {
        let mut echo = utf8_local_echo();
        assert_eq!(echo.push(b"a\xc2"), b"a");
        assert_eq!(echo.push(b"\xa9b"), b"\xc2\xa9b");

        let mut echo = utf8_local_echo();
        assert_eq!(echo.push(b"a\xc2"), b"a");
        assert_eq!(echo.push(b"\x9b31mb"), b"b");

        let mut echo = utf8_local_echo();
        assert!(echo.push(b"\xc2\x9b3").is_empty());
        assert_eq!(echo.push(b"1mb"), b"b");

        let mut echo = utf8_local_echo();
        assert!(echo.push(b"\xc2\x01").is_empty());
        assert_eq!(echo.push(b"\x9d0;T\x07b"), b"0;Tb");

        for (typed, echoed) in [
            (&b"\xc2\x01\x9b31mb"[..], &b"b"[..]),
            (b"\xc2\x1b[A\x9b31mb", b"b"),
            (b"\xc2\x1b\x9b31mb", b"b"),
            (b"\xc2Ab", b"\xc2Ab"),
            (b"\xc2\x7f", b"\xc2\x08 \x08"),
            (b"\xc2\r", b"\xc2\r\n"),
            (b"\xc2\xc2\xa9", b"\xc2\xc2\xa9"),
            (b"\xc2\x01\xa9", b"\xc2\xa9"),
            // Of several, the last makes the control, and the one before it
            // still waits: echoed now, it would make one with the next `91`.
            (b"\xc2\xc2\x9b1mA", b"\xc2A"),
            (b"\xc2\xc2\x91\x91A", b"A"),
        ] {
            assert_eq!(utf8_local_echo().push(typed), echoed, "{typed:02x?}");
        }

        // Any other character cut across reads is echoed as its bytes come.
        let mut echo = utf8_local_echo();
        assert_eq!(echo.push(b"\xf0\x9f"), b"\xf0\x9f");
        assert_eq!(echo.push(b"\x98\x80"), b"\x98\x80");
    }

    // Outside a UTF-8 locale a byte from 80 to 9F is a C1 control, skipped
    // alone: what follows it is echoed as typed. The bytes from A0 to FF are
    // letters, `C2` among them, echoed at once.
    #[test]
    fn local_echo_skips_raw_c1_controls_outside_utf8() {
        for (typed, echoed) in [
            (&b"a\x9b31mb"[..], &b"a31mb"[..]),
            (b"a\x9d0;T\x07b", b"a0;Tb"),
            (b"a\xc2\x9b31mb", b"a\xc231mb"),
            (b"a\x85b", b"ab"),
            (b"a\x8fAb", b"aAb"),
            (b"a\x8f\rb", b"a\r\nb"),
            (b"a\xe9b", b"a\xe9b"),
            // UTF-8 text typed there loses its bytes from 80 to 9F and
            // nothing else: U+015B, U+00CF and U+201B, then Enter.
            (b"\xc5\x9bwiat", b"\xc5wiat"),
            (b"\xc3\x8fle", b"\xc3le"),
            (b"\xe2\x80\x9b\r123\rshow", b"\xe2\r\n123\r\nshow"),
        ] {
            assert_eq!(super::local_echo_bytes(typed), echoed, "{typed:02x?}");
        }

        // A raw `9B` or `8F` at the end of a read holds nothing back.
        let mut echo = super::LocalEchoState::default();
        assert_eq!(echo.push(b"a\xc2"), b"a\xc2");
        assert!(echo.push(b"\x9b").is_empty());
        assert!(echo.pending.is_empty());
        assert_eq!(echo.push(b"31mb"), b"31mb");
        assert!(echo.push(b"\x8f").is_empty());
        assert!(echo.pending.is_empty());
        assert_eq!(echo.push(b"Ab"), b"Ab");
    }

    // An incomplete `C2 9B` is held and dropped at the same limit as
    // `ESC [`, and nothing of it, the `C2` included, is echoed later. A `C2`
    // in front of an oversized `ESC [` is not part of it and still waits.
    // Outside a UTF-8 locale a raw `9B` holds nothing.
    #[test]
    fn local_echo_state_bounds_incomplete_c1_csi_and_recovers() {
        let mut echo = utf8_local_echo();
        let mut incomplete = b"\xc2\x9b".to_vec();
        incomplete.resize(1 + super::MAX_LOCAL_ECHO_PENDING_BYTES, b'1');
        assert!(echo.push(&incomplete).is_empty());
        assert_eq!(echo.pending.len(), super::MAX_LOCAL_ECHO_PENDING_BYTES);
        assert!(echo.push(b"1").is_empty());
        assert!(echo.pending.is_empty());
        assert_eq!(echo.push(b"show"), b"show");

        let mut echo = utf8_local_echo();
        let mut oversized = b"\xc2\x1b[".to_vec();
        oversized.resize(3 + 300, b'1');
        assert!(echo.push(&oversized).is_empty());
        assert_eq!(echo.push(b"A"), b"\xc2A");
        assert_eq!(echo.push(b"x"), b"x");

        let mut echo = super::LocalEchoState::default();
        let mut raw = b"\x9b".to_vec();
        raw.resize(super::MAX_LOCAL_ECHO_PENDING_BYTES, b'1');
        assert_eq!(echo.push(&raw), &raw[1..]);
        assert!(echo.pending.is_empty());
    }

    // A CSI holds only bytes from 20 to 3F in front of its final byte. Any
    // other byte ends the skip and is handled as typed, so Enter and the
    // text after it, which the device receives, are echoed. A real key is
    // still skipped whole.
    #[test]
    fn local_echo_ends_a_csi_skip_at_a_byte_that_is_not_part_of_one() {
        assert_eq!(
            super::local_echo_bytes(b"date\r\x1b[\r\r\r12345 67890 !!\rmdate\r"),
            b"date\r\n\r\n\r\n\r\n12345 67890 !!\r\nmdate\r\n"
        );

        for (typed, echoed) in [
            (&b"a\x1b[Ab"[..], &b"ab"[..]),
            (b"a\x1b[1;5Cb", b"ab"),
            (b"a\x1b[200~b", b"ab"),
            (b"a\x1b[1 qb", b"ab"),
            (b"a\x1b[1\rb", b"a\r\nb"),
            (b"a\x1b[1\nb", b"a\r\nb"),
            (b"a\x1b[1\x07b", b"ab"),
            (b"a\x1b[1\tb", b"ab"),
            (b"a\x1b[1\x08b", b"a\x08 \x08b"),
            (b"a\x1b[1\x7fb", b"a\x08 \x08b"),
            (b"a\x1b[1\x1b[Ab", b"ab"),
            (b"a\x1b[1\x1bOAb", b"ab"),
            (b"a\x1b[;\x1b[;>8\rb", b"a\r\nb"),
            // The ends of the ranges: `?` (3F) is part of a CSI, `@` (40)
            // ends one, and 1F ends the skip and is not echoed.
            (b"a\x1b[?62;4cb", b"ab"),
            (b"a\x1b[2@b", b"ab"),
            (b"a\x1b[1\x1fb", b"ab"),
            // Outside a UTF-8 locale a `9B`, an `85` or an `8F` is skipped
            // alone and a letter from A0 up is echoed.
            (b"a\x1b[\x9b31mb", b"a31mb"),
            (b"a\x1b[1\x85b", b"ab"),
            (b"a\x1b[1\x8fb", b"ab"),
            (b"a\x1b[1\xe9b", b"a\xe9b"),
        ] {
            assert_eq!(super::local_echo_bytes(typed), echoed, "{typed:02x?}");
        }

        for (typed, echoed) in [
            (&b"a\x1b[\xc2\x9b31mb"[..], &b"ab"[..]),
            (b"a\xc2\x9b1;5Cb", b"ab"),
            (b"a\xc2\x9b1\rb", b"a\r\nb"),
            (b"a\xc2\x9b1\nb", b"a\r\nb"),
            (b"a\xc2\x9b1\tb", b"ab"),
            (b"a\xc2\x9b1\x08b", b"a\x08 \x08b"),
            (b"a\xc2\x9b1\x7fb", b"a\x08 \x08b"),
            (b"a\xc2\x9b1\x1b[Ab", b"ab"),
            (b"a\xc2\x9b1\xc2\x9b31mb", b"ab"),
            (b"a\x1b[1\xc3\xa9b", b"a\xc3\xa9b"),
            // A held `C2` still makes a control with a `9B` that ends a CSI,
            // and a `9B` with no `C2` held is text there.
            (b"a\xc2\x1b[1\x9b31mb", b"ab"),
            (b"a\x1b[1\x9bb", b"a\x9bb"),
            // The same for another C1 control: `C2 85` is skipped alone,
            // and an `85` with no `C2` held is text.
            (b"a\x1b[1\xc2\x85b", b"ab"),
            (b"a\x1b[1\x85b", b"a\x85b"),
            (b"a\xc2\x9b1\xc2\x85b", b"ab"),
            (b"a\xc2\x9b1\x85b", b"a\x85b"),
        ] {
            assert_eq!(utf8_local_echo().push(typed), echoed, "{typed:02x?}");
        }

        // Every byte behind `ESC [ 1`, in both locales: the skip goes on
        // with a byte from 20 to 3F, so the `m` after it ends the CSI and
        // nothing is echoed. A byte from 40 to 7E ends the CSI as its final
        // byte: it is not echoed and the `m` after it is. Any other byte
        // ends the skip in front of itself: what is echoed is what that byte
        // and the `m` give when they are typed alone.
        for byte in 0..=u8::MAX {
            let typed = [0x1b, b'[', b'1', byte, b'm'];
            let alone = [byte, b'm'];
            for (echoed, echoed_alone) in [
                (
                    super::local_echo_bytes(&typed),
                    super::local_echo_bytes(&alone),
                ),
                (
                    utf8_local_echo().push(&typed),
                    utf8_local_echo().push(&alone),
                ),
            ] {
                if (0x20..=0x3f).contains(&byte) {
                    assert!(echoed.is_empty(), "{typed:02x?} {echoed:02x?}");
                } else if (0x40..=0x7e).contains(&byte) {
                    assert_eq!(echoed, b"m", "{typed:02x?} {echoed:02x?}");
                } else {
                    assert_eq!(echoed, echoed_alone, "{typed:02x?} {echoed:02x?}");
                }
            }
        }
    }

    // A CSI cut by the end of a read keeps its state: the first byte of the
    // next read is judged by the same rule.
    #[test]
    fn local_echo_judges_the_byte_after_a_cut_csi_by_the_same_rule() {
        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(b"\x1b[1").is_empty());
        assert_eq!(echo.push(b"\rshow\r"), b"\r\nshow\r\n");
        assert!(echo.pending.is_empty());

        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(b"\x1b[1").is_empty());
        assert_eq!(echo.push(b";5Cx"), b"x");

        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(b"\x1b[").is_empty());
        assert_eq!(echo.push(b"\x9b31mb"), b"31mb");

        let mut echo = utf8_local_echo();
        assert!(echo.push(b"\xc2\x9b1").is_empty());
        assert_eq!(echo.push(b"\rshow\r"), b"\r\nshow\r\n");
        assert!(echo.pending.is_empty());
        assert_eq!(echo.held_c2, 0);

        let mut echo = utf8_local_echo();
        assert!(echo.push(b"\xc2\x9b1").is_empty());
        assert_eq!(echo.push(b";5Cx"), b"x");

        let mut echo = utf8_local_echo();
        assert!(echo.push(b"\x1b[\xc2").is_empty());
        assert_eq!(echo.push(b"\x9b31mb"), b"b");

        // Three reads.
        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(b"\x1b[").is_empty());
        assert!(echo.push(b"1;").is_empty());
        assert_eq!(echo.push(b"\rshow\r"), b"\r\nshow\r\n");

        let mut echo = utf8_local_echo();
        assert!(echo.push(b"\xc2").is_empty());
        assert!(echo.push(b"\x9b1").is_empty());
        assert_eq!(echo.push(b"\rshow\r"), b"\r\nshow\r\n");
        assert_eq!(echo.held_c2, 0);

        // A CSI as long as is kept between reads is judged the same way.
        // One byte more and it is dropped: the Enter after it is still
        // echoed, and so are the bytes from 20 to 3F in front of it.
        let mut kept = b"\x1b[".to_vec();
        kept.resize(super::MAX_LOCAL_ECHO_PENDING_BYTES, b'1');

        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(&kept).is_empty());
        assert_eq!(echo.push(b"\rshow\r"), b"\r\nshow\r\n");

        let mut echo = super::LocalEchoState::default();
        assert!(echo.push(&kept).is_empty());
        assert!(echo.push(b"1").is_empty());
        assert_eq!(echo.push(b"1\rshow\r"), b"1\r\nshow\r\n");
    }

    // Every five bytes out of those that start, continue or end a skip, in
    // both locales and cut into two reads at every place: each CR and LF is
    // echoed as a line break and each BS and DEL as an erase, a cut changes
    // nothing, and the echo holds no ESC, no C0 control other than BS, CR
    // and LF, and no C1 control as the locale reads it.
    #[test]
    fn local_echo_shows_every_enter_and_writes_no_control() {
        const KEYS: [u8; 14] = [
            b'a', b'1', b'[', b'O', 0x1b, b'\r', b'\n', 0x07, 0x08, 0x7f, 0xc2, 0x9b, 0x8f, 0x85,
        ];
        let state = |reads_utf8| super::LocalEchoState {
            reads_utf8,
            ..super::LocalEchoState::default()
        };
        for number in 0..KEYS.len().pow(5) {
            let mut typed = [0_u8; 5];
            let mut rest = number;
            for byte in &mut typed {
                *byte = KEYS[rest % KEYS.len()];
                rest /= KEYS.len();
            }
            for reads_utf8 in [false, true] {
                let echoed = state(reads_utf8).push(&typed);
                for cut in 1..typed.len() {
                    let mut echo = state(reads_utf8);
                    let mut in_two = echo.push(&typed[..cut]);
                    in_two.extend(echo.push(&typed[cut..]));
                    assert_eq!(in_two, echoed, "{typed:02x?} cut at {cut}");
                }
                let count = |bytes: &[u8], wanted: &[u8]| {
                    bytes.iter().filter(|byte| wanted.contains(byte)).count()
                };
                assert_eq!(
                    count(&echoed, b"\n"),
                    count(&typed, b"\r\n"),
                    "{typed:02x?} utf8 {reads_utf8}: {echoed:02x?}"
                );
                assert_eq!(
                    count(&echoed, b"\x08"),
                    2 * count(&typed, b"\x08\x7f"),
                    "{typed:02x?} utf8 {reads_utf8}: {echoed:02x?}"
                );
                let control = echoed.iter().enumerate().any(|(at, byte)| match byte {
                    0x08 | b'\r' | b'\n' => false,
                    0x80..=0x9f if reads_utf8 => at > 0 && echoed[at - 1] == 0xc2,
                    byte => byte.is_ascii_control() || (0x80..=0x9f).contains(byte),
                });
                assert!(!control, "{typed:02x?} utf8 {reads_utf8}: {echoed:02x?}");
            }
        }
    }

    #[test]
    fn profile_input_observation_drops_when_queue_is_full() {
        let (tx, _rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        tx.try_send(Vec::new())
            .expect("queue accepts the first send up to capacity");
        // _rx is alive and the queue is full, so the production try_send
        // exercises Err(TrySendError::Full), the drop-on-full path H3
        // introduced, rather than Err(Disconnected).

        let mut input = Cursor::new(b"show version\n".to_vec());
        let mut output = Vec::new();
        let trace = super::IoTrace::open(None).expect("trace disabled");
        let recent_input = Mutex::new(Vec::new());

        super::forward_stdin_to_pty(
            &mut input,
            &mut output,
            false,
            trace,
            Some(tx),
            &recent_input,
        )
        .expect("stdin forwards even when profile input queue is full");

        assert_eq!(output, b"show version\n");
        // The line ended with a newline, so recent_input is scoped back to empty
        // (the submitted line is dropped); the forwarding itself is unaffected.
        assert!(
            recent_input.lock().unwrap().is_empty(),
            "a submitted line is not retained in recent_input"
        );
    }

    #[test]
    fn forwarded_input_is_recorded_before_child_can_echo_it() {
        let source = include_str!("pty.rs");
        let function_source = source
            .split("fn forward_stdin_to_pty")
            .nth(1)
            .expect("forwarder exists")
            .split("#[cfg(test)]")
            .next()
            .expect("function precedes tests");

        let record_idx = function_source
            .find("record_recent_input(recent_input, input)")
            .expect("recent input is recorded");
        let write_idx = function_source
            .find("writer.write_all(input)")
            .expect("input is written to child PTY");

        assert!(
            record_idx < write_idx,
            "recent input must be recorded before PTY write so immediate echo can be matched"
        );
    }

    #[test]
    fn dropping_the_stdin_forward_writer_injects_no_input() {
        use std::os::unix::fs::OpenOptionsExt;

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(pair.master.tty_name().expect("slave tty name"))
            .expect("open slave tty");

        let writer = super::stdin_forward_writer(&*pair.master).expect("stdin writer");
        drop(writer);

        let mut poll_fd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(&slave),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 200) };
        assert_eq!(
            ready, 0,
            "ending stdin forwarding typed a line the user never entered"
        );

        let source = include_str!("pty.rs");
        let run_command = source
            .split("pub(super) fn run_command")
            .nth(1)
            .expect("run_command exists")
            .split("fn cwd_relative_program")
            .next()
            .expect("run_command boundary exists");
        assert!(run_command.contains("stdin_forward_writer("));
        assert!(!run_command.contains("take_writer("));
    }

    #[test]
    fn record_recent_input_scopes_to_current_line() {
        // Recording no longer depends on ECHO state; instead the buffer is scoped
        // to the in-progress line, so a submitted or aborted line (and any secret
        // in it) does not linger.
        let recent = Mutex::new(Vec::new());

        // Plain typing accumulates for echo matching.
        super::record_recent_input(&recent, b"show version");
        assert_eq!(recent.lock().unwrap().as_slice(), b"show version");

        // A submitted line (CR) drops; an embedded newline keeps only the tail.
        super::record_recent_input(&recent, b"\r");
        assert!(recent.lock().unwrap().is_empty());
        super::record_recent_input(&recent, b"ab\ncd");
        assert_eq!(recent.lock().unwrap().as_slice(), b"cd");

        // Abort/kill controls drop the in-progress line immediately, so a partial
        // password cannot be retained.
        super::record_recent_input(&recent, b"secret\x03"); // Ctrl-C
        assert!(
            recent.lock().unwrap().is_empty(),
            "Ctrl-C abandons the line, dropping any partial secret"
        );
        super::record_recent_input(&recent, b"secret\x1c"); // Ctrl-\
        assert!(
            recent.lock().unwrap().is_empty(),
            "Ctrl-\\ abandons the line, dropping any partial secret"
        );
        super::record_recent_input(&recent, b"pw\x15retyped"); // Ctrl-U
        assert_eq!(
            recent.lock().unwrap().as_slice(),
            b"retyped",
            "Ctrl-U kills the line, keeping only what is typed after"
        );
    }

    #[test]
    fn raw_mode_registers_cleanup_for_catchable_termination_signals() {
        for signal in [
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGINT,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGALRM,
            libc::SIGVTALRM,
            libc::SIGPROF,
            libc::SIGXCPU,
            libc::SIGXFSZ,
        ] {
            assert!(
                super::TERMINATING_SIGNALS.contains(&signal),
                "missing signal {signal} handler"
            );
        }
        #[cfg(target_os = "linux")]
        for signal in [libc::SIGPWR, libc::SIGIO] {
            assert!(
                super::TERMINATING_SIGNALS.contains(&signal),
                "missing Linux signal {signal} handler"
            );
        }
        #[cfg(all(
            target_os = "linux",
            not(any(
                target_arch = "mips",
                target_arch = "mips32r6",
                target_arch = "mips64",
                target_arch = "mips64r6",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        ))]
        assert!(super::TERMINATING_SIGNALS.contains(&libc::SIGSTKFLT));
        assert!(!super::TERMINATING_SIGNALS.contains(&libc::SIGKILL));
        assert!(!super::TERMINATING_SIGNALS.contains(&libc::SIGSTOP));
    }

    #[test]
    fn child_spawn_is_covered_by_blocked_signal_supervision() {
        let source = include_str!("pty.rs");
        let run_command = source
            .split("pub(super) fn run_command")
            .nth(1)
            .expect("run_command exists")
            .split("fn parent_terminal_is_iterm")
            .next()
            .expect("run_command boundary exists");
        let blocked = run_command
            .find("SessionSignalMask::block")
            .expect("session signals are blocked");
        let supervised = run_command
            .find("TerminalSession::start")
            .expect("signal watcher starts");
        let pre_spawn_failure = run_command
            .find("terminal_session.check_before_spawn()")
            .expect("watcher failure is checked before spawn");
        let spawned = run_command.find("spawn_command").expect("child is spawned");
        let spawned_with_caller_stdin = run_command
            .find("spawn_with_pty_slave(")
            .expect("child is spawned without a terminal on stdin");
        let published = run_command
            .find("set_forward_child_pid")
            .expect("child pid is published");
        let post_registration_failure = run_command[published..]
            .find("if terminal_session.watcher_failed()")
            .map(|offset| published + offset)
            .expect("watcher failure is checked after child registration");
        let unblocked = run_command
            .find("signal_mask.restore")
            .expect("session signals are unblocked");
        let resize_stopped = run_command
            .find("resize_watcher.stop")
            .expect("resize watcher stops before reap");
        let pre_reap_failure = run_command[resize_stopped..]
            .find("if terminal_session.watcher_failed()")
            .map(|offset| resize_stopped + offset)
            .expect("watcher failure is checked before reap");
        let reaped = run_command[resize_stopped..]
            .find("reap_child")
            .map(|offset| resize_stopped + offset)
            .expect("child reap exists");

        assert!(blocked < supervised);
        assert!(supervised < pre_spawn_failure);
        assert!(pre_spawn_failure < spawned);
        assert!(pre_spawn_failure < spawned_with_caller_stdin);
        assert!(supervised < spawned);
        assert!(supervised < spawned_with_caller_stdin);
        assert!(spawned < published);
        assert!(spawned_with_caller_stdin < published);
        assert!(published < post_registration_failure);
        assert!(post_registration_failure < unblocked);
        assert!(published < unblocked);
        assert!(resize_stopped < pre_reap_failure);
        assert!(pre_reap_failure < reaped);
    }

    #[test]
    fn termination_that_wins_startup_race_cancels_raw_mode_activation() {
        let state = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let (termination_marked_tx, termination_marked_rx) = mpsc::sync_channel(0);
        let (finish_termination_tx, finish_termination_rx) = mpsc::sync_channel(0);
        let termination_state = Arc::clone(&state);
        let termination = std::thread::spawn(move || {
            termination_state
                .lock()
                .unwrap()
                .begin_termination_with(|active| {
                    assert!(active.is_none(), "startup had not activated raw mode");
                    termination_marked_tx.send(()).unwrap();
                    finish_termination_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        termination_marked_rx.recv().unwrap();

        let applied = Arc::new(AtomicBool::new(false));
        let activation_applied = Arc::clone(&applied);
        let activation_state = Arc::clone(&state);
        let (activation_ready_tx, activation_ready_rx) = mpsc::sync_channel(0);
        let activation = std::thread::spawn(move || {
            let terminal = super::RawModeState {
                stdin_fd: -1,
                // SAFETY: termios is a plain C struct; this state is never applied to a terminal
                // (stdin_fd is -1).
                original: unsafe { std::mem::zeroed() },
                // SAFETY: termios is a plain C struct; this state is never applied to a terminal
                // (stdin_fd is -1).
                raw: unsafe { std::mem::zeroed() },
                fatal_restore: false,
                fatal_snapshot_id: 0,
                snapshot_stale: false,
            };
            activation_ready_tx.send(()).unwrap();
            activation_state
                .lock()
                .unwrap()
                .activate_with(terminal, |terminal| {
                    activation_applied.store(true, Ordering::Release);
                    Ok(Some(*terminal))
                })
                .unwrap()
        });

        activation_ready_rx.recv().unwrap();
        finish_termination_tx.send(()).unwrap();
        termination.join().unwrap();
        assert!(
            !activation.join().unwrap(),
            "late activation was not cancelled"
        );
        assert!(
            !applied.load(Ordering::Acquire),
            "raw termios was applied after termination began"
        );
    }

    #[test]
    fn failed_terminal_restore_keeps_original_state_for_cleanup_retry() {
        let terminal = super::RawModeState {
            stdin_fd: -1,
            // SAFETY: termios is a plain C struct; this state is never applied to a terminal
            // (stdin_fd is -1).
            original: unsafe { std::mem::zeroed() },
            // SAFETY: termios is a plain C struct; this state is never applied to a terminal
            // (stdin_fd is -1).
            raw: unsafe { std::mem::zeroed() },
            fatal_restore: false,
            fatal_snapshot_id: 0,
            snapshot_stale: false,
        };
        let mut lifecycle = super::RawModeLifecycle::Active(terminal);

        let error = lifecycle
            .begin_termination_with(|_| Err(std::io::Error::other("injected restore failure")))
            .expect_err("restore failure must surface");

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(matches!(
            lifecycle,
            super::RawModeLifecycle::Terminating(Some(_))
        ));
        lifecycle
            .begin_termination_with(|active| {
                assert!(active.is_some(), "retry retains the original termios state");
                Ok(())
            })
            .expect("cleanup retry succeeds");
        assert!(matches!(
            lifecycle,
            super::RawModeLifecycle::Terminating(None)
        ));
    }

    #[test]
    fn raw_mode_waits_for_the_foreground_when_started_in_the_background() {
        let terminal = super::RawModeState {
            stdin_fd: -1,
            // SAFETY: termios is a plain C struct; this state is never applied to a terminal
            // (stdin_fd is -1).
            original: unsafe { std::mem::zeroed() },
            // SAFETY: termios is a plain C struct; this state is never applied to a terminal
            // (stdin_fd is -1).
            raw: unsafe { std::mem::zeroed() },
            fatal_restore: false,
            fatal_snapshot_id: 0,
            snapshot_stale: false,
        };
        let mut lifecycle = super::RawModeLifecycle::Inactive;

        assert!(
            lifecycle
                .activate_with(terminal, |_| Ok(None))
                .expect("background activation succeeds")
        );
        assert!(
            matches!(lifecycle, super::RawModeLifecycle::Suspended(suspended) if suspended.snapshot_stale),
            "a background start must wait suspended and re-read the terminal later"
        );

        lifecycle
            .resume_with(|_| Ok(None))
            .expect("background resume succeeds");
        assert!(
            matches!(lifecycle, super::RawModeLifecycle::Suspended(_)),
            "a resume in the background must not enter raw mode"
        );

        lifecycle
            .resume_with(|_| Ok(Some(terminal)))
            .expect("foreground resume succeeds");
        assert!(
            matches!(lifecycle, super::RawModeLifecycle::Active(active) if !active.snapshot_stale),
            "the resume that brings the wrapper forward keeps the state it applied"
        );
    }

    #[test]
    fn continue_reapplies_raw_mode_only_in_the_foreground() {
        let terminal = super::RawModeState {
            stdin_fd: -1,
            // SAFETY: termios is a plain C struct; this state is never applied to a terminal
            // (stdin_fd is -1).
            original: unsafe { std::mem::zeroed() },
            // SAFETY: termios is a plain C struct; this state is never applied to a terminal
            // (stdin_fd is -1).
            raw: unsafe { std::mem::zeroed() },
            fatal_restore: false,
            fatal_snapshot_id: 0,
            snapshot_stale: false,
        };
        let mut lifecycle = super::RawModeLifecycle::Active(terminal);
        let mut applied = 0;

        lifecycle
            .reassert_with(|terminal| {
                applied += 1;
                Ok(Some(*terminal))
            })
            .expect("foreground continue succeeds");
        assert_eq!(
            applied, 1,
            "a continued foreground session re-enters raw mode"
        );
        assert!(matches!(lifecycle, super::RawModeLifecycle::Active(_)));

        lifecycle
            .reassert_with(|_| Ok(None))
            .expect("background continue succeeds");
        assert!(
            matches!(lifecycle, super::RawModeLifecycle::Suspended(_)),
            "a continued background job gives the terminal up"
        );

        lifecycle
            .reassert_with(|terminal| Ok(Some(*terminal)))
            .expect("continue into the foreground succeeds");
        assert!(matches!(lifecycle, super::RawModeLifecycle::Active(_)));

        for mut lifecycle in [
            super::RawModeLifecycle::Inactive,
            super::RawModeLifecycle::Terminating(None),
        ] {
            lifecycle
                .reassert_with(|_| panic!("raw mode applied outside a session"))
                .expect("continue outside a session is a no-op");
        }
    }

    /// The cooked mode saved at the start goes back on the terminal only
    /// while the wrapper owns the terminal: from a background job it would
    /// overwrite the settings of the job in the foreground. A termination
    /// meets a wrapper that is in the background and still holds that mode
    /// only when it is handled before the continue that follows an
    /// uncatchable stop, which a test of the whole wrapper cannot arrange.
    /// The probe has a controlling terminal whose mode differs from the
    /// saved one in ECHO. It gives the terminal to another job of its
    /// session, restores, takes the terminal back and restores again.
    #[test]
    fn the_saved_cooked_mode_is_restored_only_in_the_foreground() {
        use std::os::unix::process::CommandExt;

        let probe = "the_saved_cooked_mode_is_restored_only_in_the_foreground";
        if probe_state(probe).is_some() {
            let echo = || super::terminal_attrs(0).expect("terminal mode").c_lflag & libc::ECHO;
            let mut saved = super::terminal_attrs(0).expect("terminal mode");
            let on_terminal = saved.c_lflag & libc::ECHO;
            saved.c_lflag ^= libc::ECHO;
            let state = super::RawModeState {
                stdin_fd: 0,
                original: saved,
                raw: saved,
                fatal_restore: false,
                fatal_snapshot_id: 0,
                snapshot_stale: false,
            };
            let mut job = std::process::Command::new("sleep")
                .arg("5")
                .process_group(0)
                .spawn()
                .expect("start the other job");
            // SAFETY: tcsetpgrp has no memory-safety preconditions; the group is that of
            // the child just started, in this probe's session.
            assert_eq!(unsafe { libc::tcsetpgrp(0, job.id() as libc::pid_t) }, 0);
            super::restore_cooked_mode_in_foreground(&state).expect("restore in the background");
            let left_alone = echo() == on_terminal;
            // SAFETY: plain signal calls on a stack-local set, and tcsetpgrp as above.
            // SIGTTOU is blocked so that the probe can take the terminal back.
            unsafe {
                let mut ttou = std::mem::zeroed::<libc::sigset_t>();
                libc::sigemptyset(&mut ttou);
                libc::sigaddset(&mut ttou, libc::SIGTTOU);
                libc::pthread_sigmask(libc::SIG_BLOCK, &ttou, std::ptr::null_mut());
                assert_eq!(libc::tcsetpgrp(0, libc::getpgrp()), 0);
            }
            super::restore_cooked_mode_in_foreground(&state).expect("restore in the foreground");
            let restored = echo() != on_terminal;
            job.kill().expect("end the other job");
            job.wait().expect("reap the other job");
            println!("background left alone={left_alone} foreground restored={restored}");
            return;
        }

        let (status, output, _, timed_out) = run_raw_fatal_probe(probe);
        let printed = String::from_utf8_lossy(&output);
        assert!(!timed_out && status.success(), "{status:?}: {printed}");
        assert!(
            printed.contains("background left alone=true foreground restored=true"),
            "the saved mode went on a terminal the probe did not own, or did not go on one it \
             owned: {printed}"
        );
    }

    // The outer terminal can be resized after the PTY is opened and before the
    // resize watcher's SIGWINCH handler is installed.
    #[test]
    fn resize_watcher_starts_from_the_ptys_own_size() {
        let opened = portable_pty::PtySize {
            rows: 24,
            cols: 80,
            ..portable_pty::PtySize::default()
        };
        let resized = portable_pty::PtySize {
            rows: 30,
            cols: 100,
            ..portable_pty::PtySize::default()
        };
        let pair = portable_pty::native_pty_system()
            .openpty(opened)
            .expect("openpty");

        let synced = super::start_pty_size_sync(&*pair.master, resized);

        assert_eq!(synced, resized);
        assert_eq!(
            pair.master.get_size().expect("PTY size"),
            resized,
            "a resize made during startup never reached the PTY"
        );
    }

    #[test]
    fn session_diagnostics_do_not_panic_on_an_unwritable_stderr() {
        let source = include_str!("pty.rs");
        let runtime_source = source.split("mod tests").next().unwrap_or(source);

        assert!(
            !runtime_source.contains("eprintln!(") && !runtime_source.contains("println!("),
            "print macros panic on EIO after a terminal hangup; use warn()"
        );
    }

    #[test]
    fn raw_mode_signal_handler_does_not_restore_terminal_directly() {
        let source = include_str!("pty.rs");
        let handler_source = source
            .split("extern \"C\" fn restore_raw_mode_for_signal")
            .nth(1)
            .expect("signal handler exists")
            .split("fn terminate_raw_mode_from_signal_state")
            .next()
            .expect("handler ends before restore helper");

        assert!(
            !handler_source.contains("terminate_raw_mode_from_signal_state"),
            "signal handler should delegate restore work out of signal context"
        );
        assert!(
            !handler_source.contains("tcsetattr"),
            "signal handler must not call non-async-signal-safe terminal APIs"
        );
    }

    #[test]
    fn job_control_transition_restores_before_suspend_and_reapplies_after_resume() {
        let events = Mutex::new(Vec::new());
        super::with_terminal_restored_for_job_control(
            || {
                events.lock().unwrap().push("restore");
                Ok(())
            },
            || events.lock().unwrap().push("suspend"),
            || {
                events.lock().unwrap().push("reapply");
                Ok(())
            },
        )
        .expect("job-control transition succeeds");

        assert_eq!(
            events.into_inner().unwrap(),
            ["restore", "suspend", "reapply"]
        );
    }

    #[test]
    fn failed_job_control_restore_does_not_suspend() {
        let suspended = AtomicBool::new(false);
        let reapplied = AtomicBool::new(false);

        let error = super::with_terminal_restored_for_job_control(
            || Err(std::io::Error::other("injected restore failure")),
            || suspended.store(true, Ordering::Release),
            || {
                reapplied.store(true, Ordering::Release);
                Ok(())
            },
        )
        .expect_err("failed restore must abort suspension");

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(!suspended.load(Ordering::Acquire));
        assert!(!reapplied.load(Ordering::Acquire));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_co_ready_sources_always_emit_pipe_bytes_before_continue() {
        for continue_first in [false, true] {
            let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
            super::set_fd_nonblocking(read_fd).expect("nonblocking reader");
            // SAFETY: the byte slice is valid and the descriptor is our pipe writer.
            let written = unsafe { libc::write(write_fd, b"abc".as_ptr().cast(), 3) };
            assert_eq!(written, 3);
            let pipe = kevent_for_test(libc::EVFILT_READ, read_fd as usize, 0, 3);
            let signal = kevent_for_test(libc::EVFILT_SIGNAL, libc::SIGCONT as usize, 0, 4);
            let events = if continue_first {
                [signal, pipe]
            } else {
                [pipe, signal]
            };

            let super::SessionSignalBatch::Items(items) =
                super::macos_signal_batch(&events, read_fd)
            else {
                panic!("co-ready adapter did not produce items");
            };
            assert_eq!(
                items,
                [
                    super::SessionSignalItem::PipeByte(b'a'),
                    super::SessionSignalItem::PipeByte(b'b'),
                    super::SessionSignalItem::PipeByte(b'c'),
                    super::SessionSignalItem::Continue,
                ],
                "returned kevent array order changed policy order"
            );
            super::close_fd(read_fd);
            super::close_fd(write_fd);
        }
    }

    #[test]
    fn end_between_co_ready_items_suppresses_continue() {
        let pending_end = super::PendingEnd::new();
        let shutdown = AtomicBool::new(false);
        let mut source = InjectedSignalSource::new([super::SessionSignalBatch::Items(vec![
            super::SessionSignalItem::PipeByte(libc::SIGUSR1 as u8),
            super::SessionSignalItem::Continue,
        ])]);
        let continues = std::cell::Cell::new(0);
        let ended = Mutex::new(Vec::new());

        super::handle_session_signal_source(
            &mut source,
            &pending_end,
            &shutdown,
            || continues.set(continues.get() + 1),
            || panic!("no stop was requested"),
            |_| pending_end.record(libc::SIGTERM),
            |signal| ended.lock().unwrap().push(signal),
        )
        .expect("End is an orderly watcher outcome");

        assert_eq!(continues.get(), 0);
        assert_eq!(*ended.lock().unwrap(), [libc::SIGTERM]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn continue_runs_after_one_bounded_read_before_residual_pipe_bytes() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        super::set_fd_nonblocking(read_fd).expect("nonblocking reader");
        let bytes = [libc::SIGUSR1 as u8; 65];
        // SAFETY: `bytes` is valid and the descriptor is our pipe writer.
        let written = unsafe { libc::write(write_fd, bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(written, bytes.len() as isize);
        let pipe = kevent_for_test(libc::EVFILT_READ, read_fd as usize, 0, 65);
        let signal = kevent_for_test(libc::EVFILT_SIGNAL, libc::SIGCONT as usize, 0, 9);
        let log = std::cell::RefCell::new(Vec::new());
        let mut source = KeventSource {
            waits: VecDeque::from([vec![pipe, signal], vec![pipe]]),
            read_fd,
            log: &log,
        };

        super::handle_session_signal_source(
            &mut source,
            &super::PendingEnd::new(),
            &AtomicBool::new(false),
            || log.borrow_mut().push("continue"),
            || panic!("no stop was requested"),
            |signal| {
                assert_eq!(signal, libc::SIGUSR1);
                log.borrow_mut().push("message");
            },
            |_| panic!("no end was recorded"),
        )
        .expect("the stop byte ends the loop");

        // The first read takes 64 bytes; the Continue runs before the next
        // wait reads the residual byte.
        let mut expected = vec!["wait"];
        expected.extend(["message"; 64]);
        expected.extend(["continue", "wait", "message", "wait"]);
        assert_eq!(log.into_inner(), expected);
        super::close_fd(read_fd);
        super::close_fd(write_fd);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ev_eof_with_an_open_writer_and_no_bytes_is_not_the_end() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        super::set_fd_nonblocking(read_fd).expect("nonblocking reader");
        let event = kevent_for_test(libc::EVFILT_READ, read_fd as usize, libc::EV_EOF, 0);
        let batch = super::macos_signal_batch(&[event], read_fd);
        assert!(
            matches!(&batch, super::SessionSignalBatch::Items(items) if items.is_empty()),
            "{batch:?}"
        );
        super::close_fd(read_fd);
        super::close_fd(write_fd);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ev_eof_is_advisory_until_the_signal_pipe_reads_zero() {
        // A command another test thread starts while this pipe is open can
        // hold a copy of its write end: until its exec, or for its whole
        // life when it starts between `pipe()` and the close-on-exec flag in
        // `pipe_fds`. That pipe then never reads zero here, so its end cannot
        // be checked, and the check runs again on a new pipe.
        for _ in 0..5 {
            let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
            super::set_fd_nonblocking(read_fd).expect("nonblocking reader");
            let bytes = [libc::SIGUSR2 as u8; 129];
            // SAFETY: `bytes` is valid and the descriptor is our pipe writer.
            let written = unsafe { libc::write(write_fd, bytes.as_ptr().cast(), bytes.len()) };
            assert_eq!(written, bytes.len() as isize);
            super::close_fd(write_fd);
            let event = kevent_for_test(
                libc::EVFILT_READ,
                read_fd as usize,
                libc::EV_EOF,
                bytes.len() as isize,
            );

            let lengths: Vec<_> = (0..3)
                .map(|_| match super::macos_signal_batch(&[event], read_fd) {
                    super::SessionSignalBatch::Items(items) => items.len(),
                    other => panic!("EV_EOF dropped unread bytes: {other:?}"),
                })
                .collect();
            assert_eq!(lengths, [64, 64, 1]);
            // Every byte is read, so this read takes none: it returns zero
            // when no write end is left anywhere, and would block while
            // another process still holds one.
            let mut byte = [0_u8; 1];
            // SAFETY: `byte` is valid for writes of its length and `read_fd`
            // is our open, nonblocking pipe reader.
            let read = unsafe { libc::read(read_fd, byte.as_mut_ptr().cast(), byte.len()) };
            let held_elsewhere =
                read < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN);
            assert!(read == 0 || held_elsewhere, "unexpected read {read}");
            if held_elsewhere {
                super::close_fd(read_fd);
                continue;
            }
            let last = super::macos_signal_batch(&[event], read_fd);
            assert!(
                matches!(last, super::SessionSignalBatch::PipeEnd),
                "{last:?}"
            );
            super::close_fd(read_fd);
            return;
        }
        panic!("another process held the write end of every pipe");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn positive_coalesced_sigcont_count_yields_one_continue() {
        let event = kevent_for_test(libc::EVFILT_SIGNAL, libc::SIGCONT as usize, 0, 17);
        let log = std::cell::RefCell::new(Vec::new());
        let mut source = KeventSource {
            waits: VecDeque::from([vec![event]]),
            read_fd: -1,
            log: &log,
        };

        super::handle_session_signal_source(
            &mut source,
            &super::PendingEnd::new(),
            &AtomicBool::new(false),
            || log.borrow_mut().push("continue"),
            || panic!("no stop was requested"),
            |_| panic!("no message was sent"),
            |_| panic!("no end was recorded"),
        )
        .expect("the stop byte ends the loop");

        assert_eq!(log.into_inner(), ["wait", "continue", "wait"]);
    }

    /// The real kqueue source: 65 message bytes, the stop byte and a SIGCONT
    /// are pending before its first wait. A probe, since the SIGCONT goes to
    /// the whole process.
    #[cfg(target_os = "macos")]
    #[test]
    fn kqueue_source_continue_probe() {
        if probe_state("kqueue_source_continue_probe").is_none() {
            return;
        }
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        let mut bytes = vec![libc::SIGUSR1 as u8; 65];
        bytes.push(super::RAW_SIGNAL_STOP_BYTE);
        // SAFETY: `bytes` is valid for its length and the descriptor is our
        // pipe writer.
        let written = unsafe { libc::write(write_fd, bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(written, bytes.len() as isize);
        let mut source = super::KqueueSessionSignalSource::new(read_fd).expect("kqueue source");
        // SAFETY: the target is this probe process, where SIGCONT only
        // continues a running process.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGCONT);
        }
        let log = std::cell::RefCell::new(Vec::new());
        super::handle_session_signal_source(
            &mut source,
            &super::PendingEnd::new(),
            &AtomicBool::new(false),
            || log.borrow_mut().push("continue"),
            || panic!("no stop was requested"),
            |signal| {
                assert_eq!(signal, libc::SIGUSR1);
                log.borrow_mut().push("message");
            },
            |_| panic!("no end was recorded"),
        )
        .expect("the stop byte ends the loop");
        let log = log.into_inner();
        println!(
            "continue_at={:?} actions={}",
            log.iter().position(|action| *action == "continue"),
            log.len()
        );
        // The source closes the read end when it is dropped.
        drop(source);
        super::close_fd(write_fd);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn kqueue_source_acts_on_a_continue_before_residual_pipe_bytes() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "kqueue_source_continue_probe",
            "pending",
            Duration::from_secs(10),
        );
        assert!(!timed_out && status.success(), "{status:?} {printed}");
        assert!(
            printed.contains("continue_at=Some(64) actions=66"),
            "{printed}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn malformed_kqueue_events_are_watcher_failures() {
        for event in [
            kevent_for_test(
                libc::EVFILT_SIGNAL,
                libc::SIGCONT as usize,
                libc::EV_ERROR,
                libc::EINVAL as isize,
            ),
            kevent_for_test(libc::EVFILT_SIGNAL, libc::SIGCONT as usize, 0, 0),
            kevent_for_test(libc::EVFILT_SIGNAL, libc::SIGTERM as usize, 0, 1),
            kevent_for_test(libc::EVFILT_READ, 123_456, 0, 1),
        ] {
            assert!(matches!(
                super::macos_signal_batch(&[event], -1),
                super::SessionSignalBatch::Failure(_)
            ));
        }
    }

    #[test]
    fn zero_read_is_a_failure_only_while_the_session_is_active() {
        let pending_end = super::PendingEnd::new();
        let active = AtomicBool::new(false);
        let mut active_source = InjectedSignalSource::new([super::SessionSignalBatch::PipeEnd]);
        let error = super::handle_session_signal_source(
            &mut active_source,
            &pending_end,
            &active,
            || {},
            || Ok(()),
            |_| {},
            |_| {},
        )
        .expect_err("active EOF must fail the watcher");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);

        let shutdown = AtomicBool::new(true);
        let mut stopping_source = InjectedSignalSource::new([super::SessionSignalBatch::PipeEnd]);
        super::handle_session_signal_source(
            &mut stopping_source,
            &pending_end,
            &shutdown,
            || {},
            || Ok(()),
            |_| {},
            |_| {},
        )
        .expect("EOF after shutdown is normal");
    }

    #[test]
    fn full_pipe_shutdown_uses_the_flag_and_ignores_queued_stop_work() {
        struct HeldSource {
            entered: Arc<AtomicBool>,
            released: Arc<AtomicBool>,
        }
        impl super::SessionSignalSource for HeldSource {
            fn wait(&mut self) -> super::SessionSignalBatch {
                self.entered.store(true, Ordering::SeqCst);
                while !self.released.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                super::SessionSignalBatch::Items(vec![super::SessionSignalItem::PipeByte(
                    libc::SIGTSTP as u8,
                )])
            }

            fn read_fd(&self) -> RawFd {
                -1
            }
        }

        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        super::set_fd_nonblocking(write_fd).expect("nonblocking writer");
        let byte = [libc::SIGTSTP as u8];
        // SAFETY: `byte` is valid and `write_fd` is our nonblocking pipe writer.
        while unsafe { libc::write(write_fd, byte.as_ptr().cast(), 1) } == 1 {}
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EAGAIN)
        );

        let shutdown = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|scope| {
            let thread_shutdown = Arc::clone(&shutdown);
            let thread_entered = Arc::clone(&entered);
            let thread_released = Arc::clone(&released);
            let thread_stops = Arc::clone(&stops);
            let watcher = scope.spawn(move || {
                let mut source = HeldSource {
                    entered: thread_entered,
                    released: thread_released,
                };
                super::handle_session_signal_source(
                    &mut source,
                    &super::PendingEnd::new(),
                    &thread_shutdown,
                    || {},
                    || {
                        thread_stops.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    |_| {},
                    |_| {},
                )
            });
            let until = Instant::now() + Duration::from_secs(1);
            while !entered.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::yield_now();
            }
            assert!(entered.load(Ordering::SeqCst), "source did not enter wait");
            shutdown.store(true, Ordering::SeqCst);
            super::write_shutdown_wake(write_fd).expect("EAGAIN means the pipe is readable");
            released.store(true, Ordering::SeqCst);
            watcher.join().unwrap().expect("shutdown is orderly");
        });
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        super::close_fd(read_fd);
        super::close_fd(write_fd);
    }

    #[test]
    fn full_pipe_production_shutdown_probe() {
        if probe_state("full_pipe_production_shutdown_probe").is_none() {
            return;
        }
        // A group of its own, as a job has: in the group of a session's
        // leader, where a runner without job control starts the tests, a
        // queued stop that ran would be discarded and not show.
        // SAFETY: setpgid has no memory-safety preconditions; the probe
        // moves only itself.
        assert_eq!(unsafe { libc::setpgid(0, 0) }, 0, "own process group");
        super::SIGNAL_SOURCE_WAIT_PAUSE_ENTERED.store(false, Ordering::SeqCst);
        super::SIGNAL_SOURCE_WAIT_PAUSE_RELEASED.store(false, Ordering::SeqCst);
        super::SIGNAL_SOURCE_WAIT_PAUSE_ARMED.store(true, Ordering::SeqCst);
        let mut watcher = super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        )
        .expect("watcher");
        assert!(
            holds_within(Duration::from_secs(2), || {
                super::SIGNAL_SOURCE_WAIT_PAUSE_ENTERED.load(Ordering::SeqCst)
            }),
            "source did not enter its wait"
        );
        let byte = [libc::SIGTSTP as u8];
        let mut filled = 0;
        loop {
            // SAFETY: `byte` is valid and the watcher owns this nonblocking writer.
            let written = unsafe { libc::write(watcher.write_fd, byte.as_ptr().cast(), 1) };
            if written == 1 {
                filled += 1;
                continue;
            }
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EAGAIN)
            );
            break;
        }
        let releaser = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            super::SIGNAL_SOURCE_WAIT_PAUSE_RELEASED.store(true, Ordering::SeqCst);
        });
        let error = watcher.stop();
        releaser.join().expect("releaser");
        println!("filled={filled} stopped=true error={error:?}");
    }

    #[test]
    fn full_pipe_production_stop_is_bounded_and_suppresses_queued_stop() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "full_pipe_production_shutdown_probe",
            "full pipe",
            Duration::from_secs(3),
        );
        assert!(!timed_out && status.success(), "{status:?} {printed}");
        assert!(
            printed.contains("stopped=true error=None"),
            "production stop did not join cleanly: {printed}"
        );
    }

    #[test]
    fn shutdown_wake_epipe_probe() {
        let Some(state) = probe_state("shutdown_wake_epipe_probe") else {
            return;
        };
        let mut watcher = super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        )
        .expect("watcher");
        if state == "failure" {
            watcher
                .failure
                .begin(std::io::Error::other("stored watcher failure"));
        } else if state == "end" {
            *super::forward_child_lock() = super::ReapState::Reaped(0);
        }

        watcher.shutdown.store(true, Ordering::SeqCst);
        super::write_shutdown_wake(watcher.write_fd).expect("wake source after shutdown");
        assert!(
            holds_within(Duration::from_secs(2), || {
                watcher
                    .thread
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished)
            }),
            "watcher source did not finish before stop"
        );
        if state == "end" {
            super::PENDING_END.record(libc::SIGTERM);
        } else if state == "panic" {
            // The reader is closed now. Put a thread that panicked outside
            // the watcher's own catch in the place of the finished one.
            let finished = watcher.thread.take().expect("watcher thread");
            finished.join().expect("source finished without a panic");
            let panicked = std::thread::spawn(|| panic!("injected watcher panic"));
            assert!(
                holds_within(Duration::from_secs(2), || panicked.is_finished()),
                "injected panic did not finish"
            );
            watcher.thread = Some(panicked);
        }

        let error = watcher.stop();
        println!(
            "state={state} error={error:?} outcome={:?}",
            super::published_end_outcome()
        );
    }

    #[test]
    fn shutdown_wake_epipe_after_normal_source_exit_is_success() {
        let printed = run_probe("shutdown_wake_epipe_probe", "normal");
        assert!(printed.contains("state=normal error=None"), "{printed}");
    }

    #[test]
    fn shutdown_wake_epipe_preserves_a_stored_watcher_failure() {
        let printed = run_probe("shutdown_wake_epipe_probe", "failure");
        assert!(
            printed.contains("stored watcher failure") && !printed.contains("Broken pipe"),
            "{printed}"
        );
    }

    #[test]
    fn shutdown_wake_epipe_reports_a_watcher_panic_as_a_panic() {
        let printed = run_probe("shutdown_wake_epipe_probe", "panic");
        assert!(
            printed.contains("signal watcher stopped unexpectedly (panic)")
                && !printed.contains("Broken pipe"),
            "{printed}"
        );
    }

    #[test]
    fn shutdown_wake_epipe_still_lets_a_recorded_end_decide() {
        let printed = run_probe("shutdown_wake_epipe_probe", "end");
        assert!(
            printed.contains("state=end error=None")
                && printed.contains("signal: 15")
                && printed.contains("leader_status: Some(0)")
                && printed.contains("NormalEnd"),
            "{printed}"
        );
    }

    #[test]
    fn watcher_source_failure_keeps_first_error_and_restore_context() {
        let terminal = super::RawModeState {
            stdin_fd: -1,
            // SAFETY: termios is a plain C struct; the invalid descriptor
            // makes the restore fail before these values are applied.
            original: unsafe { std::mem::zeroed() },
            // SAFETY: as above.
            raw: unsafe { std::mem::zeroed() },
            fatal_restore: false,
            fatal_snapshot_id: 0,
            snapshot_stale: false,
        };
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Active(terminal)));
        let failure = Arc::new(super::WatcherFailureState::new());
        let shutdown = AtomicBool::new(false);
        let source = InjectedSignalSource::new([super::SessionSignalBatch::Failure(
            std::io::Error::other("injected source failure"),
        )]);

        super::run_session_signal_watcher(source, &shutdown, &raw_mode, true, &failure);

        let error = failure.error().expect("watcher error");
        let message = error.to_string();
        assert!(message.contains("injected source failure"), "{message}");
        assert!(
            message.contains("terminal restoration also failed"),
            "{message}"
        );
        assert!(matches!(
            *raw_mode.lock().unwrap(),
            super::RawModeLifecycle::Terminating(Some(_))
        ));
        failure.begin(std::io::Error::other("later failure"));
        assert!(
            failure
                .error()
                .expect("first error remains")
                .to_string()
                .contains("injected source failure")
        );
        failure.mark_complete();
    }

    #[test]
    fn watcher_failure_before_registration_probe() {
        if probe_state("watcher_failure_before_registration_probe").is_none() {
            return;
        }
        super::SIGNAL_SOURCE_WAIT_FAILURE.store(true, Ordering::SeqCst);
        let mut session = super::TerminalSession::start(false, true).expect("session starts");
        assert!(
            holds_within(Duration::from_secs(2), || session.watcher_failed()),
            "watcher did not publish the injected wait failure"
        );
        let spawned = std::cell::Cell::new(false);
        let error = session
            .check_before_spawn()
            .map(|()| spawned.set(true))
            .expect_err("failure must prevent spawn");
        println!(
            "spawned={} joined={} nonzero={} original={}",
            spawned.get(),
            session.signal_watcher.is_none(),
            error.exit_code() != 0,
            error.to_string().contains("injected source wait failure")
        );
    }

    #[test]
    fn watcher_failure_before_registration_prevents_spawn_joins_and_is_nonzero() {
        let printed = run_probe(
            "watcher_failure_before_registration_probe",
            "injected wait failure",
        );
        assert!(
            printed.contains("spawned=false joined=true nonzero=true original=true"),
            "{printed}"
        );
    }

    #[test]
    fn watcher_panic_uses_the_same_failure_path() {
        struct PanickingSource;
        impl super::SessionSignalSource for PanickingSource {
            fn wait(&mut self) -> super::SessionSignalBatch {
                panic!("injected watcher panic");
            }

            fn read_fd(&self) -> RawFd {
                -1
            }
        }

        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let failure = Arc::new(super::WatcherFailureState::new());
        super::run_session_signal_watcher(
            PanickingSource,
            &AtomicBool::new(false),
            &raw_mode,
            true,
            &failure,
        );
        assert!(
            failure
                .error()
                .expect("panic error")
                .to_string()
                .contains("panic")
        );
        failure.mark_complete();
    }

    #[test]
    fn watcher_failure_deadline_probe() {
        if probe_state("watcher_failure_deadline_probe").is_none() {
            return;
        }
        super::WATCHER_FAILURE_LIMIT_MS.store(50, Ordering::SeqCst);
        super::STALL_BEFORE_WATCHER_FAILURE_RESTORE.store(true, Ordering::SeqCst);
        super::SIGNAL_SOURCE_WAIT_FAILURE.store(true, Ordering::SeqCst);
        let _watcher = super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        )
        .expect("watcher");
        std::thread::sleep(Duration::from_secs(5));
        std::process::exit(9);
    }

    #[test]
    fn watcher_failure_last_resort_exits_one_at_its_deadline() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "watcher_failure_deadline_probe",
            "force deadline",
            Duration::from_secs(2),
        );
        assert!(!timed_out, "watchdog did not end the probe: {printed}");
        assert_eq!(status.code(), Some(1), "{status:?} {printed}");
    }

    #[test]
    fn watcher_failure_after_child_registration_probe() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        if probe_state("watcher_failure_after_child_registration_probe").is_none() {
            return;
        }
        let terminal_pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("terminal pty");
        let terminal_name = terminal_pair.master.tty_name().expect("terminal name");
        let terminal = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(terminal_name)
            .expect("open terminal");
        // Give the probe a foreground controlling terminal so the production
        // ownership check performs, rather than skips, cooked restoration.
        // SAFETY: this isolated probe has no controlling terminal of its own;
        // the descriptor names the slave PTY it just opened.
        unsafe {
            assert!(
                libc::setsid() >= 0,
                "setsid: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::ioctl(terminal.as_raw_fd(), libc::TIOCSCTTY as _, 0),
                0,
                "TIOCSCTTY: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::tcsetpgrp(terminal.as_raw_fd(), libc::getpgrp()),
                0,
                "tcsetpgrp: {}",
                std::io::Error::last_os_error()
            );
        }
        let terminal_state =
            super::raw_mode_state_for(terminal.as_raw_fd(), false).expect("raw state");
        super::set_terminal_attrs_retrying_eintr(terminal.as_raw_fd(), &terminal_state.raw)
            .expect("enter raw mode");
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Active(terminal_state)));
        let mut watcher =
            super::SessionSignalWatcher::start(Arc::clone(&raw_mode), true).expect("watcher");

        let (mut child, child_pty) =
            spawn_command("sh", &["-c", "trap '' HUP; echo ready; sleep 30"]);
        let child_pid = child.process_id().expect("child pid") as libc::pid_t;
        super::set_forward_child_pid(child_pid);

        let mut child_output = child_pty
            .master
            .try_clone_reader()
            .expect("child PTY reader");
        let (ready_sender, ready_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut buffer = [0; 64];
            loop {
                match child_output.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        output.extend_from_slice(&buffer[..read]);
                        if output
                            .windows(b"ready".len())
                            .any(|window| window == b"ready")
                        {
                            let _ = ready_sender.send(true);
                            return;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = ready_sender.send(false);
        });
        // If readiness times out, the reader may remain blocked until this
        // isolated probe process exits.
        assert!(
            matches!(
                ready_receiver.recv_timeout(Duration::from_secs(2)),
                Ok(true)
            ),
            "child did not report readiness within 2 seconds of installing its hangup trap"
        );

        let closable = super::RAW_MODE_SIGNAL_PIPE.disarm();
        assert!(closable, "no signal handler was in flight");
        super::close_fd(watcher.write_fd);
        watcher.write_fd = -1;
        assert!(
            holds_within(Duration::from_secs(2), || watcher.failed()),
            "watcher did not report active EOF"
        );
        // `failed` turns true a moment before the error is stored. The
        // product's cleanup falls back there and takes the stored error from
        // `stop`; this probe waits for it.
        assert!(
            holds_within(Duration::from_secs(2), || watcher.failure_error().is_some()),
            "watcher stored no error"
        );
        let observed = watcher.failure_error().expect("watcher error");
        super::cleanup_child_on_err::<(), _>(Err(observed), &mut child)
            .expect_err("failure remains an error");
        let joined = watcher.stop().expect("watcher stop returned no error");
        let restored = super::terminal_attrs(terminal.as_raw_fd()).expect("terminal attrs");
        let cooked = restored.c_lflag & (libc::ICANON | libc::ECHO)
            == terminal_state.original.c_lflag & (libc::ICANON | libc::ECHO);
        // On Linux runners the group was still signalable immediately after
        // cleanup and gone at the next check.
        let child_gone = holds_within(Duration::from_secs(2), || {
            !super::process_group_exists(child_pid)
        });
        println!("error={joined} cooked={cooked} child_gone={child_gone} joined=true");
        // This probe is the session leader of that terminal. Closing the
        // master here would hang the terminal up and end the probe by SIGHUP
        // before it can exit 0 (seen on Linux), so keep it open to the end.
        std::mem::forget(terminal_pair);
    }

    #[test]
    fn watcher_failure_after_registration_restores_cleans_joins_and_returns_cause() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "watcher_failure_after_child_registration_probe",
            "active EOF",
            Duration::from_secs(14),
        );
        assert!(!timed_out && status.success(), "{status:?} {printed}");
        assert!(
            printed.contains("signal pipe ended during an active session")
                && printed.contains("cooked=true child_gone=true joined=true"),
            "{printed}"
        );
    }

    /// The pid a command wrote to `marker`, once its line is complete.
    fn pid_in(marker: &std::path::Path) -> Option<libc::pid_t> {
        let text = std::fs::read_to_string(marker).ok()?;
        text.strip_suffix('\n')?.parse().ok()
    }

    /// Fails the watcher of a real `run_session` after the command is
    /// spawned and before the session checks the watcher once the command is
    /// registered. A helper holds the forward-child lock, so registration
    /// waits. Once the command has trapped HUP and written its pid, the helper
    /// releases the paused source wait, which then fails; the watcher stores
    /// its error and then restores the terminal, and only then does the
    /// helper let registration go on. The input worker's start is armed to
    /// fail: the session starts it after that check, so it stays armed only
    /// when the session stopped there. After registration the session's
    /// cleanup and the watcher's own wake of the main loop both end the
    /// command under the forward-child lock, whichever takes it first: the
    /// cleanup kills it two seconds after its hangup, the wake 100 ms after
    /// its own. Either way the session reaps it.
    #[test]
    fn watcher_failure_in_session_after_child_registration_probe() {
        if probe_state("watcher_failure_in_session_after_child_registration_probe").is_none() {
            return;
        }
        let (outer_pty, terminal, original) = setup_thread_failure_terminal();
        let scratch = tempfile::tempdir().expect("probe scratch directory");
        let marker = scratch.path().join("command-pid");
        let config = scratch.path().join("config.yml");
        std::fs::write(&config, "rules: []\n").expect("empty config");
        let is_raw = || {
            nix::sys::termios::tcgetattr(&terminal)
                .is_ok_and(|attrs| !attrs.local_flags.contains(LocalFlags::ICANON))
        };
        super::SIGNAL_SOURCE_WAIT_PAUSE_ENTERED.store(false, Ordering::SeqCst);
        super::SIGNAL_SOURCE_WAIT_PAUSE_RELEASED.store(false, Ordering::SeqCst);
        super::SIGNAL_SOURCE_WAIT_PAUSE_ARMED.store(true, Ordering::SeqCst);
        super::SIGNAL_SOURCE_WAIT_FAILURE.store(true, Ordering::SeqCst);
        super::fail_thread_start(super::ThreadStart::InputWorker);
        let command: Vec<std::ffi::OsString> = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "trap '' HUP; echo $$ > \"$1\"; exec /bin/sleep {THREAD_FAILURE_COMMAND_SECONDS}"
            )
            .into(),
            "sh".into(),
            marker.clone().into_os_string(),
        ];

        let (result, (spawned, raw_before, cooked_at_release)) = std::thread::scope(|scope| {
            let (locked_sender, locked_receiver) = mpsc::channel();
            let (marker, is_raw) = (&marker, &is_raw);
            let helper = scope.spawn(move || {
                let registration = super::forward_child_lock();
                let _ = locked_sender.send(());
                // Shorter than the paused wait's own five-second limit.
                let spawned = holds_within(Duration::from_secs(4), || pid_in(marker).is_some());
                let raw_before = is_raw();
                super::SIGNAL_SOURCE_WAIT_PAUSE_RELEASED.store(true, Ordering::SeqCst);
                let cooked = holds_within(Duration::from_secs(2), || !is_raw());
                drop(registration);
                (spawned, raw_before, cooked)
            });
            locked_receiver.recv().expect("the helper holds the lock");
            let result = super::run_session(
                super::Options {
                    no_auto_detect: true,
                    config: Some(config),
                    ..super::Options::default()
                },
                command,
                true,
            );
            (result, helper.join().expect("helper"))
        });
        let error = match result {
            Err(error) => error.to_string(),
            Ok(_) => "none".to_owned(),
        };
        let session_went_on = super::THREAD_START_FAILURE.with(std::cell::Cell::get)
            != Some(super::ThreadStart::InputWorker);
        let restored = nix::sys::termios::tcgetattr(&terminal).expect("restored terminal attrs");
        let terminal_restored = same_terminal_mode(&original, &restored);
        let (group_gone, reaped) = pid_in(&marker).map_or((false, false), |pid| {
            let group_gone =
                holds_within(Duration::from_secs(2), || !super::process_group_exists(pid));
            let mut status = 0;
            // SAFETY: `status` is valid for output and `pid` is the command
            // this probe's session spawned. WNOHANG cannot block.
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            let reaped = waited == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
            if waited == 0 {
                // A cleanup that failed left the command running; end it so
                // this probe leaves no process behind.
                // SAFETY: the command is this probe's unreaped child, so its
                // process-group id has not been reused.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                    libc::waitpid(pid, &mut status, 0);
                }
            }
            (group_gone, reaped)
        });
        println!(
            "error={error} spawned={spawned} raw_before={raw_before} cooked_at_release={cooked_at_release} session_went_on={session_went_on} terminal_restored={terminal_restored} group_gone={group_gone} reaped={reaped} unarmed={}",
            super::RAW_MODE_SIGNAL_PIPE.write_fd.load(Ordering::SeqCst) == -1
        );
        // Closing the master would hang up this isolated probe's controlling
        // terminal before the test harness can report success.
        std::mem::forget(outer_pty);
    }

    #[test]
    fn watcher_failure_after_registration_in_a_session_cleans_up_before_it_goes_on() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "watcher_failure_in_session_after_child_registration_probe",
            "injected wait failure after the spawn",
            Duration::from_secs(14),
        );
        assert!(!timed_out && status.success(), "{status:?} {printed}");
        assert!(
            printed.contains("injected source wait failure")
                && printed.contains(
                    "spawned=true raw_before=true cooked_at_release=true session_went_on=false terminal_restored=true group_gone=true reaped=true unarmed=true"
                ),
            "{printed}"
        );
    }

    extern "C" fn prior_thread_failure_signal(_signal: libc::c_int) {}

    fn signal_action(signal: libc::c_int) -> usize {
        // SAFETY: sigaction fills the plain C struct for this query-only call.
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        // SAFETY: a null new action queries only; `action` is valid for output.
        let result = unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) };
        assert_eq!(result, 0);
        action.sa_sigaction
    }

    fn setup_thread_failure_terminal() -> (
        portable_pty::PtyPair,
        std::fs::File,
        nix::sys::termios::Termios,
    ) {
        use std::os::fd::AsRawFd;

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("outer terminal PTY");
        let terminal = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pair.master.tty_name().expect("outer terminal name"))
            .expect("open outer terminal");
        // The parent runner keeps this probe in the parent's process group, so it cannot already
        // be a group leader and setsid can reliably detach it. The descriptor is the slave of the
        // PTY it just opened, and dup2 targets its own stdin.
        // SAFETY: this isolated probe has no controlling terminal.
        unsafe {
            assert!(
                libc::setsid() >= 0,
                "setsid: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::ioctl(terminal.as_raw_fd(), libc::TIOCSCTTY as _, 0),
                0,
                "TIOCSCTTY: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::tcsetpgrp(terminal.as_raw_fd(), libc::getpgrp()),
                0,
                "tcsetpgrp: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(libc::dup2(terminal.as_raw_fd(), libc::STDIN_FILENO), 0);
        }
        let original = nix::sys::termios::tcgetattr(&terminal).expect("outer terminal attrs");
        (pair, terminal, original)
    }

    fn thread_failure_command(script: &str) -> Vec<std::ffi::OsString> {
        ["/bin/sh", "-c", script]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect()
    }

    const THREAD_FAILURE_COMMAND_SECONDS: u64 = 8;
    // A failed product cleanup must be observable before the command ends itself.
    const _: () = assert!(THREAD_FAILURE_COMMAND_SECONDS > super::END_LIMIT.as_secs());

    fn thread_start_error(
        result: Result<super::SessionEnd, crate::cli::CliError>,
    ) -> std::io::Error {
        match result {
            Err(crate::cli::CliError::Io(error)) => error,
            Err(other) => panic!("thread start returned the wrong error: {other}"),
            Ok(_) => panic!("thread start failure returned success"),
        }
    }

    fn failed_thread_child_is_gone_and_reaped() -> (libc::pid_t, bool, bool) {
        let pid = super::FAILED_THREAD_CHILD_PID.load(Ordering::SeqCst);
        assert!(pid > 0, "the failed start did not record a child pid");
        let group_gone = !super::process_group_exists(pid);
        let mut status = 0;
        // SAFETY: `status` is valid for output and `pid` is the exact wrapped child recorded by
        // the test seam. WNOHANG cannot block if a regression left it alive.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        let reaped =
            waited == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
        (pid, group_gone, reaped)
    }

    fn assert_thread_start_probe_within(
        probe: &str,
        state: &str,
        limit: Duration,
        check: impl FnOnce(&std::process::ExitStatus, &str) -> Result<(), String>,
    ) {
        use std::io::Read;
        use std::os::unix::process::CommandExt;

        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        // A probe that gets as far as live reload must not register in the
        // caller's runtime directory.
        let runtime = tempfile::tempdir().expect("probe runtime directory");
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "--exact",
                &format!("{module}::{probe}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{probe}:{state}"))
            .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Keep the probe in the parent's group until its own setsid call. Its pid therefore
        // cannot already be the process-group id, even if the outer runner leads a group.
        // SAFETY: getpgrp has no preconditions and only queries the calling process.
        let parent_process_group = unsafe { libc::getpgrp() };
        command.process_group(parent_process_group);
        let mut child = command.spawn().expect("run the thread-start probe");
        let until = Instant::now() + limit;
        let mut timed_out = false;
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll the thread-start probe") {
                break status;
            }
            if Instant::now() >= until {
                timed_out = true;
                let _ = child.kill();
                break child.wait().expect("reap the timed-out thread-start probe");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let probe_ended = Instant::now();
        let mut printed = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut printed);
        }
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut printed);
        }

        let failure = if timed_out {
            Some(format!("timed out after {limit:?}"))
        } else {
            check(&status, &printed).err()
        };
        if let Some(failure) = failure {
            // The commands end by themselves. This best-effort wait lets a leftover command end
            // before failure is reported; a pre-sleep stall or external stop can outlive it.
            std::thread::sleep(
                (probe_ended + Duration::from_secs(THREAD_FAILURE_COMMAND_SECONDS + 1))
                    .saturating_duration_since(Instant::now()),
            );
            panic!(
                "thread-start probe {probe} for {state} failed: {failure}; status={status:?} timed_out={timed_out} output={printed}"
            );
        }
    }

    fn setup_fds_are_closed(fds: &[std::sync::atomic::AtomicI32]) -> bool {
        fds.iter().all(|stored| {
            let fd = stored.load(Ordering::SeqCst);
            if fd < 0 {
                return false;
            }
            // SAFETY: F_GETFD on an integer descriptor has no memory-safety preconditions.
            (unsafe { libc::fcntl(fd, libc::F_GETFD) }) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EBADF)
        })
    }

    #[test]
    fn signal_watcher_thread_start_failure_probe() {
        if probe_state("signal_watcher_thread_start_failure_probe").is_none() {
            return;
        }
        probe_signals_at_default();
        let prior: extern "C" fn(libc::c_int) = prior_thread_failure_signal;
        // SAFETY: `prior` is an extern C signal handler that returns without touching state.
        unsafe {
            libc::signal(libc::SIGUSR1, prior as libc::sighandler_t);
        }
        let before = signal_action(libc::SIGUSR1);
        super::fail_thread_start(super::ThreadStart::SessionSignalWatcher);
        let error = match super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        ) {
            Ok(_) => panic!("signal watcher start unexpectedly succeeded"),
            Err(error) => error,
        };
        // This probe checks one handler, the raw-mode pipe slot, and the pipe's two descriptors.
        eprintln!(
            "would_block={} sigusr1_restored={} pipe_unarmed={} two_descriptors_closed={}",
            error.kind() == std::io::ErrorKind::WouldBlock,
            signal_action(libc::SIGUSR1) == before,
            super::RAW_MODE_SIGNAL_PIPE.write_fd.load(Ordering::SeqCst) == -1,
            setup_fds_are_closed(&super::SIGNAL_THREAD_SETUP_FDS),
        );
    }

    #[test]
    fn signal_watcher_failed_start_restores_one_handler_and_pipe_resources() {
        assert_thread_start_probe_within(
            "signal_watcher_thread_start_failure_probe",
            "fail signal watcher start",
            Duration::from_secs(10),
            |status, printed| {
                if !status.success() {
                    return Err(format!("probe status was {status:?}"));
                }
                if !printed.contains(
                    "would_block=true sigusr1_restored=true pipe_unarmed=true two_descriptors_closed=true",
                ) {
                    return Err("one-handler or pipe-resource assertion was false".to_owned());
                }
                Ok(())
            },
        );
    }

    #[test]
    fn input_worker_thread_start_failure_probe() {
        if probe_state("input_worker_thread_start_failure_probe").is_none() {
            return;
        }
        let (outer_pty, terminal, original) = setup_thread_failure_terminal();
        let config = tempfile::NamedTempFile::new().expect("config file");
        super::fail_thread_start(super::ThreadStart::InputWorker);
        let error = thread_start_error(super::run_session(
            super::Options {
                no_auto_detect: true,
                config: Some(config.path().to_path_buf()),
                ..super::Options::default()
            },
            thread_failure_command(&format!("exec /bin/sleep {THREAD_FAILURE_COMMAND_SECONDS}")),
            true,
        ));
        let restored = nix::sys::termios::tcgetattr(&terminal).expect("restored terminal attrs");
        let terminal_restored = same_terminal_mode(&original, &restored);
        let (pid, group_gone, reaped) = failed_thread_child_is_gone_and_reaped();
        eprintln!(
            "pid={pid} would_block={} group_gone={group_gone} reaped={reaped} terminal_restored={terminal_restored}",
            error.kind() == std::io::ErrorKind::WouldBlock,
        );
        // Closing the master would hang up this isolated probe's controlling terminal before the
        // test harness can report success.
        std::mem::forget(outer_pty);
    }

    #[test]
    fn input_worker_failed_start_cleans_child_and_restores_terminal() {
        assert_thread_start_probe_within(
            "input_worker_thread_start_failure_probe",
            "fail input worker start",
            Duration::from_secs(12),
            |status, printed| {
                if !status.success() {
                    return Err(format!("probe status was {status:?}"));
                }
                if !printed
                    .contains("would_block=true group_gone=true reaped=true terminal_restored=true")
                {
                    return Err("child or terminal assertion was false".to_owned());
                }
                Ok(())
            },
        );
    }

    #[test]
    fn resize_watcher_thread_start_failure_probe() {
        if probe_state("resize_watcher_thread_start_failure_probe").is_none() {
            return;
        }
        let (outer_pty, terminal, original) = setup_thread_failure_terminal();
        let prior: extern "C" fn(libc::c_int) = prior_thread_failure_signal;
        // SAFETY: `prior` is an extern C signal handler that returns without touching state.
        unsafe {
            libc::signal(libc::SIGWINCH, prior as libc::sighandler_t);
        }
        let before = signal_action(libc::SIGWINCH);
        let config = tempfile::NamedTempFile::new().expect("config file");
        super::fail_thread_start(super::ThreadStart::ResizeWatcher);
        let error = thread_start_error(super::run_session(
            super::Options {
                no_auto_detect: true,
                config: Some(config.path().to_path_buf()),
                ..super::Options::default()
            },
            thread_failure_command(&format!("exec /bin/sleep {THREAD_FAILURE_COMMAND_SECONDS}")),
            true,
        ));
        let restored = nix::sys::termios::tcgetattr(&terminal).expect("restored terminal attrs");
        let terminal_restored = same_terminal_mode(&original, &restored);
        let (_pid, group_gone, reaped) = failed_thread_child_is_gone_and_reaped();
        eprintln!(
            "would_block={} group_gone={group_gone} reaped={reaped} terminal_restored={terminal_restored} sigwinch_restored={} unarmed={} descriptors_closed={}",
            error.kind() == std::io::ErrorKind::WouldBlock,
            signal_action(libc::SIGWINCH) == before,
            super::RESIZE_SIGNAL_PIPE.write_fd.load(Ordering::SeqCst) == -1,
            setup_fds_are_closed(&super::RESIZE_THREAD_SETUP_FDS),
        );
        // Closing the master would hang up this isolated probe's controlling terminal before the
        // test harness can report success.
        std::mem::forget(outer_pty);
    }

    #[test]
    fn resize_watcher_failed_start_cleans_child_signal_and_pipe_state() {
        assert_thread_start_probe_within(
            "resize_watcher_thread_start_failure_probe",
            "fail resize watcher start",
            Duration::from_secs(12),
            |status, printed| {
                if !status.success() {
                    return Err(format!("probe status was {status:?}"));
                }
                if !printed.contains(
                    "would_block=true group_gone=true reaped=true terminal_restored=true sigwinch_restored=true unarmed=true descriptors_closed=true",
                ) {
                    return Err("child, terminal, signal, or pipe assertion was false".to_owned());
                }
                Ok(())
            },
        );
    }

    #[test]
    fn stream_error_drain_thread_start_failure_probe() {
        use std::os::fd::{AsRawFd, FromRawFd};

        if probe_state("stream_error_drain_thread_start_failure_probe").is_none() {
            return;
        }
        // Preserve the test harness output, then make product stdout a pipe with no reader.
        // SAFETY: dup has no pointer preconditions and returns a new descriptor on success.
        let saved_stdout = unsafe { libc::dup(1) };
        assert!(saved_stdout >= 0, "dup stdout");
        // SAFETY: the successful dup returned a new descriptor owned only by this probe.
        let saved_stdout = unsafe { std::os::fd::OwnedFd::from_raw_fd(saved_stdout) };
        super::set_fd_cloexec(saved_stdout.as_raw_fd()).expect("close-on-exec saved stdout");
        let (read_fd, write_fd) = super::pipe_fds().expect("closed stdout pipe");
        super::close_fd(read_fd);
        // SAFETY: write_fd is live and dup2 targets this probe's stdout.
        assert_eq!(unsafe { libc::dup2(write_fd, libc::STDOUT_FILENO) }, 1);
        super::close_fd(write_fd);

        let config = tempfile::NamedTempFile::new().expect("config file");
        super::fail_thread_start(super::ThreadStart::StreamErrorDrain);
        let result = super::run_session(
            super::Options {
                no_auto_detect: true,
                config: Some(config.path().to_path_buf()),
                ..super::Options::default()
            },
            thread_failure_command(&format!(
                "trap '' HUP; printf 'x\\n'; exec /bin/sleep {THREAD_FAILURE_COMMAND_SECONDS}"
            )),
            true,
        );
        // Restore stdout before the test harness reports the probe result.
        // SAFETY: saved_stdout is the live duplicate made above.
        let restored_stdout = unsafe { libc::dup2(saved_stdout.as_raw_fd(), libc::STDOUT_FILENO) };
        assert_eq!(restored_stdout, 1);
        let error = thread_start_error(result);
        let (_pid, group_gone, reaped) = failed_thread_child_is_gone_and_reaped();
        // This unit-level probe checks the returned BrokenPipe; CLI exit mapping is outside its
        // scope.
        eprintln!(
            "group_gone={group_gone} reaped={reaped} error={:?}",
            error.kind(),
        );
    }

    #[test]
    fn stream_error_drain_failed_start_keeps_broken_pipe_and_cleans_child() {
        assert_thread_start_probe_within(
            "stream_error_drain_thread_start_failure_probe",
            "fail stream error drain start",
            Duration::from_secs(12),
            |status, printed| {
                if !status.success() {
                    return Err(format!("probe status was {status:?}"));
                }
                if !printed.contains("group_gone=true reaped=true error=BrokenPipe") {
                    return Err("BrokenPipe or child-reap assertion was false".to_owned());
                }
                if printed.contains("prismtty:")
                    || printed.contains("Resource temporarily unavailable")
                    || printed.contains("failed to spawn thread")
                {
                    return Err("ignored drain-start failure produced a diagnostic".to_owned());
                }
                Ok(())
            },
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn signal_source_setup_rollback_probe() {
        let Some(state) = probe_state("signal_source_setup_rollback_probe") else {
            return;
        };
        let step: u8 = state.parse().expect("setup step");
        probe_signals_at_default();
        let before = [libc::SIGTSTP, libc::SIGCONT].map(signal_action_for_test);
        super::SIGNAL_SOURCE_SETUP_FAILURE.store(step, Ordering::SeqCst);

        let result = super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        );
        super::SIGNAL_SOURCE_SETUP_FAILURE.store(0, Ordering::SeqCst);
        let after = [libc::SIGTSTP, libc::SIGCONT].map(signal_action_for_test);
        let descriptors_closed = super::SIGNAL_SOURCE_SETUP_FDS.iter().all(|stored| {
            let fd = stored.load(Ordering::SeqCst);
            if fd < 0 {
                return true;
            }
            // SAFETY: F_GETFD on an integer descriptor has no memory-safety preconditions.
            (unsafe { libc::fcntl(fd, libc::F_GETFD) }) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EBADF)
        });
        println!(
            "failed={} closed={descriptors_closed} unarmed={} actions_unchanged={}",
            result.is_err(),
            super::RAW_MODE_SIGNAL_PIPE.write_fd.load(Ordering::SeqCst) == -1,
            before == after
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_signal_source_setup_failures_roll_back_everything() {
        for step in 1..=4 {
            let printed = run_probe("signal_source_setup_rollback_probe", &step.to_string());
            assert!(
                printed.contains("failed=true closed=true unarmed=true actions_unchanged=true"),
                "step {step}: {printed}"
            );
        }
        let printed = run_probe("signal_handler_setup_rollback_probe", "fail after SIGTSTP");
        assert!(
            printed.contains("failed=true closed=true unarmed=true actions_unchanged=true"),
            "handler rollback: {printed}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn signal_handler_setup_rollback_probe() {
        if probe_state("signal_handler_setup_rollback_probe").is_none() {
            return;
        }
        probe_signals_at_default();
        let signals: Vec<_> = super::TERMINATING_SIGNALS
            .into_iter()
            .chain(super::JOB_CONTROL_SIGNALS)
            .chain([libc::SIGCONT])
            .collect();
        let before: Vec<_> = signals
            .iter()
            .map(|signal| signal_action_for_test(*signal))
            .collect();
        super::SIGNAL_HANDLER_SETUP_FAILURE.store(libc::SIGTTIN, Ordering::SeqCst);
        let result = super::SessionSignalWatcher::start(
            Arc::new(Mutex::new(super::RawModeLifecycle::Inactive)),
            true,
        );
        super::SIGNAL_HANDLER_SETUP_FAILURE.store(0, Ordering::SeqCst);
        let after: Vec<_> = signals
            .iter()
            .map(|signal| signal_action_for_test(*signal))
            .collect();
        let descriptors_closed = super::SIGNAL_SOURCE_SETUP_FDS.iter().all(|stored| {
            let fd = stored.load(Ordering::SeqCst);
            if fd < 0 {
                return true;
            }
            // SAFETY: F_GETFD on an integer descriptor has no memory-safety preconditions.
            (unsafe { libc::fcntl(fd, libc::F_GETFD) }) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EBADF)
        });
        println!(
            "failed={} closed={descriptors_closed} unarmed={} actions_unchanged={}",
            result.is_err(),
            super::RAW_MODE_SIGNAL_PIPE.write_fd.load(Ordering::SeqCst) == -1,
            before == after
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_signal_kqueue_is_close_on_exec() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        let source = super::KqueueSessionSignalSource::new(read_fd).expect("kqueue source");
        // SAFETY: F_GETFD reads flags from the live descriptor owned by source.
        let flags = unsafe { libc::fcntl(source.queue_fd, libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        drop(source);
        super::close_fd(write_fd);
    }

    #[cfg(target_os = "macos")]
    fn signal_action_for_test(signal: libc::c_int) -> usize {
        // SAFETY: sigaction fills the plain C struct for a query-only call.
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        // SAFETY: null new action queries only; `action` is valid for output.
        let result = unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) };
        assert_eq!(result, 0);
        action.sa_sigaction
    }

    // A background read of the terminal raises SIGTTIN again every time it
    // restarts, so a burst of stop requests is queued before the wrapper
    // stops. One stop satisfies them all, as SIGCONT discards pending stops.
    #[test]
    fn stop_requests_queued_before_a_resume_are_coalesced() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        for _ in 0..200 {
            super::write_signal_byte(write_fd, libc::SIGTTIN as u8);
        }
        super::write_signal_byte(write_fd, super::RAW_SIGNAL_STOP_BYTE);
        let state = Mutex::new(super::RawModeLifecycle::Inactive);
        let mut stops = 0;

        super::handle_session_signals_with(
            read_fd,
            &super::PendingEnd::new(),
            &state,
            || {
                stops += 1;
                Ok(())
            },
            |_| panic!("no message was sent"),
            |_| panic!("no ending signal was sent"),
        );

        assert_eq!(stops, 1, "stale stop requests stopped the wrapper again");
        super::close_fd(write_fd);
    }

    // The self-pipe only wakes the watcher, and a burst of messages can fill
    // it so that the byte of a later ending signal is lost. The ending signal
    // is recorded beside the pipe, and it is taken before any queued message.
    #[test]
    fn an_ending_signal_outranks_queued_messages_and_a_full_signal_pipe() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        super::set_fd_nonblocking(write_fd).expect("nonblocking write end");
        let message = [libc::SIGUSR1 as u8];
        let mut queued = 0;
        // SAFETY: `message` is valid for reads of one byte and `write_fd` is our pipe end.
        while unsafe { libc::write(write_fd, message.as_ptr().cast(), 1) } == 1 {
            queued += 1;
        }
        let pending_end = super::PendingEnd::new();
        pending_end.record(libc::SIGTERM);
        // The handler's byte for the ending signal cannot be written now.
        super::write_signal_byte(write_fd, libc::SIGTERM as u8);
        let state = Mutex::new(super::RawModeLifecycle::Inactive);
        let mut forwarded = 0;
        let mut ended = Vec::new();

        super::handle_session_signals_with(
            read_fd,
            &pending_end,
            &state,
            || panic!("no job-control signal was sent"),
            |_| forwarded += 1,
            |signal| ended.push(signal),
        );

        assert!(queued > 0, "the pipe took no message byte");
        assert_eq!(ended, [libc::SIGTERM]);
        assert_eq!(forwarded, 0, "messages were forwarded before the end");
        super::close_fd(write_fd);
    }

    // An ending signal that arrives while messages are queued is taken before
    // the rest of them.
    #[test]
    fn an_ending_signal_is_taken_before_the_messages_still_queued() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        for _ in 0..32 {
            super::write_signal_byte(write_fd, libc::SIGUSR1 as u8);
        }
        let pending_end = super::PendingEnd::new();
        let state = Mutex::new(super::RawModeLifecycle::Inactive);
        let mut forwarded = 0;
        let mut ended = Vec::new();

        super::handle_session_signals_with(
            read_fd,
            &pending_end,
            &state,
            || panic!("no job-control signal was sent"),
            |_| {
                forwarded += 1;
                // SIGTERM arrives while the first message is passed on.
                if forwarded == 1 {
                    pending_end.record(libc::SIGTERM);
                }
            },
            |signal| ended.push(signal),
        );

        assert_eq!(ended, [libc::SIGTERM]);
        assert_eq!(
            forwarded, 1,
            "queued messages were passed on before the end"
        );
        super::close_fd(write_fd);
    }

    // A byte of an ending signal that nothing recorded still ends the session,
    // after the messages queued before it.
    #[test]
    fn an_ending_signal_byte_alone_ends_the_session_after_earlier_messages() {
        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        for byte in [libc::SIGUSR1, libc::SIGUSR2, libc::SIGHUP, libc::SIGUSR1] {
            super::write_signal_byte(write_fd, byte as u8);
        }
        let state = Mutex::new(super::RawModeLifecycle::Inactive);
        let mut forwarded = Vec::new();
        let mut ended = Vec::new();

        super::handle_session_signals_with(
            read_fd,
            &super::PendingEnd::new(),
            &state,
            || panic!("no job-control signal was sent"),
            |signal| forwarded.push(signal),
            |signal| ended.push(signal),
        );

        assert_eq!(forwarded, [libc::SIGUSR1, libc::SIGUSR2]);
        assert_eq!(ended, [libc::SIGHUP]);
        super::close_fd(write_fd);
    }

    // Two threads can race to take the same End: the watcher at the top of
    // its loop and the stopping thread after joining it. Only one wins, and
    // a watcher that finds the End taken stops without acting on it.
    #[test]
    fn a_recorded_end_is_taken_by_one_thread_only() {
        let pending_end = super::PendingEnd::new();
        assert_eq!(pending_end.take(), None);
        pending_end.record(libc::SIGTERM);
        let start = std::sync::Barrier::new(4);
        let taken: Vec<_> = std::thread::scope(|scope| {
            let takers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        pending_end.take()
                    })
                })
                .collect();
            takers
                .into_iter()
                .filter_map(|taker| taker.join().ok().flatten())
                .collect()
        });
        assert_eq!(taken, [libc::SIGTERM]);
        assert_eq!(pending_end.get(), Some(libc::SIGTERM));

        let (read_fd, write_fd) = super::pipe_fds().expect("signal pipe");
        super::write_signal_byte(write_fd, libc::SIGUSR1 as u8);
        let state = Mutex::new(super::RawModeLifecycle::Inactive);
        let mut forwarded = 0;
        super::handle_session_signals_with(
            read_fd,
            &pending_end,
            &state,
            || panic!("no job-control signal was sent"),
            |_| forwarded += 1,
            |_| panic!("an End another thread took was taken again"),
        );
        assert_eq!(forwarded, 0);
        super::close_fd(write_fd);
    }

    #[test]
    fn the_first_ending_signal_recorded_wins() {
        let pending_end = super::PendingEnd::new();
        assert_eq!(pending_end.get(), None);
        pending_end.record(libc::SIGTERM);
        pending_end.record(libc::SIGHUP);
        assert_eq!(pending_end.get(), Some(libc::SIGTERM));
    }

    #[test]
    fn messages_are_sigusr1_and_sigusr2_and_every_other_caught_signal_ends_the_session() {
        for signal in super::TERMINATING_SIGNALS {
            let message = signal == libc::SIGUSR1 || signal == libc::SIGUSR2;
            assert_eq!(super::is_message_signal(signal), message, "signal {signal}");
            assert_eq!(super::is_end_signal(signal), !message, "signal {signal}");
        }
        for signal in [libc::SIGCONT, libc::SIGTSTP, libc::SIGWINCH, libc::SIGKILL] {
            assert!(!super::is_end_signal(signal), "signal {signal}");
            assert!(!super::is_message_signal(signal), "signal {signal}");
        }
    }

    // When no late hangup was sent, the raw wait status decides: an ordinary
    // exit, whatever its code, leaves the end to the main thread as long as
    // the watchdog bounds it. A signal death, or no status at all, does not.
    #[test]
    fn the_command_exited_by_itself_only_with_an_ordinary_exit_status() {
        use super::EndOwner::{NormalEnd, Watcher};

        let exited = |code: libc::c_int| code << 8;
        assert_eq!(super::end_owner(Some(exited(0)), true), NormalEnd);
        assert_eq!(super::end_owner(Some(exited(7)), true), NormalEnd);
        assert_eq!(super::end_owner(Some(exited(137)), true), NormalEnd);
        assert_eq!(super::end_owner(Some(exited(7)), false), Watcher);
        assert_eq!(super::end_owner(Some(libc::SIGTERM), true), Watcher);
        assert_eq!(super::end_owner(Some(libc::SIGKILL), true), Watcher);
        assert_eq!(super::end_owner(None, true), Watcher);
        assert!(libc::WIFEXITED(exited(7)) && libc::WEXITSTATUS(exited(7)) == 7);
    }

    /// An outcome as the watcher publishes it for a command that exited 0.
    fn ended_with_exit_0() -> super::ReapState {
        super::ReapState::Ended(super::EndOutcome {
            signal: libc::SIGTERM,
            leader_status: Some(0),
            deadline: Instant::now() + super::END_LIMIT,
            owner: super::EndOwner::NormalEnd,
        })
    }

    /// Spawns `program` with `args` in a session of its own, as the wrapper
    /// spawns its command, and returns it with its PTY, which the caller
    /// keeps open: closing it would hang the command up.
    fn spawn_command(
        program: &str,
        args: &[&str],
    ) -> (
        Box<dyn portable_pty::Child + Send + Sync>,
        portable_pty::PtyPair,
    ) {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let mut builder = portable_pty::CommandBuilder::new(program);
        builder.args(args);
        builder.cwd("/");
        let child =
            super::spawn_with_pty_slave(&builder, &*pair.master, false, &[]).expect("spawn");
        (child, pair)
    }

    /// Holds teardown just after its original grace, then makes the leader
    /// exit 7 and releases teardown only once that exit is waitable. A live
    /// same-group peer keeps a late group HUP successful; if the peer ended
    /// by itself first, it left a marker and the result does not count.
    #[test]
    fn ordinary_exit_after_grace_poll_probe() {
        if probe_state("ordinary_exit_after_grace_poll_probe").is_none() {
            return;
        }
        let scratch = tempfile::tempdir().expect("probe scratch directory");
        let ready = scratch.path().join("ready");
        let expired = scratch.path().join("expired");
        let script = "trap '' TERM HUP; trap 'exit 7' USR1; \
                      (trap '' TERM HUP USR1; sleep 6; printf expired > \"$2\") & \
                      printf ready > \"$1\"; while :; do sleep 0.1; done";
        let (child, _pty) = spawn_command(
            "sh",
            &[
                "-c",
                script,
                "sh",
                ready.to_str().expect("UTF-8 probe path"),
                expired.to_str().expect("UTF-8 probe path"),
            ],
        );
        let pid = child.process_id().expect("probe child pid") as libc::pid_t;
        assert!(
            holds_within(Duration::from_secs(2), || ready.is_file()),
            "probe child did not become ready"
        );

        super::CHILD_EXIT_GRACE_PAUSE
            .entered
            .store(false, Ordering::SeqCst);
        super::CHILD_EXIT_GRACE_PAUSE
            .released
            .store(false, Ordering::SeqCst);
        super::CHILD_EXIT_GRACE_PAUSE
            .armed
            .store(true, Ordering::SeqCst);
        let teardown = std::thread::spawn(move || {
            super::terminate_and_reap_process_group(
                pid,
                libc::SIGTERM,
                Instant::now() + super::END_LIMIT,
            )
        });
        let entered = holds_within(Duration::from_secs(3), || {
            super::CHILD_EXIT_GRACE_PAUSE.entered.load(Ordering::SeqCst)
        });
        if entered {
            // SAFETY: kill has no memory-safety preconditions; this is the live leader the probe
            // spawned and has not reaped.
            unsafe {
                libc::kill(pid, libc::SIGUSR1);
            }
        }
        let waitable = entered
            && holds_within(Duration::from_secs(2), || {
                super::child_exit_is_waitable(pid).unwrap_or(false)
            });
        super::CHILD_EXIT_GRACE_PAUSE
            .released
            .store(true, Ordering::SeqCst);
        let group_end = teardown.join().expect("teardown thread");
        let ordinary_7 = group_end
            .leader_status
            .is_some_and(|status| libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 7);
        let peer_outlived_teardown = !expired.exists();
        println!(
            "entered={entered} waitable={waitable} peer_outlived_teardown={peer_outlived_teardown} \
             ordinary_7={ordinary_7} hangup_sent={}",
            group_end.hangup_sent
        );
    }

    // The leader cannot exit until the test-only post-grace pause is entered,
    // and teardown is released only after WNOWAIT observes its exit 7. The
    // final check must therefore preserve that ordinary exit without a late
    // HUP; no wall-clock boundary decides this result. The peer must still
    // be there at the end: without it a late group HUP would fail and the
    // result would be the same with the final check missing.
    #[test]
    fn an_ordinary_exit_after_the_last_grace_poll_keeps_its_code() {
        let printed = run_probe("ordinary_exit_after_grace_poll_probe", "exit 7");
        assert!(
            printed.contains(
                "entered=true waitable=true peer_outlived_teardown=true ordinary_7=true \
                 hangup_sent=false"
            ),
            "{printed}"
        );
    }

    /// Publishes the watcher's end while a live decoy is registered, then runs
    /// the failure cleanup of a stream error, and prints whether the decoy
    /// was signalled.
    #[test]
    fn cleanup_after_end_probe() {
        if probe_state("cleanup_after_end_probe").is_none() {
            return;
        }
        let (mut child, _pty) = spawn_command("sleep", &["60"]);
        let pid = child.process_id().expect("decoy pid") as libc::pid_t;
        super::set_forward_child_pid(pid);
        {
            let mut reap_state = super::forward_child_lock();
            super::FORWARD_CHILD_PID.store(0, Ordering::SeqCst);
            *reap_state = ended_with_exit_0();
        }
        super::terminate_and_reap_registered_child(&mut child);
        std::thread::sleep(Duration::from_millis(300));
        // Alive means neither waitable nor reaped.
        // SAFETY: siginfo_t is a plain C struct; all-zero bytes are a valid value that waitid
        // overwrites.
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        // SAFETY: `info` is valid for the call; WNOWAIT leaves the decoy unreaped.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // SAFETY: waitid returned 0, so `info` is populated.
        let alive = waited == 0 && unsafe { info.si_pid() } == 0;
        println!("decoy-exited={}", !alive);
        // SAFETY: kill has no memory-safety preconditions; `pid` is this probe's own child,
        // not reaped yet.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }

    // After the watcher reaped the command and killed its group, a stream
    // error's cleanup must not signal that group again: its id may belong to
    // other processes by then. The decoy is a live command in that place.
    #[test]
    fn cleanup_after_the_watcher_ended_the_session_signals_nothing() {
        let printed = run_probe("cleanup_after_end_probe", "after the watcher's reap");
        assert!(printed.contains("decoy-exited=false"), "{printed}");
    }

    /// Reaps a finished command the way the watcher does, publishes the
    /// outcome, and prints what the main thread's reap makes of it.
    #[test]
    fn reap_after_end_probe() {
        if probe_state("reap_after_end_probe").is_none() {
            return;
        }
        let (mut child, _pty) = spawn_command("sh", &["-c", "exit 7"]);
        let pid = child.process_id().expect("command pid") as libc::pid_t;
        super::set_forward_child_pid(pid);
        let mut status = 0;
        {
            let mut reap_state = super::forward_child_lock();
            super::FORWARD_CHILD_PID.store(0, Ordering::SeqCst);
            // SAFETY: `status` is a valid, exclusively borrowed c_int for the call.
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            *reap_state = super::ReapState::Ended(super::EndOutcome {
                signal: libc::SIGTERM,
                leader_status: Some(status),
                deadline: Instant::now() + super::END_LIMIT,
                owner: super::end_owner(Some(status), true),
            });
        }
        match super::reap_child(&mut child) {
            Ok(exit) => println!("code={} status={:?}", exit.code, exit.wait_status),
            Err(error) => println!("error={error}"),
        }
    }

    /// Runs the probe test `probe` alone in a copy of this test binary, for
    /// `state`, and returns how that process ended and what it printed. For a
    /// probe that ends its process itself.
    fn run_ending_probe(probe: &str, state: &str) -> (std::process::ExitStatus, String) {
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!("{module}::{probe}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{probe}:{state}"))
            .output()
            .expect("run the probe");
        let printed = String::from_utf8_lossy(&output.stdout).into_owned();
        fail_on_a_crash(probe, state, output.status, &printed);
        (output.status, printed)
    }

    /// A probe that died by a fault (SIGBUS, SIGSEGV and the like) or dumped
    /// core crashed: that is never an outcome any test looks for, so it
    /// fails the test at once, whatever the test then checks.
    fn fail_on_a_crash(probe: &str, state: &str, status: std::process::ExitStatus, printed: &str) {
        use std::os::unix::process::ExitStatusExt;

        let faults = [
            libc::SIGBUS,
            libc::SIGSEGV,
            libc::SIGILL,
            libc::SIGFPE,
            libc::SIGTRAP,
            libc::SIGABRT,
            libc::SIGSYS,
        ];
        assert!(
            !status.core_dumped()
                && !status
                    .signal()
                    .is_some_and(|signal| faults.contains(&signal)),
            "probe {probe} for {state} crashed (signal {:?}, core dumped {}): {printed}",
            status.signal(),
            status.core_dumped()
        );
    }

    /// Publishes the watcher's outcome for a command that SIGINT killed, the
    /// signal received being INT or TERM, and then runs the limit's end at
    /// the deadline: as when the watcher, delayed after its reap, has not yet
    /// ended the process itself. With `LOCKED_INT` the watcher is delayed
    /// while it still holds the reap lock, for longer than the limit would
    /// ever wait for it.
    #[test]
    fn end_at_deadline_probe() {
        let Some(state) = probe_state("end_at_deadline_probe") else {
            return;
        };
        let signal = if state == "TERM" {
            libc::SIGTERM
        } else {
            libc::SIGINT
        };
        let outcome = super::EndOutcome {
            signal,
            leader_status: Some(libc::SIGINT),
            deadline: Instant::now(),
            owner: super::EndOwner::Watcher,
        };
        let mut reap_state = super::forward_child_lock();
        super::publish_end_outcome(&mut reap_state, outcome);
        if state == "LOCKED_INT" {
            let limit = std::thread::spawn(move || super::end_at_deadline(signal, true));
            std::thread::sleep(Duration::from_millis(1500));
            drop(reap_state);
            let _ = limit.join();
        } else {
            drop(reap_state);
            super::end_at_deadline(signal, true);
        }
        println!("the limit did not end the process");
    }

    #[test]
    fn the_status_published_for_the_limit_reads_back_as_written() {
        assert_eq!(super::published_leader_status_from(0), None);
        for status in [
            None,
            Some(0),
            Some(libc::SIGINT),
            Some(7 << 8),
            Some(137 << 8),
        ] {
            let encoded = super::encode_published_status(status);
            assert_eq!(super::published_leader_status_from(encoded), Some(status));
        }
    }

    /// Starts the signal watcher as a session does, publishes that the main
    /// thread reaped the command (`exit 0`, or `killed` by SIGKILL), and stops
    /// the watcher while the handler runs for a SIGTERM at its shutdown wake:
    /// after the watcher's last check, as one can arrive while the session
    /// stops. Prints the outcome published then, and whether SIGUSR1 and
    /// SIGUSR2 are caught by prismtty's handler.
    #[test]
    fn end_at_stop_probe() {
        let Some(state) = probe_state("end_at_stop_probe") else {
            return;
        };
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let mut watcher =
            super::SessionSignalWatcher::start(Arc::clone(&raw_mode), true).expect("watcher");
        let status = if state == "killed" { libc::SIGKILL } else { 0 };
        *super::forward_child_lock() = super::ReapState::Reaped(status);
        super::END_TO_RECORD_AT_STOP.store(libc::SIGTERM, Ordering::SeqCst);
        watcher.stop();
        println!(
            "outcome={:?} caught={}",
            super::published_end_outcome(),
            messages_caught()
        );
    }

    // An ending signal that a handler records while the session stops, after
    // the watcher's last check, is still taken: its command was reaped, so
    // the command's status decides as for any end. A command that exited 0
    // gives 0 through the normal end; one that was killed gives 128 plus the
    // signal received.
    #[test]
    fn an_ending_signal_recorded_while_the_session_stops_is_taken() {
        use std::os::unix::process::ExitStatusExt;

        let printed = run_probe("end_at_stop_probe", "exit 0");
        assert!(
            printed.contains("signal: 15")
                && printed.contains("leader_status: Some(0)")
                && printed.contains("NormalEnd")
                && printed.contains("caught=true"),
            "{printed}"
        );
        let (status, printed) = run_ending_probe("end_at_stop_probe", "killed");
        assert_eq!(
            (status.signal(), status.code()),
            (None, Some(128 + libc::SIGTERM)),
            "{printed}"
        );
    }

    static PRIOR_USR1_RAN: AtomicBool = AtomicBool::new(false);

    extern "C" fn prior_usr1(_: libc::c_int) {
        PRIOR_USR1_RAN.store(true, Ordering::SeqCst);
    }

    /// Gives SIGUSR1 an action of its own, as a caller can, starts the signal
    /// watcher, lets it take SIGTERM and holds that End at the entry of its
    /// path, before anything is published, and meanwhile stops the session
    /// from another thread. Prints whether a SIGUSR1 sent then ran the prior
    /// action and whether the End was published yet, then lets the End go on,
    /// which ends the process.
    #[test]
    fn stop_during_end_probe() {
        if probe_state("stop_during_end_probe").is_none() {
            return;
        }
        let prior: extern "C" fn(libc::c_int) = prior_usr1;
        // SIGTERM at its default and unblocked, whatever the runner left, so
        // that the watcher catches it; the watcher thread inherits this
        // thread's mask.
        // SAFETY: the handler is an `extern "C" fn(c_int)` that only stores to an atomic; the set
        // is a stack-local sigset_t initialized before use. Only this probe runs in this process.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGUSR1, prior as libc::sighandler_t);
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let watcher = super::SessionSignalWatcher::start(raw_mode, true).expect("watcher");
        super::END_ENTRY_PAUSE.armed.store(true, Ordering::SeqCst);
        // SAFETY: kill has no memory-safety preconditions; the target is this probe's own process.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGTERM);
        }
        let until = Instant::now() + Duration::from_secs(5);
        while !super::END_ENTRY_PAUSE.entered.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        let entered = super::END_ENTRY_PAUSE.entered.load(Ordering::SeqCst);
        let stopper = std::thread::spawn(move || {
            let mut watcher = watcher;
            watcher.stop();
        });
        // Time for stop to give the signals back, or keep them, and then
        // wait for the watcher.
        std::thread::sleep(Duration::from_millis(300));
        // SAFETY: kill has no memory-safety preconditions; the target is this probe's own process.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGUSR1);
        }
        std::thread::sleep(Duration::from_millis(100));
        println!(
            "entered={entered} prior_ran={} unpublished={}",
            PRIOR_USR1_RAN.load(Ordering::SeqCst),
            super::published_end_outcome().is_none()
        );
        super::END_ENTRY_PAUSE
            .released
            .store(true, Ordering::SeqCst);
        let _ = stopper.join();
        println!("the End did not end the process");
    }

    // While an End is in progress (taken, not yet published), stopping the
    // session keeps the signals from their earlier actions: a SIGUSR1 with a
    // default action could otherwise kill PrismTTY before its pid file is
    // removed and its status returned. The End then ends the process with
    // 128 plus SIGTERM.
    #[test]
    fn signals_stay_caught_while_an_end_is_in_progress() {
        use std::os::unix::process::ExitStatusExt;

        let (status, printed) = run_ending_probe("stop_during_end_probe", "TERM");
        assert!(
            printed.contains("entered=true prior_ran=false unpublished=true"),
            "{printed}"
        );
        assert_eq!(
            (status.signal(), status.code()),
            (None, Some(128 + libc::SIGTERM)),
            "{printed}"
        );
    }

    /// As `run_ending_probe`, but the probe is killed if it has not ended
    /// within `limit`; the last value says whether it had to be.
    fn run_ending_probe_within(
        probe: &str,
        state: &str,
        limit: Duration,
    ) -> (std::process::ExitStatus, String, bool) {
        use std::io::Read;

        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, path)| path);
        // A probe that gets as far as live reload must not register in the
        // caller's runtime directory.
        let runtime = tempfile::tempdir().expect("probe runtime directory");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!("{module}::{probe}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{probe}:{state}"))
            .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run the probe");
        let until = Instant::now() + limit;
        let mut timed_out = false;
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll the probe") {
                break status;
            }
            if Instant::now() >= until {
                timed_out = true;
                let _ = child.kill();
                break child.wait().expect("reap the probe");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut printed = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut printed);
        }
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut printed);
        }
        fail_on_a_crash(probe, state, status, &printed);
        (status, printed, timed_out)
    }

    /// In a probe: SIGTERM, SIGUSR1 and SIGUSR2 at their default and
    /// unblocked in this thread, whatever the runner left, before the
    /// watcher catches them.
    fn probe_signals_at_default() {
        // SAFETY: plain signal calls on a stack-local signal set; only the probe runs in this
        // process.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            for signal in [libc::SIGTERM, libc::SIGUSR1, libc::SIGUSR2] {
                libc::sigaddset(&mut set, signal);
                libc::signal(signal, libc::SIG_DFL);
            }
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }

    /// Blocks SIGUSR1 and SIGUSR2 in the calling thread, so that a flood
    /// sent to another thread stays there.
    fn block_messages_here() {
        // SAFETY: a stack-local signal set.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::sigaddset(&mut set, libc::SIGUSR2);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
    }

    /// Whether SIGUSR1 and SIGUSR2 are both caught by prismtty's handler.
    fn messages_caught() -> bool {
        let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
            super::restore_raw_mode_for_signal;
        message_actions() == [handler as libc::sighandler_t; 2]
    }

    /// The probes' flood: two threads, each blocking the messages itself,
    /// send SIGUSR1 or SIGUSR2 to one thread alone as fast as they can,
    /// until it is stopped or gives up. Each run of the message handler is
    /// made to last about 200 microseconds, so the flood outruns it whatever
    /// the machine, and a thread it lands on can do nothing else: so every
    /// thread a probe needs is started before the flood. The senders keep
    /// the count of sends up to date.
    #[derive(Clone)]
    struct Flood {
        stop: Arc<AtomicBool>,
        sent: Arc<std::sync::atomic::AtomicU64>,
        /// When the senders give up, in milliseconds after `start`.
        give_up_ms: Arc<std::sync::atomic::AtomicU64>,
        start: Instant,
    }

    impl Flood {
        /// A flood not yet aimed, which gives up ten seconds after it is
        /// made unless told otherwise.
        fn new() -> Self {
            Self {
                stop: Arc::new(AtomicBool::new(false)),
                sent: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                give_up_ms: Arc::new(std::sync::atomic::AtomicU64::new(10_000)),
                start: Instant::now(),
            }
        }

        /// Starts the senders, aimed at the calling thread.
        fn aim_at_this_thread(&self) {
            super::SLOW_MESSAGE_HANDLER.store(true, Ordering::SeqCst);
            // SAFETY: pthread_self has no preconditions.
            let target = unsafe { libc::pthread_self() } as usize;
            for kind in [libc::SIGUSR1, libc::SIGUSR2] {
                let flood = self.clone();
                std::thread::spawn(move || {
                    block_messages_here();
                    while !flood.stop.load(Ordering::Relaxed)
                        && flood.start.elapsed().as_millis()
                            < u128::from(flood.give_up_ms.load(Ordering::Relaxed))
                    {
                        // SAFETY: `target` is the probe's thread, which lives until the process
                        // exits.
                        unsafe {
                            libc::pthread_kill(target as libc::pthread_t, kind);
                        }
                        flood.sent.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        }

        fn sent(&self) -> u64 {
            self.sent.load(Ordering::Relaxed)
        }

        /// Keeps the flood on for `time` from now, unless it is stopped.
        fn go_on_for(&self, time: Duration) {
            let until = (self.start.elapsed() + time).as_millis();
            self.give_up_ms
                .store(u64::try_from(until).unwrap_or(u64::MAX), Ordering::SeqCst);
        }

        fn stop(&self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// The reporter thread of the flood probes: waits for 10,000 sends (five
    /// seconds at most) and then for `settle`, keeps the flood on for eight
    /// more seconds, twice the four-second limit, so that a flood that holds
    /// a thread is still on when the limit ends the process instead of
    /// letting go first, and takes SIGTERM. Returns the count of sends
    /// before SIGTERM. Blocks the messages itself, so the flood never lands
    /// on it.
    fn send_sigterm_into(flood: &Flood, settle: Duration) -> u64 {
        block_messages_here();
        let until = Instant::now() + Duration::from_secs(5);
        while flood.sent() < 10_000 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(settle);
        flood.go_on_for(Duration::from_secs(8));
        let before = flood.sent();
        // SAFETY: raise has no memory-safety preconditions; SIGTERM is caught by the
        // watcher's handler.
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        before
    }

    /// Starts the signal watcher with a command registered that exits 7 on
    /// SIGTERM, floods this thread (see `Flood`), and once 10,000 messages
    /// are sent has another thread, started before the flood, take SIGTERM
    /// (see `send_sigterm_into`). That thread prints how many were sent
    /// before SIGTERM and in the 200 ms after it. This thread does what the
    /// main thread does at a normal end: it waits for the watcher's outcome,
    /// works for 100 ms, and claims the exit with the command's 7, then
    /// waits for that report (five seconds at most) and exits. A thread the
    /// flood still holds in the handler cannot, and the limit ends the
    /// process with 128 plus SIGTERM at four seconds. Its state is a folder
    /// the parent owns, for the command's marker.
    ///
    /// Timing: a runner too slow for 10,000 sends in five seconds fails the
    /// run on its counts. Without the fix, only a stall of the limit's own
    /// thread past the flood's eight seconds after SIGTERM could let the
    /// held thread recover and the run pass.
    #[test]
    fn end_under_flood_probe() {
        let Some(folder) = probe_state("end_under_flood_probe") else {
            return;
        };
        probe_signals_at_default();
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let _watcher = super::SessionSignalWatcher::start(raw_mode, true).expect("watcher");
        let ready_path = std::path::Path::new(&folder).join("ready");
        // Nothing goes to the command's terminal, which nobody reads: on macOS
        // the exit of a session leader waits for its unread output (here the
        // shell's report of its sleep killed by SIGTERM). The loop ends by
        // itself after 200 sleeps of 0.05 s, about ten seconds, more under
        // load; a probe the parent kills can leave it running until then.
        let script = format!(
            "exec > /dev/null 2>&1; trap '' USR1 USR2; trap 'exit 7' TERM; echo > '{}'; \
             i=0; while [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done",
            ready_path.display()
        );
        let (child, _pty) = spawn_command("sh", &["-c", &script]);
        let pid = child.process_id().expect("command pid") as libc::pid_t;
        super::set_forward_child_pid(pid);
        let until = Instant::now() + Duration::from_secs(5);
        while !ready_path.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !ready_path.exists() {
            println!("the command never set its traps");
            std::process::exit(3);
        }

        let flood = Flood::new();
        let reported = Arc::new(AtomicBool::new(false));
        {
            let (flood, reported) = (flood.clone(), Arc::clone(&reported));
            std::thread::spawn(move || {
                let before = send_sigterm_into(&flood, Duration::ZERO);
                std::thread::sleep(Duration::from_millis(200));
                println!(
                    "flood: {before} messages sent before SIGTERM, {} in the 200 ms after",
                    flood.sent() - before
                );
                reported.store(true, Ordering::SeqCst);
            });
        }
        flood.aim_at_this_thread();
        let started = Instant::now();
        let outcome = loop {
            if let Some(outcome) = super::published_end_outcome() {
                break outcome;
            }
            if started.elapsed() > Duration::from_secs(8) {
                println!("no outcome was published");
                std::process::exit(3);
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(2));
        }
        flood.stop();
        if outcome.owner == super::EndOwner::NormalEnd
            && super::claim_exit(super::EXIT_AFTER_NORMAL_END)
        {
            let done = started.elapsed();
            // The exit is claimed, so the limit no longer ends the process.
            holds_within(Duration::from_secs(5), || reported.load(Ordering::SeqCst));
            println!("normal end done {done:?} after the flood began");
            std::process::exit(7);
        }
        println!("outcome {outcome:?}");
        super::wait_for_the_claimed_exit();
    }

    // An End cannot be held up by a flood of messages that outruns their
    // handler on the thread that finishes the session: once the End is
    // recorded they are no longer handled, so the normal end goes on and the
    // command's code is returned, not the limit's 128 plus the signal. The
    // flood must have run on across SIGTERM for the run to say so.
    #[test]
    fn a_flood_of_messages_cannot_hold_up_the_normal_end() {
        use std::os::unix::process::ExitStatusExt;

        let folder = tempfile::tempdir().expect("probe folder");
        let (status, printed, timed_out) = run_ending_probe_within(
            "end_under_flood_probe",
            folder.path().to_str().expect("UTF-8 path"),
            Duration::from_secs(15),
        );
        assert!(!timed_out, "the probe did not end within 15 s: {printed}");
        let counts: Vec<u64> = printed
            .lines()
            .find_map(|line| line.split_once("flood: "))
            .map(|(_, rest)| {
                rest.split_whitespace()
                    .filter_map(|word| word.trim_end_matches(',').parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            counts.len() >= 2 && counts[0] >= 10_000 && counts[1] > 0,
            "the flood did not run on across SIGTERM (sent before, after): {counts:?} {printed}"
        );
        assert_eq!(
            (status.signal(), status.code()),
            (None, Some(7)),
            "the normal end did not finish under the flood: {printed}"
        );
        assert!(printed.contains("normal end done"), "{printed}");
    }

    /// Starts the signal watcher and holds the reap lock on this thread, as
    /// the main thread does while it reaps the command or cleans up after a
    /// failure, while this thread is flooded (see `Flood`). The watcher,
    /// passing a queued message on, waits for that lock. Another thread,
    /// started before the flood, then takes SIGTERM (see `send_sigterm_into`)
    /// and prints, 300 ms later, whether the End was recorded, whether the
    /// watcher could take it, and whether this thread ran again by then while
    /// the flood was still on (`freed`). It then stops the flood and lets
    /// this thread release the lock; with no command registered, the End then
    /// ends the process with 128 plus SIGTERM.
    #[test]
    fn end_recorded_while_the_reap_lock_is_held_probe() {
        if probe_state("end_recorded_while_the_reap_lock_is_held_probe").is_none() {
            return;
        }
        probe_signals_at_default();
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let _watcher = super::SessionSignalWatcher::start(raw_mode, true).expect("watcher");
        let release = Arc::new(AtomicBool::new(false));
        let freed = Arc::new(AtomicBool::new(false));
        let reap_lock = super::forward_child_lock();
        let flood = Flood::new();
        {
            let (flood, release, freed) = (flood.clone(), Arc::clone(&release), Arc::clone(&freed));
            std::thread::spawn(move || {
                // The watcher has bytes to pass on 300 ms after 10,000 sends
                // and waits for the lock. One that has not reached it by then
                // takes the End, and the run fails on `taken` rather than
                // passing.
                send_sigterm_into(&flood, Duration::from_millis(300));
                std::thread::sleep(Duration::from_millis(300));
                println!(
                    "recorded end={:?} taken={} freed={}",
                    super::PENDING_END.get(),
                    super::PENDING_END.taken.load(Ordering::SeqCst),
                    freed.load(Ordering::SeqCst)
                );
                flood.stop();
                release.store(true, Ordering::SeqCst);
            });
        }
        flood.aim_at_this_thread();
        holds_within(Duration::from_secs(8), || {
            if super::PENDING_END.get().is_some() && !flood.stop.load(Ordering::SeqCst) {
                freed.store(true, Ordering::SeqCst);
            }
            release.load(Ordering::SeqCst)
        });
        drop(reap_lock);
        std::thread::sleep(Duration::from_secs(6));
        println!("the End did not end the process");
    }

    // An End recorded while the watcher waits for the reap lock, which the
    // flooded thread holds, already lets go of that thread: it runs again
    // while the flood goes on, before the watcher can take the End.
    #[test]
    fn an_end_recorded_while_the_watcher_waits_for_the_reap_lock_frees_the_flooded_thread() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "end_recorded_while_the_reap_lock_is_held_probe",
            "held",
            Duration::from_secs(20),
        );
        assert!(!timed_out, "the probe did not end within 20 s: {printed}");
        assert!(
            printed.contains("recorded end=Some(15) taken=false"),
            "the watcher took the End while the lock was held, so this run says nothing: \
             {status:?} {printed}"
        );
        assert!(
            printed.contains("freed=true"),
            "the End was recorded and the flood still held the thread: {status:?} {printed}"
        );
    }

    /// Catches SIGTERM, SIGUSR1 and SIGUSR2 with prismtty's handler, as a
    /// session does, gives all three back to their default actions, runs
    /// `catch_signals_again` on them as `stop` does when an End came while
    /// they were being given back, with the messages given back too in state
    /// "given back" and not in state "kept", and prints what each is set to
    /// then.
    #[test]
    fn catch_again_probe() {
        let Some(state) = probe_state("catch_again_probe") else {
            return;
        };
        let handlers: Vec<_> = [libc::SIGTERM, libc::SIGUSR1, libc::SIGUSR2]
            .into_iter()
            .map(|signal| {
                let previous = super::install_session_handler(signal).expect("catch");
                (signal, previous)
            })
            .collect();
        for signal in [libc::SIGTERM, libc::SIGUSR1, libc::SIGUSR2] {
            // SAFETY: plain signal call; only this probe runs in this process.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        super::catch_signals_again(&handlers, state == "given back");
        let state = |signal| {
            // SAFETY: sigaction is a plain C struct that the query fills.
            let mut current = unsafe { std::mem::zeroed::<libc::sigaction>() };
            // SAFETY: a null new action only queries; `current` is valid for the call.
            unsafe {
                libc::sigaction(signal, std::ptr::null(), &mut current);
            }
            if current.sa_sigaction == libc::SIG_IGN {
                "ignored"
            } else if current.sa_sigaction == libc::SIG_DFL {
                "default"
            } else {
                "caught"
            }
        };
        println!(
            "term={} usr1={} usr2={}",
            state(libc::SIGTERM),
            state(libc::SIGUSR1),
            state(libc::SIGUSR2)
        );
    }

    // An End that came while the session gave its signals back puts
    // prismtty's handler back on the ending signals, and on SIGUSR1 and
    // SIGUSR2 only when they were given back too, so that a default action
    // cannot end the process by a message after the End. Their actions are
    // otherwise left alone: an action changed while one is being delivered
    // can crash the process on macOS. Never SIG_IGN.
    #[test]
    fn catching_the_signals_again_catches_the_messages_only_when_given_back() {
        let printed = run_probe("catch_again_probe", "given back");
        assert!(
            printed.contains("term=caught usr1=caught usr2=caught"),
            "{printed}"
        );
        let printed = run_probe("catch_again_probe", "kept");
        assert!(
            printed.contains("term=caught usr1=default usr2=default"),
            "{printed}"
        );
    }

    /// Arms the handler's self-pipe with a descriptor that cannot be
    /// written, and for SIGUSR2, then SIGTERM (which records an End), then
    /// SIGUSR2 again sets errno, runs the handler as the kernel would, with
    /// a zeroed context, and prints errno before and after; then whether the
    /// last run blocked both messages in that context.
    #[test]
    fn handler_errno_probe() {
        use std::os::fd::AsRawFd;

        if probe_state("handler_errno_probe").is_none() {
            return;
        }
        let read_only = std::fs::File::open("/dev/null").expect("open /dev/null");
        super::RAW_MODE_SIGNAL_PIPE.arm(read_only.as_raw_fd());
        // Larger than any ucontext_t, and aligned for one.
        let mut context = [0u64; 512];
        let context = context.as_mut_ptr().cast::<libc::c_void>();
        for (step, signal) in [libc::SIGUSR2, libc::SIGTERM, libc::SIGUSR2]
            .into_iter()
            .enumerate()
        {
            nix::errno::Errno::set_raw(libc::EDOM);
            super::restore_raw_mode_for_signal(signal, std::ptr::null_mut(), context);
            let after = nix::errno::Errno::last_raw();
            println!(
                "step {step} signal {signal}: errno before={} after={after}",
                libc::EDOM
            );
        }
        let _ = super::RAW_MODE_SIGNAL_PIPE.disarm();
        let blocked = super::resumed_mask(context).is_some_and(|mask| {
            // SAFETY: `mask` points into `context`, which lives here.
            unsafe {
                libc::sigismember(mask, libc::SIGUSR1) == 1
                    && libc::sigismember(mask, libc::SIGUSR2) == 1
            }
        });
        println!("messages blocked in the context={blocked}");
    }

    // The signal handler leaves errno as it found it: the code it interrupts
    // may read errno next, and a failed write to the self-pipe would
    // otherwise have changed it. After an End, a message is not written to
    // the pipe, and the handler blocks both messages in the context of the
    // thread it interrupted.
    #[test]
    fn the_signal_handler_leaves_errno_as_it_found_it() {
        let printed = run_probe("handler_errno_probe", "unwritable pipe");
        for (step, signal) in [libc::SIGUSR2, libc::SIGTERM, libc::SIGUSR2]
            .into_iter()
            .enumerate()
        {
            assert!(
                printed.contains(&format!(
                    "step {step} signal {signal}: errno before={0} after={0}",
                    libc::EDOM
                )),
                "{printed}"
            );
        }
        // Where `resumed_mask` knows the context's layout.
        let blocks = cfg!(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        ));
        assert!(
            printed.contains(&format!("messages blocked in the context={blocks}")),
            "{printed}"
        );
    }

    /// Arms the resize handler's self-pipe with a descriptor that cannot be
    /// written, sets errno, runs the SIGWINCH handler as the kernel would,
    /// and prints errno before and after.
    #[test]
    fn resize_handler_errno_probe() {
        use std::os::fd::AsRawFd;

        if probe_state("resize_handler_errno_probe").is_none() {
            return;
        }
        let read_only = std::fs::File::open("/dev/null").expect("open /dev/null");
        super::RESIZE_SIGNAL_PIPE.arm(read_only.as_raw_fd());
        nix::errno::Errno::set_raw(libc::EDOM);
        super::notify_resize_for_signal(libc::SIGWINCH);
        let after = nix::errno::Errno::last_raw();
        let _ = super::RESIZE_SIGNAL_PIPE.disarm();
        println!("errno before={} after={after}", libc::EDOM);
    }

    // The SIGWINCH handler leaves errno as it found it too: a failed write
    // to its self-pipe (full, under a burst of resizes) would otherwise
    // change errno under the code it interrupted.
    #[test]
    fn the_resize_handler_leaves_errno_as_it_found_it() {
        let printed = run_probe("resize_handler_errno_probe", "read-only descriptor");
        assert!(
            printed.contains(&format!("errno before={0} after={0}", libc::EDOM)),
            "{printed}"
        );
    }

    /// The thread that takes the signals `give_back_probe` sends, a parked
    /// one that is neither the watcher nor the one that stops the session.
    static TAKER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static GIVE_BACK_STATE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static GIVE_BACK_DONE: AtomicBool = AtomicBool::new(false);

    fn send_to_taker(signal: libc::c_int) {
        // SAFETY: the taker is parked for the life of the process.
        unsafe {
            libc::pthread_kill(TAKER.load(Ordering::SeqCst) as libc::pthread_t, signal);
        }
    }

    /// Whether `done` held within `limit`.
    fn holds_within(limit: Duration, done: impl Fn() -> bool) -> bool {
        let until = Instant::now() + limit;
        while !done() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        done()
    }

    fn end_recorded() -> bool {
        super::PENDING_END.get().is_some()
    }

    /// The give-back probe's states in which the End comes after the
    /// give-back: SIGUSR1 inherited ignored with SIGUSR2 caught ("mixed"),
    /// both inherited ignored, and SIGUSR1 inherited blocked.
    const LATE_STATES: [&str; 3] = ["mixed", "both ignored", "usr1 blocked"];

    /// The actions SIGUSR1 and SIGUSR2 must have once an End is recorded in
    /// `give_back_probe`: prismtty's handler, or SIG_IGN for one inherited
    /// ignored.
    fn expected_message_actions() -> [usize; 2] {
        let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
            super::restore_raw_mode_for_signal;
        let ours = handler as libc::sighandler_t;
        match GIVE_BACK_STATE.get().map_or("", String::as_str) {
            "mixed" => [libc::SIG_IGN, ours],
            "both ignored" => [libc::SIG_IGN, libc::SIG_IGN],
            _ => [ours, ours],
        }
    }

    /// What `give_back_probe` does at each step of the give-back.
    fn act_at_give_back_step(step: super::GiveBackStep) {
        let state = GIVE_BACK_STATE.get().map_or("", String::as_str);
        let pause = &super::END_HANDLER_PAUSE;
        let limit = Duration::from_secs(5);
        match step {
            super::GiveBackStep::Begin if state == "before" => {
                send_to_taker(libc::SIGTERM);
                holds_within(limit, end_recorded);
            }
            super::GiveBackStep::Begin if state != "none" => {
                send_to_taker(libc::SIGTERM);
                holds_within(limit, || pause.held.load(Ordering::SeqCst));
            }
            super::GiveBackStep::Gated if state.starts_with("waiting") => {
                pause.released.store(true, Ordering::SeqCst);
                holds_within(limit, || {
                    pause.waited.load(Ordering::SeqCst) || end_recorded()
                });
            }
            super::GiveBackStep::Gated if state == "in flight" => {
                pause.released.store(true, Ordering::SeqCst);
                holds_within(limit, end_recorded);
            }
            super::GiveBackStep::GivenBack(signal)
                if super::is_message_signal(signal) && end_recorded() =>
            {
                println!(
                    "signal {signal} given back after the End {:?} was recorded; sending one",
                    super::PENDING_END.get()
                );
                send_to_taker(signal);
                std::thread::sleep(Duration::from_secs(1));
            }
            super::GiveBackStep::Done => {
                if LATE_STATES.contains(&state) {
                    // The End comes now, after the give-back; it is held
                    // again past the gate, before the record.
                    pause.released.store(true, Ordering::SeqCst);
                    let gate_exit = &super::GATE_EXIT_PAUSE;
                    let held = holds_within(limit, || gate_exit.held.load(Ordering::SeqCst));
                    // SAFETY: raise has no memory-safety preconditions.
                    unsafe {
                        libc::raise(libc::SIGUSR1);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    println!(
                        "before the record: held={held} usr1 ignored={} usr1 passed on={}",
                        super::signal_is_ignored(libc::SIGUSR1),
                        super::USR1_PASSED_ON_FOR_TEST.load(Ordering::SeqCst)
                    );
                    gate_exit.released.store(true, Ordering::SeqCst);
                }
                if state == "waiting, held at the record" {
                    let record = &super::RECORD_PAUSE;
                    holds_within(limit, || record.held.load(Ordering::SeqCst));
                    println!(
                        "held just after the record={} with the messages caught={}",
                        record.held.load(Ordering::SeqCst),
                        messages_caught()
                    );
                    record.released.store(true, Ordering::SeqCst);
                }
                if state != "none" {
                    pause.released.store(true, Ordering::SeqCst);
                    holds_within(limit, end_recorded);
                    // Before `stop` catches anything again.
                    send_to_taker(libc::SIGUSR1);
                    std::thread::sleep(Duration::from_millis(100));
                    println!("a SIGUSR1 right after the record did not end the process");
                }
                GIVE_BACK_DONE.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
    }

    /// Starts the signal watcher as a session does, with no command
    /// registered, holds the End it takes at the entry of its path, and stops
    /// the session on another thread. A third thread takes an End (SIGTERM)
    /// after `stop`'s first check and before the first signal is given back.
    /// Its handler goes on at once in state "before"; in state "waiting" it
    /// is held before the gate and let go once the give-back passed the gate;
    /// state "waiting, held at the record" also holds it just after it
    /// records the End, prints whether the messages are caught then, and
    /// lets it go; in state "in flight" it is held just past the gate and let
    /// go once the give-back is done, or, should the give-back pass the gate
    /// all the same, then. In states "mixed" (SIGUSR1 inherited ignored),
    /// "both ignored" and "usr1 blocked" (SIGUSR1 inherited blocked in every
    /// thread), it is held before the gate until the give-back is done and
    /// again past the gate, where a SIGUSR1 is raised and what it met is
    /// printed. In state "none", no End comes. A message given back after
    /// an End was recorded is printed, and one is sent, which kills the probe
    /// at its default action; so is one sent right after the record, at the
    /// end of the give-back, before `stop` catches anything again. A thread
    /// samples the actions of SIGUSR1 and SIGUSR2 without a pause once the
    /// End is recorded. After the give-back, prints the End recorded, whether
    /// both are caught by prismtty's handler and whether the sampler saw any
    /// other action after the record, sends a SIGUSR1 and says so if the
    /// probe is still there, then lets the End go on, which ends the process
    /// with 128 plus SIGTERM.
    #[test]
    fn give_back_probe() {
        let Some(state) = probe_state("give_back_probe") else {
            return;
        };
        probe_signals_at_default();
        if state == "waiting, held at the record" {
            super::RECORD_PAUSE.at.store(1, Ordering::SeqCst);
        }
        if LATE_STATES.contains(&state.as_str()) {
            super::GATE_EXIT_PAUSE.at.store(1, Ordering::SeqCst);
        }
        // SAFETY: plain signal calls on a stack-local set; only this probe runs in this process,
        // and no other thread is started yet.
        unsafe {
            if state == "mixed" || state == "both ignored" {
                libc::signal(libc::SIGUSR1, libc::SIG_IGN);
            }
            if state == "both ignored" {
                libc::signal(libc::SIGUSR2, libc::SIG_IGN);
            }
            if state == "usr1 blocked" {
                let mut set = std::mem::zeroed::<libc::sigset_t>();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGUSR1);
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            }
        }
        let point = match state.as_str() {
            "waiting"
            | "waiting, held at the record"
            | "mixed"
            | "both ignored"
            | "usr1 blocked" => Some(super::EndHandlerPoint::BeforeTheGate),
            "in flight" => Some(super::EndHandlerPoint::AfterTheGate),
            _ => None,
        };
        if let Some(point) = point {
            super::END_HANDLER_PAUSE
                .at
                .store(point as u8, Ordering::SeqCst);
        }
        let _ = GIVE_BACK_STATE.set(state);
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: pthread_self has no preconditions.
            let _ = sender.send(unsafe { libc::pthread_self() } as usize);
            loop {
                std::thread::park();
            }
        });
        TAKER.store(receiver.recv().expect("taker"), Ordering::SeqCst);
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let watcher = super::SessionSignalWatcher::start(raw_mode, true).expect("watcher");
        super::END_ENTRY_PAUSE.armed.store(true, Ordering::SeqCst);
        *super::GIVE_BACK_HOOK.lock().expect("hook") = Some(act_at_give_back_step);
        let sampling = Arc::new(AtomicBool::new(true));
        let sampler = {
            let sampling = Arc::clone(&sampling);
            std::thread::spawn(move || {
                block_messages_here();
                let until = Instant::now() + Duration::from_secs(10);
                while sampling.load(Ordering::SeqCst) && Instant::now() < until {
                    if end_recorded() && message_actions() != expected_message_actions() {
                        return false;
                    }
                }
                true
            })
        };
        let stopper = std::thread::spawn(move || {
            let mut watcher = watcher;
            watcher.stop();
        });
        if !holds_within(Duration::from_secs(5), || {
            GIVE_BACK_DONE.load(Ordering::SeqCst)
        }) {
            println!("the give-back did not finish");
            std::process::exit(3);
        }
        sampling.store(false, Ordering::SeqCst);
        let only_ours = sampler.join().expect("sampler");
        println!(
            "recorded={:?} caught={} held={} waited={}",
            super::PENDING_END.get(),
            messages_caught(),
            super::END_HANDLER_PAUSE.held.load(Ordering::SeqCst),
            super::END_HANDLER_PAUSE.waited.load(Ordering::SeqCst)
        );
        println!("after the record, only the expected actions on the messages={only_ours}");
        println!(
            "late catches={}",
            super::LATE_CATCHES_FOR_TEST.load(Ordering::SeqCst)
        );
        send_to_taker(libc::SIGUSR1);
        std::thread::sleep(Duration::from_millis(100));
        println!("a SIGUSR1 sent then did not end the process");
        super::END_ENTRY_PAUSE
            .released
            .store(true, Ordering::SeqCst);
        let _ = stopper.join();
        std::thread::sleep(Duration::from_secs(6));
        println!("the End did not end the process");
    }

    // SIGUSR1 and SIGUSR2 are never given back to their earlier actions
    // once an End is recorded, wherever the End lands in the give-back: a
    // message at its default action would otherwise kill PrismTTY instead
    // of the End returning its status. An End whose handler reaches the gate
    // while they are being given back waits for that and catches them again
    // before it records the End, so that from the record on they are only
    // ever caught by prismtty's handler; one whose handler passed the gate
    // first keeps them from being given back. With no End, they are given
    // back.
    #[test]
    fn the_messages_are_not_given_back_once_an_end_is_recorded() {
        use std::os::unix::process::ExitStatusExt;

        let (status, printed, timed_out) =
            run_ending_probe_within("give_back_probe", "none", Duration::from_secs(15));
        assert!(
            !timed_out
                && printed.contains("recorded=None caught=false")
                && status.signal() == Some(libc::SIGUSR1),
            "with no End, the messages were not given back: {status:?} {printed}"
        );
        // Whether the messages are both caught at the end, whether the
        // handler was held and whether it waited at the gate (the
        // interleaving each state is for), how many actions the handler of
        // the End put back on the messages, and for the states where the End
        // comes after the give-back, what a SIGUSR1 raised between that and
        // the record met: one inherited ignored must stay ignored and never
        // be passed on.
        for (state, caught, interleaving, late_catches, before_the_record) in [
            ("before", true, "held=false waited=false", 0, None),
            ("waiting", true, "held=true waited=true", 2, None),
            (
                "waiting, held at the record",
                true,
                "held=true waited=true",
                2,
                None,
            ),
            ("in flight", true, "held=true waited=false", 0, None),
            (
                "mixed",
                false,
                "held=true waited=false",
                1,
                Some("held=true usr1 ignored=true usr1 passed on=0"),
            ),
            (
                "both ignored",
                false,
                "held=true waited=false",
                0,
                Some("held=true usr1 ignored=true usr1 passed on=0"),
            ),
            (
                "usr1 blocked",
                true,
                "held=true waited=false",
                2,
                Some("held=true usr1 ignored=false usr1 passed on=0"),
            ),
        ] {
            let (status, printed, timed_out) =
                run_ending_probe_within("give_back_probe", state, Duration::from_secs(15));
            assert!(
                !timed_out,
                "{state}: the probe did not end within 15 s: {printed}"
            );
            assert!(
                !printed.contains("given back after the End"),
                "{state}: {status:?} {printed}"
            );
            assert!(
                printed.contains(&format!("recorded=Some(15) caught={caught} {interleaving}"))
                    && printed.contains("a SIGUSR1 right after the record did not end the process")
                    && printed.contains(
                        "after the record, only the expected actions on the messages=true"
                    )
                    && printed.contains("a SIGUSR1 sent then did not end the process"),
                "{state}: {status:?} {printed}"
            );
            assert!(
                printed.contains(&format!("late catches={late_catches}")),
                "{state}: the handler of the End put back other actions: {printed}"
            );
            assert!(
                before_the_record
                    .is_none_or(|line| { printed.contains(&format!("before the record: {line}")) }),
                "{state}: a message inherited ignored was caught again: {printed}"
            );
            assert!(
                state != "waiting, held at the record"
                    || printed
                        .contains("held just after the record=true with the messages caught=true"),
                "{state}: an End was recorded while a message kept its earlier action: {printed}"
            );
            assert_eq!(
                (status.signal(), status.code()),
                (None, Some(128 + libc::SIGTERM)),
                "{state}: {printed}"
            );
        }
    }

    /// The actions of SIGUSR1 and SIGUSR2, as handler addresses.
    fn message_actions() -> [usize; 2] {
        [libc::SIGUSR1, libc::SIGUSR2].map(|signal| {
            // SAFETY: sigaction is a plain C struct that the query fills.
            let mut current = unsafe { std::mem::zeroed::<libc::sigaction>() };
            // SAFETY: a null new action only queries; `current` is valid for the call.
            unsafe {
                libc::sigaction(signal, std::ptr::null(), &mut current);
            }
            current.sa_sigaction
        })
    }

    /// Starts the signal watcher as a session does, with the command
    /// published as reaped (exit 0), so that an End takes the normal end and
    /// returns. A thread samples the actions of SIGUSR1 and SIGUSR2 without
    /// a pause while a parked thread takes SIGTERM, the watcher ends the
    /// session, that thread takes a SIGUSR1 and a SIGUSR2, and the session
    /// stops. Prints the actions before, the first other action sampled, if
    /// any, and the actions after.
    #[test]
    fn end_keeps_message_actions_probe() {
        if probe_state("end_keeps_message_actions_probe").is_none() {
            return;
        }
        probe_signals_at_default();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: pthread_self has no preconditions.
            let _ = sender.send(unsafe { libc::pthread_self() } as usize);
            loop {
                std::thread::park();
            }
        });
        TAKER.store(receiver.recv().expect("taker"), Ordering::SeqCst);
        let raw_mode = Arc::new(Mutex::new(super::RawModeLifecycle::Inactive));
        let mut watcher =
            super::SessionSignalWatcher::start(Arc::clone(&raw_mode), true).expect("watcher");
        *super::forward_child_lock() = super::ReapState::Reaped(0);
        let before = message_actions();
        let ours = messages_caught();
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                block_messages_here();
                let until = Instant::now() + Duration::from_secs(10);
                while !stop.load(Ordering::SeqCst) && Instant::now() < until {
                    let now = message_actions();
                    if now != before {
                        return Some(now);
                    }
                }
                None
            })
        };
        send_to_taker(libc::SIGTERM);
        if !holds_within(Duration::from_secs(5), || {
            super::published_end_outcome().is_some()
        }) {
            println!("no outcome was published");
            std::process::exit(3);
        }
        send_to_taker(libc::SIGUSR1);
        send_to_taker(libc::SIGUSR2);
        std::thread::sleep(Duration::from_millis(100));
        watcher.stop();
        stop.store(true, Ordering::SeqCst);
        let changed = sampler.join().expect("sampler");
        let fmt = |actions: [usize; 2]| format!("{:#x},{:#x}", actions[0], actions[1]);
        println!("prismtty's handler before the End={ours}");
        println!(
            "actions before={} changed to={} after={}",
            fmt(before),
            changed.map_or_else(|| "none".to_owned(), fmt),
            fmt(message_actions())
        );
    }

    // Once an End is recorded, the actions of SIGUSR1 and SIGUSR2 are never
    // changed: on macOS the kernel can deliver a signal whose action another
    // thread is changing with the new action read after the old one decided
    // to deliver it, and with SIG_IGN that calls address 1 and the process
    // dies by SIGBUS. Messages sent after the End do not end the process.
    #[test]
    fn an_end_never_changes_the_message_actions() {
        let (status, printed, timed_out) = run_ending_probe_within(
            "end_keeps_message_actions_probe",
            "an End during the session",
            Duration::from_secs(20),
        );
        assert!(
            !timed_out && status.success(),
            "the probe did not finish: {status:?} {printed}"
        );
        let before = printed
            .lines()
            .find_map(|line| line.split_once("actions before="))
            .and_then(|(_, rest)| rest.split(' ').next())
            .unwrap_or("no actions printed");
        assert!(
            printed.contains(&format!(
                "actions before={before} changed to=none after={before}"
            )),
            "the End changed the message actions: {printed}"
        );
        assert!(
            printed.contains("prismtty's handler before the End=true"),
            "the messages were not caught by prismtty's handler: {printed}"
        );
    }

    /// Blocks or unblocks SIGWINCH in the calling thread, as `how` says.
    fn mask_sigwinch_here(how: libc::c_int) {
        // SAFETY: a stack-local signal set.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGWINCH);
            libc::pthread_sigmask(how, &set, std::ptr::null_mut());
        }
    }

    /// Sets SIGWINCH to its default action, or to SIG_IGN in state
    /// "ignored", as a caller can leave it. Then, for three seconds, starts
    /// the resize watcher of a new PTY and stops it, over and over as
    /// sessions do, while two threads flood a third, parked one with
    /// SIGWINCH. That thread stands for any thread but the one that stops the
    /// watcher: the kernel gives a resize to such a thread when the first
    /// thread of the process has SIGWINCH masked (it is running the handler
    /// for the resize before, in a burst), or when the session does not run
    /// on the first thread. Prints how many watchers it stopped.
    #[test]
    fn resize_stop_probe() {
        let Some(state) = probe_state("resize_stop_probe") else {
            return;
        };
        let action = match state.as_str() {
            "default" => libc::SIG_DFL,
            "ignored" => libc::SIG_IGN,
            other => panic!("unknown SIGWINCH state {other}"),
        };
        // SAFETY: a plain signal call, made before the probe starts any thread.
        unsafe {
            libc::signal(libc::SIGWINCH, action);
        }
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            mask_sigwinch_here(libc::SIG_UNBLOCK);
            // SAFETY: pthread_self has no preconditions.
            let _ = sender.send(unsafe { libc::pthread_self() } as usize);
            loop {
                std::thread::park();
            }
        });
        let taker = receiver.recv().expect("taker");
        let stop = Arc::new(AtomicBool::new(false));
        let senders: Vec<_> = (0..2)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    mask_sigwinch_here(libc::SIG_BLOCK);
                    let until = Instant::now() + Duration::from_secs(10);
                    while !stop.load(Ordering::Relaxed) && Instant::now() < until {
                        // SAFETY: the taker is parked for the life of the process.
                        unsafe {
                            libc::pthread_kill(taker as libc::pthread_t, libc::SIGWINCH);
                        }
                    }
                })
            })
            .collect();
        let until = Instant::now() + Duration::from_secs(3);
        let mut stopped = 0_u64;
        while Instant::now() < until {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize::default())
                .expect("openpty");
            let mut watcher = super::PtyResizeWatcher::start(pair.master).expect("resize watcher");
            watcher.stop();
            stopped += 1;
        }
        stop.store(true, Ordering::SeqCst);
        for sender in senders {
            sender.join().expect("sender");
        }
        println!("watchers stopped={stopped}");
    }

    // On macOS, a signal the kernel chose to deliver on one thread while
    // another changed its action from a handler to SIG_DFL ends the process
    // by that signal, and to SIG_IGN makes the kernel call address 1
    // (SIGBUS). A window resized as the resize watcher stops, at the end of
    // every session, must do neither. Linux reads the action under a lock:
    // there the probes pass, each after its three seconds.
    #[test]
    fn a_resize_as_the_resize_watcher_stops_neither_kills_nor_crashes() {
        use std::os::unix::process::ExitStatusExt;

        for state in ["default", "ignored"] {
            let (status, printed, timed_out) =
                run_ending_probe_within("resize_stop_probe", state, Duration::from_secs(20));
            assert_ne!(
                status.signal(),
                Some(libc::SIGWINCH),
                "SIGWINCH {state}: the probe was killed by SIGWINCH: {printed}"
            );
            assert!(
                !timed_out && status.success(),
                "SIGWINCH {state}: the probe did not finish: {status:?} {printed}"
            );
            // A probe that stopped no watcher tried nothing.
            let stopped = printed
                .split("watchers stopped=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|count| count.parse::<u64>().ok());
            assert!(
                stopped.is_some_and(|count| count > 0),
                "SIGWINCH {state}: no watcher was stopped: {printed}"
            );
        }
    }

    // When the limit ends the process, the 1.4.0 SIGINT rule still holds: a
    // SIGINT that PrismTTY was sent and that killed the command ends PrismTTY
    // by SIGINT; with any other signal it exits with 128 plus that signal.
    #[test]
    fn the_limit_ends_by_sigint_when_the_sigint_it_was_sent_killed_the_command() {
        use std::os::unix::process::ExitStatusExt;

        let (status, printed) = run_ending_probe("end_at_deadline_probe", "INT");
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?} {printed}");
        // The same while the watcher, delayed, still holds the reap lock.
        let (status, printed) = run_ending_probe("end_at_deadline_probe", "LOCKED_INT");
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?} {printed}");
        let (status, printed) = run_ending_probe("end_at_deadline_probe", "TERM");
        assert_eq!(
            (status.signal(), status.code()),
            (None, Some(128 + libc::SIGTERM)),
            "{printed}"
        );
    }

    // The main thread's reap finds the command gone (ECHILD) when the watcher
    // reaped it first; it takes the code from the outcome published with that
    // reap instead of failing.
    #[test]
    fn the_main_thread_takes_the_code_from_the_watchers_reap() {
        let printed = run_probe("reap_after_end_probe", "after the watcher's reap");
        assert!(printed.contains("code=7"), "{printed}");
    }

    #[test]
    fn only_background_io_stops_shortly_after_a_resume_in_the_foreground_are_stale() {
        let just_resumed = Some(Instant::now());
        let long_resumed = Instant::now().checked_sub(super::STALE_STOP_WINDOW * 2);

        assert!(super::is_stale_stop_request(
            libc::SIGTTIN,
            just_resumed,
            || true
        ));
        assert!(super::is_stale_stop_request(
            libc::SIGTTOU,
            just_resumed,
            || true
        ));
        // An explicit stop from the user is honored, and so is any request
        // while in the background or long after the last resume.
        assert!(!super::is_stale_stop_request(
            libc::SIGTSTP,
            just_resumed,
            || true
        ));
        assert!(!super::is_stale_stop_request(
            libc::SIGTTIN,
            just_resumed,
            || false
        ));
        assert!(!super::is_stale_stop_request(libc::SIGTTIN, None, || true));
        if long_resumed.is_some() {
            assert!(!super::is_stale_stop_request(
                libc::SIGTTIN,
                long_resumed,
                || true
            ));
        }
    }

    #[test]
    fn only_known_and_equal_ids_name_the_session_leaders_group() {
        assert!(super::names_the_session_leaders_group(4321, 4321));
        assert!(!super::names_the_session_leaders_group(4321, 1234));
        // Linux, both leaders outside the caller's PID namespace: neither id
        // is known, and the caller may well be a job that can be continued.
        assert!(!super::names_the_session_leaders_group(0, 0));
        // Two failed calls.
        assert!(!super::names_the_session_leaders_group(-1, -1));
    }

    #[test]
    fn input_worker_failure_is_reported_and_wakes_the_session() {
        struct BrokenWriter;
        impl std::io::Write for BrokenWriter {
            fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected PTY write failure",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut input = Cursor::new(b"show version\n".to_vec());
        let mut output = BrokenWriter;
        let recent_input = Mutex::new(Vec::new());
        let state = Mutex::new(None);
        let mut woke_session = false;
        super::run_input_worker(
            &state,
            || {
                super::forward_stdin_to_pty(
                    &mut input,
                    &mut output,
                    false,
                    super::IoTrace::open(None).expect("trace disabled"),
                    None,
                    &recent_input,
                )
            },
            || woke_session = true,
        );

        assert!(
            woke_session,
            "main PTY loop was not woken after worker failure"
        );
        assert_eq!(
            super::take_input_worker_failure(&state)
                .expect("main PTY loop receives the worker failure")
                .kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    // The self-pipe protocol between a signal handler and the watcher's stop:
    // once the slot is disarmed a handler must never write, and the descriptor
    // must not be closed while a handler that already loaded it is still
    // writing (its number could be reused by then).
    fn signal_pipe_for_test() -> (RawFd, RawFd) {
        let (read_fd, write_fd) = super::pipe_fds().expect("pipe");
        super::set_fd_nonblocking(read_fd).expect("nonblocking read end");
        super::set_fd_nonblocking(write_fd).expect("nonblocking write end");
        (read_fd, write_fd)
    }

    fn drain_signal_pipe(read_fd: RawFd) -> Vec<u8> {
        let mut buffer = [0_u8; 16];
        // SAFETY: `buffer` is valid for writes of its length and `read_fd` is our pipe end.
        let read = unsafe { libc::read(read_fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read <= 0 {
            Vec::new()
        } else {
            buffer[..read as usize].to_vec()
        }
    }

    #[test]
    fn signal_pipe_slot_notify_writes_only_while_armed() {
        let slot = super::SignalPipeSlot::new();
        let (read_fd, write_fd) = signal_pipe_for_test();

        slot.notify(b'x');
        assert!(drain_signal_pipe(read_fd).is_empty(), "unarmed slot wrote");

        slot.arm(write_fd);
        slot.notify(b'y');
        assert_eq!(drain_signal_pipe(read_fd), b"y");

        assert!(slot.disarm(), "no handler in flight, so closable");
        slot.notify(b'z');
        assert!(drain_signal_pipe(read_fd).is_empty(), "disarmed slot wrote");

        super::close_fd(read_fd);
        super::close_fd(write_fd);
    }

    #[test]
    fn signal_pipe_slot_disarm_waits_for_an_in_flight_handler() {
        static SLOT: super::SignalPipeSlot = super::SignalPipeSlot::new();
        let (read_fd, write_fd) = signal_pipe_for_test();
        SLOT.arm(write_fd);

        // A handler that has announced itself but not finished writing yet.
        SLOT.in_flight.fetch_add(1, Ordering::SeqCst);
        let disarm = std::thread::spawn(|| SLOT.disarm());
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !disarm.is_finished(),
            "disarm returned while a handler was still in flight"
        );

        SLOT.in_flight.fetch_sub(1, Ordering::SeqCst);
        assert!(
            disarm.join().expect("disarm thread"),
            "descriptor is closable once the handler has left"
        );

        super::close_fd(read_fd);
        super::close_fd(write_fd);
    }

    #[test]
    fn signal_pipe_slot_disarm_gives_up_on_a_stalled_handler() {
        let slot = super::SignalPipeSlot::new();
        slot.arm(3);
        slot.in_flight.fetch_add(1, Ordering::SeqCst);

        let started = Instant::now();
        assert!(
            !slot.disarm_within(Duration::from_millis(50)),
            "a stalled handler must make the descriptor non-closable"
        );
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert_eq!(slot.write_fd.load(Ordering::SeqCst), -1);
    }

    fn fd_is_close_on_exec(fd: RawFd) -> bool {
        // SAFETY: F_GETFD takes no pointer argument; an invalid `fd` reports EBADF.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(
            flags >= 0,
            "fcntl(F_GETFD) on {fd}: {}",
            std::io::Error::last_os_error()
        );
        flags & libc::FD_CLOEXEC != 0
    }

    // The signal self-pipe exists before the wrapped command is spawned, and
    // portable-pty's /dev/fd scan, the only other thing that keeps it out of
    // the child, does nothing when /proc is not mounted.
    #[test]
    fn self_pipe_ends_are_close_on_exec() {
        let (read_fd, write_fd) = super::pipe_fds().expect("pipe");
        let read_cloexec = fd_is_close_on_exec(read_fd);
        let write_cloexec = fd_is_close_on_exec(write_fd);
        super::close_fd(read_fd);
        super::close_fd(write_fd);
        assert!(read_cloexec, "self-pipe read end lacks FD_CLOEXEC");
        assert!(write_cloexec, "self-pipe write end lacks FD_CLOEXEC");
    }

    #[test]
    fn master_dup_is_close_on_exec() {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let duped = super::dup_master_fd(&*pair.master).expect("dup master");
        assert!(
            fd_is_close_on_exec(std::os::fd::AsRawFd::as_raw_fd(&duped)),
            "PTY master dup lacks FD_CLOEXEC"
        );
    }

    #[test]
    fn output_of_a_child_that_exits_before_the_slave_is_closed_is_read() {
        use std::io::Read;

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let mut builder = portable_pty::CommandBuilder::new("printf");
        builder.arg("short-lived output");
        builder.cwd("/");
        let mut child =
            super::spawn_with_pty_slave(&builder, &*pair.master, false, &[]).expect("spawn printf");
        // Let the child write and exit while the parent still holds the slave,
        // as a short command can before the parent reaches the close.
        std::thread::sleep(Duration::from_millis(300));
        super::close_slave_after_child_exit(pair.slave, child.process_id(), None);

        let mut reader = pair.master.try_clone_reader().expect("master reader");
        let mut output = Vec::new();
        let mut buffer = [0u8; 256];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => output.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // EIO: every slave descriptor is closed (Linux).
                Err(_) => break,
            }
        }
        assert_eq!(super::reap_child(&mut child).expect("reap printf").code, 0);
        assert_eq!(output, b"short-lived output");

        let source = include_str!("pty.rs");
        let run_command = source
            .split("pub(super) fn run_command")
            .nth(1)
            .expect("run_command exists")
            .split("fn child_working_directory")
            .next()
            .expect("run_command boundary exists");
        assert!(run_command.contains("close_slave_after_child_exit(pair.slave"));
        assert!(!run_command.contains("drop(pair.slave)"));
    }

    /// A pipe as two owned files: (read end, write end).
    fn test_pipe() -> (std::fs::File, std::fs::File) {
        use std::os::fd::FromRawFd;

        let (read, write) = super::pipe_fds().expect("pipe");
        // SAFETY: both descriptors were just created by pipe_fds and nothing
        // else owns them.
        unsafe {
            (
                std::fs::File::from_raw_fd(read),
                std::fs::File::from_raw_fd(write),
            )
        }
    }

    /// An exit pipe whose byte is already written and whose writer is closed,
    /// as the waiter leaves it after the child has exited.
    fn reported_exit() -> std::fs::File {
        use std::io::Write;

        let (read, mut write) = test_pipe();
        write.write_all(&[1]).expect("write the exit byte");
        drop(write);
        read
    }

    struct FalseEofThenData {
        first: bool,
        resume: Arc<AtomicBool>,
    }

    impl std::io::Read for FalseEofThenData {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.first {
                self.first = false;
                buffer[..5].copy_from_slice(b"early");
                return Ok(5);
            }
            if !self.resume.load(Ordering::Acquire) {
                return Ok(0);
            }
            buffer[..4].copy_from_slice(b"late");
            Ok(4)
        }
    }

    // A zero-byte master read while the child-exit pipe is still open is not
    // passed to the stream as EOF. After the ordinary holdback it reports one
    // private idle turn, then can return output from a reopened slave.
    #[test]
    fn transient_eof_reader_keeps_output_after_a_false_eof() {
        use std::io::Read;

        let (exit_read, _exit_write) = test_pipe();
        let resume = Arc::new(AtomicBool::new(false));
        let mut reader = super::TransientEofReader::new(
            FalseEofThenData {
                first: true,
                resume: Arc::clone(&resume),
            },
            exit_read,
        );
        let mut buffer = [0_u8; 16];
        let read = reader.read(&mut buffer).expect("initial read");
        assert_eq!(&buffer[..read], b"early");

        let started = Instant::now();
        let idle = reader.read(&mut buffer).expect_err("provisional idle");
        assert!(
            idle.get_ref()
                .is_some_and(|source| source.is::<crate::cli::stream::ProvisionalEofIdle>()),
            "unexpected idle result: {idle}"
        );
        assert!(
            started.elapsed() >= crate::cli::stream::PROGRAM_OUTPUT_HOLDBACK,
            "the provisional idle arrived before the holdback"
        );

        resume.store(true, Ordering::Release);
        let read = reader.read(&mut buffer).expect("read after false EOF");
        assert_eq!(&buffer[..read], b"late");
    }

    // One quiet episode gives the stream one idle turn. While the EOF goes on
    // with no new data, the reader waits for the child's exit and does not
    // report idle again.
    #[test]
    fn transient_eof_reader_reports_idle_once_per_quiet_episode() {
        use std::io::{Read, Write};

        let (exit_read, mut exit_write) = test_pipe();
        let mut reader = super::TransientEofReader::new(
            FalseEofThenData {
                first: true,
                resume: Arc::new(AtomicBool::new(false)),
            },
            exit_read,
        );
        let mut buffer = [0_u8; 16];
        let read = reader.read(&mut buffer).expect("initial read");
        assert_eq!(&buffer[..read], b"early");
        reader.read(&mut buffer).expect_err("provisional idle");

        let reporter = std::thread::spawn(move || {
            std::thread::sleep(crate::cli::stream::PROGRAM_OUTPUT_HOLDBACK * 2);
            exit_write.write_all(&[1]).expect("report child exit");
        });
        let end = reader.read(&mut buffer);
        reporter.join().expect("exit reporter");
        assert_eq!(end.expect("a second idle report instead of the end"), 0);
    }

    struct CountingEof(Arc<AtomicUsize>);

    impl std::io::Read for CountingEof {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(0)
        }
    }

    // A master that keeps returning EOF is sampled only once per retry
    // interval, and a reported child exit wakes the reader before another
    // interval has to pass.
    #[test]
    fn transient_eof_reader_waits_without_spinning_until_child_exit() {
        use std::io::{Read, Write};

        let (exit_read, mut exit_write) = test_pipe();
        let reads = Arc::new(AtomicUsize::new(0));
        let mut reader = super::TransientEofReader::new(CountingEof(Arc::clone(&reads)), exit_read);
        // The clock starts before the reporter, so its sleep cannot end
        // before the measured interval begins.
        let started = Instant::now();
        let reporter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(90));
            exit_write.write_all(&[1]).expect("report child exit");
        });
        assert_eq!(reader.read(&mut [0_u8; 16]).expect("read at exit"), 0);
        let elapsed = started.elapsed();
        reporter.join().expect("exit reporter");
        assert!(
            elapsed >= Duration::from_millis(60),
            "ended too early: {elapsed:?}"
        );
        let expected_retry = Duration::from_millis(20);
        let intervals = elapsed.as_nanos().div_ceil(expected_retry.as_nanos());
        let allowed_reads = usize::try_from(intervals)
            .unwrap_or(usize::MAX)
            .saturating_add(2);
        let read_count = reads.load(Ordering::Relaxed);
        assert!(
            read_count <= allowed_reads,
            "the EOF reader made {read_count} reads in {elapsed:?}; allowed {allowed_reads}"
        );
    }

    #[test]
    fn transient_eof_reader_accepts_an_immediate_child_exit() {
        use std::io::Read;

        let reads = Arc::new(AtomicUsize::new(0));
        let mut reader =
            super::TransientEofReader::new(CountingEof(Arc::clone(&reads)), reported_exit());
        assert_eq!(reader.read(&mut [0_u8; 16]).expect("read at exit"), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    /// A reader over `file` that polls `file` itself, as on Linux the reader
    /// polls the master descriptor it reads.
    fn exit_reader(
        file: std::fs::File,
        exit_read: std::fs::File,
        exit_seen: &Arc<AtomicBool>,
    ) -> super::ChildExitReader<std::fs::File> {
        let master = std::os::fd::AsRawFd::as_raw_fd(&file);
        super::ChildExitReader::new(file, master, exit_read, Arc::clone(exit_seen))
    }

    // When the exit and output are both ready in one poll, the reader takes
    // the exit first, so the read that follows counts against the limit. A
    // regular file stands in for a master that always has more to read, as
    // under a leftover job that never stops writing: the reader stops at
    // exactly the limit, a read is cut to what is left, and the end stays.
    #[test]
    fn child_exit_reader_stops_at_exactly_the_limit_counting_from_the_first_read() {
        use std::io::{Read, Seek, Write};

        let mut file = tempfile::tempfile().expect("temp file");
        file.write_all(&vec![b'x'; 2 * super::CHILD_EXIT_READ_LIMIT])
            .expect("fill the file");
        file.rewind().expect("rewind");
        let exit_seen = Arc::new(AtomicBool::new(false));
        let mut reader = exit_reader(file, reported_exit(), &exit_seen);

        // 7000 does not divide the limit, so the last read is cut short.
        let mut buffer = vec![0_u8; 7000];
        let first = reader.read(&mut buffer).expect("first read");
        assert!(first > 0, "the first read returned nothing");
        assert!(
            exit_seen.load(Ordering::Acquire),
            "the exit was not taken before the output of the same poll"
        );
        let mut total = first;
        loop {
            let read = reader.read(&mut buffer).expect("read");
            if read == 0 {
                break;
            }
            total += read;
            assert!(
                total <= super::CHILD_EXIT_READ_LIMIT,
                "read past the limit: {total}"
            );
        }
        assert_eq!(total, super::CHILD_EXIT_READ_LIMIT);
        for _ in 0..3 {
            assert_eq!(reader.read(&mut buffer).expect("read after the end"), 0);
        }
    }

    // After the exit, the reader returns what is queued and then ends; the
    // end stays even when more output arrives later.
    #[test]
    fn child_exit_reader_returns_queued_output_then_ends_for_good() {
        use std::io::{Read, Write};

        let (master_read, mut master_write) = test_pipe();
        master_write.write_all(b"last").expect("queue output");
        let exit_seen = Arc::new(AtomicBool::new(false));
        let mut reader = exit_reader(master_read, reported_exit(), &exit_seen);
        let mut buffer = [0_u8; 64];
        let read = reader.read(&mut buffer).expect("read queued output");
        assert_eq!(&buffer[..read], b"last");
        assert!(exit_seen.load(Ordering::Acquire));
        assert_eq!(reader.read(&mut buffer).expect("read at the end"), 0);
        master_write
            .write_all(b"late")
            .expect("write after the end");
        assert_eq!(reader.read(&mut buffer).expect("read after the end"), 0);
    }

    // An exit seen on its own, with nothing queued, ends the read.
    #[test]
    fn child_exit_reader_ends_when_the_exit_comes_with_nothing_queued() {
        use std::io::Read;

        let (master_read, _master_write) = test_pipe();
        let exit_seen = Arc::new(AtomicBool::new(false));
        let mut reader = exit_reader(master_read, reported_exit(), &exit_seen);
        let mut buffer = [0_u8; 64];
        assert_eq!(reader.read(&mut buffer).expect("read"), 0);
        assert!(exit_seen.load(Ordering::Acquire));
    }

    // The poll that shows the exit can show the master still empty while the
    // child's last write is about to land. The reader polls the master again
    // after taking the exit, so output that arrives in between is read, and
    // counted, instead of being cut off by the earlier, empty sample.
    #[test]
    fn child_exit_reader_reads_output_that_lands_after_the_exit_was_polled() {
        use std::io::{Read, Write};

        /// The exit pipe; reading its byte, which the reader does only after
        /// the poll that found it, makes the master readable.
        struct ExitThenOutput {
            exit_read: std::fs::File,
            master_write: Option<std::fs::File>,
        }
        impl Read for ExitThenOutput {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(mut master_write) = self.master_write.take() {
                    master_write.write_all(b"lastword")?;
                }
                self.exit_read.read(buf)
            }
        }
        impl std::os::fd::AsRawFd for ExitThenOutput {
            fn as_raw_fd(&self) -> RawFd {
                self.exit_read.as_raw_fd()
            }
        }

        let (master_read, master_write) = test_pipe();
        let master = std::os::fd::AsRawFd::as_raw_fd(&master_read);
        let exit_seen = Arc::new(AtomicBool::new(false));
        let mut reader = super::ChildExitReader::new(
            master_read,
            master,
            ExitThenOutput {
                exit_read: reported_exit(),
                master_write: Some(master_write),
            },
            Arc::clone(&exit_seen),
        );
        let mut buffer = [0_u8; 64];
        let read = reader.read(&mut buffer).expect("read");
        assert_eq!(&buffer[..read], b"lastword");
        assert!(exit_seen.load(Ordering::Acquire));
        assert_eq!(
            reader.remaining,
            Some(super::CHILD_EXIT_READ_LIMIT - b"lastword".len())
        );
        assert_eq!(reader.read(&mut buffer).expect("read at the end"), 0);
    }

    // A waiter that could not report the exit closes the pipe without a
    // byte. The reader then reads to the master's EOF exactly as without it,
    // and stops polling the dead pipe. /dev/null stands in for that pipe: it
    // reads as the end at once, and it has no write end that a child another
    // test spawns could inherit, as a pipe's can between pipe() and
    // FD_CLOEXEC and then hold open after the test has closed its own.
    #[test]
    fn child_exit_reader_without_an_exit_byte_reads_to_eof() {
        use std::io::{Read, Write};

        let exit_read = std::fs::File::open("/dev/null").expect("open /dev/null");
        let (master_read, mut master_write) = test_pipe();
        let exit_seen = Arc::new(AtomicBool::new(false));
        let mut reader = exit_reader(master_read, exit_read, &exit_seen);
        master_write.write_all(b"abc").expect("write");
        // A reader that kept polling the dead pipe would spin instead of
        // returning, so the read runs on a thread the test can give up on.
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 64];
            let read = reader.read(&mut buffer).map(|read| buffer[..read].to_vec());
            let _ = done_tx.send((read, reader));
        });
        let (read, mut reader) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the read did not return; the closed exit pipe is still polled");
        assert_eq!(read.expect("read"), b"abc");
        assert!(
            reader.exit_read.is_none(),
            "the dead exit pipe is still polled"
        );
        let mut buffer = [0_u8; 64];
        master_write.write_all(b"def").expect("write");
        let read = reader.read(&mut buffer).expect("read");
        assert_eq!(&buffer[..read], b"def");
        drop(master_write);
        assert_eq!(reader.read(&mut buffer).expect("read at EOF"), 0);
        assert!(!exit_seen.load(Ordering::Acquire));
    }

    // A read into an empty buffer returns nothing and takes nothing: the
    // exit and the queued output are still there for the next read.
    #[test]
    fn child_exit_reader_changes_nothing_for_an_empty_buffer() {
        use std::io::{Read, Write};

        let (master_read, mut master_write) = test_pipe();
        master_write.write_all(b"last").expect("queue output");
        let exit_seen = Arc::new(AtomicBool::new(false));
        let mut reader = exit_reader(master_read, reported_exit(), &exit_seen);
        assert_eq!(reader.read(&mut []).expect("empty read"), 0);
        assert!(!exit_seen.load(Ordering::Acquire));
        let mut buffer = [0_u8; 64];
        let read = reader.read(&mut buffer).expect("read");
        assert_eq!(&buffer[..read], b"last");
        assert!(exit_seen.load(Ordering::Acquire));
    }

    // Output is read first, whatever else comes with it; then an invalid
    // descriptor or an error is a failure; a hangup alone is the end without
    // a read, which could block if something opened the slave again.
    #[test]
    fn master_readiness_reads_output_first_and_ends_at_a_hangup_alone() {
        use super::MasterReadiness::{Data, Failed, HungUp, Quiet};

        assert_eq!(super::master_readiness(libc::POLLIN), Data);
        assert_eq!(super::master_readiness(libc::POLLIN | libc::POLLHUP), Data);
        assert_eq!(super::master_readiness(libc::POLLIN | libc::POLLERR), Data);
        assert_eq!(super::master_readiness(libc::POLLHUP), HungUp);
        assert_eq!(
            super::master_readiness(libc::POLLHUP | libc::POLLERR),
            Failed
        );
        assert_eq!(super::master_readiness(libc::POLLERR), Failed);
        assert_eq!(super::master_readiness(libc::POLLNVAL), Failed);
        assert_eq!(
            super::master_readiness(libc::POLLIN | libc::POLLNVAL),
            Failed
        );
        assert_eq!(super::master_readiness(0), Quiet);
    }

    // On Linux a master whose slaves are all closed reports a hangup alone.
    // The reader ends there without a read of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn child_exit_reader_ends_at_a_hangup_alone_without_reading() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        struct MustNotRead;
        impl Read for MustNotRead {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                panic!("the reader read a master that reported a hangup alone");
            }
        }

        // A command that another test starts while a pair is open can hold a
        // copy of its slave: until its exec, or, when it starts between
        // `openpty` and the close-on-exec flag, for its whole life and that
        // of the commands it starts. The master then reports no hangup once
        // this test closes its slave, and the reader, which polls with no
        // timeout, would wait for that command, so the pair is made again.
        // Once the master reports a hangup, no copy of the slave is left
        // anywhere to hand on.
        let master = (0..100)
            .find_map(|_| {
                let pty = nix::pty::openpty(None, None).expect("openpty");
                for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
                    super::set_fd_cloexec(fd).expect("close-on-exec");
                }
                drop(pty.slave);
                let [revents] =
                    super::poll_input([pty.master.as_raw_fd()], 0).expect("poll the master");
                (revents & libc::POLLHUP != 0).then_some(pty.master)
            })
            .expect("the master of every pair reported no hangup once its slave was closed");
        let (exit_read, _exit_write) = test_pipe();
        let mut reader = super::ChildExitReader::new(
            MustNotRead,
            master.as_raw_fd(),
            exit_read,
            Arc::new(AtomicBool::new(false)),
        );
        let mut buffer = [0_u8; 64];
        assert_eq!(reader.read(&mut buffer).expect("read"), 0);
    }

    // The early end needs a kernel with both PTY fixes it relies on: from
    // 4.7 a master poll lets output still on its way arrive first, and from
    // 4.12 a slave flush no longer removes output a poll has reported.
    #[test]
    fn pty_drain_is_reliable_from_linux_4_12() {
        for release in [
            "6.8.0-110-generic",
            "5.14.0-427.13.1.el9_4.x86_64",
            "4.18.0-553.el8_10.x86_64",
            "4.12.0",
            "4.12",
            "4.14.336",
            "10.0.1",
        ] {
            assert!(super::pty_drain_is_reliable(release), "{release}");
        }
        for release in [
            "4.11.12",
            "4.11",
            "4.8.0-22-generic",
            "4.7.0",
            "4.7",
            "4.6.9",
            "4.4.0-19041-Microsoft",
            "3.10.0-1160.el7.x86_64",
            "",
            "garbage",
            "6",
            "6.",
            ".8",
            "v6.8.0",
            "6.x",
        ] {
            assert!(!super::pty_drain_is_reliable(release), "{release}");
        }
    }

    // Only a process that is gone counts as exited. waitid also reports a
    // child that made prismtty its tracer when it stops: that child is alive,
    // and so is one that stopped or continued.
    #[test]
    fn only_a_real_exit_counts() {
        for (si_code, exited) in [
            (libc::CLD_EXITED, true),
            (libc::CLD_KILLED, true),
            (libc::CLD_DUMPED, true),
            (libc::CLD_TRAPPED, false),
            (libc::CLD_STOPPED, false),
            (libc::CLD_CONTINUED, false),
        ] {
            assert_eq!(super::child_has_exited(si_code), exited, "{si_code}");
        }
    }

    /// Everything the exit pipe receives until its write end is closed. A
    /// write end left open fails here, after a bound, instead of blocking the
    /// test.
    fn exit_pipe_bytes(mut exit_read: std::fs::File) -> Vec<u8> {
        use std::io::Read;

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut bytes = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = libc::c_int::try_from(remaining.as_millis()).unwrap_or(libc::c_int::MAX);
            let [revents] =
                super::poll_input([std::os::fd::AsRawFd::as_raw_fd(&exit_read)], timeout)
                    .expect("poll the exit pipe");
            assert!(revents != 0, "the exit pipe's write end was left open");
            let mut chunk = [0_u8; 16];
            let read = exit_read.read(&mut chunk).expect("read the exit pipe");
            if read == 0 {
                return bytes;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
    }

    // The waiter can report the exit before or after the read loop's pipe is
    // handed over. Either way the byte is written exactly once, by whichever
    // comes second, and the pipe is closed after it.
    #[test]
    fn child_exit_notice_writes_the_byte_once_in_either_order() {
        let notice = super::ChildExitNotice::default();
        let (exit_read, exit_write) = test_pipe();
        notice.report(true);
        notice.install(exit_write.into());
        assert_eq!(exit_pipe_bytes(exit_read), vec![1], "exit before the pipe");

        let notice = super::ChildExitNotice::default();
        let (exit_read, exit_write) = test_pipe();
        notice.install(exit_write.into());
        notice.report(true);
        assert_eq!(exit_pipe_bytes(exit_read), vec![1], "pipe before the exit");
    }

    // A wait that ended without a real exit, in either order, and a waiter
    // that never ran close the pipe without a byte.
    #[test]
    fn child_exit_notice_writes_no_byte_without_a_real_exit() {
        let notice = super::ChildExitNotice::default();
        let (exit_read, exit_write) = test_pipe();
        notice.report(false);
        notice.install(exit_write.into());
        assert!(exit_pipe_bytes(exit_read).is_empty(), "unknown end first");

        let notice = super::ChildExitNotice::default();
        let (exit_read, exit_write) = test_pipe();
        notice.install(exit_write.into());
        notice.report(false);
        assert!(exit_pipe_bytes(exit_read).is_empty(), "pipe first");

        let notice = Arc::new(super::ChildExitNotice::default());
        let (exit_read, exit_write) = test_pipe();
        notice.install(exit_write.into());
        drop(super::ChildExitReporter {
            notice: Arc::clone(&notice),
            exited: false,
        });
        assert!(exit_pipe_bytes(exit_read).is_empty(), "waiter never ran");
    }

    // The waiter reports a real exit after it has closed the slave: on Linux
    // from 4.12, and on macOS so a transient revoke EOF can be distinguished
    // from the child's end. Elsewhere there is no notice and nothing changes.
    #[test]
    fn waiter_reports_the_child_exit_where_the_kernel_allows_it() {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let mut builder = portable_pty::CommandBuilder::new("true");
        builder.cwd("/");
        let mut child =
            super::spawn_with_pty_slave(&builder, &*pair.master, false, &[]).expect("spawn true");
        let notice = super::close_slave_after_child_exit(pair.slave, child.process_id(), None);
        #[cfg(target_os = "linux")]
        let expected =
            super::kernel_release().is_some_and(|release| super::pty_drain_is_reliable(&release));
        #[cfg(target_os = "macos")]
        let expected = true;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let expected = false;
        assert_eq!(notice.is_some(), expected);
        if let Some(notice) = notice {
            let (exit_read, exit_write) = test_pipe();
            notice.install(exit_write.into());
            assert_eq!(exit_pipe_bytes(exit_read), vec![1]);
        }
        assert_eq!(super::reap_child(&mut child).expect("reap true").code, 0);
    }

    /// A PTY for the end-of-input tests: its master, and its slave as a file
    /// that does not block, so a read with nothing waiting says so.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn end_of_input_pty() -> (std::os::fd::OwnedFd, std::fs::File) {
        use std::os::fd::AsRawFd;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        super::set_fd_nonblocking(pty.slave.as_raw_fd()).expect("nonblocking slave");
        (pty.master, std::fs::File::from(pty.slave))
    }

    /// The descriptor a session with no terminal on stdin keeps of `slave`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn slave_probe(slave: &impl std::os::fd::AsFd) -> Arc<super::SlaveProbe> {
        let name = nix::unistd::ttyname(slave).expect("slave name");
        Arc::new(super::SlaveProbe {
            slave: Mutex::new(Some(std::fs::File::open(name).expect("open the slave"))),
        })
    }

    /// What a reader of the slave gets now: the bytes of a read, or None
    /// when nothing waits for it. Input the kernel is still handing over is
    /// given a moment to arrive.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn slave_read(slave: &std::fs::File) -> Option<Vec<u8>> {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        if super::poll_input([slave.as_raw_fd()], 200).expect("poll the slave") == [0] {
            return None;
        }
        let mut buffer = [0_u8; 16];
        let mut slave = slave;
        let read = slave.read(&mut buffer).expect("read the slave");
        Some(buffer[..read].to_vec())
    }

    // The end of input is given when none waits, once: a second one would
    // answer a read nobody made yet. It is given again when it was read and
    // when a flush removed it, as prompt code does before it reads. On macOS
    // a new PTY echoes, and the echo of an end of input must not reach the
    // output; the mode stays as the command set it.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn end_of_input_is_given_once_when_none_waits_and_leaves_no_echo() {
        use std::os::fd::AsRawFd;

        let (master, slave) = end_of_input_pty();
        let (master_fd, slave_fd) = (master.as_raw_fd(), slave.as_raw_fd());
        let mode = super::terminal_attrs(master_fd).expect("mode");
        assert_ne!(mode.c_lflag & libc::ECHO, 0, "a new PTY echoes");

        super::give_end_of_input_if_missing(master_fd, slave_fd);
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_eq!(slave_read(&slave), Some(Vec::new()), "no end of input");
        assert_eq!(slave_read(&slave), None, "a second end of input");

        super::give_end_of_input_if_missing(master_fd, slave_fd);
        nix::sys::termios::tcflush(&slave, nix::sys::termios::FlushArg::TCIFLUSH).expect("flush");
        assert_eq!(slave_read(&slave), None, "the flush kept the end of input");
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_eq!(
            slave_read(&slave),
            Some(Vec::new()),
            "no end of input after a flush"
        );

        assert_eq!(
            super::poll_input([master_fd], 200).expect("poll the master"),
            [0],
            "an end of input was echoed to the output"
        );
        let after = super::terminal_attrs(master_fd).expect("mode");
        assert_eq!(
            (after.c_iflag, after.c_oflag, after.c_lflag, after.c_cc),
            (mode.c_iflag, mode.c_oflag, mode.c_lflag, mode.c_cc),
            "giving the end of input changed the mode"
        );
    }

    // In raw mode VEOF is a key, and with VEOF switched off there is no end
    // of input to give: nothing is written.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn end_of_input_is_not_given_in_raw_mode_or_without_a_veof() {
        use std::os::fd::AsRawFd;

        use nix::sys::termios::{SetArg, SpecialCharacterIndices, tcgetattr, tcsetattr};

        let (master, slave) = end_of_input_pty();
        let (master_fd, slave_fd) = (master.as_raw_fd(), slave.as_raw_fd());
        let cooked = tcgetattr(&slave).expect("mode");

        let mut raw = cooked.clone();
        raw.local_flags.remove(LocalFlags::ICANON);
        tcsetattr(&slave, SetArg::TCSANOW, &raw).expect("raw mode");
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_eq!(slave_read(&slave), None, "a key nobody typed in raw mode");

        let mut no_veof = cooked;
        no_veof.control_chars[SpecialCharacterIndices::VEOF as usize] = libc::_POSIX_VDISABLE;
        tcsetattr(&slave, SetArg::TCSANOW, &no_veof).expect("no VEOF");
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_eq!(slave_read(&slave), None, "input without a VEOF");
        // A byte written all the same ends no line, so it would only show in
        // front of the next line end.
        nix::unistd::write(&master, b"\n").expect("write a line end");
        assert_eq!(
            slave_read(&slave),
            Some(b"\n".to_vec()),
            "a byte was written with VEOF switched off"
        );
    }

    // The command can switch the echo on between the test for a missing end
    // of input and the write: prompt code switches it off, reads, and
    // switches it back on. The write must not echo whatever the mode said
    // that was read before it, or macOS puts `^D` and two backspaces into
    // the output. Here a thread switches ECHO on and off without a pause
    // while ends of input are given, each one right after a switch. Every
    // one is read and none reaches the output.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn end_of_input_leaves_no_echo_while_the_command_switches_the_echo() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use nix::sys::termios::{SetArg, tcgetattr, tcsetattr};

        const ROUNDS: usize = 1000;
        let (master, slave) = end_of_input_pty();
        let (master_fd, slave_fd) = (master.as_raw_fd(), slave.as_raw_fd());
        // Ends the other thread also when an assertion fails here.
        struct Done(Arc<AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let switches = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let stop = Done(Arc::clone(&done));
        let command = {
            let slave = slave.try_clone().expect("a second slave descriptor");
            let (switches, done) = (Arc::clone(&switches), Arc::clone(&done));
            std::thread::spawn(move || {
                let mut mode = tcgetattr(&slave).expect("mode");
                while !done.load(Ordering::Relaxed) {
                    mode.local_flags.toggle(LocalFlags::ECHO);
                    tcsetattr(&slave, SetArg::TCSANOW, &mode).expect("switch the echo");
                    switches.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        // What reached the output so far; an echo left there fills its queue.
        let echoed = std::cell::RefCell::new(Vec::new());
        let mut output = std::fs::File::from(master);
        let mut read_output = |wait_ms| {
            let mut buffer = [0_u8; 4096];
            while super::poll_input([master_fd], wait_ms).expect("poll the master") != [0] {
                match output.read(&mut buffer).expect("read the master") {
                    0 => break,
                    read => echoed.borrow_mut().extend_from_slice(&buffer[..read]),
                }
            }
        };
        for round in 0..ROUNDS {
            let seen = switches.load(Ordering::Relaxed);
            while switches.load(Ordering::Relaxed) == seen {
                assert!(!command.is_finished(), "the echo is no longer switched");
                std::thread::yield_now();
            }
            super::give_end_of_input_if_missing(master_fd, slave_fd);
            assert_eq!(
                slave_read(&slave),
                Some(Vec::new()),
                "no end of input in round {round}"
            );
            read_output(0);
        }
        drop(stop);
        command.join().expect("the thread that switches the echo");
        read_output(200);

        let echoed = echoed.into_inner();
        let marks = echoed.windows(2).filter(|mark| mark == b"^D").count();
        assert!(
            echoed.is_empty(),
            "{marks} of {ROUNDS} ends of input were echoed to the output ({} bytes)",
            echoed.len()
        );
    }

    // macOS: after the command went to raw mode and back, the kernel retypes
    // the end of input that waited at the next poll or read of the slave,
    // with echo. The test for a missing end of input polls the slave. That
    // poll must not put the `^D` of the one that waited into the output, and
    // the one that waited must still be read as one end of input.
    #[test]
    #[cfg(target_os = "macos")]
    fn end_of_input_leaves_no_echo_after_raw_mode_and_back_without_a_read() {
        use std::os::fd::AsRawFd;

        use nix::sys::termios::{SetArg, tcgetattr, tcsetattr};

        let (master, slave) = end_of_input_pty();
        let (master_fd, slave_fd) = (master.as_raw_fd(), slave.as_raw_fd());
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        let cooked = tcgetattr(&slave).expect("mode");
        let mut raw = cooked.clone();
        raw.local_flags.remove(LocalFlags::ICANON);
        tcsetattr(&slave, SetArg::TCSANOW, &raw).expect("raw mode");
        tcsetattr(&slave, SetArg::TCSANOW, &cooked).expect("line mode");

        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_eq!(
            super::poll_input([master_fd], 200).expect("poll the master"),
            [0],
            "the end of input that waited was echoed to the output"
        );
        assert_eq!(slave_read(&slave), Some(Vec::new()), "no end of input");
        assert_eq!(slave_read(&slave), None, "a second end of input");
    }

    // The EXTPROC window for a retype is taken only while one is pending: a
    // command that never changes its mode must not see the flag come and go.
    // A master in packet mode gets a packet for each change of EXTPROC. So
    // nothing waits on it after a test with no retype pending, and a packet
    // does after a test with one.
    #[test]
    #[cfg(target_os = "macos")]
    fn end_of_input_test_switches_extproc_only_while_a_retype_is_pending() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        use nix::sys::termios::{SetArg, tcgetattr, tcsetattr};

        let (master, slave) = end_of_input_pty();
        let (master_fd, slave_fd) = (master.as_raw_fd(), slave.as_raw_fd());
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        let packets: libc::c_int = 1;
        // SAFETY: TIOCPKT reads one c_int through the pointer, which is valid
        // for the call.
        let packet_mode = unsafe { libc::ioctl(master_fd, libc::TIOCPKT, &packets) };
        assert_eq!(packet_mode, 0, "packet mode on the master");

        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_eq!(
            super::poll_input([master_fd], 200).expect("poll the master"),
            [0],
            "EXTPROC was switched with no retype pending"
        );

        let cooked = tcgetattr(&slave).expect("mode");
        let mut raw = cooked.clone();
        raw.local_flags.remove(LocalFlags::ICANON);
        tcsetattr(&slave, SetArg::TCSANOW, &raw).expect("raw mode");
        tcsetattr(&slave, SetArg::TCSANOW, &cooked).expect("line mode");
        super::give_end_of_input_if_missing(master_fd, slave_fd);
        assert_ne!(
            super::poll_input([master_fd], 200).expect("poll the master"),
            [0],
            "EXTPROC was not switched for the pending retype"
        );
        let mut packet = [0_u8; 1];
        let read = std::fs::File::from(master)
            .read(&mut packet)
            .expect("read the master");
        assert_eq!(
            (read, packet[0] & libc::TIOCPKT_IOCTL as u8),
            (1, libc::TIOCPKT_IOCTL as u8),
            "the packet does not report a change of the mode"
        );
    }

    // The end of input is written only to a master that takes a byte at
    // once: a write that waited would hold the reader of the session's
    // output. A master in line mode takes no byte while lines fill its input
    // queue. One PTY shows those lines as input that waits, which ends the
    // test for a missing end of input earlier, so the state is staged with
    // two: the master whose queue is full, and the slave of another PTY,
    // which is quiet. Nothing is done to that master: no byte is written and
    // EXTPROC is not switched, which a master in packet mode would report.
    // Once its queue is empty the same call gives the end of input. The test
    // holds that the guard is there and refuses a master with no room; it
    // does not hold that the guard never waits.
    #[test]
    #[cfg(target_os = "macos")]
    fn end_of_input_is_not_written_to_a_master_that_takes_no_byte() {
        use std::os::fd::AsRawFd;

        use nix::sys::termios::{SetArg, tcgetattr, tcsetattr};

        let (master, full_slave) = end_of_input_pty();
        let (_quiet_master, quiet_slave) = end_of_input_pty();
        let (master_fd, quiet_fd) = (master.as_raw_fd(), quiet_slave.as_raw_fd());
        // No echo: what the master reports below is then a packet.
        let mut mode = tcgetattr(&full_slave).expect("mode");
        mode.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&full_slave, SetArg::TCSANOW, &mode).expect("no echo");
        super::set_fd_nonblocking(master_fd).expect("nonblocking master");
        let line = [&[b'x'; 99][..], b"\n"].concat();
        let refused = (0..64).find_map(|_| nix::unistd::write(&master, &line).err());
        assert_eq!(
            refused,
            Some(nix::errno::Errno::EAGAIN),
            "the master still takes bytes after 64 lines"
        );
        let packets: libc::c_int = 1;
        // SAFETY: TIOCPKT reads one c_int through the pointer, which is valid
        // for the call.
        let packet_mode = unsafe { libc::ioctl(master_fd, libc::TIOCPKT, &packets) };
        assert_eq!(packet_mode, 0, "packet mode on the master");

        super::give_end_of_input_if_missing(master_fd, quiet_fd);
        assert_eq!(
            super::poll_input([master_fd], 200).expect("poll the master"),
            [0],
            "EXTPROC was switched on a master that takes no byte"
        );

        // Empty the queue: the lines, then what the last write left of one.
        let mut lines = 0;
        while let Some(read) = slave_read(&full_slave) {
            lines += read.iter().filter(|byte| **byte == b'\n').count();
        }
        assert!(lines > 0, "no line filled the queue");
        nix::unistd::write(&master, b"\n").expect("end the line that was cut");
        while slave_read(&full_slave).is_some() {}
        super::give_end_of_input_if_missing(master_fd, quiet_fd);
        assert_eq!(
            slave_read(&full_slave),
            Some(Vec::new()),
            "no end of input once the master takes a byte"
        );
    }

    // The reader in front of the master gives the end of input to a reader
    // of the terminal that flushed first, while the PTY is quiet, and then
    // returns the output that follows. The flush here comes after the end of
    // input given at once, so only a test after a wait can answer the read.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn end_of_input_reader_answers_a_reader_that_flushed_on_a_quiet_pty() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;

        let pty = nix::pty::openpty(None, None).expect("openpty");
        let probe = slave_probe(&pty.slave);
        let command = std::thread::spawn(move || {
            let mut slave = std::fs::File::from(pty.slave);
            // The bounds only end the test when no end of input comes.
            let _ = super::poll_input([slave.as_raw_fd()], 10_000);
            nix::sys::termios::tcflush(&slave, nix::sys::termios::FlushArg::TCIFLUSH)
                .expect("flush");
            let mut buffer = [0_u8; 16];
            let answer = match super::poll_input([slave.as_raw_fd()], 10_000) {
                Ok([0]) => None,
                _ => slave.read(&mut buffer).ok(),
            };
            let report: &[u8] = match answer {
                Some(0) => b"end of input",
                _ => b"no end of input",
            };
            slave.write_all(report).expect("report");
            slave
        });

        let master = std::fs::File::from(pty.master);
        let mut reader = super::EndOfInputReader {
            master: master.as_raw_fd(),
            inner: master,
            exit: None,
            slave: probe,
        };
        let mut buffer = [0_u8; 64];
        let read = reader.read(&mut buffer).expect("read the master");
        assert_eq!(
            String::from_utf8_lossy(&buffer[..read]),
            "end of input",
            "the reader of the terminal was not answered"
        );
        drop(command.join().expect("the reader of the terminal"));
    }

    /// The read of an [`super::EndOfInputReader`] on a quiet PTY whose inner
    /// reader reports the end, or None when it is still waiting after ten
    /// seconds.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn quiet_end_of_input_read(
        exit: Option<Arc<std::fs::File>>,
        closed: bool,
    ) -> Option<std::io::Result<usize>> {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let (master, slave) = end_of_input_pty();
        let probe = slave_probe(&slave);
        if closed {
            drop(super::SlaveProbeCloser(Arc::clone(&probe)));
        }
        let (done, read) = mpsc::channel();
        std::thread::spawn(move || {
            let _slave = slave;
            let mut reader = super::EndOfInputReader {
                inner: CountingEof(Arc::default()),
                master: master.as_raw_fd(),
                exit,
                slave: probe,
            };
            let _ = done.send(reader.read(&mut [0_u8; 16]));
        });
        read.recv_timeout(Duration::from_secs(10)).ok()
    }

    // The waits between two tests for a missing end of input end with the
    // child: at the report of its exit, and without one, once the waiter has
    // closed the slave. The read is then the inner reader's, which ends the
    // session.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn end_of_input_reader_leaves_the_read_to_its_inner_reader_at_the_child_exit() {
        let reported = quiet_end_of_input_read(Some(Arc::new(reported_exit())), false);
        assert!(
            matches!(reported, Some(Ok(0))),
            "the report of the child's exit did not end the wait: {reported:?}"
        );
        let closed = quiet_end_of_input_read(None, true);
        assert!(
            matches!(closed, Some(Ok(0))),
            "the closed slave did not end the wait: {closed:?}"
        );
    }

    // The slave descriptor of a session with no terminal on stdin takes the
    // place of the one portable-pty opened: the output of a child that has
    // already exited is still read, and the waiter closes the descriptor
    // when the child has exited. Kept longer, it would keep the master from
    // reporting the end on Linux.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn waiter_closes_the_sessions_own_slave_descriptor_at_the_child_exit() {
        use std::io::Read;

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let master_fd = pair.master.as_raw_fd().expect("master fd");
        let mut builder = portable_pty::CommandBuilder::new("printf");
        builder.arg("short-lived output");
        builder.cwd("/");
        let mut child =
            super::spawn_with_pty_slave(&builder, &*pair.master, false, &[]).expect("spawn printf");
        // Let the child write and exit while the parent still holds the slave.
        std::thread::sleep(Duration::from_millis(300));
        let probe = super::SlaveProbe::open(&*pair.master).expect("open the slave");
        super::close_slave_after_child_exit(
            pair.slave,
            child.process_id(),
            Some(Arc::clone(&probe)),
        );

        let mut reader = pair.master.try_clone_reader().expect("master reader");
        let mut output = Vec::new();
        let mut buffer = [0u8; 256];
        while output.len() < b"short-lived output".len() {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => output.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // EIO: every slave descriptor is closed (Linux).
                Err(_) => break,
            }
        }
        assert_eq!(output, b"short-lived output");
        let deadline = Instant::now() + Duration::from_secs(10);
        while probe.give_end_of_input_if_missing(master_fd) {
            assert!(
                Instant::now() < deadline,
                "the waiter left the session's slave descriptor open after the child's exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(super::reap_child(&mut child).expect("reap printf").code, 0);

        // A waiter that cannot wait closes at once.
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("openpty");
        let master_fd = pair.master.as_raw_fd().expect("master fd");
        let probe = super::SlaveProbe::open(&*pair.master).expect("open the slave");
        super::close_slave_after_child_exit(pair.slave, None, Some(Arc::clone(&probe)));
        assert!(!probe.give_end_of_input_if_missing(master_fd));
    }

    #[test]
    fn master_write_eio_ends_forwarding_without_failure() {
        // EIO on the PTY master means the slave side is gone: the wrapped child
        // has exited (a paste ending in `exit`, or fast typing). That is the
        // session ending, not an input failure, so the worker must return Ok
        // and let the main loop report the child's own exit code.
        struct ClosedSlaveWriter;
        impl std::io::Write for ClosedSlaveWriter {
            fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut input = Cursor::new(b"y\n".to_vec());
        let mut output = ClosedSlaveWriter;
        let recent_input = Mutex::new(Vec::new());
        let state = Mutex::new(None);
        let mut woke_session = false;
        super::run_input_worker(
            &state,
            || {
                super::forward_stdin_to_pty(
                    &mut input,
                    &mut output,
                    false,
                    super::IoTrace::open(None).expect("trace disabled"),
                    None,
                    &recent_input,
                )
            },
            || woke_session = true,
        );

        assert!(
            !woke_session,
            "a closed slave must not be treated as an input worker failure"
        );
        assert!(
            super::take_input_worker_failure(&state).is_none(),
            "EIO on the PTY master must not surface as a session error"
        );
    }

    #[test]
    fn input_worker_panic_is_reported_and_wakes_the_session() {
        let state = Mutex::new(None);
        let mut woke_session = false;
        super::run_input_worker(
            &state,
            || -> std::io::Result<()> { panic!("injected input worker panic") },
            || woke_session = true,
        );

        assert!(
            woke_session,
            "main PTY loop was not woken after worker panic"
        );
        assert_eq!(
            super::take_input_worker_failure(&state)
                .expect("main PTY loop receives the worker panic")
                .kind(),
            std::io::ErrorKind::Other
        );
    }

    #[test]
    fn signal_restore_state_uses_owned_shared_storage() {
        let source = include_str!("pty.rs");
        let runtime_source = source.split("mod tests").next().unwrap_or(source);

        assert!(
            !runtime_source.contains("AtomicPtr"),
            "signal restoration must not dereference raw pointers into a dropping guard"
        );
        let worker_source = runtime_source
            .split("fn run_input_worker")
            .nth(1)
            .expect("input worker helper exists")
            .split("fn take_input_worker_failure")
            .next()
            .expect("input worker helper has a boundary");
        assert!(
            !worker_source.contains("restore_raw_mode"),
            "detached input workers must leave terminal restoration to the owning teardown"
        );
    }

    #[test]
    fn pty_resize_uses_sigwinch_instead_of_fixed_polling() {
        let source = include_str!("pty.rs");
        let runtime_source = source.split("mod tests").next().unwrap_or(source);

        assert!(runtime_source.contains("SIGWINCH"));
        assert!(!runtime_source.contains("Duration::from_millis(250)"));
    }

    #[test]
    fn pty_size_falls_back_to_standard_terminal_dimensions() {
        assert_eq!(
            super::fallback_pty_size(None),
            portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            }
        );
    }

    #[test]
    fn iterm_shell_integration_guard_removes_nested_iterm_environment() {
        let mut builder = portable_pty::CommandBuilder::new("/bin/zsh");
        builder.env("TERM_PROGRAM", "iTerm.app");
        builder.env("TERM_PROGRAM_VERSION", "3.6.0");
        builder.env("LC_TERMINAL", "iTerm.app");
        builder.env("LC_TERMINAL_VERSION", "3.6.0");
        builder.env("ITERM_SESSION_ID", "w0t0p0");
        builder.env("ITERM_PROFILE", "Default");

        super::apply_iterm_shell_integration_guard(&mut builder, true, true);

        for key in [
            "TERM_PROGRAM",
            "TERM_PROGRAM_VERSION",
            "LC_TERMINAL",
            "LC_TERMINAL_VERSION",
            "ITERM_SESSION_ID",
            "ITERM_PROFILE",
        ] {
            assert!(builder.get_env(key).is_none(), "{key} should be removed");
        }
        for (key, value) in [
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM_PROGRAM_VERSION", "3.6.0"),
            ("LC_TERMINAL", "iTerm.app"),
            ("LC_TERMINAL_VERSION", "3.6.0"),
            ("ITERM_SESSION_ID", "w0t0p0"),
            ("ITERM_PROFILE", "Default"),
        ] {
            let parent_key = format!("PRISMTTY_PARENT_{key}");
            assert_eq!(
                builder.get_env(&parent_key),
                Some(std::ffi::OsStr::new(value)),
                "{parent_key} should preserve {key}"
            );
        }
        assert_eq!(
            builder.get_env("ITERM2_SQUELCH_MARK"),
            Some(std::ffi::OsStr::new("1"))
        );
        assert_eq!(
            builder.get_env("ITERM_SHELL_INTEGRATION_INSTALLED"),
            Some(std::ffi::OsStr::new("prismtty"))
        );
        assert_eq!(
            builder.get_env("PRISMTTY_NESTED_ITERM"),
            Some(std::ffi::OsStr::new("1"))
        );
    }

    #[test]
    fn iterm_shell_integration_guard_keeps_environment_for_non_iterm_or_noninteractive() {
        let mut builder = portable_pty::CommandBuilder::new("/bin/zsh");
        // CommandBuilder seeds itself from the process environment, so clear it
        // first: otherwise an ambient PRISMTTY_PARENT_* (present when the suite
        // runs inside a nested prismtty session) would masquerade as output of
        // the guard under test and fail the is_none() assertions below.
        builder.env_clear();
        builder.env("TERM_PROGRAM", "iTerm.app");
        builder.env("ITERM_SESSION_ID", "w0t0p0");

        super::apply_iterm_shell_integration_guard(&mut builder, true, false);
        assert_eq!(
            builder.get_env("TERM_PROGRAM"),
            Some(std::ffi::OsStr::new("iTerm.app"))
        );
        assert!(builder.get_env("PRISMTTY_PARENT_TERM_PROGRAM").is_none());
        assert!(
            builder
                .get_env("PRISMTTY_PARENT_ITERM_SESSION_ID")
                .is_none()
        );

        super::apply_iterm_shell_integration_guard(&mut builder, false, true);
        assert_eq!(
            builder.get_env("TERM_PROGRAM"),
            Some(std::ffi::OsStr::new("iTerm.app"))
        );
        assert!(builder.get_env("PRISMTTY_PARENT_TERM_PROGRAM").is_none());
        assert!(
            builder
                .get_env("PRISMTTY_PARENT_ITERM_SESSION_ID")
                .is_none()
        );
    }
}
