//! Integration coverage for prismtty's PTY signal handling (AUDIT L14).
//!
//! These tests run the `ptty` binary *inside* a PTY (so it treats its stdin as
//! a terminal and installs its signal handlers), then deliver a real signal to
//! it and assert the wrapped child observes the forwarded signal rather than
//! being orphaned.
#![cfg(unix)]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::Child;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::termios::Termios;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    #[link_name = "revoke"]
    fn revoke_terminal(path: *const libc::c_char) -> libc::c_int;
}

const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const RECEIVE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CAPTURE_BYTE_LIMIT: usize = 1024 * 1024;
const CLEANUP_WAIT_LIMIT: Duration = Duration::from_secs(2);
const THREAD_JOIN_LIMIT: Duration = Duration::from_millis(250);
// A supervised job-control stop lasts until something continues the wrapper,
// so the transition is sampled continuously rather than read after a fixed
// sleep. Nothing in the kernel ends it early: a wrapper started as a job (see
// `spawn_wrapper_as_a_job`) that stops stays stopped until this test, its
// parent, continues it. Some developer machines run security tooling that
// sends SIGCONT to freshly executed binaries (observed here from a root
// daemon, identified through `si_pid`), which truncates the stop and, because
// SIGCONT also discards a pending SIGSTOP, can hide it from any sampler.
const JOB_CONTROL_OBSERVE_LIMIT: Duration = Duration::from_secs(10);
const JOB_CONTROL_SAMPLE_INTERVAL: Duration = Duration::from_millis(5);
const HEARTBEAT_FREEZE_WINDOW: Duration = Duration::from_millis(160);
/// How long to let the wrapper run before stopping it. The SIGCONT senders
/// mentioned above only react to a freshly executed binary, so a stop that
/// starts outside that window is not truncated and the whole transition can
/// be asserted.
const POST_EXEC_SETTLE: Duration = Duration::from_millis(2000);
/// macOS can report a stop that a process raised itself (the wrapper's
/// supervised stop) a moment before the process is suspended, and a continue
/// sent in that moment can be lost: the process then stays suspended until
/// another continue. A test that sends one continue waits this long after it
/// has seen the stop.
const OBSERVED_STOP_SETTLE: Duration = Duration::from_millis(50);
/// How many times in all a stop watch sends its stop to one wrapper when
/// something other than the test continued the wrapper during a try (see
/// `job_change`). Such a try is not judged: a stop that was cut short or
/// hidden says nothing of what the wrapper does when it is left alone. The
/// senders described at `JOB_CONTROL_OBSERVE_LIMIT` react mostly to a program
/// shortly after its start, so the next try on the same wrapper is most
/// often clean. A try in which nothing else continued the wrapper is the
/// verdict, whatever it shows, and a test that expects a stop passes only on
/// a stop it saw.
const STOP_TRIES: u32 = 3;
/// How long a stop watch gives a wrapper around a continue from outside. A
/// stop that such a continue came just ahead of shows within it. A wrapper
/// that such a continue set going again is sent the next stop this long
/// after it is back in raw mode: it has then dropped the stop requests that
/// were queued before its resume, and would drop a new one with them.
const OUTSIDE_CONTINUE_SETTLE: Duration = Duration::from_millis(250);

/// Longer than the second for which a wrapper that was resumed from a stop
/// drops a SIGTTIN or SIGTTOU that reaches it in the foreground (its
/// `STALE_STOP_WINDOW`).
const STALE_STOP_WAIT: Duration = Duration::from_millis(1500);

/// What `job_change` reports of a wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobChange {
    /// It is stopped, by this signal, and the stop was not reported yet.
    Stopped(libc::c_int),
    /// A SIGCONT reached it since its last stop and since the last report.
    /// macOS reports every SIGCONT, also one that met a running process or
    /// that discarded a stop still pending, and one that the process sent
    /// itself the same as one from outside; Linux one that ended a stop.
    Continued,
}

/// One look of a stop watch at `pid`, a child of this test, without waiting
/// for it and without reaping it. A watch that only asks from time to time
/// whether the child is stopped takes a stop that something else ended
/// between two looks for no stop at all (see `JOB_CONTROL_OBSERVE_LIMIT`).
/// The kernel keeps the continue for the parent until it is reported or the
/// child stops again, so a watch that asks for both sees the stop or the
/// continue that ended it, however long it slept, when the continue came
/// half a millisecond or more after the stop showed. An earlier one can be
/// lost on macOS (measured: 1 to 10 of 80 at 0 to 200 microseconds, none of
/// 80 from 500): nothing is reported then, neither stop nor continue, and
/// the process stays suspended until one more SIGCONT while its process
/// state says that it runs, so `process_is_stopped` does not show it
/// either. A watch for a stop then ends at its limit with no stop seen:
/// this report makes that false failure rarer, not impossible.
///
/// A continue that the test did not send makes the try one that is not
/// judged (see `STOP_TRIES`). The report does not name the sender, so on
/// macOS a wrapper that continues itself looks the same as one that
/// something else continued: a wrapper that answers some stop requests with
/// a SIGCONT to itself passes a test that expects a stop on the stop of
/// another try. A wrapper that does so at every stop request is caught by
/// `macos_sigcont_dispositions_stay_unchanged_and_ignore_reaches_exec` in
/// src/cli/pty.rs, whose probe must be seen stopped at its stop request in
/// one of three runs, not by the tests here. One that does so only now and
/// then can pass there as well: a run that was continued is not judged.
fn job_change(pid: libc::pid_t) -> Option<JobChange> {
    // SAFETY: siginfo_t is a plain C struct; all-zero bytes are a valid value that waitid
    // overwrites.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    // SAFETY: `info` is valid for the call. Without WEXITED an exit is not reported, so the
    // child is left to be reaped by its guard.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WSTOPPED | libc::WCONTINUED | libc::WNOHANG,
        )
    };
    assert_eq!(
        result,
        0,
        "waitid for pid {pid}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: waitid returned 0, so `info` is populated; its pid stays 0 when there is nothing
    // to report.
    let (reported, status) = unsafe { (info.si_pid(), info.si_status()) };
    match info.si_code {
        libc::CLD_STOPPED if reported == pid => Some(JobChange::Stopped(status)),
        libc::CLD_CONTINUED if reported == pid => Some(JobChange::Continued),
        _ => None,
    }
}

/// Says that try `tries` of the stop watch of `what` is not judged, or fails
/// the test when it was the last of `STOP_TRIES`.
fn stop_try_is_not_judged(tries: u32, what: &str) {
    assert!(
        tries < STOP_TRIES,
        "{what}: in each of {STOP_TRIES} tries the wrapper or its command got a SIGCONT that \
         this test did not send, from something else or from the wrapper itself, so none of \
         them is a verdict"
    );
    // Past the test harness's capture, so that the output of a test that
    // passes in the end shows it too, and in one write, so that the
    // harness's own lines cannot split it.
    let line = format!(
        "{}: {what}: try {tries} of {STOP_TRIES} is not judged, because the wrapper or its \
         command got a SIGCONT that this test did not send; sending the stop again\n",
        thread::current().name().unwrap_or("a stop watch")
    );
    let _ = std::io::stderr().write_all(line.as_bytes());
}

struct PtyChildGuard {
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    pid: libc::pid_t,
}

impl PtyChildGuard {
    fn new(child: Box<dyn portable_pty::Child + Send + Sync>) -> Self {
        let pid = child.process_id().expect("PTY child pid") as libc::pid_t;
        Self {
            child: Some(child),
            pid,
        }
    }

    fn pid(&self) -> libc::pid_t {
        self.pid
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            let child = self.child.as_mut()?;
            if let Some(status) = child.try_wait().expect("poll PTY child") {
                self.child.take();
                return Some(status.exit_code());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(20)),
            );
        }
    }

    fn terminate_and_wait(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // SAFETY: kill has no memory-safety preconditions; the target is a process this test
        // spawned.
        unsafe {
            libc::kill(-self.pid, libc::SIGKILL);
            libc::kill(self.pid, libc::SIGKILL);
        }
        let _ = child.kill();
        let deadline = Instant::now() + CLEANUP_WAIT_LIMIT;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

impl Drop for PtyChildGuard {
    fn drop(&mut self) {
        self.terminate_and_wait();
    }
}

struct ProcessGuard {
    child: Option<Child>,
}

impl ProcessGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("process still owned")
    }

    fn pid(&self) -> libc::pid_t {
        self.child.as_ref().expect("process still owned").id() as libc::pid_t
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let child = self.child.as_mut()?;
            if let Some(status) = child.try_wait().expect("poll process") {
                self.child.take();
                return Some(status);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(20)),
            );
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.kill();
        let deadline = Instant::now() + CLEANUP_WAIT_LIMIT;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

struct PidGuard {
    pid: Option<libc::pid_t>,
    marker_path: Option<std::path::PathBuf>,
}

impl PidGuard {
    fn from_marker(marker_path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            pid: None,
            marker_path: Some(marker_path.into()),
        }
    }

    fn set(&mut self, pid: libc::pid_t) {
        self.pid = Some(pid);
    }

    fn disarm(&mut self) {
        self.pid = None;
        self.marker_path = None;
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        let marker_pid = self.marker_path.as_ref().and_then(|path| {
            let deadline = Instant::now() + THREAD_JOIN_LIMIT;
            loop {
                if let Some(pid) = std::fs::read_to_string(path).ok().and_then(|contents| {
                    contents
                        .split_whitespace()
                        .next()
                        .and_then(|value| value.parse().ok())
                }) {
                    break Some(pid);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        if let Some(pid) = self.pid.or(marker_pid) {
            // SAFETY: kill has no memory-safety preconditions; the target is a process this test
            // spawned.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

struct CaptureTask {
    receiver: mpsc::Receiver<()>,
    output: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    completion: mpsc::Receiver<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl CaptureTask {
    fn from_master(master: &dyn portable_pty::MasterPty) -> Self {
        let master_fd = master.as_raw_fd().expect("PTY master fd");
        // Close-on-exec: a child started through std `Command` while this copy
        // is open would otherwise keep it for its whole life, and the terminal
        // would not hang up when this test closes its own descriptors.
        // SAFETY: `master_fd` is the open PTY master; F_DUPFD_CLOEXEC returns a fresh descriptor
        // this test owns.
        let reader_fd = unsafe { libc::fcntl(master_fd, libc::F_DUPFD_CLOEXEC, 0) };
        assert!(reader_fd >= 0, "duplicate PTY master fd failed");
        // SAFETY: `reader_fd` is a freshly duplicated descriptor that nothing else owns or closes.
        let reader = unsafe { File::from_raw_fd(reader_fd) };
        Self::from_reader(reader, reader_fd)
    }

    fn from_reader(mut reader: impl Read + Send + 'static, reader_fd: libc::c_int) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let output = Arc::new(Mutex::new(Vec::new()));
        let thread_output = Arc::clone(&output);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let finished = Arc::new(AtomicBool::new(false));
        let thread_finished = Arc::clone(&finished);
        let (completion_tx, completion) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            struct Finished(Arc<AtomicBool>, mpsc::SyncSender<()>);
            impl Drop for Finished {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                    let _ = self.1.try_send(());
                }
            }
            let _finished = Finished(thread_finished, completion_tx);
            let mut buf = [0u8; 256];
            while !thread_stop.load(Ordering::Acquire) {
                let mut poll_fd = libc::pollfd {
                    fd: reader_fd,
                    events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                    revents: 0,
                };
                // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
                let ready = unsafe {
                    libc::poll(
                        &mut poll_fd,
                        1,
                        CAPTURE_POLL_INTERVAL.as_millis() as libc::c_int,
                    )
                };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if ready == 0 {
                    continue;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut output = thread_output
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let remaining = CAPTURE_BYTE_LIMIT.saturating_sub(output.len());
                        if remaining > 0 {
                            output.extend_from_slice(&buf[..n.min(remaining)]);
                        }
                        drop(output);
                        if matches!(
                            sender.try_send(()),
                            Err(mpsc::TrySendError::Disconnected(()))
                        ) {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        Self {
            receiver,
            output,
            stop,
            finished,
            completion,
            thread: Some(thread),
        }
    }

    fn wait_until(&self, timeout: Duration, mut predicate: impl FnMut(&[u8]) -> bool) -> Vec<u8> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let output = self
                    .output
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if predicate(&output) {
                    return output.clone();
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return self
                    .output
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(RECEIVE_POLL_INTERVAL);
            match self.receiver.recv_timeout(wait) {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return self
                        .output
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                }
            }
        }
    }

    fn finished_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.finished)
    }

    fn stop_bounded(&mut self) {
        self.stop.store(true, Ordering::Release);
        let completed = self.completion.recv_timeout(THREAD_JOIN_LIMIT).is_ok()
            || self.finished.load(Ordering::Acquire);
        if completed {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        } else {
            self.thread.take();
        }
    }
}

impl Drop for CaptureTask {
    fn drop(&mut self) {
        self.stop_bounded();
    }
}

struct PtySession {
    child: PtyChildGuard,
    capture: CaptureTask,
}

impl PtySession {
    fn new(
        child: Box<dyn portable_pty::Child + Send + Sync>,
        master: &dyn portable_pty::MasterPty,
    ) -> Self {
        Self {
            child: PtyChildGuard::new(child),
            capture: CaptureTask::from_master(master),
        }
    }

    fn pid(&self) -> libc::pid_t {
        self.child.pid()
    }

    fn capture(&self) -> &CaptureTask {
        &self.capture
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<u32> {
        self.child.wait_for_exit(timeout)
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.child.terminate_and_wait();
        self.capture.stop_bounded();
    }
}

fn wait_for_condition(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(20)),
        );
    }
}

/// True while `pid` is in a stopped process state. The job-control stop is
/// only observable for a few hundred milliseconds, so this must be cheap
/// enough to poll at millisecond granularity: no process is spawned.
#[cfg(target_os = "macos")]
fn process_is_stopped(pid: libc::pid_t) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    // SAFETY: the buffer is a valid, exclusively borrowed proc_bsdshortinfo of the size passed.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return false;
    }
    // SAFETY: proc_pidinfo reported it filled the whole structure.
    unsafe { info.assume_init() }.pbsi_status == libc::SSTOP
}

#[cfg(target_os = "linux")]
fn process_is_stopped(pid: libc::pid_t) -> bool {
    process_state(pid).is_some_and(|(state, _)| state == 'T')
}

/// The state letter and the parent pid of `pid`.
#[cfg(target_os = "linux")]
fn process_state(pid: libc::pid_t) -> Option<(char, libc::pid_t)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The comm field is parenthesised and may contain spaces; state follows it.
    let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
    let state = fields.next()?.chars().next()?;
    Some((state, fields.next()?.parse().ok()?))
}

/// True while the wrapped shell `pid` is stopped with its job. dash starts a
/// simple command such as `sleep` with vfork, and a stop that lands before
/// the vforked child has exec'd stops that child while the shell keeps
/// waiting for it in state D, so the shell never reaches T until the job is
/// continued. Its job is just as frozen then, so a stopped child counts.
#[cfg(target_os = "linux")]
fn shell_job_is_stopped(pid: libc::pid_t) -> bool {
    match process_state(pid) {
        Some(('T', _)) => true,
        Some(('D', _)) => std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .filter_map(process_state)
            .any(|(state, parent)| state == 'T' && parent == pid),
        _ => false,
    }
}

/// bash, the /bin/sh of macOS, starts commands with fork, so the shell
/// itself stops with its job.
#[cfg(target_os = "macos")]
fn shell_job_is_stopped(pid: libc::pid_t) -> bool {
    process_is_stopped(pid)
}

/// True while a child of the shell `pid` is stopped and the shell is not. A
/// stop of the shell's process group stops the shell with its children, so
/// something continued the shell alone, as the senders described at
/// `JOB_CONTROL_OBSERVE_LIMIT` do with a shell that a new binary started.
/// The shell runs its CONT trap only once the command it waits for is over,
/// so the stopped command is all that shows of it.
#[cfg(target_os = "macos")]
fn shell_was_continued_alone(pid: libc::pid_t) -> bool {
    if process_is_stopped(pid) {
        return false;
    }
    let mut children = [0 as libc::pid_t; 16];
    // SAFETY: the buffer is valid for writes of the size passed; entries the call does not
    // fill stay 0.
    unsafe {
        libc::proc_listchildpids(
            pid,
            children.as_mut_ptr().cast(),
            std::mem::size_of_val(&children) as libc::c_int,
        );
    }
    children
        .iter()
        .any(|child| *child > 0 && process_is_stopped(*child))
}

/// Not looked for on Linux, where `shell_job_is_stopped` takes a stopped
/// child of a waiting shell for a stopped job.
#[cfg(not(target_os = "macos"))]
fn shell_was_continued_alone(_pid: libc::pid_t) -> bool {
    false
}

fn process_exists(pid: libc::pid_t) -> bool {
    // SAFETY: kill with signal 0 has no memory-safety preconditions and only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn process_group_exists(pgid: libc::pid_t) -> bool {
    // SAFETY: kill with signal 0 has no memory-safety preconditions and only checks for existence.
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn wait_for_pid_file(path: &std::path::Path, timeout: Duration) -> libc::pid_t {
    let mut pid = None;
    assert!(
        wait_for_condition(timeout, || {
            pid = std::fs::read_to_string(path)
                .ok()
                .and_then(|contents| contents.trim().parse().ok());
            pid.is_some()
        }),
        "pid marker was not written: {}",
        path.display()
    );
    pid.expect("pid parsed")
}

fn wait_for_pid_pair(path: &std::path::Path, timeout: Duration) -> (libc::pid_t, libc::pid_t) {
    let mut pair = None;
    assert!(
        wait_for_condition(timeout, || {
            pair = std::fs::read_to_string(path).ok().and_then(|contents| {
                let mut fields = contents.split_whitespace();
                Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
            });
            pair.is_some()
        }),
        "pid pair marker was not written: {}",
        path.display()
    );
    pair.expect("pid pair parsed")
}

#[test]
fn harness_reaps_child_and_joins_reader_on_early_error() {
    let started = Instant::now();
    let (result, child_pid, reader_finished): (
        Result<(), &'static str>,
        libc::pid_t,
        Arc<AtomicBool>,
    ) = {
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let mut builder = CommandBuilder::new("sh");
        builder.arg("-c");
        builder.arg("trap '' HUP TERM; while true; do sleep 1; done");
        let child = pair
            .slave
            .spawn_command(builder)
            .expect("spawn guarded child");
        drop(pair.slave);
        let session = PtySession::new(child, &*pair.master);
        let child_pid = session.pid();
        let reader_finished = session.capture().finished_flag();

        (Err("intentional early error"), child_pid, reader_finished)
    };

    assert_eq!(result, Err("intentional early error"));
    assert!(
        started.elapsed() < CLEANUP_WAIT_LIMIT + THREAD_JOIN_LIMIT + Duration::from_millis(250),
        "early-error RAII cleanup exceeded its bounded wait"
    );
    assert!(
        wait_for_condition(Duration::from_secs(2), || !process_exists(child_pid)),
        "child survived guard cleanup after an early error"
    );
    assert!(
        reader_finished.load(Ordering::Acquire),
        "capture thread was not joined on the early-error path"
    );
}

#[test]
fn capture_cleanup_is_bounded_when_a_reader_is_stuck() {
    use std::sync::Condvar;

    struct GatedReader {
        file: File,
        entered: Arc<AtomicBool>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Read for GatedReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.entered.store(true, Ordering::Release);
            let (lock, wake) = &*self.gate;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = wake.wait(released).unwrap();
            }
            self.file.read(buffer)
        }
    }

    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid array of two c_int that pipe fills on success.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let read_fd = fds[0];
    let write_fd = fds[1];
    // SAFETY: `write_fd` is our pipe end and the buffer is a valid 1-byte slice.
    assert_eq!(unsafe { libc::write(write_fd, b"x".as_ptr().cast(), 1) }, 1);
    let entered = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let reader = GatedReader {
        // SAFETY: `read_fd` is our pipe end and this File becomes its sole owner.
        file: unsafe { File::from_raw_fd(read_fd) },
        entered: Arc::clone(&entered),
        gate: Arc::clone(&gate),
    };
    let capture = CaptureTask::from_reader(reader, read_fd);
    assert!(
        wait_for_condition(Duration::from_secs(1), || entered.load(Ordering::Acquire)),
        "capture reader did not enter injected blocking read"
    );

    let (drop_tx, drop_rx) = mpsc::sync_channel(1);
    let dropper = thread::spawn(move || {
        drop(capture);
        let _ = drop_tx.send(());
    });
    let bounded = drop_rx.recv_timeout(THREAD_JOIN_LIMIT + Duration::from_millis(250));
    let (lock, wake) = &*gate;
    *lock.lock().unwrap() = true;
    wake.notify_all();
    dropper.join().expect("capture dropper joins after release");
    // SAFETY: `write_fd` is our pipe end, opened above and not used after this close.
    unsafe {
        libc::close(write_fd);
    }

    assert!(bounded.is_ok(), "capture cleanup blocked on a stuck reader");
}

#[test]
fn marker_backed_pid_guard_cleans_an_unrecorded_wrapped_group() {
    let marker = tempfile::NamedTempFile::new().expect("pid marker");
    let marker_path = marker.path().to_path_buf();
    std::fs::remove_file(&marker_path).ok();
    let guard = PidGuard::from_marker(&marker_path);
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new("sh");
    builder.env("PRISMTTY_PID_MARKER", &marker_path);
    builder.arg("-c");
    builder
        .arg("echo $$ > \"$PRISMTTY_PID_MARKER\"; trap '' HUP TERM; while true; do sleep 1; done");
    let mut child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn marker-guarded child");
    drop(pair.slave);
    let child_pid = wait_for_pid_file(&marker_path, Duration::from_secs(2));

    drop(guard);

    assert!(
        wait_for_condition(Duration::from_secs(2), || {
            child.try_wait().ok().flatten().is_some()
        }),
        "marker-backed guard did not terminate and reap its test process"
    );
    assert!(
        !process_exists(child_pid),
        "marker-backed guard left the wrapped process group alive"
    );
}

#[test]
fn interactive_termination_reaps_a_signal_immune_child_group() {
    let runtime = tempfile::tempdir().expect("runtime directory");
    let marker = tempfile::NamedTempFile::new().expect("pid marker");
    let marker_path = marker.path().to_path_buf();
    std::fs::remove_file(&marker_path).ok();
    let mut wrapped_guard = PidGuard::from_marker(&marker_path);
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.arg("-c");
    builder.arg(&config);
    builder.env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"));
    builder.env("PRISMTTY_PID_MARKER", &marker_path);
    builder.arg("sh");
    builder.arg("-c");
    builder.arg(
        "echo $$ > \"$PRISMTTY_PID_MARKER\"; trap '' HUP INT QUIT TERM USR1 USR2; sh -c 'trap \"\" HUP INT QUIT TERM USR1 USR2; while true; do sleep 1; done' & descendant=$!; echo \"$$ $descendant\" > \"$PRISMTTY_PID_MARKER\"; echo READY; wait",
    );
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);
    let ready = ptty
        .capture()
        .wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapped child reached READY"
    );

    let (wrapped_pid, descendant_pid) = wait_for_pid_pair(&marker_path, Duration::from_secs(2));
    wrapped_guard.set(wrapped_pid);
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(ptty.pid(), libc::SIGTERM) }, 0);

    assert_eq!(
        ptty.wait_for_exit(Duration::from_secs(5)),
        Some(128 + libc::SIGTERM as u32),
        "interactive wrapper did not report signal-style termination"
    );
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !process_exists(wrapped_pid)
                && !process_exists(descendant_pid)
                && !process_group_exists(wrapped_pid)
        }),
        "interactive wrapped child group survived wrapper termination"
    );
    wrapped_guard.disarm();
}

#[test]
fn noninteractive_termination_reaps_a_signal_immune_child_group() {
    use std::process::{Command, Stdio};

    let runtime = tempfile::tempdir().expect("runtime directory");
    let marker = tempfile::NamedTempFile::new().expect("pid marker");
    let marker_path = marker.path().to_path_buf();
    std::fs::remove_file(&marker_path).ok();
    let mut wrapped_guard = PidGuard::from_marker(&marker_path);
    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ptty"));
    command
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .arg("-c")
        .arg(&config)
        .env("PRISMTTY_PID_MARKER", &marker_path)
        .arg("sh")
        .arg("-c")
        .arg(
            "echo $$ > \"$PRISMTTY_PID_MARKER\"; trap '' HUP INT QUIT TERM USR1 USR2; sh -c 'trap \"\" HUP INT QUIT TERM USR1 USR2; while true; do sleep 1; done' & descendant=$!; echo \"$$ $descendant\" > \"$PRISMTTY_PID_MARKER\"; wait",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A wrapper that inherited SIGTERM ignored or blocked keeps it so, and
    // the test's SIGTERM would then reach nothing.
    start_with_signals(&mut command, Leader::Inherited, &at_default(&TEST_SIGNALS));
    let ptty = command.spawn().expect("spawn noninteractive ptty");
    let mut ptty = ProcessGuard::new(ptty);
    let (wrapped_pid, descendant_pid) = wait_for_pid_pair(&marker_path, Duration::from_secs(10));
    wrapped_guard.set(wrapped_pid);
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(ptty.pid(), libc::SIGTERM) }, 0);

    let status = ptty
        .wait_for_exit(Duration::from_secs(5))
        .expect("noninteractive wrapper exits after SIGTERM");
    assert_eq!(
        status.code(),
        Some(128 + libc::SIGTERM),
        "noninteractive wrapper did not report signal-style termination"
    );
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !process_exists(wrapped_pid)
                && !process_exists(descendant_pid)
                && !process_group_exists(wrapped_pid)
        }),
        "noninteractive wrapped child group survived wrapper termination"
    );
    wrapped_guard.disarm();
}

/// A wrapped command killed by a real-time signal reports `128 + signal`,
/// like any other signal death. Linux only: macOS has no real-time signals.
#[cfg(target_os = "linux")]
#[test]
fn child_killed_by_a_real_time_signal_reports_128_plus_signal() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    let home = tempfile::tempdir().expect("scratch home");
    let config = home.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    for signal in [50, 64] {
        let script = format!("kill -{signal} $$");
        let bare = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .status()
            .expect("run sh without the wrapper");
        assert_eq!(
            bare.signal(),
            Some(signal),
            "control: sh without the wrapper did not die from signal {signal}"
        );

        let stderr_path = home.path().join(format!("stderr-{signal}"));
        let ptty = Command::new(env!("CARGO_BIN_EXE_ptty"))
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"))
            .arg("-c")
            .arg(&config)
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&stderr_path).expect("stderr file"))
            .spawn()
            .expect("spawn noninteractive ptty");
        let mut ptty = ProcessGuard::new(ptty);
        let status = ptty
            .wait_for_exit(Duration::from_secs(10))
            .expect("wrapper exits after its command was killed");
        let stderr = std::fs::read_to_string(&stderr_path).expect("read stderr");
        assert_eq!(
            (status.code(), stderr.as_str()),
            (Some(128 + signal), ""),
            "wrapped command killed by signal {signal}"
        );
    }
}

/// A signal the caller ignored (`nohup`, or `cmd &` in a non-interactive
/// shell) stays ignored: the wrapper must not catch it and end the job.
#[test]
fn inherited_ignored_signals_do_not_terminate_the_wrapped_job() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let marker_dir = tempfile::tempdir().expect("marker directory");
    let pid_path = marker_dir.path().join("child.pid");
    let done_path = marker_dir.path().join("done");
    let mut wrapped_guard = PidGuard::from_marker(&pid_path);
    let config = marker_dir.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ptty"));
    command
        .env("PRISMTTY_RUNTIME_DIR", marker_dir.path().join("runtime"))
        .arg("-c")
        .arg(&config)
        .env("PRISMTTY_PID_MARKER", &pid_path)
        .env("PRISMTTY_DONE_MARKER", &done_path)
        .arg("sh")
        .arg("-c")
        .arg("echo $$ > \"$PRISMTTY_PID_MARKER\"; sleep 1; echo done > \"$PRISMTTY_DONE_MARKER\"")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: signal is async-signal-safe and runs in the forked child before exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut ptty = ProcessGuard::new(command.spawn().expect("spawn ptty"));
    wrapped_guard.set(wait_for_pid_file(&pid_path, Duration::from_secs(10)));

    for signal in [libc::SIGHUP, libc::SIGINT] {
        // SAFETY: kill has no memory-safety preconditions; the target is a process this test
        // spawned.
        assert_eq!(unsafe { libc::kill(ptty.pid(), signal) }, 0);
    }

    let status = ptty
        .wait_for_exit(Duration::from_secs(10))
        .expect("wrapper exits when the job finishes");
    assert_eq!(
        status.code(),
        Some(0),
        "an ignored signal ended the wrapped job"
    );
    assert_eq!(
        std::fs::read_to_string(&done_path).ok().as_deref(),
        Some("done\n"),
        "the wrapped job did not finish"
    );
    wrapped_guard.disarm();
}

/// A wrapper started as a session leader with no controlling terminal but a
/// terminal on stdin (`setsid ptty ...`) must not take the wrapped command's
/// PTY as its own controlling terminal: the child then cannot claim it, the
/// spawn fails, and the PTY hangup kills the wrapper. Linux only, since BSD
/// kernels never assign a controlling terminal on open.
#[cfg(target_os = "linux")]
#[test]
fn session_leader_without_controlling_terminal_runs_the_command() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    let runtime = tempfile::tempdir().expect("runtime directory");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(pair.master.tty_name().expect("outer PTY tty name"))
        .expect("open outer slave tty");
    let capture = CaptureTask::from_master(&*pair.master);
    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ptty"));
    command
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .arg("-c")
        .arg(&config)
        .args(["sh", "-c", "echo CHILD-RAN"])
        .stdin(Stdio::from(tty.try_clone().expect("stdin tty")))
        .stdout(Stdio::from(tty.try_clone().expect("stdout tty")))
        .stderr(Stdio::from(tty.try_clone().expect("stderr tty")));
    // SAFETY: setsid is async-signal-safe and runs in the forked child before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut ptty = ProcessGuard::new(command.spawn().expect("spawn ptty"));
    drop(command);
    drop(tty);

    let status = ptty
        .wait_for_exit(Duration::from_secs(10))
        .expect("session-leader wrapper exits");
    let output = capture.wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"CHILD-RAN")
    });
    assert_eq!(
        status.signal(),
        None,
        "wrapper was killed; output: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(status.code(), Some(0));
    assert!(
        contains_bytes(&output, b"CHILD-RAN"),
        "wrapped command never ran: {:?}",
        String::from_utf8_lossy(&output)
    );
}

/// From a terminal, a script whose `#!` interpreter cannot be run is caught
/// before the spawn, so the message names the bad interpreter and the exit
/// code is the shell's 127. When portable-pty spawned the command here, the
/// child aborted with "fatal runtime error" (exit 134) drawn into the output.
#[test]
fn interactive_script_with_unusable_interpreter_exits_127() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work directory");
    let mut scripts = vec![("crlf.sh", "#!/bin/sh\r\necho ran\r\n")];
    // Linux ends the `#!` line of a short file with no newline at its end.
    // macOS reports ENOEXEC for it instead, and execvp runs it with /bin/sh.
    if cfg!(target_os = "linux") {
        scripts.push(("short.sh", "#!/nonexistent/prismtty-interp"));
    }
    for (name, body) in scripts {
        let script = work.path().join(name);
        std::fs::write(&script, body).expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("script is executable");
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let config = work.path().join("empty.yml");
        std::fs::write(&config, "rules: []\n").expect("empty config");
        let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
        builder.arg("-c");
        builder.arg(&config);
        builder.env("PRISMTTY_RUNTIME_DIR", work.path().join("runtime"));
        builder.cwd(work.path());
        builder.arg(format!("./{name}"));
        let child = pair
            .slave
            .spawn_command(builder)
            .expect("spawn interactive ptty");
        drop(pair.slave);
        let mut ptty = PtySession::new(child, &*pair.master);

        let status = ptty.wait_for_exit(Duration::from_secs(10));
        let output = ptty.capture().wait_until(Duration::from_secs(2), |out| {
            contains_bytes(out, b"bad interpreter")
        });
        assert_eq!(
            status,
            Some(127),
            "{name} output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            contains_bytes(&output, b"bad interpreter"),
            "{name}: the bad interpreter was not reported: {:?}",
            String::from_utf8_lossy(&output)
        );
    }
}

/// From a terminal, an execve that fails after the fork is reported with the
/// shell's exit code and a prismtty message. The child used to abort with
/// "fatal runtime error" (exit 134) instead: portable-pty closed std's
/// exec-error pipe in it. On macOS a program for another CPU type fails there
/// (126); on Linux a script whose interpreter is a script with a missing
/// interpreter (127).
#[test]
fn interactive_exec_failure_after_the_fork_uses_shell_exit_codes() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work directory");
    let config = work.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("config writes");
    let (program, code) = if cfg!(target_os = "linux") {
        let inner = work.path().join("inner");
        std::fs::write(&inner, "#!/nonexistent/prismtty-interp\n").expect("write inner");
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755))
            .expect("inner is executable");
        let outer = work.path().join("outer.sh");
        std::fs::write(&outer, format!("#!{}\necho ran\n", inner.display())).expect("write outer");
        (outer, 127)
    } else {
        // A 64-bit Mach-O header for PowerPC, which no Mac runs.
        let mut header = Vec::new();
        for word in [0xfeed_facf_u32, 0x0100_0012, 0, 2, 0, 0, 0, 0] {
            header.extend_from_slice(&word.to_le_bytes());
        }
        header.resize(header.len() + 4096, 0);
        let binary = work.path().join("ppc");
        std::fs::write(&binary, header).expect("write binary");
        (binary, 126)
    };
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("program is executable");

    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.env_clear();
    builder.env("HOME", work.path());
    builder.env("PRISMTTY_RUNTIME_DIR", work.path().join("runtime"));
    builder.env("PATH", "/usr/bin:/bin");
    builder.cwd(work.path());
    builder.arg("--config");
    builder.arg(&config);
    builder.arg("--");
    builder.arg(&program);
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);

    let status = ptty.wait_for_exit(Duration::from_secs(10));
    let output = ptty.capture().wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"Unable to spawn")
    });
    assert_eq!(status, Some(code), "{:?}", String::from_utf8_lossy(&output));
    assert!(
        contains_bytes(&output, b"prismtty: PTY error: Unable to spawn"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    // Not "fatal runtime error": the highlighter would color "error".
    assert!(
        !contains_bytes(&output, b"output.write(&bytes)"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

/// From a terminal too, a descriptor the caller hands the wrapped command on
/// purpose (`cmd 3<file`, a process substitution) reaches it as it does
/// without the wrapper, and nothing prismtty opens itself joins it: the
/// command lists the same descriptors as when the shell runs it directly,
/// with `--trace-io` on as well.
#[test]
fn interactive_command_inherits_exactly_the_callers_extra_descriptors() {
    let home = tempfile::tempdir().expect("home");
    let config = home.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("config writes");
    let fd7 = home.path().join("fd7.out");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new("/bin/sh");
    builder.env_clear();
    builder.env("HOME", home.path());
    builder.env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"));
    builder.env("PATH", "/usr/bin:/bin");
    builder.env("PTTY", env!("CARGO_BIN_EXE_ptty"));
    builder.env("CONFIG", &config);
    builder.env("TRACE", home.path().join("trace.log"));
    builder.env("FD7", &fd7);
    builder.args([
        "-c",
        "list='echo via-fd7 >&7; echo fd-list; exec ls /dev/fd'; \
         echo direct-start; /bin/sh -c \"$list\" 7>>\"$FD7\"; echo direct-end; \
         echo plain-start; \"$PTTY\" --config \"$CONFIG\" -- /bin/sh -c \"$list\" 7>>\"$FD7\"; \
         echo plain-end=$?; \
         echo traced-start; \"$PTTY\" --config \"$CONFIG\" --trace-io \"$TRACE\" -- \
         /bin/sh -c \"$list\" 7>>\"$FD7\"; echo traced-end=$?",
    ]);
    let child = pair.slave.spawn_command(builder).expect("spawn shell");
    drop(pair.slave);
    let mut shell = PtySession::new(child, &*pair.master);

    let status = shell.wait_for_exit(Duration::from_secs(20));
    let output = shell.capture().wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"traced-end=")
    });
    let text = String::from_utf8_lossy(&output).replace('\r', "");
    assert_eq!(status, Some(0), "{text:?}");
    let listed = |start: &str, end: &str| -> Vec<u32> {
        // Sorted: on a terminal `ls` fills columns, so with enough
        // descriptors to need a second row the words are not in order.
        let mut fds: Vec<u32> = text
            .split(start)
            .nth(1)
            .and_then(|rest| rest.split(end).next())
            .and_then(|run| run.split("fd-list").nth(1))
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|word| word.parse().ok())
            .collect();
        fds.sort_unstable();
        fds
    };
    let direct = listed("direct-start", "direct-end");
    assert!(direct.contains(&7), "direct: {text:?}");
    assert_eq!(listed("plain-start", "plain-end=0"), direct, "{text:?}");
    assert_eq!(listed("traced-start", "traced-end=0"), direct, "{text:?}");
    assert_eq!(
        std::fs::read_to_string(&fd7).expect("fd 7 output"),
        "via-fd7\n".repeat(3),
        "{text:?}"
    );
}

/// A current directory the user cannot enter makes the wrapped command start
/// in the home directory, from a terminal and with stdin redirected. As in
/// portable-pty's spawn, a HOME that is not UTF-8 is passed over for the home
/// directory in the passwd database.
#[test]
fn command_from_an_unenterable_directory_starts_in_the_passwd_home() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        // root can enter any directory, so nothing falls back.
        return;
    }
    // SAFETY: passwd is a plain C struct that getpwuid_r fills before it is read.
    let mut entry = unsafe { std::mem::zeroed::<libc::passwd>() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call and the buffer length is its own;
    // getpwuid_r is the thread-safe lookup, as other tests spawn concurrently.
    let result = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if result != 0 || found.is_null() || entry.pw_dir.is_null() {
        // No passwd entry or home (some containers): nothing to compare with.
        return;
    }
    // SAFETY: getpwuid_r succeeded, so pw_dir points into `buffer` at a
    // NUL-terminated string.
    let passwd_home = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    let Ok(passwd_home) = std::fs::canonicalize(OsStr::from_bytes(passwd_home.to_bytes())) else {
        // A home directory that does not exist (packaging sandboxes).
        return;
    };
    let work = tempfile::tempdir().expect("work directory");
    let locked = work.path().join("locked");
    std::fs::create_dir(&locked).expect("locked directory");
    let config = work.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("config writes");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new("/bin/sh");
    builder.env_clear();
    builder.env(
        "HOME",
        OsStr::from_bytes(b"/nonexistent/prismtty-home-\xff"),
    );
    builder.env("PRISMTTY_RUNTIME_DIR", work.path().join("runtime"));
    builder.env("PATH", "/usr/bin:/bin");
    builder.env("PTTY", env!("CARGO_BIN_EXE_ptty"));
    builder.env("CONFIG", &config);
    builder.env("LOCKED", &locked);
    builder.cwd(work.path());
    builder.args([
        "-c",
        "show='echo \"cwd=$(/bin/pwd -P)\"'; cd \"$LOCKED\" && chmod 000 . || exit 9; \
         \"$PTTY\" --config \"$CONFIG\" -- /bin/sh -c \"$show\"; echo terminal=$?; \
         \"$PTTY\" --config \"$CONFIG\" -- /bin/sh -c \"$show\" </dev/null; echo redirected=$?; \
         chmod 755 \"$LOCKED\"",
    ]);
    let child = pair.slave.spawn_command(builder).expect("spawn shell");
    drop(pair.slave);
    let mut shell = PtySession::new(child, &*pair.master);

    let status = shell.wait_for_exit(Duration::from_secs(20));
    let output = shell.capture().wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"redirected=")
    });
    let raw = String::from_utf8_lossy(&output).replace('\r', "");
    let mut text = String::new();
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            // Drop a CSI sequence: the highlighter may color the path.
            if chars.next() == Some('[') {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        text.push(ch);
    }
    let expected = format!("cwd={}\n", passwd_home.display());
    assert_eq!(status, Some(0), "{text:?}");
    assert_eq!(
        text.matches(&expected).count(),
        2,
        "{expected:?} in {text:?}"
    );
    for line in ["terminal=0", "redirected=0"] {
        assert!(text.contains(line), "{line} missing: {text:?}");
    }
}

/// In an iTerm2 session the wrapped shell must not see the variables that
/// turn iTerm2's shell integration on a second time: they move to
/// PRISMTTY_PARENT_* and the session is marked as nested. SHELL is set, as
/// for any wrapped command.
#[test]
fn interactive_command_gets_the_iterm_guard_environment() {
    let home = tempfile::tempdir().expect("home");
    let config = home.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("config writes");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.env_clear();
    builder.env("HOME", home.path());
    builder.env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"));
    builder.env("PATH", "/usr/bin:/bin");
    builder.env("TERM_PROGRAM", "iTerm.app");
    builder.env("LC_TERMINAL", "iTerm.app");
    builder.env("ITERM_SESSION_ID", "w0t0p0:prismtty-test");
    builder.arg("--config");
    builder.arg(&config);
    builder.args(["--", "/usr/bin/env"]);
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);

    let status = ptty.wait_for_exit(Duration::from_secs(10));
    let output = ptty.capture().wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"PRISMTTY_NESTED_ITERM=")
    });
    let text = String::from_utf8_lossy(&output).replace('\r', "");
    assert_eq!(status, Some(0), "{text:?}");
    let env: Vec<&str> = text.lines().collect();
    for line in [
        "PRISMTTY_PARENT_TERM_PROGRAM=iTerm.app",
        "PRISMTTY_PARENT_LC_TERMINAL=iTerm.app",
        "PRISMTTY_PARENT_ITERM_SESSION_ID=w0t0p0:prismtty-test",
        "ITERM_SHELL_INTEGRATION_INSTALLED=prismtty",
        "ITERM2_SQUELCH_MARK=1",
        "PRISMTTY_NESTED_ITERM=1",
        "PATH=/usr/bin:/bin",
    ] {
        assert!(env.contains(&line), "{line} missing: {text:?}");
    }
    for name in ["TERM_PROGRAM=", "LC_TERMINAL=", "ITERM_SESSION_ID="] {
        assert!(
            !env.iter().any(|line| line.starts_with(name)),
            "{name} reached the command: {text:?}"
        );
    }
    assert!(
        env.iter()
            .any(|line| line.len() > "SHELL=".len() && line.starts_with("SHELL=")),
        "SHELL missing: {text:?}"
    );
}

/// The ending signals the test below sends, by the names `trap` takes.
const HANDLED_ENDS: [(libc::c_int, &str); 9] = [
    (libc::SIGTERM, "TERM"),
    (libc::SIGHUP, "HUP"),
    (libc::SIGQUIT, "QUIT"),
    (libc::SIGINT, "INT"),
    (libc::SIGALRM, "ALRM"),
    (libc::SIGVTALRM, "VTALRM"),
    (libc::SIGPROF, "PROF"),
    (libc::SIGXCPU, "XCPU"),
    (libc::SIGXFSZ, "XFSZ"),
];

/// By when, after the signal, the command's handler must be about to exit
/// for its exit code to be owed: well inside the wrapper's two-second grace.
const HANDLED_BY: Duration = Duration::from_millis(1500);

/// What one round of the test below saw after it sent its signal, for its
/// failure messages: when the command's handler started and when it was
/// about to exit, when the wrapper exited, and how.
#[derive(Debug)]
struct HandledEnd {
    started: Option<Duration>,
    exiting: Option<Duration>,
    wrapper_exited: Option<Duration>,
    status: Option<(Option<i32>, Option<i32>)>,
}

/// Sends `name` to a wrapper whose command handles it and exits 0, and
/// records what happened. The terminal must be restored at once.
///
/// The command waits on the `wait` builtin, which a trapped signal ends at
/// once, for a child that ignores the ending signals; the wrapper kills that
/// child with the rest of the group once the command has exited. Had the
/// command waited on a foreground child, it would run its handler only once
/// that child, which gets the signal too, was gone, and a child killed by
/// SIGQUIT, SIGXCPU or SIGXFSZ dumps core first: on the Ubuntu runners
/// through systemd-coredump, which can take seconds, past the grace.
fn handled_end(
    signal: libc::c_int,
    name: &'static str,
    earlier: &[(&str, HandledEnd)],
) -> HandledEnd {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let names = HANDLED_ENDS.map(|(_, name)| name).join(" ");
    let mut session = OnTerminal::start(
        &scratch,
        &[],
        &format!(
            "trap 'echo started > \"$SCRATCH/started\"; sleep 0.3; echo exiting > \"$SCRATCH/exiting\"; exit 0' {names}; \
             trap > \"$SCRATCH/traps\"; \
             (trap '' {names}; echo READY; exec sleep 10) & wait $!"
        ),
    );
    let traps = std::fs::read_to_string(scratch.path("traps")).unwrap_or_default();
    assert!(
        traps.lines().any(|line| line.contains("exiting")
            && line
                .split_whitespace()
                .last()
                .is_some_and(|last| last.strip_prefix("SIG").unwrap_or(last) == name)),
        "the command had no handler for SIG{name} when it was sent: {traps:?}; earlier: {earlier:?}"
    );
    let sent = Instant::now();
    send(session.pid, signal);
    assert!(
        wait_for_condition(Duration::from_secs(1), || session.is_restored()),
        "terminal attributes were not restored after SIG{name}; earlier: {earlier:?}"
    );
    let mut round = HandledEnd {
        started: None,
        exiting: None,
        wrapper_exited: None,
        status: None,
    };
    let seen = |round: &mut HandledEnd, at: Duration| {
        if round.started.is_none() && scratch.path("started").exists() {
            round.started = Some(at);
        }
        if round.exiting.is_none() && scratch.path("exiting").exists() {
            round.exiting = Some(at);
        }
    };
    while sent.elapsed() < Duration::from_secs(6) {
        seen(&mut round, sent.elapsed());
        if let Some(status) = session.exited() {
            let at = sent.elapsed();
            // A marker written just before this check is seen here, by `at`.
            seen(&mut round, at);
            round.wrapper_exited = Some(at);
            round.status = Some((status.signal(), status.code()));
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    round
}

/// The signals that end the wrapper restore the terminal it put in raw mode,
/// and a command that handles one and exits by itself keeps its exit code.
/// SIGUSR1 and SIGUSR2 are messages for the command instead (below). Each
/// round first checks what that exit code depends on, and says which failed.
#[test]
fn ending_signals_restore_raw_terminal_state_and_keep_a_handled_exit_code() {
    let mut rounds: Vec<(&str, HandledEnd)> = Vec::new();
    for (signal, name) in HANDLED_ENDS {
        let round = handled_end(signal, name, &rounds);
        rounds.push((name, round));
        let (_, round) = rounds.last().expect("this round");
        assert!(
            round.started.is_some(),
            "the command never ran its handler for SIG{name}: {rounds:?}"
        );
        assert!(
            round.exiting.is_some_and(|at| at < HANDLED_BY),
            "the command's handler for SIG{name} was not about to exit within {HANDLED_BY:?} \
             of the signal, too close to the wrapper's two-second grace to owe its code: {rounds:?}"
        );
        assert!(
            round.wrapper_exited.is_some(),
            "the wrapper did not exit within 6 s of SIG{name}: {rounds:?}"
        );
        assert_eq!(
            round.status,
            Some((None, Some(0))),
            "the command exited 0 by itself within {HANDLED_BY:?} of SIG{name}, and the \
             wrapper did not return that 0: {rounds:?}"
        );
    }
}

/// A terminating signal ends the session through `_exit`, which skips the
/// destructor that removes the session's pid file, so each closed window or
/// `kill` used to leave one behind in `pids.d`. Here the command dies at
/// once, and the read loop, which owns the registration, usually returns
/// and drops it before the signal watcher's `_exit`: its destructor removes
/// the file then, and this test fails only when neither removes it. The
/// test after it keeps the read loop from returning, so that only the
/// removal before `_exit` can.
fn assert_pid_file_removed_after(signal: libc::c_int) {
    use std::os::unix::fs::PermissionsExt;

    let runtime_dir = tempfile::tempdir().expect("runtime directory");
    // A temporary directory takes its mode from the umask, and a runtime
    // directory that the group can write to is refused.
    std::fs::set_permissions(runtime_dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("runtime directory mode");
    let marker_dir = tempfile::tempdir().expect("signal child marker directory");
    let child_pid_path = marker_dir.path().join("child.pid");
    let mut child_guard = PidGuard::from_marker(&child_pid_path);
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let config = marker_dir.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.arg("-c");
    builder.arg(&config);
    builder.env("PRISMTTY_RUNTIME_DIR", runtime_dir.path());
    builder.env("PRISMTTY_CHILD_PID", &child_pid_path);
    builder.arg("sh");
    builder.arg("-c");
    builder.arg("echo $$ > \"$PRISMTTY_CHILD_PID\"; echo READY; exec sleep 1000");
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);
    let ready = ptty
        .capture()
        .wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapped child reached READY"
    );
    child_guard.set(wait_for_pid_file(&child_pid_path, Duration::from_secs(2)));
    let pid_file = runtime_dir
        .path()
        .join("pids.d")
        .join(ptty.pid().to_string());
    assert!(
        pid_file.is_file(),
        "the session did not register: {}",
        pid_file.display()
    );

    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(ptty.pid(), signal) }, 0);
    assert_eq!(
        ptty.wait_for_exit(Duration::from_secs(5)),
        Some(128 + signal as u32),
        "interactive wrapper did not report signal-style termination"
    );
    assert!(
        !pid_file.exists(),
        "signal {signal} left the session's pid file behind"
    );
    child_guard.disarm();
}

#[test]
fn terminating_signals_remove_the_session_pid_file() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        assert_pid_file_removed_after(signal);
    }
}

/// The same end when only the removal before `_exit` can remove the pid
/// file. The wrapper's terminal is full and nobody reads it. The command
/// answers the signal with one short line and then dies from that signal.
/// The read loop has the line before the command is gone (macOS holds a
/// session leader's exit until its terminal's output is read; on Linux the
/// read loop takes what is queued before it ends), and it blocks writing
/// the line, so it never returns to drop the registration. The session
/// then ends with `_exit` (the watcher's once it has reaped the command,
/// or the limit's), and only the removal before it can remove the file.
fn assert_pid_file_removed_before_exit_after(signal: libc::c_int, name: &str) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut session = OnTerminal::start(
        &scratch,
        &[],
        &format!(
            "trap 'echo bye; trap - {name}; kill -s {name} $$' {name}; echo READY; \
             sleep 30 & wait $!"
        ),
    );
    session.capture.stop_bounded();
    let mut filler = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&session.tty_path)
        .expect("filler description of the terminal");
    fill(&mut filler);
    let pid_file = scratch.pid_file(session.pid);
    assert!(pid_file.is_file(), "the session did not register");
    send(session.pid, signal);
    let removed = wait_for_condition(Duration::from_millis(5500), || !pid_file.exists());
    // The run says something only if the terminal stayed full until the
    // pid file was gone; reading it again ends that.
    let full = still_full(&mut filler);
    session.read_again();
    let status = session.wait(Duration::from_secs(10));
    assert!(
        full,
        "the terminal was not full when SIG{name} ended the session: {status:?}"
    );
    assert!(removed, "SIG{name} left the session's pid file behind");
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + signal)),
        "SIG{name}"
    );
}

#[test]
fn terminating_signals_remove_the_pid_file_of_a_session_blocked_on_output() {
    for (signal, name) in [(libc::SIGTERM, "TERM"), (libc::SIGHUP, "HUP")] {
        assert_pid_file_removed_before_exit_after(signal, name);
    }
}

fn file_counter(path: &std::path::Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Runs the job-control round for `signal`, and once more if the wrapped
/// child ran while ptty was stopped and nothing had continued ptty (a
/// continue of ptty itself from outside is dealt with in the round, see
/// `STOP_TRIES`). A SIGCONT from outside to the child alone can run it for a
/// moment in one round; ptty continuing it before its own stop would do so
/// in every round, and fails.
fn assert_job_control_stop_resume(signal: libc::c_int) {
    let Some(first) = job_control_round(signal) else {
        return;
    };
    eprintln!("job-control round for signal {signal} runs again: {first}");
    if let Some(second) = job_control_round(signal) {
        panic!(
            "wrapped child kept running while ptty was stopped by signal {signal}, in two \
             rounds: {first}; then {second}"
        );
    }
}

fn resumed_lines(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |contents| {
        contents.lines().filter(|line| *line == "resumed").count()
    })
}

/// The slave of the terminal `master` belongs to, opened without making it
/// this test's controlling terminal.
fn open_slave(master: &dyn portable_pty::MasterPty) -> File {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(master.tty_name().expect("outer PTY tty name"))
        .expect("open outer slave tty")
}

/// Starts `ptty -c <config> -- /bin/sh -c <script>` on the terminal `tty` the
/// way a job-control shell starts a job: in a process group of its own, in
/// this test's session, with this test as its parent. Something in the
/// session can continue such a group, so a stop signal stops the wrapper
/// there; in the group of a session's leader it is discarded (see
/// `assert_stop_is_discarded_in_the_session_leaders_group`). The terminal is
/// the wrapper's stdin, stdout and stderr, and not its controlling terminal.
fn spawn_wrapper_as_a_job(scratch: &Scratch, tty: &File, script: &str) -> ProcessGuard {
    let mut command = scratch.wrapper(&[], script);
    command
        .stdin(tty.try_clone().expect("stdin tty"))
        .stdout(tty.try_clone().expect("stdout tty"))
        .stderr(tty.try_clone().expect("stderr tty"));
    let mut signals = at_default(&TEST_SIGNALS);
    signals.extend(at_default(&JOB_CONTROL_TEST_SIGNALS));
    start_with_signals(&mut command, Leader::Job, &signals);
    let wrapper = ProcessGuard::new(command.spawn().expect("spawn ptty as a job"));
    let pid = wrapper.pid();
    // SAFETY: getpgid and getsid have no memory-safety preconditions.
    let (group, leader) = unsafe { (libc::getpgid(pid), libc::getsid(pid)) };
    assert!(
        group == pid && leader != pid,
        "the wrapper is not a job: pid {pid}, process group {group}, session {leader}"
    );
    wrapper
}

/// One stop and resume of a wrapped shell by `signal`. Returns what was seen
/// when the shell's heartbeat moved while ptty was stopped and nothing had
/// continued ptty, after finishing the round; every other failure panics.
fn job_control_round(signal: libc::c_int) -> Option<String> {
    use nix::sys::termios::{LocalFlags, tcgetattr};

    let scratch = Scratch::new();
    let child_pid_path = scratch.path("child.pid");
    let heartbeat_path = scratch.path("heartbeat");
    let resume_path = scratch.path("resumed");
    let size_path = scratch.path("size");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty = open_slave(&*pair.master);
    let original = tcgetattr(&tty).expect("original tty attrs");
    let mut child_guard = PidGuard::from_marker(&child_pid_path);
    let capture = CaptureTask::from_master(&*pair.master);
    let mut ptty = spawn_wrapper_as_a_job(
        &scratch,
        &tty,
        "trap 'echo resumed >> \"$SCRATCH/resumed\"' CONT; echo $$ > \"$SCRATCH/child.pid\"; echo READY; i=0; while true; do i=$((i+1)); echo $i > \"$SCRATCH/heartbeat\"; stty size > \"$SCRATCH/size\"; sleep 0.03; done",
    );
    let spawned_at = Instant::now();
    drop(pair.slave);
    let pid = ptty.pid();
    let ready = capture.wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapped child reached READY"
    );
    let child_pid = wait_for_pid_file(&child_pid_path, Duration::from_secs(5));
    child_guard.set(child_pid);
    let initial_heartbeat = file_counter(&heartbeat_path).unwrap_or(0);
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            file_counter(&heartbeat_path).is_some_and(|value| value > initial_heartbeat)
        }),
        "wrapped child heartbeat did not start"
    );
    let is_raw = || {
        tcgetattr(&tty)
            .map(|attrs| !attrs.local_flags.contains(LocalFlags::ICANON))
            .unwrap_or(false)
    };
    assert!(
        wait_for_condition(Duration::from_secs(5), is_raw),
        "ptty never entered raw mode before job-control signal {signal}"
    );

    // Stop the wrapper only once it is past the window in which external
    // SIGCONT senders react to a new process; see POST_EXEC_SETTLE.
    let settle = POST_EXEC_SETTLE.saturating_sub(spawned_at.elapsed());
    if !settle.is_zero() {
        thread::sleep(settle);
    }
    let what = format!("the supervised stop for signal {signal}");
    let mut tries = 0;
    let (missed_freeze, stopped_heartbeat) = loop {
        tries += 1;
        // A SIGCONT from before this try did not end its stop.
        let _ = job_change(pid);
        let cont_trap_lines = resumed_lines(&resume_path);
        let heartbeat_before_stop = file_counter(&heartbeat_path).unwrap_or(0);
        // SAFETY: kill has no memory-safety preconditions; the target is a process this test
        // spawned.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);

        // Sample the whole transition instead of waiting for it and then
        // assuming it holds: the kernel reports the wrapper's stop to this
        // test, its parent, the wrapped child must be stopped too, and the
        // terminal must be cooked while that lasts.
        let mut observed_stop = None;
        let mut observed_child_stopped = false;
        let mut observed_cooked_terminal = false;
        // Since when a SIGCONT that this test did not send has reached the
        // wrapper with no stop after it.
        let mut continued_at: Option<Instant> = None;
        // The wrapper is stopped and the wrapped shell was not seen stopped,
        // but its CONT trap ran or a command of it is stopped (see
        // `shell_was_continued_alone`). A stopped wrapper sends no SIGCONT,
        // so something else continued the shell, and can have done so before
        // any look saw its stop. The shell must be seen stopped itself: a
        // wrapper that leaves it running fails in every try.
        let mut shell_continued = false;
        let deadline = Instant::now() + JOB_CONTROL_OBSERVE_LIMIT;
        while Instant::now() < deadline {
            match job_change(pid) {
                Some(JobChange::Stopped(stopped_by)) => {
                    observed_stop = Some(stopped_by);
                    continued_at = None;
                }
                Some(JobChange::Continued) => {
                    // What was seen so far belongs to a stop that is over.
                    observed_stop = None;
                    observed_child_stopped = false;
                    observed_cooked_terminal = false;
                    continued_at = Some(Instant::now());
                }
                None => {}
            }
            if !observed_child_stopped && shell_job_is_stopped(child_pid) {
                observed_child_stopped = true;
            }
            if !observed_cooked_terminal
                && tcgetattr(&tty).is_ok_and(|attrs| {
                    attrs.local_flags.contains(LocalFlags::ICANON)
                        && same_terminal_mode(&attrs, &original)
                })
            {
                observed_cooked_terminal = true;
            }
            if observed_stop.is_some() && observed_child_stopped && observed_cooked_terminal {
                break;
            }
            if continued_at.is_some_and(|at| at.elapsed() >= OUTSIDE_CONTINUE_SETTLE) {
                break;
            }
            if observed_stop.is_some()
                && !observed_child_stopped
                && (resumed_lines(&resume_path) > cont_trap_lines
                    || shell_was_continued_alone(child_pid))
            {
                shell_continued = true;
                break;
            }
            thread::sleep(JOB_CONTROL_SAMPLE_INTERVAL);
        }

        let mut not_judged = continued_at.is_some() || shell_continued;
        let mut missed_freeze = None;
        if !not_judged {
            if observed_stop.is_some() {
                assert_eq!(
                    observed_stop,
                    Some(libc::SIGSTOP),
                    "ptty stopped before completing its supervised job-control transition for signal {signal}"
                );
            }
            assert!(
                observed_stop.is_some(),
                "ptty did not stop through its supervised job-control transition for signal {signal}"
            );
            assert!(
                observed_cooked_terminal,
                "terminal was never cooked around the job-control stop for signal {signal}"
            );
            assert!(
                observed_child_stopped,
                "wrapped child was never stopped while ptty was stopped by signal {signal}"
            );
            // The stop persists until this test resumes the wrapper, so the
            // child must stay frozen: a momentary stop followed by a spurious
            // continue would advance the heartbeat here. A continue of the
            // wrapper from outside in this window ends the try unjudged, as
            // one before it does. When the heartbeat moved without one, what
            // was seen is recorded, with whether the shell's CONT trap ran.
            let frozen_heartbeat = file_counter(&heartbeat_path);
            let resumed_before = resumed_lines(&resume_path);
            thread::sleep(HEARTBEAT_FREEZE_WINDOW);
            let heartbeat_after = file_counter(&heartbeat_path);
            not_judged = job_change(pid) == Some(JobChange::Continued);
            if !not_judged && heartbeat_after != frozen_heartbeat {
                missed_freeze = Some(format!(
                    "heartbeat {frozen_heartbeat:?} then {heartbeat_after:?} though nothing \
                     continued the wrapper, CONT trap lines {resumed_before} then {}",
                    resumed_lines(&resume_path)
                ));
            }
        }
        if !not_judged {
            break (
                missed_freeze,
                file_counter(&heartbeat_path).unwrap_or(heartbeat_before_stop),
            );
        }
        stop_try_is_not_judged(tries, &what);
        if shell_continued {
            // The wrapper is still in its stop.
            // SAFETY: kill has no memory-safety preconditions; the target is a process this
            // test spawned.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        }
        // The wrapper went on as after a resume: it is in raw mode again and
        // its command runs.
        assert!(
            wait_for_condition(Duration::from_secs(5), is_raw),
            "ptty did not return to raw mode after a continue from outside"
        );
        let beat = file_counter(&heartbeat_path);
        assert!(
            wait_for_condition(Duration::from_secs(5), || {
                file_counter(&heartbeat_path) != beat
            }),
            "wrapped child did not go on after a continue from outside"
        );
        thread::sleep(OUTSIDE_CONTINUE_SETTLE);
    };

    let resized = PtySize {
        rows: 31,
        cols: 97,
        ..PtySize::default()
    };
    if signal == libc::SIGTSTP {
        pair.master
            .resize(resized)
            .expect("resize outer PTY while stopped");
    }

    let resumed_before = resumed_lines(&resume_path);
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let resumed_raw = wait_for_condition(Duration::from_secs(5), is_raw);
    if !resumed_raw {
        let diagnostics = capture.wait_until(Duration::from_millis(200), |_| false);
        panic!(
            "ptty did not reapply raw mode after resume; output: {:?}",
            String::from_utf8_lossy(&diagnostics)
        );
    }
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            file_counter(&heartbeat_path).is_some_and(|value| value > stopped_heartbeat)
                && resumed_lines(&resume_path) > resumed_before
        }),
        "wrapped child did not resume after job-control signal {signal}"
    );
    if signal == libc::SIGTSTP {
        assert!(
            wait_for_condition(Duration::from_secs(5), || {
                std::fs::read_to_string(&size_path).is_ok_and(|size| size.trim() == "31 97")
            }),
            "wrapped child did not receive the stopped resize after one observed-stop continue"
        );
    }

    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert_eq!(
        ptty.wait_for_exit(Duration::from_secs(5))
            .and_then(|status| status.code()),
        Some(128 + libc::SIGTERM),
        "ptty exits after cleanup signal"
    );
    assert!(
        wait_for_condition(Duration::from_secs(5), || !process_exists(child_pid)),
        "wrapped child survived cleanup after job-control signal {signal}"
    );
    child_guard.disarm();
    missed_freeze
}

#[test]
fn job_control_signals_restore_stop_and_resume_wrapper_and_child() {
    for signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
        assert_job_control_stop_resume(signal);
    }
}

/// The signals of a job-control stop, and the one that resumes it.
const JOB_CONTROL_TEST_SIGNALS: [libc::c_int; 4] =
    [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGCONT];

/// Watches `pid`, a wrapper that must discard the stop signal it was just
/// sent, for 300 ms. A stop fails the test with `stopped`: one that the
/// kernel reports to this test, its parent, or one that shows in the
/// wrapper's state; `each_look` asserts what else must hold meanwhile.
/// Returns false when something other than this test continued the wrapper
/// since the last `job_change`: that can have ended a stop before any look
/// saw it, so the try is not judged (see `STOP_TRIES`).
///
/// The tests of a discard take every SIGCONT at the wrapper for one that the
/// wrapper did not send, and every one at its command for the end of a stop
/// (see `CONT_WITNESS`): a wrapper that discards the signal sends neither.
/// One that discarded it by a SIGCONT to itself would fail them on macOS,
/// where the kernel reports that one too, with nothing stopped.
fn no_stop_shows(pid: libc::pid_t, stopped: &str, mut each_look: impl FnMut()) -> bool {
    let mut judged = true;
    let sample_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < sample_until {
        match job_change(pid) {
            Some(JobChange::Stopped(_)) => panic!("{stopped}"),
            Some(JobChange::Continued) => judged = false,
            None => {}
        }
        assert!(!process_is_stopped(pid), "{stopped}");
        each_look();
        thread::sleep(JOB_CONTROL_SAMPLE_INTERVAL);
    }
    judged
}

/// For the script of a command that its wrapper must not stop: the command
/// adds a line to `cont` in the scratch directory for each SIGCONT it gets.
/// The wrapper sends its command a SIGCONT only after it stopped it, and
/// passes on none that reaches itself, so a line there says that the command
/// was stopped and that something continued it, the wrapper or something
/// else (see `JOB_CONTROL_OBSERVE_LIMIT`). The looks at the command's state
/// miss a stop that ended between two of them. The shell runs the trap
/// between two commands of its own, once the one it waits for is over: the
/// line is there by the time it starts its second command after the SIGCONT.
const CONT_WITNESS: &str = "trap 'echo cont >> \"$SCRATCH/cont\"' CONT";

/// Fails the test with `stopped` when the command of a wrapper is stopped
/// now, or was stopped and then continued by whatever it was: the shell
/// `command` whose script holds `CONT_WITNESS`, or a command of it that
/// stayed stopped when the shell alone was continued.
fn assert_command_was_not_stopped(scratch: &Scratch, command: libc::pid_t, stopped: &str) {
    assert!(
        !shell_job_is_stopped(command) && !shell_was_continued_alone(command),
        "{stopped}"
    );
    assert_eq!(
        lines_in(scratch, "cont"),
        0,
        "{stopped}, and something continued it: the command got a SIGCONT"
    );
}

/// A wrapper in the process group of its session's leader; here it leads the
/// session of its terminal itself, in the terminal's foreground, as one that
/// a terminal window, tmux, ssh or a container starts directly does. Nothing
/// in that session can continue it, so the kernel would discard `signal` with
/// its default action, and the wrapper discards it too: it and its command
/// are not stopped, the terminal keeps its mode, and the session goes on to
/// its normal end. Through 1.7.4 the wrapper stopped itself and its command
/// with SIGSTOP there, and stayed stopped until a SIGCONT came from outside
/// the session.
fn assert_stop_is_discarded_in_the_session_leaders_group(signal: libc::c_int, name: &str) {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut session = OnTerminal::start_with(
        &scratch,
        &[],
        &format!(
            "trap 'echo got >> \"$SCRATCH/got\"' USR1; {CONT_WITNESS}; echo READY; i=0; \
             until [ -e \"$SCRATCH/go\" ] || [ $i -ge 400 ]; do \
             i=$((i+1)); echo beat >> \"$SCRATCH/beat\"; sleep 0.05; done; \
             [ -e \"$SCRATCH/go\" ] && exit 7; exit 9"
        ),
        &JOB_CONTROL_TEST_SIGNALS,
    );
    let pid = session.pid;
    // SAFETY: getpgid and getsid have no memory-safety preconditions.
    let (group, leader) = unsafe { (libc::getpgid(pid), libc::getsid(pid)) };
    assert_eq!(
        (group, leader),
        (pid, pid),
        "the wrapper does not lead its session and its process group"
    );
    let command = wait_for_pid_file(&scratch.sessions(), Duration::from_secs(5));
    let command_stopped = format!(
        "SIG{name} stopped the command of a wrapper that nothing in its session can continue"
    );
    let raw = session.settings();

    let mut tries = 0;
    let beats = loop {
        tries += 1;
        // A SIGCONT from before this try hid no stop of it.
        let _ = job_change(pid);
        send(pid, signal);
        // The watcher that takes the stop request passes SIGUSR1 on as well,
        // in the order their handlers ran, and a stopped wrapper passes
        // nothing on. The pause lets the stop request be queued first: once
        // the command has the SIGUSR1, the request was taken and did not
        // stop the wrapper. The normal end below fails for a stop that came
        // later all the same.
        thread::sleep(Duration::from_millis(100));
        send(pid, libc::SIGUSR1);
        wait_for_condition(Duration::from_secs(5), || {
            process_is_stopped(pid) || lines_in(&scratch, "got") >= tries as usize
        });
        let beats = lines_in(&scratch, "beat");
        let judged = no_stop_shows(
            pid,
            &format!("SIG{name} stopped a wrapper that nothing in its session can continue"),
            || {
                assert_command_was_not_stopped(&scratch, command, &command_stopped);
                assert!(
                    same_terminal_mode(&session.settings(), &raw),
                    "SIG{name} changed the mode of the terminal of a wrapper that it must not \
                     stop"
                );
            },
        );
        if judged {
            break beats;
        }
        stop_try_is_not_judged(tries, &format!("the discard of SIG{name}"));
        // A wrapper that did stop, and that something else continued, is in
        // the foreground of its terminal here and takes a SIGTTIN or SIGTTOU
        // of the next second for a stale request of that stop: it would not
        // stop at the next try, which would then pass.
        thread::sleep(STALE_STOP_WAIT);
    };
    assert_eq!(
        lines_in(&scratch, "got"),
        tries as usize,
        "each SIGUSR1 sent after a SIG{name} did not reach the command once"
    );
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            lines_in(&scratch, "beat") > beats
        }),
        "the command made no progress after SIG{name}"
    );

    std::fs::write(scratch.path("go"), "").expect("let the command end");
    let status = session.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(7)),
        "SIG{name}: {:?}",
        String::from_utf8_lossy(&session.output())
    );
    // The command ran every trap that was due when it was told to end.
    assert_eq!(lines_in(&scratch, "cont"), 0, "{command_stopped}");
    assert!(
        wait_for_condition(Duration::from_secs(1), || session.is_restored()),
        "the terminal was not given back in its own settings after SIG{name}"
    );
}

#[test]
fn sigtstp_is_discarded_in_the_session_leaders_process_group() {
    assert_stop_is_discarded_in_the_session_leaders_group(libc::SIGTSTP, "TSTP");
}

#[test]
fn sigttin_is_discarded_in_the_session_leaders_process_group() {
    assert_stop_is_discarded_in_the_session_leaders_group(libc::SIGTTIN, "TTIN");
}

#[test]
fn sigttou_is_discarded_in_the_session_leaders_process_group() {
    assert_stop_is_discarded_in_the_session_leaders_group(libc::SIGTTOU, "TTOU");
}

/// A wrapper that leads a session without a controlling terminal, as one that
/// cron, a service manager or ssh without a terminal starts: no terminal has
/// it in its background, and the three stop signals are discarded there too.
/// Through 1.7.4 each of them stopped it.
#[test]
fn stop_signals_are_discarded_in_a_session_without_a_terminal() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let output = scratch.path("output");
    let mut command = scratch.wrapper(
        &[],
        &format!(
            "{CONT_WITNESS}; echo READY; i=0; while [ $i -lt 100 ]; do \
             echo beat >> \"$SCRATCH/beat\"; sleep 0.1; i=$((i+1)); done"
        ),
    );
    command.stdout(File::create(&output).expect("output file"));
    // Runs in the child before what `Redirected` adds.
    start_with_signals(
        &mut command,
        Leader::Session,
        &at_default(&JOB_CONTROL_TEST_SIGNALS),
    );
    let mut run = Redirected::spawn(&scratch, command, output);
    run.wait_for_ready();
    let pid = run.pid;
    // SAFETY: getpgid and getsid have no memory-safety preconditions.
    let (group, leader) = unsafe { (libc::getpgid(pid), libc::getsid(pid)) };
    assert_eq!(
        (group, leader),
        (pid, pid),
        "the wrapper does not lead its session and its process group"
    );
    let command = wait_for_pid_file(&scratch.sessions(), Duration::from_secs(5));

    for (signal, name) in [
        (libc::SIGTSTP, "TSTP"),
        (libc::SIGTTIN, "TTIN"),
        (libc::SIGTTOU, "TTOU"),
    ] {
        let command_stopped = format!(
            "SIG{name} stopped the command of a wrapper that leads a session without a terminal"
        );
        let mut tries = 0;
        loop {
            tries += 1;
            // A SIGCONT from before this try hid no stop of it.
            let _ = job_change(pid);
            send(pid, signal);
            if no_stop_shows(
                pid,
                &format!("SIG{name} stopped a wrapper that leads a session without a terminal"),
                || assert_command_was_not_stopped(&scratch, command, &command_stopped),
            ) {
                break;
            }
            stop_try_is_not_judged(tries, &format!("the discard of SIG{name}"));
        }
    }
    // Two more turns of the command's loop: it runs, and it has run every
    // trap that was due when the last look ended (see `CONT_WITNESS`).
    let beats = lines_in(&scratch, "beat");
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            lines_in(&scratch, "beat") >= beats + 2
        }),
        "the command made no progress after the stop signals"
    );
    assert_command_was_not_stopped(
        &scratch,
        command,
        "a stop signal stopped the command of a wrapper that leads a session without a terminal",
    );
    send(pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{:?}",
        run.output()
    );
}

/// Names the part `leaders_group_stage` plays: `leader` or `job`.
const STAGE_PART: &str = "PTY4_STAGE_PART";

/// A wrapper in the process group of its session's leader that is in the
/// background of its terminal, with its parent in the foreground job: where
/// bash 3.2 puts the process of a process substitution in a pipeline
/// (`cat <(ptty cmd) | cat`). Its parent could continue that group, so the
/// kernel does not take it as orphaned, and sends SIGTTIN again each time the
/// wrapper's read of the terminal restarts. The wrapper must stop there, as it
/// did through 1.7.4 and as a plain program does: a wrapper that discarded
/// the stop would take one SIGTTIN after another in a busy loop.
#[test]
fn a_wrapper_in_the_leaders_group_stops_in_the_background_of_its_terminal() {
    let scratch = Scratch::new();
    let (master, _tty_path, tty) = open_terminal();
    // Declared before the guards below, so the terminal is still read while
    // they end the session.
    let capture = CaptureTask::from_master(&*master);
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    scratch.environment(&mut command);
    command
        .args([
            "--exact",
            "leaders_group_stage",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(STAGE_PART, "leader")
        .stdin(tty.try_clone().expect("stdin tty"))
        .stdout(tty.try_clone().expect("stdout tty"))
        .stderr(tty.try_clone().expect("stderr tty"));
    start_with_signals(
        &mut command,
        Leader::SessionOnTerminal,
        &at_default(&TEST_SIGNALS),
    );
    let stage = ProcessGuard::new(command.spawn().expect("spawn the session leader"));
    let leader = stage.pid();
    // Declared after the leader's guard, so it runs first, while the tree is
    // whole.
    let _sweep = SessionSweep::new(leader, scratch.sessions());
    let output =
        || String::from_utf8_lossy(&capture.wait_until(Duration::ZERO, |_| true)).into_owned();

    let staged = scratch.path("staged");
    assert!(
        wait_for_condition(MARKER_WAIT, || staged.exists()),
        "the staging did not start the wrapper: {:?}",
        output()
    );
    let (wrapper, job) = wait_for_pid_pair(&staged, MARKER_WAIT);
    let master_fd = master.as_raw_fd().expect("the terminal's master");
    // SAFETY: getpgid, getsid and tcgetpgrp have no memory-safety
    // preconditions.
    let ids = unsafe {
        (
            libc::getpgid(wrapper),
            libc::getsid(wrapper),
            libc::getpgid(job),
            libc::getsid(job),
            libc::tcgetpgrp(master_fd),
        )
    };
    assert_eq!(
        ids,
        (leader, leader, job, leader, job),
        "the wrapper's group and session, its parent's group and session, and the terminal's \
         foreground group"
    );
    // The look that `StrandWatch` takes at a job-control shell's group finds
    // a wrapper there by its name: here one is known to be in its leader's.
    // What it finds can also be the wrapper's command, which has the
    // wrapper's name and group until it leaves both on its way to its exec.
    #[cfg(target_os = "macos")]
    assert!(
        wrapper_in_group(leader).is_some(),
        "the strand watch does not know the wrapper in its session leader's group"
    );

    assert!(
        wait_for_condition(JOB_CONTROL_OBSERVE_LIMIT, || process_is_stopped(wrapper)),
        "the wrapper keeps running in the background of its terminal: {:?}",
        output()
    );
    // And it stays stopped. Something that continues a new stop once (see
    // `JOB_CONTROL_OBSERVE_LIMIT`) costs a sample or two; a wrapper in a busy
    // loop is never stopped.
    let (mut samples, mut stopped) = (0u32, 0u32);
    let sample_until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < sample_until {
        samples += 1;
        stopped += u32::from(process_is_stopped(wrapper));
        thread::sleep(JOB_CONTROL_SAMPLE_INTERVAL);
    }
    assert!(
        stopped * 10 >= samples * 9,
        "the wrapper was stopped in only {stopped} of {samples} samples"
    );
}

/// The session leader and the foreground job of the test above, when
/// `STAGE_PART` names the part; as an ordinary test it does nothing.
///
/// `leader` leads the session of the terminal on its stdin and ignores the
/// stop signals, as an interactive shell does: the kernel sends the SIGTTIN
/// for the wrapper's read to the whole process group. It starts `job` in a
/// process group of its own and makes that group the terminal's foreground
/// job. `job` starts the wrapper, which moves into the leader's process group
/// before its exec, and writes the wrapper's pid and its own to
/// `$SCRATCH/staged`. Both parts end by themselves after thirty seconds.
#[test]
fn leaders_group_stage() {
    use std::os::unix::process::CommandExt;

    let Some(part) = std::env::var_os(STAGE_PART) else {
        return;
    };
    let _started = if part == "leader" {
        // SAFETY: signal has no memory-safety preconditions, and SIG_IGN is a
        // valid action for these three.
        unsafe {
            for signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
        settle_fork_handlers();
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "--exact",
                "leaders_group_stage",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(STAGE_PART, "job");
        // Only the child sets its group: macOS can refuse one side when the
        // parent sets it too.
        // SAFETY: the closure runs in the forked child before exec and only
        // calls setpgid, which is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let job = command.spawn().expect("spawn the foreground job");
        // SAFETY: tcsetpgrp has no memory-safety preconditions; the group is
        // the one the job made before its exec.
        let given = unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, job.id() as libc::pid_t) };
        assert_eq!(
            given,
            0,
            "make the job the terminal's foreground job: {}",
            std::io::Error::last_os_error()
        );
        ProcessGuard::new(job)
    } else {
        assert!(
            // SAFETY: tcgetpgrp and getpgrp have no memory-safety
            // preconditions.
            wait_for_condition(Duration::from_secs(5), || unsafe {
                libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp()
            }),
            "the job was not made the terminal's foreground job"
        );
        // SAFETY: getsid has no memory-safety preconditions.
        let leader = unsafe { libc::getsid(0) };
        let mut command =
            std::process::Command::new(std::env::var_os("PTTY").expect("wrapper path"));
        command
            .arg("-c")
            .arg(std::env::var_os("CONFIG").expect("config path"))
            .args([
                "--",
                "/bin/sh",
                "-c",
                "echo $$ >> \"$SCRATCH/sessions\"; exec sleep 30",
            ]);
        let mut signals = at_default(&TEST_SIGNALS);
        signals.extend(at_default(&JOB_CONTROL_TEST_SIGNALS));
        start_with_signals(&mut command, Leader::Inherited, &signals);
        // SAFETY: the closure runs in the forked child before exec and only
        // calls setpgid, which is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, leader) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let wrapper = command.spawn().expect("spawn ptty");
        let scratch =
            std::path::PathBuf::from(std::env::var_os("SCRATCH").expect("scratch directory"));
        // Renamed into place, so the test never reads half of it.
        std::fs::write(
            scratch.join("staged.new"),
            format!("{} {}\n", wrapper.id(), std::process::id()),
        )
        .expect("write the pids");
        std::fs::rename(scratch.join("staged.new"), scratch.join("staged"))
            .expect("publish the pids");
        ProcessGuard::new(wrapper)
    };
    thread::sleep(Duration::from_secs(30));
}

/// Smoke coverage for a stop of a job while its command is already ending.
/// The wrapper is a job in a process group of its own, with the terminal as
/// its stdio and not as its controlling terminal (see
/// `spawn_wrapper_as_a_job`); the `set -m` tests below stop a foreground job
/// on its controlling terminal. The deterministic action test and the
/// bounded stop gate, not this timing sample, pin the macOS give-back
/// behavior.
#[test]
fn a_stop_near_teardown_does_not_strand_the_wrapper() {
    let scratch = Scratch::new();
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty = open_slave(&*pair.master);
    let capture = CaptureTask::from_master(&*pair.master);
    let mut ptty = spawn_wrapper_as_a_job(&scratch, &tty, "echo READY; sleep 0.03");
    drop(pair.slave);
    let pid = ptty.pid();
    let ready = capture.wait_until(Duration::from_secs(5), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapper never became ready"
    );

    // SAFETY: target is the exact wrapper this test started.
    let sent = unsafe { libc::kill(pid, libc::SIGTSTP) } == 0;
    if sent {
        let _ = wait_for_condition(Duration::from_millis(500), || {
            process_is_stopped(pid) || !process_exists(pid)
        });
        if process_is_stopped(pid) {
            thread::sleep(OBSERVED_STOP_SETTLE);
            // SAFETY: target is the exact stopped wrapper.
            unsafe {
                libc::kill(pid, libc::SIGCONT);
            }
        }
    }
    let mut exit = ptty.wait_for_exit(Duration::from_secs(5));
    if exit.is_none() {
        // SAFETY: exact owned wrapper cleanup; continuing first makes a
        // stopped process able to take the termination.
        unsafe {
            libc::kill(pid, libc::SIGCONT);
            libc::kill(pid, libc::SIGTERM);
        }
        exit = ptty.wait_for_exit(Duration::from_secs(5));
    }
    assert_eq!(
        exit.and_then(|status| status.code()),
        Some(0),
        "teardown stop smoke failed"
    );
}

#[test]
fn ordinary_true_sessions_exit_zero_under_two_sigcont_floods() {
    const SESSIONS: usize = 200;
    const FLOOD_LIMIT: Duration = Duration::from_millis(20);
    let config_dir = tempfile::tempdir().expect("flood config directory");
    let config = config_dir.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty flood config");

    for session in 0..SESSIONS {
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
        builder.env("PRISMTTY_RUNTIME_DIR", config_dir.path().join("runtime"));
        builder.arg("-c");
        builder.arg(&config);
        builder.arg("/usr/bin/true");
        let mut child = pair
            .slave
            .spawn_command(builder)
            .expect("spawn interactive ptty");
        drop(pair.slave);
        let pid = child.process_id().expect("wrapper pid") as libc::pid_t;
        let sends = Arc::new(AtomicUsize::new(0));
        let (finished_tx, finished_rx) = mpsc::sync_channel(2);
        let helpers: Vec<_> = (0..2)
            .map(|_| {
                let helper_sends = Arc::clone(&sends);
                let helper_finished = finished_tx.clone();
                thread::spawn(move || {
                    let deadline = Instant::now() + FLOOD_LIMIT;
                    while Instant::now() < deadline {
                        // SAFETY: pid is the exact wrapper this session
                        // spawned and remains unreaped until both helpers end.
                        if unsafe { libc::kill(pid, libc::SIGCONT) } == 0 {
                            helper_sends.fetch_add(1, Ordering::Relaxed);
                        }
                        thread::yield_now();
                    }
                    let _ = helper_finished.send(());
                })
            })
            .collect();
        drop(finished_tx);
        for _ in 0..2 {
            finished_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("SIGCONT helper exceeded its deadline");
        }
        for helper in helpers {
            helper.join().expect("join SIGCONT helper");
        }
        assert!(sends.load(Ordering::Relaxed) > 0, "session {session}");

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll wrapper") {
                break Some(status.exit_code());
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(5));
        };
        if status.is_none() {
            // SAFETY: exact owned wrapper cleanup. Continue first so a
            // stopped wrapper can take the uncatchable signal.
            unsafe {
                libc::kill(pid, libc::SIGCONT);
                libc::kill(pid, libc::SIGKILL);
            }
            let reap_deadline = Instant::now() + CLEANUP_WAIT_LIMIT;
            let mut reaped = false;
            while Instant::now() < reap_deadline {
                if child.try_wait().ok().flatten().is_some() {
                    reaped = true;
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(reaped, "session {session} wrapper was not reaped");
        }
        assert_eq!(status, Some(0), "session {session} exited incorrectly");
    }
}

/// SIGSTOP cannot be caught, so the wrapper stops without restoring the
/// terminal, and a shell resets the terminal to its own cooked mode while the
/// job is stopped. Once continued in the foreground the wrapper must enter raw
/// mode again; otherwise Ctrl-C raises SIGINT in the wrapper and ends the
/// session instead of reaching the wrapped command.
#[test]
fn uncatchable_stop_then_continue_reapplies_raw_mode() {
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};

    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty_name = pair.master.tty_name().expect("outer PTY tty name");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open(tty_name)
        .expect("open outer slave tty");
    let original = tcgetattr(&tty).expect("original tty attrs");
    let marker_dir = tempfile::tempdir().expect("signal child marker directory");
    let child_pid_path = marker_dir.path().join("child.pid");
    let continue_path = marker_dir.path().join("continued");
    let progress_path = marker_dir.path().join("progress");
    let size_path = marker_dir.path().join("size");
    let mut child_guard = PidGuard::from_marker(&child_pid_path);
    let config = marker_dir.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.arg("-c");
    builder.arg(&config);
    builder.env("PRISMTTY_RUNTIME_DIR", marker_dir.path().join("runtime"));
    builder.env("PRISMTTY_CHILD_PID", &child_pid_path);
    builder.env("PRISMTTY_CONTINUED", &continue_path);
    builder.env("PRISMTTY_PROGRESS", &progress_path);
    builder.env("PRISMTTY_SIZE", &size_path);
    builder.arg("sh");
    builder.arg("-c");
    builder.arg(
        "trap '' INT; trap 'echo continued >> \"$PRISMTTY_CONTINUED\"' CONT; echo $$ > \"$PRISMTTY_CHILD_PID\"; echo READY; while true; do stty size > \"$PRISMTTY_SIZE\"; echo resumed >> \"$PRISMTTY_PROGRESS\"; sleep 0.05; done",
    );
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    let spawned_at = Instant::now();
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);
    let pid = ptty.pid();
    let ready = ptty
        .capture()
        .wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapped child reached READY"
    );
    child_guard.set(wait_for_pid_file(&child_pid_path, Duration::from_secs(5)));
    let is_raw = || {
        tcgetattr(&tty)
            .map(|attrs| !attrs.local_flags.contains(LocalFlags::ICANON))
            .unwrap_or(false)
    };
    assert!(
        wait_for_condition(Duration::from_secs(5), is_raw),
        "ptty never entered raw mode"
    );
    // Stop the wrapper only once it is past the window in which external
    // SIGCONT senders react to a new process; see POST_EXEC_SETTLE.
    let settle = POST_EXEC_SETTLE.saturating_sub(spawned_at.elapsed());
    if !settle.is_zero() {
        thread::sleep(settle);
    }

    // A SIGCONT from before the stop did not end it.
    let _ = job_change(pid);
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    let stop = || assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    stop();
    assert!(
        wait_for_condition(Duration::from_secs(5), || match job_change(pid) {
            Some(JobChange::Stopped(_)) => true,
            // Something else continued the wrapper (see `job_change`). The
            // test's subject is what follows a stop that lasts, and SIGSTOP
            // stops the wrapper whatever it does, so it is sent again, each
            // time: no count of tries as in `STOP_TRIES` and no note, the
            // five seconds of this wait are the bound.
            Some(JobChange::Continued) => {
                stop();
                false
            }
            None => false,
        }),
        "ptty did not stop on SIGSTOP"
    );
    tcsetattr(&tty, SetArg::TCSANOW, &original).expect("restore the shell's cooked mode");
    pair.master
        .resize(PtySize {
            rows: 32,
            cols: 98,
            ..PtySize::default()
        })
        .expect("resize outer PTY while wrapper is stopped");
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    assert!(
        wait_for_condition(Duration::from_secs(5), is_raw),
        "ptty did not reapply raw mode after SIGCONT"
    );
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            std::fs::read_to_string(&size_path).is_ok_and(|size| size.trim() == "32 98")
        }),
        "resized PTY was not propagated after the wrapper resumed"
    );
    let progress_after_continue = resumed_lines(&progress_path);
    assert!(
        wait_for_condition(Duration::from_secs(2), || {
            resumed_lines(&progress_path) > progress_after_continue
        }),
        "wrapped child made no progress after the direct continue"
    );
    assert_eq!(
        resumed_lines(&continue_path),
        0,
        "direct continue to the wrapper was forwarded to the child"
    );

    let master_fd = pair.master.as_raw_fd().expect("outer PTY master fd");
    let interrupt = [0x03_u8];
    // SAFETY: `interrupt` is valid for reads of its length and the master stays open for the call.
    let written = unsafe { libc::write(master_fd, interrupt.as_ptr().cast(), interrupt.len()) };
    assert_eq!(written, 1, "write Ctrl-C to the outer terminal");
    assert_eq!(
        ptty.wait_for_exit(Duration::from_millis(500)),
        None,
        "Ctrl-C ended the wrapper instead of reaching the wrapped command"
    );

    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert_eq!(
        ptty.wait_for_exit(Duration::from_secs(5)),
        Some(128 + libc::SIGTERM as u32),
        "ptty exits after cleanup signal"
    );
    child_guard.disarm();
}

/// The shell that runs a `JobControlShell` script. macOS's sh is bash 3.2,
/// which after `set -m` in a non-interactive shell neither hands the terminal
/// to a job on `fg` nor notices that its foreground job stopped. The dash that
/// macOS also ships does both, as do the dash and newer bash behind sh on
/// Linux.
#[cfg(target_os = "macos")]
const JOB_CONTROL_SHELL: &str = "/bin/dash";
#[cfg(not(target_os = "macos"))]
const JOB_CONTROL_SHELL: &str = "sh";

/// What dash prints when a job it starts in the foreground cannot take the
/// terminal. dash and the child it forks for a job both put the job in a
/// process group of its own with `setpgid`. On a loaded Mac the child's call
/// can fail with EPERM: if dash's has not landed yet either, the child's
/// `tcsetpgrp` fails, and it prints this line and exits 2 without running the
/// command; or, with the exec right after, the job can end up in the shell's
/// own process group (see `StrandWatch`). Either way the job start was
/// stranded, and the run does not test what its script means to.
const STRANDED_JOB_LINE: &[u8] = b"Cannot set tty process group";
/// How many times in all a job-control test starts its shell when the job
/// start was stranded.
const JOB_START_ATTEMPTS: u32 = 3;
/// How long a finished run waits for dash's line to reach the capture.
const STRANDED_LINE_GRACE: Duration = Duration::from_millis(100);
/// How often `StrandWatch` looks at the shell's process group: a stranded
/// wrapper lives some 30 to 200 ms before the terminal's EIO ends it.
const STRAND_WATCH_INTERVAL: Duration = Duration::from_millis(10);
/// How long `StrandWatch` keeps looking once the wrapped command has written
/// its pid marker.
const STRAND_WATCH_GRACE: Duration = Duration::from_millis(200);
/// How long a job-control test waits for a pid marker.
const MARKER_WAIT: Duration = Duration::from_secs(10);

/// Runs `script` with `JOB_CONTROL_SHELL -c` as the session leader of a fresh
/// PTY. With `set -m` the shell does job control like an interactive one: it
/// can start the wrapper as a background job and move it between foreground
/// and background. `PTTY` names the wrapper binary, `CONFIG` an empty
/// configuration to pass it with `-c`, and the script should write the
/// wrapper's pid to `$PRISMTTY_WRAPPER_PID` and the wrapped child's
/// to `$PRISMTTY_CHILD_PID` so both can be cleaned up.
struct JobControlShell {
    // Dropped first, so the wrapper and the wrapped child are killed before
    // the shell, whatever state the test left them in.
    _guards: (PidGuard, PidGuard),
    strand_watch: StrandWatch,
    session: PtySession,
    master: Box<dyn portable_pty::MasterPty + Send>,
    wrapper_pid_path: std::path::PathBuf,
    child_pid_path: std::path::PathBuf,
    spawned_at: Instant,
    _marker_dir: tempfile::TempDir,
}

/// Watches the process group of a job-control shell during its job start for
/// a wrapper that runs in it: one whose job start was stranded in the shell's
/// own group (see `STRANDED_JOB_LINE`). The shell leads the session and this
/// test, its parent, is outside it, so that group is orphaned: a wrapper in it
/// that reads the terminal from the background gets EIO and exits within a
/// fraction of a second. So it is looked for every `STRAND_WATCH_INTERVAL`,
/// not once a test has failed, but only until the job has started: walking
/// the process list goes with more of the race it looks for. Each script
/// starts the wrapper once, and the command the wrapper runs writes the child
/// pid marker as it starts, so the wrapper's group is settled by then; the
/// watch ends `STRAND_WATCH_GRACE` after that marker. The race is one of
/// macOS; elsewhere nothing is watched.
struct StrandWatch {
    found: Arc<AtomicI32>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl StrandWatch {
    fn start(shell: libc::pid_t, child_marker: std::path::PathBuf) -> Self {
        let found = Arc::new(AtomicI32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = cfg!(target_os = "macos").then(|| {
            let (found, stop) = (Arc::clone(&found), Arc::clone(&stop));
            thread::spawn(move || {
                // A backstop for a wrapper that ends before it starts its
                // command, so that the marker never comes: the watch waits
                // for the marker as long as a test does (`marked_pid`), far
                // longer than a loaded shell takes to start the wrapper.
                let marker_wait_ends = Instant::now() + MARKER_WAIT;
                let mut marked_at = None;
                while !stop.load(Ordering::Acquire) {
                    if let Some(pid) = wrapper_in_group(shell) {
                        found.store(pid, Ordering::Release);
                        return;
                    }
                    let now = Instant::now();
                    if marked_at.is_none() && pid_in_marker(&child_marker).is_some() {
                        marked_at = Some(now);
                    }
                    if marked_at.is_some_and(|at| now.duration_since(at) >= STRAND_WATCH_GRACE)
                        || now >= marker_wait_ends
                    {
                        return;
                    }
                    thread::sleep(STRAND_WATCH_INTERVAL);
                }
            })
        });
        Self {
            found,
            stop,
            thread,
        }
    }

    /// The pid of a wrapper seen in the shell's process group, if one was.
    fn found(&self) -> Option<libc::pid_t> {
        Some(self.found.load(Ordering::Acquire)).filter(|pid| *pid > 0)
    }
}

impl Drop for StrandWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A process with the wrapper's name in the process group `group` now, other
/// than its leader, if there is one. The name is that of the binary under
/// test, as the kernel keeps it: at most 15 bytes of its file name, so a
/// build that names the wrapper otherwise is watched all the same. Its group
/// and its name are read in one snapshot,
/// so a job that dash has forked and that has not exec'd yet (it is still
/// named dash) does not count, nor one that leaves the group between the
/// listing and that read.
#[cfg(target_os = "macos")]
fn wrapper_in_group(group: libc::pid_t) -> Option<libc::pid_t> {
    let wrapper_name = std::path::Path::new(env!("CARGO_BIN_EXE_ptty"))
        .file_name()
        .expect("the wrapper's file name")
        .as_encoded_bytes();
    let wrapper_name = &wrapper_name[..wrapper_name.len().min(15)];
    let mut pids = [0 as libc::pid_t; 64];
    // SAFETY: `pids` is valid for writes of the size passed.
    let count = unsafe {
        libc::proc_listpgrppids(
            group,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    pids.into_iter()
        .take(usize::try_from(count).unwrap_or(0))
        .filter(|pid| *pid > 0 && *pid != group)
        .find(|pid| {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
            // SAFETY: the buffer is a valid, exclusively borrowed proc_bsdshortinfo of the size
            // passed.
            let read = unsafe {
                libc::proc_pidinfo(
                    *pid,
                    libc::PROC_PIDT_SHORTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if read != size {
                return false;
            }
            // SAFETY: proc_pidinfo reported it filled the whole structure.
            let info = unsafe { info.assume_init() };
            // The name ends at its NUL.
            let name = info
                .pbsi_comm
                .iter()
                .map(|byte| *byte as u8)
                .take_while(|byte| *byte != 0);
            info.pbsi_pgid == group as u32 && name.eq(wrapper_name.iter().copied())
        })
}

#[cfg(not(target_os = "macos"))]
fn wrapper_in_group(_group: libc::pid_t) -> Option<libc::pid_t> {
    None
}

/// Runs `test` on a `JobControlShell` that runs `script`. A run whose job
/// start was stranded (see `JobControlShell::stranded`) did not test what the
/// script means to, whether it passed or failed, so it is made again on a new
/// shell and terminal, `JOB_START_ATTEMPTS` times in all, and the test says so
/// on its standard error. A run that was not stranded counts as it is.
fn job_control_test(script: &str, test: impl Fn(&JobControlShell)) {
    let name = thread::current()
        .name()
        .unwrap_or("a job-control test")
        .to_owned();
    let mut stranded = Vec::new();
    let mut last_outcome = String::new();
    for run in 1..=JOB_START_ATTEMPTS {
        let shell = JobControlShell::spawn(script);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&shell)));
        let Some(why) = shell.stranded(STRANDED_LINE_GRACE) else {
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
            return;
        };
        let outcome = match &result {
            Ok(()) => "passed".to_owned(),
            Err(panic) => format!("failed ({})", panic_message(&**panic)),
        };
        // Past the test harness's capture, so that the output of a test that
        // passes in the end shows it too, and in one write, so that the
        // harness's own lines cannot split it.
        let line = format!(
            "{name}: run {run} of {JOB_START_ATTEMPTS} {outcome}, but its job start was \
             stranded: {why}; starting again on a new terminal\n"
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
        stranded.push(why);
        last_outcome = outcome;
    }
    panic!(
        "the job start was stranded {JOB_START_ATTEMPTS} times in a row: either the macOS race \
         (a job's setpgid fails under load) struck every time, or the wrapper leaves its own \
         process group, which looks the same; last run {last_outcome}; signatures: {stranded:?}"
    );
}

/// The pid in the marker at `path`, if it has been written.
fn pid_in_marker(path: &std::path::Path) -> Option<libc::pid_t> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| contents.trim().parse().ok())
}

/// The message of a caught panic.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_owned())
}

impl JobControlShell {
    fn spawn(script: &str) -> Self {
        let marker_dir = tempfile::tempdir().expect("marker directory");
        let wrapper_pid_path = marker_dir.path().join("wrapper.pid");
        let child_pid_path = marker_dir.path().join("child.pid");
        let guards = (
            PidGuard::from_marker(&wrapper_pid_path),
            PidGuard::from_marker(&child_pid_path),
        );
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let mut builder = CommandBuilder::new(JOB_CONTROL_SHELL);
        builder.env("PRISMTTY_RUNTIME_DIR", marker_dir.path().join("runtime"));
        let config = marker_dir.path().join("empty.yml");
        std::fs::write(&config, "rules: []\n").expect("empty config");
        builder.env("PTTY", env!("CARGO_BIN_EXE_ptty"));
        builder.env("CONFIG", &config);
        builder.env("PRISMTTY_WRAPPER_PID", &wrapper_pid_path);
        builder.env("PRISMTTY_CHILD_PID", &child_pid_path);
        builder.arg("-c");
        builder.arg(script);
        let child = pair
            .slave
            .spawn_command(builder)
            .expect("spawn job-control shell");
        let spawned_at = Instant::now();
        drop(pair.slave);
        let session = PtySession::new(child, &*pair.master);
        Self {
            _guards: guards,
            strand_watch: StrandWatch::start(session.pid(), child_pid_path.clone()),
            session,
            master: pair.master,
            wrapper_pid_path,
            child_pid_path,
            spawned_at,
            _marker_dir: marker_dir,
        }
    }

    fn wrapper_pid(&self) -> libc::pid_t {
        self.marked_pid(&self.wrapper_pid_path)
    }

    fn child_pid(&self) -> libc::pid_t {
        self.marked_pid(&self.child_pid_path)
    }

    /// The pid in the marker at `path`, once it is written. A stranded job
    /// start may never write it, so the wait ends as soon as it shows.
    fn marked_pid(&self, path: &std::path::Path) -> libc::pid_t {
        let mut pid = None;
        wait_for_condition(MARKER_WAIT, || {
            pid = pid_in_marker(path);
            pid.is_some() || self.stranded(Duration::ZERO).is_some()
        });
        pid.unwrap_or_else(|| {
            panic!(
                "pid marker was not written: {}; the shell's terminal received: {:?}",
                path.display(),
                String::from_utf8_lossy(&self.output())
            )
        })
    }

    /// What the shell's terminal has received so far.
    fn output(&self) -> Vec<u8> {
        self.session.capture().wait_until(Duration::ZERO, |_| true)
    }

    /// Why the start of a job was stranded in this run, if it was: dash
    /// printed `STRANDED_JOB_LINE`, so a foreground job never ran, or the
    /// wrapper ran in the shell's own process group (`StrandWatch`). `grace`
    /// lets the capture catch up with the terminal.
    fn stranded(&self, grace: Duration) -> Option<String> {
        let output = self
            .session
            .capture()
            .wait_until(grace, |out| contains_bytes(out, STRANDED_JOB_LINE));
        if let Some(line) = output
            .split(|byte| *byte == b'\n')
            .find(|line| contains_bytes(line, STRANDED_JOB_LINE))
        {
            return Some(format!(
                "the shell printed {:?}",
                String::from_utf8_lossy(line).trim_end()
            ));
        }
        self.strand_watch.found().map(|pid| {
            format!(
                "the wrapper (pid {pid}) ran in the shell's own process group {}",
                self.session.pid()
            )
        })
    }

    /// The shell's terminal, opened so its settings can be read and set.
    fn tty(&self) -> File {
        use std::os::unix::fs::OpenOptionsExt;

        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(self.master.tty_name().expect("shell PTY tty name"))
            .expect("open shell tty")
    }

    /// Waits out the window in which external SIGCONT senders react to a new
    /// process, so a stop sent now is not cut short; see POST_EXEC_SETTLE.
    fn settle(&self) {
        let settle = POST_EXEC_SETTLE.saturating_sub(self.spawned_at.elapsed());
        if !settle.is_zero() {
            thread::sleep(settle);
        }
    }

    fn wait_for_output(&self, needle: &[u8]) -> Vec<u8> {
        self.session
            .capture()
            .wait_until(Duration::from_secs(10), |out| contains_bytes(out, needle))
    }
}

/// A wrapper started in the background stops when it reads the terminal, and
/// that read raises SIGTTIN again every time it restarts, so a burst of stop
/// requests queues up before the stop. Once `fg` resumes the wrapper those
/// requests are stale: it must keep running and forward input.
#[test]
fn background_wrapper_keeps_running_after_fg() {
    job_control_test(
        "set -m; \"$PTTY\" -c \"$CONFIG\" sh -c 'echo $$ > \"$PRISMTTY_CHILD_PID\"; read line; echo \"GOT-$((1+1)):$line\"' & echo $! > \"$PRISMTTY_WRAPPER_PID\"; sleep 1; fg %1; echo \"FG-DONE-$((1+1)):$?\"",
        |shell| {
            // Typed input waits in the terminal until the wrapper, once in the
            // foreground, reads it.
            let mut writer = shell.master.take_writer().expect("take writer");
            writer.write_all(b"hello\r").expect("type a line");
            writer.flush().expect("flush typed line");

            let output = shell.wait_for_output(b"FG-DONE-2");
            assert!(
                contains_bytes(&output, b"GOT-2:hello") && contains_bytes(&output, b"FG-DONE-2:0"),
                "wrapper stopped again after fg: {:?}",
                String::from_utf8_lossy(&output)
            );
        },
    );
}

/// A wrapper started in the background must not put the shell's terminal in
/// raw mode: the shell owns its settings until `fg` hands the terminal over.
#[test]
fn background_wrapper_enters_raw_mode_only_once_in_the_foreground() {
    use nix::sys::termios::{LocalFlags, tcgetattr};

    job_control_test(
        "set -m; \"$PTTY\" -c \"$CONFIG\" sh -c 'echo $$ > \"$PRISMTTY_CHILD_PID\"; exec sleep 30' & echo $! > \"$PRISMTTY_WRAPPER_PID\"; sleep 2; fg %1",
        |shell| {
            let tty = shell.tty();
            let original = tcgetattr(&tty).expect("original tty attrs");
            let sample_until = shell.spawned_at + Duration::from_millis(1500);
            while Instant::now() < sample_until {
                let attrs = tcgetattr(&tty).expect("tty attrs");
                assert!(
                    attrs.local_flags.contains(LocalFlags::ISIG),
                    "a background wrapper put the shell's terminal in raw mode"
                );
                thread::sleep(Duration::from_micros(500));
            }
            assert_eq!(
                tcgetattr(&tty).expect("tty attrs"),
                original,
                "a background wrapper changed the shell's terminal settings"
            );

            assert!(
                wait_for_condition(Duration::from_secs(10), || {
                    tcgetattr(&tty)
                        .map(|attrs| !attrs.local_flags.contains(LocalFlags::ICANON))
                        .unwrap_or(false)
                }),
                "the wrapper never entered raw mode after fg"
            );
        },
    );
}

/// After a stop the shell owns the terminal again and may change its settings.
/// `bg` continues the wrapper without handing the terminal back, so it must
/// leave those settings alone instead of applying raw mode and then, when its
/// next read stops it, restoring the cooked mode it saved earlier.
#[test]
fn wrapper_resumed_with_bg_leaves_the_shells_terminal_settings_alone() {
    use nix::sys::termios::{LocalFlags, tcgetattr};

    job_control_test(
        "set -m; \"$PTTY\" -c \"$CONFIG\" sh -c 'echo $PPID > \"$PRISMTTY_WRAPPER_PID\"; echo $$ > \"$PRISMTTY_CHILD_PID\"; exec sleep 30'; stty -echo; bg %1; echo \"BG-$((1+1))\"; sleep 30",
        |shell| {
            let wrapper_pid = shell.wrapper_pid();
            let tty = shell.tty();
            assert!(
                wait_for_condition(Duration::from_secs(10), || {
                    tcgetattr(&tty)
                        .map(|attrs| !attrs.local_flags.contains(LocalFlags::ICANON))
                        .unwrap_or(false)
                }),
                "the foreground wrapper never entered raw mode"
            );
            shell.settle();

            // SAFETY: kill has no memory-safety preconditions; the target is a process this test
            // spawned.
            assert_eq!(unsafe { libc::kill(wrapper_pid, libc::SIGTSTP) }, 0);
            let output = shell.wait_for_output(b"BG-2");
            assert!(
                contains_bytes(&output, b"BG-2"),
                "the shell never resumed the wrapper with bg: {:?}",
                String::from_utf8_lossy(&output)
            );
            thread::sleep(Duration::from_millis(500));

            let attrs = tcgetattr(&tty).expect("tty attrs");
            assert!(
                !attrs.local_flags.contains(LocalFlags::ECHO)
                    && attrs.local_flags.contains(LocalFlags::ICANON),
                "a background wrapper overwrote the shell's terminal settings: {:?}; the shell's \
                 terminal received: {:?}",
                attrs.local_flags,
                String::from_utf8_lossy(&shell.output())
            );
        },
    );
}

/// SIGSTOP cannot be caught, so a wrapper it stops is still in raw mode when
/// the shell takes the terminal back. A termination queued before the wrapper
/// is continued is then handled in the background, and must not restore the
/// cooked mode saved at startup over the settings the shell has made since.
/// The caller's ignored SIGCONT action is preserved. Kqueue still observes
/// the continue, but the foreground-ownership check prevents a background
/// raw-mode reassertion from changing the shell's terminal.
#[test]
fn termination_in_the_background_leaves_the_shells_terminal_settings_alone() {
    use nix::sys::termios::{LocalFlags, tcgetattr};

    job_control_test(
        "set -m; trap '' CONT; \"$PTTY\" -c \"$CONFIG\" sh -c 'echo $PPID > \"$PRISMTTY_WRAPPER_PID\"; echo $$ > \"$PRISMTTY_CHILD_PID\"; exec sleep 30'; stty sane -echo; echo \"STOPPED-$((1+1))\"; sleep 30",
        |shell| {
            let wrapper_pid = shell.wrapper_pid();
            let child_pid = shell.child_pid();
            let tty = shell.tty();
            assert!(
                wait_for_condition(Duration::from_secs(10), || {
                    tcgetattr(&tty)
                        .map(|attrs| !attrs.local_flags.contains(LocalFlags::ICANON))
                        .unwrap_or(false)
                }),
                "the foreground wrapper never entered raw mode"
            );
            shell.settle();

            // SAFETY: kill has no memory-safety preconditions; the target is a process this test
            // spawned.
            assert_eq!(unsafe { libc::kill(wrapper_pid, libc::SIGSTOP) }, 0);
            let output = shell.wait_for_output(b"STOPPED-2");
            assert!(
                contains_bytes(&output, b"STOPPED-2"),
                "the shell never took the terminal back: {:?}",
                String::from_utf8_lossy(&output)
            );
            // SAFETY: kill has no memory-safety preconditions; the target is a process this test
            // spawned.
            assert_eq!(unsafe { libc::kill(wrapper_pid, libc::SIGTERM) }, 0);
            // SAFETY: kill has no memory-safety preconditions; the target is a process this test
            // spawned.
            assert_eq!(unsafe { libc::kill(wrapper_pid, libc::SIGCONT) }, 0);
            assert!(
                wait_for_condition(Duration::from_secs(10), || {
                    // A background read can reach the watcher before the termination
                    // and stop the wrapper again; continue it so the termination runs.
                    if process_is_stopped(wrapper_pid) {
                        // SAFETY: kill has no memory-safety preconditions; the target is a
                        // process this test spawned.
                        unsafe { libc::kill(wrapper_pid, libc::SIGCONT) };
                    }
                    !process_exists(child_pid)
                }),
                "the wrapper never ended the wrapped command after SIGTERM"
            );

            let attrs = tcgetattr(&tty).expect("tty attrs");
            assert!(
                !attrs.local_flags.contains(LocalFlags::ECHO)
                    && attrs.local_flags.contains(LocalFlags::ICANON),
                "a background wrapper overwrote the shell's terminal settings on exit: {:?}; the \
                 shell's terminal received: {:?}",
                attrs.local_flags,
                String::from_utf8_lossy(&shell.output())
            );
        },
    );
}

/// The kernel signals a resize to the terminal's foreground job, which is the
/// shell while the wrapper is stopped. The wrapped PTY must still take the new
/// size once `fg` resumes the wrapper.
#[test]
fn resize_while_stopped_reaches_the_wrapped_pty_after_fg() {
    job_control_test(
        "set -m; \"$PTTY\" -c \"$CONFIG\" sh -c 'echo $PPID > \"$PRISMTTY_WRAPPER_PID\"; echo $$ > \"$PRISMTTY_CHILD_PID\"; while true; do echo \"SZ=$(stty size)\"; sleep 0.05; done'; echo \"STOPPED-$((1+1))\"; sleep 1; fg %1",
        |shell| {
            let wrapper_pid = shell.wrapper_pid();
            let output = shell.wait_for_output(b"SZ=24 80");
            assert!(
                contains_bytes(&output, b"SZ=24 80"),
                "the wrapped command never reported its size: {:?}",
                String::from_utf8_lossy(&output)
            );
            shell.settle();

            // SAFETY: kill has no memory-safety preconditions; the target is a process this test
            // spawned.
            assert_eq!(unsafe { libc::kill(wrapper_pid, libc::SIGTSTP) }, 0);
            let output = shell.wait_for_output(b"STOPPED-2");
            assert!(
                contains_bytes(&output, b"STOPPED-2"),
                "the wrapper never stopped: {:?}",
                String::from_utf8_lossy(&output)
            );
            shell
                .master
                .resize(PtySize {
                    rows: 40,
                    cols: 120,
                    ..PtySize::default()
                })
                .expect("resize the shell's terminal");

            let output = shell.wait_for_output(b"SZ=40 120");
            assert!(
                contains_bytes(&output, b"SZ=40 120"),
                "the wrapped PTY kept its old size after fg: {:?}",
                String::from_utf8_lossy(&output)
            );
        },
    );
}

/// AUDIT L14: a signal delivered to prismtty is forwarded to the wrapped
/// child's process group instead of orphaning it.
#[test]
fn external_signal_is_forwarded_to_wrapped_child() {
    let runtime = tempfile::tempdir().expect("runtime directory");
    let marker = tempfile::NamedTempFile::new().expect("marker file");
    let marker_path = marker.path().to_path_buf();
    let pid_marker = tempfile::NamedTempFile::new().expect("pid marker");
    let pid_marker_path = pid_marker.path().to_path_buf();
    // Start absent so its later presence proves the child's TERM trap ran.
    std::fs::remove_file(&marker_path).ok();
    std::fs::remove_file(&pid_marker_path).ok();
    let mut wrapped_guard = PidGuard::from_marker(&pid_marker_path);

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty");

    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.arg("-c");
    builder.arg(&config);
    builder.env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"));
    builder.env("PRISMTTY_SIGNAL_MARKER", marker_path.as_os_str());
    builder.env("PRISMTTY_PID_MARKER", pid_marker_path.as_os_str());
    builder.arg("sh");
    builder.arg("-c");
    // Ignore SIGHUP (which PTY teardown delivers when prismtty exits) so that
    // writing the marker can only be the result of a *forwarded* SIGTERM.
    builder.arg(
        "echo $$ > \"$PRISMTTY_PID_MARKER\"; trap '' HUP; trap 'echo forwarded > \"$PRISMTTY_SIGNAL_MARKER\" ; exit 0' TERM; echo READY; while true; do sleep 0.2; done",
    );

    let child = pair.slave.spawn_command(builder).expect("spawn ptty");
    drop(pair.slave);
    let mut session = PtySession::new(child, &*pair.master);
    let ptty_pid = session.pid();

    // Wait until the wrapped shell has installed its traps and printed READY
    // (relayed through prismtty to the outer master).
    let ready = session
        .capture()
        .wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapped child reached READY"
    );
    wrapped_guard.set(wait_for_pid_file(&pid_marker_path, Duration::from_secs(2)));

    // Deliver SIGTERM to prismtty; it must forward to the wrapped child group.
    let signal_started = Instant::now();
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(ptty_pid, libc::SIGTERM) }, 0);

    // The child's TERM trap writes the marker and exits; poll for it.
    let forwarded = wait_for_condition(Duration::from_secs(10), || {
        std::fs::read_to_string(&marker_path)
            .map(|c| c.contains("forwarded"))
            .unwrap_or(false)
    });
    let marker_at = signal_started.elapsed();
    let status = session.wait_for_exit(Duration::from_secs(4));
    let exited_after_marker = signal_started.elapsed().saturating_sub(marker_at);

    assert!(
        forwarded,
        "wrapped child never received the forwarded SIGTERM (it was orphaned)"
    );
    assert_eq!(
        status,
        Some(0),
        "the wrapper did not return the exit code of the command that handled SIGTERM"
    );
    // Timed from the command's exit, not from the signal: a wrapper that
    // waits through the two-second grace ends about two seconds after the
    // signal although its command exited at once, while a command that a
    // loaded runner kept from its trap for a while says nothing about it.
    assert!(
        exited_after_marker < Duration::from_millis(1500),
        "graceful child exit waited through the full termination grace period: the wrapper \
         ended {exited_after_marker:?} after its command, which exited {marker_at:?} after the signal"
    );
    wrapped_guard.disarm();
}

/// PTY EOF can arrive before the wrapped process exits when it deliberately
/// closes all terminal descriptors. The process must remain registered for
/// signal forwarding until it has actually exited and is ready to be reaped.
#[test]
fn signal_after_pty_eof_still_terminates_wrapped_child() {
    let marker_dir = tempfile::tempdir().expect("marker directory");
    let pid_path = marker_dir.path().join("child.pid");
    let closed_path = marker_dir.path().join("pty-closed");
    let mut wrapped_guard = PidGuard::from_marker(&pid_path);

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty");
    let config = marker_dir.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.arg("-c");
    builder.arg(&config);
    builder.env("PRISMTTY_RUNTIME_DIR", marker_dir.path().join("runtime"));
    builder.env("PRISMTTY_PID_MARKER", pid_path.as_os_str());
    builder.env("PRISMTTY_CLOSED_MARKER", closed_path.as_os_str());
    builder.arg("sh");
    builder.arg("-c");
    builder.arg(
        "echo $$ > \"$PRISMTTY_PID_MARKER\"; exec 0<&- 1>&- 2>&-; : > \"$PRISMTTY_CLOSED_MARKER\"; sleep 30",
    );

    let child = pair.slave.spawn_command(builder).expect("spawn ptty");
    drop(pair.slave);
    let mut session = PtySession::new(child, &*pair.master);
    let wrapped_pid = wait_for_pid_file(&pid_path, Duration::from_secs(2));
    wrapped_guard.set(wrapped_pid);
    assert!(
        wait_for_condition(Duration::from_secs(2), || closed_path.exists()),
        "wrapped child did not close its terminal descriptors"
    );
    thread::sleep(Duration::from_millis(200));
    assert!(
        process_exists(wrapped_pid),
        "wrapped child exited too early"
    );

    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(session.pid(), libc::SIGTERM) }, 0);
    assert_eq!(
        session.wait_for_exit(Duration::from_secs(3)),
        Some(128 + libc::SIGTERM as u32),
        "wrapper did not report signal-style termination after PTY EOF"
    );
    assert!(
        wait_for_condition(Duration::from_secs(2), || !process_exists(wrapped_pid)),
        "wrapped child survived a signal delivered after PTY EOF"
    );
    wrapped_guard.disarm();
}

/// Runs the helper test below as PrismTTY's command and returns its status and
/// captured output. The helper waits after disrupting the slave so the reader
/// has time to observe the zero-byte master read before it reopens the path.
fn run_reopened_pty_helper(mode: &str) -> (std::process::ExitStatus, Vec<u8>, String) {
    let scratch = Scratch::new();
    std::fs::copy(
        std::env::current_exe().expect("test binary"),
        scratch.path("reopen-helper"),
    )
    .expect("copy helper binary");
    let mut session = OnTerminal::start(
        &scratch,
        &[],
        &format!(
            "PTY3_REOPEN_MODE={mode} exec \"$SCRATCH/reopen-helper\" \
             --exact reopened_pty_output_helper --nocapture --test-threads=1"
        ),
    );
    let status = session.wait(Duration::from_secs(5));
    let output = session
        .capture
        .wait_until(Duration::from_secs(1), |output| {
            contains_bytes(output, b"POST-2")
        });
    let error = std::fs::read_to_string(scratch.path("reopen-error")).unwrap_or_default();
    (status, output, error)
}

fn assert_reopened_output(mode: &str) {
    use std::os::unix::process::ExitStatusExt;

    let (status, output, error) = run_reopened_pty_helper(mode);
    assert!(
        !(mode == "revoke" && status.code() == Some(72)),
        "revoke(2) was refused: {}",
        error.trim()
    );
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(23)),
        "{mode}: wrapper status; output={:?}; error={error:?}",
        String::from_utf8_lossy(&output)
    );
    for line in [b"POST-0", b"POST-1", b"POST-2"] {
        assert!(
            contains_bytes(&output, line),
            "{mode}: output after reopen is missing {line:?}: {:?}; error={error:?}",
            String::from_utf8_lossy(&output)
        );
    }
}

/// revoke(2) makes the macOS PTY master return a transient zero-byte read. The
/// same master must keep supplying output after the living child reopens the
/// slave, without ending and rebuilding the highlighter in between.
#[cfg(target_os = "macos")]
#[test]
fn output_continues_after_the_child_revokes_and_reopens_its_terminal() {
    assert_reopened_output("revoke");
}

/// Closing the command's three terminal descriptors is a more common way to
/// reopen a terminal. PrismTTY's parent-held slave keeps this from looking like
/// the end, on both supported systems.
#[test]
fn output_continues_after_the_child_closes_and_reopens_its_terminal() {
    assert_reopened_output("close");
}

/// Whether the held word of the tail helper reached the terminal. The wrapper
/// may color it, so it need not follow "status " byte for byte.
#[cfg(target_os = "macos")]
fn held_tail_drawn(output: &[u8]) -> bool {
    contains_bytes(output, b"status ") && contains_bytes(output, b"fail")
}

/// A provisional EOF keeps one stream alive, but it must still give a held
/// partial line the same bounded idle flush as an ordinary quiet terminal.
#[cfg(target_os = "macos")]
#[test]
fn output_tail_is_flushed_while_revoked_child_lives() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    std::fs::copy(
        std::env::current_exe().expect("test binary"),
        scratch.path("reopen-helper"),
    )
    .expect("copy helper binary");
    let mut session = OnTerminal::start(
        &scratch,
        &[],
        "PTY3_REOPEN_MODE=tail exec \"$SCRATCH/reopen-helper\" \
         --exact reopened_pty_output_helper --nocapture --test-threads=1",
    );
    let revoked = scratch.path("tail-revoked");
    assert!(
        wait_for_condition(Duration::from_secs(2), || revoked.exists()
            || !session.alive()),
        "the helper neither revoked its terminal nor exited"
    );
    if !revoked.exists() {
        let status = session.wait(Duration::from_secs(1));
        let error = std::fs::read_to_string(scratch.path("reopen-error")).unwrap_or_default();
        panic!(
            "revoke(2) was refused: status={:?}; {}",
            (status.signal(), status.code()),
            error.trim()
        );
    }

    let shown = session
        .capture
        .wait_until(Duration::from_millis(600), held_tail_drawn);
    assert!(
        held_tail_drawn(&shown),
        "held output was not drawn within 600 ms of revoke: {:?}",
        String::from_utf8_lossy(&shown)
    );
    assert!(
        session.alive(),
        "the tail appeared only after the command exited"
    );
    let status = session.wait(Duration::from_secs(4));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(17)),
        "the helper's status changed: {:?}",
        String::from_utf8_lossy(&session.output())
    );
}

/// A stream failure (stdout closing mid-session) must terminate and reap a
/// wrapped child that ignores SIGHUP instead of hanging forever in the reap:
/// portable-pty's `kill()` only delivers SIGHUP on unix, which such a child
/// shrugs off, so the exit path needs a bounded escalation to SIGKILL.
#[test]
fn stream_error_terminates_sighup_immune_child() {
    use std::process::{Command, Stdio};

    let runtime = tempfile::tempdir().expect("runtime directory");
    let marker = tempfile::NamedTempFile::new().expect("marker file");
    let marker_path = marker.path().to_path_buf();
    std::fs::remove_file(&marker_path).ok();
    let mut wrapped_guard = PidGuard::from_marker(&marker_path);

    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let ptty = Command::new(env!("CARGO_BIN_EXE_ptty"))
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .arg("-c")
        .arg(&config)
        .env("PRISMTTY_PID_MARKER", &marker_path)
        .arg("sh")
        .arg("-c")
        // The child ignores HUP/TERM, records its pid, announces readiness,
        // then keeps emitting output so ptty's next stdout write hits EPIPE
        // once the test closes its end. The loop is bounded so a regression
        // cannot leak a runaway process.
        .arg(
            "echo $$ > \"$PRISMTTY_PID_MARKER\"; trap '' HUP TERM; echo START; i=0; while [ $i -lt 300 ]; do i=$((i+1)); echo tick; sleep 0.1; done",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ptty");
    let mut ptty = ProcessGuard::new(ptty);

    // Wait for START so the wrapped shell has installed its traps and written
    // its pid before the stream is broken.
    let stdout = ptty.child_mut().stdout.take().expect("piped stdout");
    let stdout_fd = stdout.as_raw_fd();
    let capture = CaptureTask::from_reader(stdout, stdout_fd);
    let output = capture.wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"START"));
    assert!(
        contains_bytes(&output, b"START"),
        "wrapped child never announced readiness"
    );
    let wrapped_pid: libc::pid_t = std::fs::read_to_string(&marker_path)
        .expect("pid marker")
        .trim()
        .parse()
        .expect("pid marker contents");
    wrapped_guard.set(wrapped_pid);

    // Break the stream: ptty's next relay write fails with EPIPE.
    drop(capture);

    // Race external termination against the failure-path cleanup. The wrapped
    // child ignores both HUP and TERM, so clearing its registered pid before
    // the bounded reap would let the signal watcher exit and orphan it.
    thread::sleep(Duration::from_millis(250));
    // SAFETY: kill has no memory-safety preconditions; the target is a process this test spawned.
    assert_eq!(unsafe { libc::kill(ptty.pid(), libc::SIGTERM) }, 0);

    // ptty must exit instead of blocking forever reaping the HUP-immune child.
    assert!(
        ptty.wait_for_exit(Duration::from_secs(10)).is_some(),
        "ptty hung reaping a wrapped child that ignores SIGHUP"
    );

    // And the wrapped child must be gone, not orphaned.
    assert!(
        wait_for_condition(Duration::from_secs(5), || !process_exists(wrapped_pid)),
        "wrapped child survived ptty's stream failure (orphaned)"
    );
    wrapped_guard.disarm();
}

#[test]
fn stream_error_kills_immune_descendant_after_group_leader_exits() {
    use std::process::{Command, Stdio};

    let runtime = tempfile::tempdir().expect("runtime directory");
    let marker = tempfile::NamedTempFile::new().expect("marker file");
    let marker_path = marker.path().to_path_buf();
    std::fs::remove_file(&marker_path).ok();
    let mut wrapped_guard = PidGuard::from_marker(&marker_path);

    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let ptty = Command::new(env!("CARGO_BIN_EXE_ptty"))
        .env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"))
        .arg("-c")
        .arg(&config)
        .env("PRISMTTY_PID_MARKER", &marker_path)
        .arg("sh")
        .arg("-c")
        .arg(
            "sh -c 'trap \"\" HUP TERM; while true; do sleep 1; done' & descendant=$!; echo \"$$ $descendant\" > \"$PRISMTTY_PID_MARKER\"; echo START; i=0; while [ $i -lt 300 ]; do i=$((i+1)); echo tick; sleep 0.1; done",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ptty");
    let mut ptty = ProcessGuard::new(ptty);
    let stdout = ptty.child_mut().stdout.take().expect("piped stdout");
    let stdout_fd = stdout.as_raw_fd();
    let capture = CaptureTask::from_reader(stdout, stdout_fd);
    let output = capture.wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"START"));
    assert!(
        contains_bytes(&output, b"START"),
        "wrapped child never announced readiness"
    );

    let (wrapped_pid, descendant_pid) = wait_for_pid_pair(&marker_path, Duration::from_secs(2));
    wrapped_guard.set(wrapped_pid);
    drop(capture);

    assert!(
        ptty.wait_for_exit(Duration::from_secs(10)).is_some(),
        "ptty hung after its stream failed"
    );
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            !process_exists(wrapped_pid)
                && !process_exists(descendant_pid)
                && !process_group_exists(wrapped_pid)
        }),
        "signal-immune descendant survived after its group leader exited"
    );
    wrapped_guard.disarm();
}

/// Input that reaches the wrapper after the wrapped child has already exited
/// (a paste ending in `exit`, or fast typing) fails the PTY master write with
/// EIO because the slave side is gone. That is the session ending, not an
/// input failure: the child's own exit code must be reported, not an I/O error.
#[test]
fn input_after_child_exit_preserves_wrapped_exit_code() {
    let runtime = tempfile::tempdir().expect("runtime directory");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let config = runtime.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.arg("-c");
    builder.arg(&config);
    builder.env("PRISMTTY_RUNTIME_DIR", runtime.path().join("runtime"));
    builder.arg("sh");
    builder.arg("-c");
    // No output before `read`: the echoed line is the wrapper's first chunk,
    // so it is still building the highlighter when the child exits, which is
    // the widest window for late input to hit the closed slave.
    builder.arg("read line; exit 3");
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut writer = pair.master.take_writer().expect("take writer");
    let mut ptty = PtySession::new(child, &*pair.master);
    thread::sleep(Duration::from_millis(300));

    writer.write_all(b"go\n").expect("write line");
    writer.flush().expect("flush line");
    // Keep typing while the child exits so some bytes reach the wrapper after
    // the slave has closed. Writes to our master fail once ptty itself is gone.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if writer
            .write_all(b"y\n")
            .and_then(|()| writer.flush())
            .is_err()
        {
            break;
        }
        thread::sleep(Duration::from_micros(100));
    }

    let code = ptty.wait_for_exit(Duration::from_secs(5));
    let output = ptty
        .capture()
        .wait_until(Duration::from_millis(200), |_| false);
    assert_eq!(
        code,
        Some(3),
        "wrapped exit code not preserved; wrapper output: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        !contains_bytes(&output, b"I/O error"),
        "wrapper reported an input I/O error after the child exited: {:?}",
        String::from_utf8_lossy(&output)
    );
}

/// Whether the wrapper ends the session at the wrapped command's exit while
/// a background job still holds the terminal: on macOS, which revokes the
/// terminal at the exit, and on Linux from 4.12, where prismtty learns of
/// the exit itself. Older Linux kernels read the terminal to its EOF.
fn session_ends_at_command_exit() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    if !cfg!(target_os = "linux") {
        return false;
    }
    // SAFETY: utsname is a plain C struct of byte arrays; all-zero bytes are a
    // valid value that uname overwrites.
    let mut name = unsafe { std::mem::zeroed::<libc::utsname>() };
    // SAFETY: `name` is a valid, exclusively borrowed utsname for the call.
    if unsafe { libc::uname(&mut name) } != 0 {
        return false;
    }
    // SAFETY: uname filled `release` with a NUL-terminated string that lives
    // as long as `name`.
    let release = unsafe { std::ffi::CStr::from_ptr(name.release.as_ptr()) }.to_string_lossy();
    let mut parts = release.splitn(2, '.');
    let major = parts.next().and_then(|major| major.parse::<u64>().ok());
    let minor = parts
        .next()
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|minor| minor.parse::<u64>().ok());
    matches!((major, minor), (Some(major), Some(minor)) if (major, minor) >= (4, 12))
}

/// A wrapped command that leaves a background job behind and then ends with
/// `last`. The job ignores SIGHUP and SIGTERM, keeps the PTY slave open on
/// its stdout and stderr, and holds the write end of its `alive` FIFO for as
/// long as it lives. It reports its pid and whether its stdout is that
/// terminal, then waits on its FIFO gate. When the gate opens it records that
/// it is still alive, writes once more to the terminal and exits. The command
/// waits for the job's report before it prints its marker and ends.
fn command_leaving_a_job_behind(last: &str) -> String {
    format!(
        "sh -c 'exec 3>\"$1/alive\"; trap \"\" HUP TERM; \
         if [ -t 1 ]; then held=terminal; else held=none; fi; \
         echo \"$$ $held\" > \"$1/ready\"; read gate < \"$1/gate\"; : > \"$1/released\"; \
         echo late' job \"$1\" &\n\
         read job < \"$1/ready\"\n\
         echo \"$job\" > \"$1/job\"\n\
         {last}\n"
    )
}

/// The background job of [`command_leaving_a_job_behind`], reached only
/// through its private FIFOs. It is ended by opening its gate and never by a
/// signal to its pid, which can belong to another process once the job has
/// exited. Dropping this, also while a failed test unwinds, opens the gate if
/// the job still waits there and waits for the job to be gone.
struct LeftJob {
    dir: tempfile::TempDir,
    /// The read end of the FIFO the job holds open for writing while it
    /// lives: it reads EOF once the job is gone (or before it started).
    alive: File,
}

impl LeftJob {
    /// A scratch directory with the job's FIFOs, an empty config and a
    /// private home and runtime directory for the wrapper.
    fn new() -> Self {
        use std::os::unix::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().expect("job directory");
        for fifo in ["ready", "gate", "alive"] {
            let path =
                std::ffi::CString::new(dir.path().join(fifo).into_os_string().into_encoded_bytes())
                    .expect("FIFO path");
            // SAFETY: `path` is a valid NUL-terminated string for the call.
            let made = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
            assert_eq!(made, 0, "mkfifo {fifo}");
        }
        std::fs::write(dir.path().join("empty.yml"), "rules: []\n").expect("empty config");
        for subdirectory in ["home", "runtime"] {
            std::fs::create_dir(dir.path().join(subdirectory)).expect("private directory");
        }
        let alive = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(dir.path().join("alive"))
            .expect("open the job's alive FIFO");
        Self { dir, alive }
    }

    fn path(&self) -> &std::path::Path {
        self.dir.path()
    }

    /// Whether the job (which must have started) has exited.
    fn is_gone(&mut self) -> bool {
        let mut byte = [0_u8; 1];
        matches!(self.alive.read(&mut byte), Ok(0))
    }

    /// Opens the gate if a process waits on it. Fails with ENXIO when none
    /// does.
    fn open_gate(&self) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(self.path().join("gate"))?
            .write_all(b"go\n")
    }

    /// Opens the gate and requires the job to say it saw it open, so it was
    /// still alive then, and then to be gone. The job must be waiting on the
    /// gate, so a gate nobody opens for reading within the bound is a failure.
    fn release(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.open_gate() {
                Ok(()) => break,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(
                        Instant::now() < deadline,
                        "the background job is not waiting on its gate"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("open the job's gate: {error}"),
            }
        }
        assert!(
            wait_for_condition(Duration::from_secs(10), || self
                .path()
                .join("released")
                .exists()),
            "the background job never saw its gate open"
        );
        assert!(
            wait_for_condition(Duration::from_secs(10), || self.is_gone()),
            "the background job did not exit after its gate opened"
        );
    }

    /// Checks that the job the command left held the wrapped terminal.
    fn assert_held_the_terminal(&self) {
        let record = std::fs::read_to_string(self.path().join("job"))
            .expect("the command did not record its background job");
        assert_eq!(
            record.split_whitespace().nth(1),
            Some("terminal"),
            "the background job's stdout was not the wrapped terminal: {record:?}"
        );
    }
}

impl Drop for LeftJob {
    fn drop(&mut self) {
        use std::os::unix::fs::OpenOptionsExt;

        if self.is_gone() {
            return;
        }
        // A job still parked on its gate leaves through it; one still waiting
        // to report on `ready` finds a reader there and goes on to the gate.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !self.is_gone() {
            let _ = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(self.path().join("ready"));
            let _ = self.open_gate();
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The wrapper's arguments for running `script` with `dir` as `$1`.
fn job_command_arguments(dir: &std::path::Path, script: &str) -> Vec<std::ffi::OsString> {
    let mut arguments: Vec<std::ffi::OsString> = ["-c".into(), dir.join("empty.yml").into()].into();
    arguments.extend(["--", "sh", "-c", script, "sh"].map(std::ffi::OsString::from));
    arguments.push(dir.into());
    arguments
}

/// Waits for the wrapper to end while the job left behind holds the
/// terminal and returns its status. Where the session ends at the command's
/// exit, the wrapper must return with the job still waiting on its gate, and
/// the job must then see the gate open, so it outlived the wrapper. Where it
/// does not, the gate is opened first and the wrapper ends at the terminal's
/// EOF, as before.
fn wrapper_status_leaving_a_job<T>(
    job: &mut LeftJob,
    mut wait_for_exit: impl FnMut(Duration) -> Option<T>,
) -> T {
    let ends_at_exit = session_ends_at_command_exit();
    if !ends_at_exit {
        job.release();
    }
    let status = wait_for_exit(Duration::from_secs(20)).unwrap_or_else(|| {
        if ends_at_exit {
            panic!(
                "the wrapper did not exit after the wrapped command did while its background \
                 job still held the terminal"
            )
        }
        panic!("the wrapper did not exit after its background job let the terminal go")
    });
    if ends_at_exit {
        job.release();
    }
    job.assert_held_the_terminal();
    status
}

/// Everything `capture` read, once its source has reached its end.
fn completed_output(capture: &CaptureTask) -> Vec<u8> {
    let finished = capture.finished_flag();
    assert!(
        wait_for_condition(Duration::from_secs(10), || finished.load(Ordering::Acquire)),
        "the wrapper's output did not reach its end"
    );
    capture.wait_until(Duration::ZERO, |_| true)
}

/// `bytes` with CSI sequences (the highlighter's colors) taken out.
fn without_csi(bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'[') {
            index += 2;
            while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) {
                index += 1;
            }
            index += 1;
            continue;
        }
        plain.push(bytes[index]);
        index += 1;
    }
    plain
}

/// Runs `script` under the wrapper on a terminal of its own and returns the
/// wrapper's exit status and everything that reached the terminal.
fn run_on_terminal_leaving_a_job(script: &str) -> (u32, Vec<u8>) {
    let mut job = LeftJob::new();
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.env("HOME", job.path().join("home"));
    builder.env("XDG_CONFIG_HOME", job.path().join("home"));
    builder.env("PRISMTTY_RUNTIME_DIR", job.path().join("runtime"));
    builder.args(job_command_arguments(job.path(), script));
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);
    let status = wrapper_status_leaving_a_job(&mut job, |timeout| ptty.wait_for_exit(timeout));
    (status, without_csi(&completed_output(ptty.capture())))
}

// A command that exits while a job it started keeps the terminal open ends
// the session: the wrapper reports the command's status at once, the
// command's last output is drawn, and the job is left running, as it would
// be without the wrapper. On Linux the PTY stays open for the job, so the
// wrapper ends at the command's exit, not at the PTY's EOF; macOS revokes
// the terminal at the exit and ends the same way.
#[test]
fn session_ends_with_the_command_while_its_background_job_holds_the_terminal() {
    let (status, output) = run_on_terminal_leaving_a_job(&command_leaving_a_job_behind(
        "printf '%s\\n' eos-last-marker; exit 7",
    ));
    assert_eq!(status, 7, "output: {:?}", String::from_utf8_lossy(&output));
    assert!(
        contains_bytes(&output, b"eos-last-marker"),
        "the command's last output was lost: {:?}",
        String::from_utf8_lossy(&output)
    );
}

// The same with stdin and stdout not a terminal: no raw mode, no live
// output, and the wrapper still ends with the command.
#[test]
fn session_ends_with_the_command_while_its_background_job_holds_the_terminal_without_a_terminal_on_stdin()
 {
    use std::process::{Command, Stdio};

    let mut job = LeftJob::new();
    let script = command_leaving_a_job_behind("printf '%s\\n' eos-last-marker; exit 7");
    let ptty = Command::new(env!("CARGO_BIN_EXE_ptty"))
        .env("HOME", job.path().join("home"))
        .env("XDG_CONFIG_HOME", job.path().join("home"))
        .env("PRISMTTY_RUNTIME_DIR", job.path().join("runtime"))
        .args(job_command_arguments(job.path(), &script))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ptty");
    let mut ptty = ProcessGuard::new(ptty);
    let stdout = ptty.child_mut().stdout.take().expect("piped stdout");
    let stdout_fd = stdout.as_raw_fd();
    let capture = CaptureTask::from_reader(stdout, stdout_fd);
    let status = wrapper_status_leaving_a_job(&mut job, |timeout| ptty.wait_for_exit(timeout));
    let output = without_csi(&completed_output(&capture));
    assert_eq!(
        status.code(),
        Some(7),
        "the wrapper did not exit with the command's status; output: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        contains_bytes(&output, b"eos-last-marker"),
        "the command's last output was lost: {:?}",
        String::from_utf8_lossy(&output)
    );
}

// A command killed by a signal while its job holds the terminal is reported
// as 128 plus the signal, with its output drawn.
#[test]
fn session_reports_a_command_killed_while_its_background_job_holds_the_terminal() {
    for (signal, name) in [(libc::SIGTERM, "TERM"), (libc::SIGKILL, "KILL")] {
        let (status, output) = run_on_terminal_leaving_a_job(&command_leaving_a_job_behind(
            &format!("printf '%s\\n' eos-last-marker; kill -{name} $$"),
        ));
        assert_eq!(
            status,
            128 + signal as u32,
            "SIG{name}: output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            contains_bytes(&output, b"eos-last-marker"),
            "SIG{name}: the command's last output was lost: {:?}",
            String::from_utf8_lossy(&output)
        );
    }
}

// A test that fails while the job it left still waits on its gate ends the
// job through the gate as its fixture is dropped, not by a signal to a pid
// that could belong to another process by then.
#[test]
fn left_job_leaves_through_its_gate_when_its_test_ends_early() {
    use std::process::{Command, Stdio};

    let job = LeftJob::new();
    let alive = job.alive.try_clone().expect("keep the alive FIFO");
    let status = Command::new("sh")
        .args(["-c", &command_leaving_a_job_behind("exit 0"), "sh"])
        .arg(job.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run the command");
    assert!(status.success(), "the command failed: {status:?}");
    let mut byte = [0_u8; 1];
    assert!(
        matches!((&alive).read(&mut byte), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the job is not waiting on its gate"
    );
    drop(job);
    assert!(
        matches!((&alive).read(&mut byte), Ok(0)),
        "the job outlived its fixture"
    );
}

// A last word with no line end is held back by the live highlighter in case
// the command continues it. When the command exits instead, the word is
// drawn once, as the session ends.
#[test]
fn held_back_last_word_is_drawn_once_when_the_command_exits_leaving_a_job() {
    let (status, output) =
        run_on_terminal_leaving_a_job(&command_leaving_a_job_behind("printf eosheldtail; exit 0"));
    assert_eq!(status, 0, "output: {:?}", String::from_utf8_lossy(&output));
    let drawn = output
        .windows(b"eosheldtail".len())
        .filter(|window| *window == b"eosheldtail")
        .count();
    assert_eq!(
        drawn,
        1,
        "the held-back last word was not drawn exactly once: {:?}",
        String::from_utf8_lossy(&output)
    );
}

/// The lowest descriptor the wrapper under [`TIGHT_DESCRIPTOR_LIMIT`] may
/// still get: descriptors 3 to one below it are taken when it starts.
const TIGHT_DESCRIPTOR_FLOOR: libc::c_int = 55;
/// A limit on open descriptors that leaves the wrapper just what it needs.
/// macOS needs one more for the session's close-on-exec kqueue.
#[cfg(target_os = "macos")]
const TIGHT_DESCRIPTOR_LIMIT: libc::rlim_t = 65;
#[cfg(not(target_os = "macos"))]
const TIGHT_DESCRIPTOR_LIMIT: libc::rlim_t = 64;
/// The wrapped command for the tight-limit test: it counts the descriptors
/// from 3 to below the floor that it inherited (the caller's descriptors
/// reach the command), then prints its word and exits 23.
const COUNT_INHERITED_DESCRIPTORS: &str = "inherited=0; fd=3; while [ $fd -lt 55 ]; do \
     if [ -e /dev/fd/$fd ]; then inherited=$((inherited+1)); fi; fd=$((fd+1)); done; \
     printf 'inherited=%s\\n' \"$inherited\"; printf own-word; exit 23";

/// Starts the wrapper as a caller short of descriptors would: from a child
/// forked by hand that closes every descriptor above stderr, opens
/// /dev/null on every one from 3 to below [`TIGHT_DESCRIPTOR_FLOOR`] without
/// close-on-exec, lowers RLIMIT_NOFILE to `limit` and execs. Nothing of the
/// test process (std's close-on-exec descriptors, other tests' files) can
/// leave a gap among them at the exec. `stdio` becomes the wrapper's 0, 1
/// and 2; with `terminal`, its stdin becomes its controlling terminal in a
/// session of its own. Returns the child's pid.
fn spawn_wrapper_short_of_descriptors(
    arguments: &[std::ffi::OsString],
    home: &std::path::Path,
    runtime: &std::path::Path,
    stdio: [libc::c_int; 3],
    terminal: bool,
    limit: libc::rlim_t,
) -> libc::pid_t {
    use std::ffi::CString;

    let program = CString::new(env!("CARGO_BIN_EXE_ptty")).expect("program path");
    let argv: Vec<CString> = std::iter::once(program.clone())
        .chain(
            arguments
                .iter()
                .map(|argument| CString::new(argument.as_encoded_bytes()).expect("argument")),
        )
        .collect();
    let home = home.as_os_str().as_encoded_bytes();
    let runtime = runtime.as_os_str().as_encoded_bytes();
    let envp: Vec<CString> = [
        b"PATH=/usr/bin:/bin".to_vec(),
        [b"HOME=".as_slice(), home].concat(),
        [b"XDG_CONFIG_HOME=".as_slice(), home].concat(),
        [b"PRISMTTY_RUNTIME_DIR=".as_slice(), runtime].concat(),
        b"TERM=xterm-256color".to_vec(),
    ]
    .into_iter()
    .map(|entry| CString::new(entry).expect("environment entry"))
    .collect();
    let argv_pointers: Vec<*const libc::c_char> = argv
        .iter()
        .map(|argument| argument.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let envp_pointers: Vec<*const libc::c_char> = envp
        .iter()
        .map(|entry| entry.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a valid, exclusively borrowed rlimit for the call.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) };
    assert_eq!(got, 0, "getrlimit");
    let highest = libc::c_int::try_from(current.rlim_cur.min(65_536)).unwrap_or(65_536);
    let limit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };

    // SAFETY: fork has no memory-safety preconditions. Between fork and exec
    // the child calls only async-signal-safe functions (setsid, dup2, ioctl,
    // close, open, setrlimit, execve, _exit) on data prepared before the fork,
    // and allocates nothing.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        // SAFETY: see the fork above.
        unsafe {
            if terminal && libc::setsid() == -1 {
                libc::_exit(126);
            }
            for (target, fd) in stdio.into_iter().enumerate() {
                if libc::dup2(fd, target as libc::c_int) == -1 {
                    libc::_exit(126);
                }
            }
            if terminal && libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                libc::_exit(126);
            }
            for fd in 3..highest {
                libc::close(fd);
            }
            loop {
                let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                if fd < 0 {
                    libc::_exit(126);
                }
                if fd >= TIGHT_DESCRIPTOR_FLOOR {
                    libc::close(fd);
                    break;
                }
            }
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == -1 {
                libc::_exit(126);
            }
            libc::execve(
                program.as_ptr(),
                argv_pointers.as_ptr(),
                envp_pointers.as_ptr(),
            );
            libc::_exit(127);
        }
    }
    pid
}

/// Waits for this test's own child `pid` and returns its exit status; kills
/// and reaps it if it has not exited in time. The pid cannot be reused while
/// the child is unreaped, so the kill reaches only that child.
fn wait_for_own_child(pid: libc::pid_t, timeout: Duration) -> Option<libc::c_int> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut status = 0;
        // SAFETY: `status` is a valid, exclusively borrowed int for the call.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            return Some(status);
        }
        if Instant::now() >= deadline {
            // SAFETY: kill and waitpid have no memory-safety preconditions;
            // `pid` is this test's unreaped child.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A pipe as two owned files: (read end, write end), close-on-exec from just
/// after pipe() returns. A child started through std `Command` while an end
/// is open, by this test or another one, would otherwise keep a copy of it
/// for its whole life, and the other end would not see it close.
fn pipe_files() -> (File, File) {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid array of two c_int that pipe fills on success.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
    for fd in fds {
        // SAFETY: F_GETFD and F_SETFD take integer arguments and the descriptor is open.
        let set = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            assert!(flags >= 0, "F_GETFD");
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC)
        };
        assert_eq!(set, 0, "FD_CLOEXEC");
    }
    // SAFETY: both descriptors were just created and nothing else owns them.
    unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
}

// A wrapper that starts with few descriptors to spare still runs the command
// and reports its status and output. The early end at the command's exit is
// optional: its two descriptors are taken only once everything the session
// needs is open, and the session goes without it when they are not there.
// The command reports how many of descriptors 3 to 54 it inherited, which
// shows that the wrapper really started with only those above to spare.
#[test]
fn wrapped_command_runs_with_few_descriptors_to_spare() {
    use std::os::unix::fs::OpenOptionsExt;

    for terminal in [false, true] {
        let dir = tempfile::tempdir().expect("scratch directory");
        std::fs::write(dir.path().join("empty.yml"), "rules: []\n").expect("empty config");
        for subdirectory in ["home", "runtime"] {
            std::fs::create_dir(dir.path().join(subdirectory)).expect("private directory");
        }
        let mut arguments = job_command_arguments(dir.path(), COUNT_INHERITED_DESCRIPTORS);
        arguments.pop();
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("openpty");
        let null = File::open("/dev/null").expect("open /dev/null");
        let (captures, child_ends, pid) = if terminal {
            let tty = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOCTTY)
                .open(pair.master.tty_name().expect("outer PTY tty name"))
                .expect("open outer slave tty");
            let capture = CaptureTask::from_master(&*pair.master);
            let fd = tty.as_raw_fd();
            let pid = spawn_wrapper_short_of_descriptors(
                &arguments,
                &dir.path().join("home"),
                &dir.path().join("runtime"),
                [fd, fd, fd],
                true,
                TIGHT_DESCRIPTOR_LIMIT,
            );
            (vec![capture], vec![tty], pid)
        } else {
            let (stdout_read, stdout_write) = pipe_files();
            let (stderr_read, stderr_write) = pipe_files();
            let pid = spawn_wrapper_short_of_descriptors(
                &arguments,
                &dir.path().join("home"),
                &dir.path().join("runtime"),
                [
                    null.as_raw_fd(),
                    stdout_write.as_raw_fd(),
                    stderr_write.as_raw_fd(),
                ],
                false,
                TIGHT_DESCRIPTOR_LIMIT,
            );
            let (stdout_fd, stderr_fd) = (stdout_read.as_raw_fd(), stderr_read.as_raw_fd());
            (
                vec![
                    CaptureTask::from_reader(stdout_read, stdout_fd),
                    CaptureTask::from_reader(stderr_read, stderr_fd),
                ],
                vec![stdout_write, stderr_write],
                pid,
            )
        };
        // The captures end only once no other copy of their write ends or of
        // the outer slave is left, this test's own included.
        drop(child_ends);
        drop(null);
        drop(pair.slave);
        let status = wait_for_own_child(pid, Duration::from_secs(20))
            .unwrap_or_else(|| panic!("terminal stdin {terminal}: the wrapper did not exit"));
        let output: Vec<u8> = captures.iter().flat_map(completed_output).collect();
        let output = without_csi(&output);
        assert!(
            contains_bytes(&output, b"live reload disabled"),
            "terminal stdin {terminal}: the tight descriptor limit did not disable live reload; \
             output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            contains_bytes(&output, b"inherited=52"),
            "terminal stdin {terminal}: the wrapper did not start with descriptors 3 to 54 \
             taken, or the command did not get them; output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 23,
            "terminal stdin {terminal}: the command's status was lost under a tight \
             descriptor limit (wait status {status:#x}); output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            contains_bytes(&output, b"own-word"),
            "terminal stdin {terminal}: the command's output was lost under a tight descriptor \
             limit: {:?}",
            String::from_utf8_lossy(&output)
        );
    }
}

/// The wrapped command for the reload test: it says it is ready, waits for
/// the file `gate` in `$1`, prints a word that only the reloaded rules color,
/// waits for the file `end` and exits 23. Each wait ends after 10 s anyway.
/// The command stays alive until its word has been read: at its exit the
/// wrapper closes its copy of the terminal, which would free a descriptor.
const PRINT_AFTER_THE_GATE: &str = "dir=$1; \
     wait_for() { i=0; while [ ! -e \"$dir/$1\" ] && [ $i -lt 200 ]; do sleep 0.05; \
     i=$((i+1)); done; }; \
     printf 'ready\\n'; wait_for gate; printf 'reloadedword\\n'; wait_for end; exit 23";

/// Runs [`PRINT_AFTER_THE_GATE`] under the wrapper short of descriptors with
/// `limit`, stdin /dev/null and stdout and stderr pipes. Once the command is
/// ready, it gives the configuration a rule for the word and asks for a
/// reload in this test's own runtime directory, then opens the gate, and
/// once the word is out it lets the command end. Returns the wrapper's wait
/// status, its stdout and stderr, and what the reload request printed.
fn ask_for_a_reload_short_of_descriptors(
    limit: libc::rlim_t,
) -> (libc::c_int, Vec<u8>, Vec<u8>, Vec<u8>) {
    let dir = tempfile::tempdir().expect("scratch directory");
    let config = dir.path().join("rules.yml");
    std::fs::write(&config, "rules: []\n").expect("config without rules");
    let (home, runtime) = (dir.path().join("home"), dir.path().join("runtime"));
    for private in [&home, &runtime] {
        std::fs::create_dir(private).expect("private directory");
        // Private whatever the umask: a runtime directory that the group
        // can write to is refused.
        std::fs::set_permissions(private, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("private directory mode");
    }
    let arguments: Vec<std::ffi::OsString> = vec![
        "-c".into(),
        config.clone().into(),
        "--".into(),
        "sh".into(),
        "-c".into(),
        PRINT_AFTER_THE_GATE.into(),
        "sh".into(),
        dir.path().into(),
    ];
    let null = File::open("/dev/null").expect("open /dev/null");
    let (stdout_read, stdout_write) = pipe_files();
    let (stderr_read, stderr_write) = pipe_files();
    let pid = spawn_wrapper_short_of_descriptors(
        &arguments,
        &home,
        &runtime,
        [
            null.as_raw_fd(),
            stdout_write.as_raw_fd(),
            stderr_write.as_raw_fd(),
        ],
        false,
        limit,
    );
    let (stdout_fd, stderr_fd) = (stdout_read.as_raw_fd(), stderr_read.as_raw_fd());
    let stdout = CaptureTask::from_reader(stdout_read, stdout_fd);
    let stderr = CaptureTask::from_reader(stderr_read, stderr_fd);
    drop((null, stdout_write, stderr_write));
    // The session registers for reload before it reads the command's output.
    stdout.wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"ready"));
    std::fs::write(
        &config,
        "rules:\n  - description: reloaded\n    regex: reloadedword\n    color: f#123456\n",
    )
    .expect("config with a rule");
    let reload = std::process::Command::new(env!("CARGO_BIN_EXE_prismtty"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("PRISMTTY_RUNTIME_DIR", &runtime)
        .arg("--reload")
        .output()
        .expect("the reload request runs");
    assert!(
        reload.status.success(),
        "the reload request failed: {:?}",
        String::from_utf8_lossy(&reload.stderr)
    );
    std::fs::write(dir.path().join("gate"), "").expect("open the gate");
    stdout.wait_until(Duration::from_secs(10), |out| {
        contains_bytes(&without_csi(out), b"reloadedword")
    });
    std::fs::write(dir.path().join("end"), "").expect("let the command end");
    let status = wait_for_own_child(pid, Duration::from_secs(20))
        .unwrap_or_else(|| panic!("limit {limit}: the wrapper did not exit"));
    (
        status,
        completed_output(&stdout),
        completed_output(&stderr),
        reload.stdout,
    )
}

// A reload works wherever the session registered for it. Registration is
// optional and comes after everything else the session needs, so at the
// lowest limit where a session off the terminal still registers it has just
// the room registration took; a descriptor the session holds from then on
// would make every reload fail with "Too many open files". The test finds
// that limit instead of counting descriptors, and asks for a reload there
// while the command runs.
#[test]
fn reload_works_at_the_lowest_descriptor_limit_that_registers_it() {
    for limit in TIGHT_DESCRIPTOR_LIMIT..TIGHT_DESCRIPTOR_LIMIT + 32 {
        let (status, stdout, stderr, reload) = ask_for_a_reload_short_of_descriptors(limit);
        let report = format!(
            "limit {limit}; wait status {status:#x}; stdout {:?}; stderr {:?}; reload {:?}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr),
            String::from_utf8_lossy(&reload)
        );
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 23,
            "the command's status was lost: {report}"
        );
        if contains_bytes(&stderr, b"live reload disabled") {
            continue;
        }
        // A descriptor taken before live reload registers moves this limit
        // up, so it is pinned where it was measured.
        #[cfg(target_os = "macos")]
        assert_eq!(
            limit,
            TIGHT_DESCRIPTOR_LIMIT + 4,
            "the lowest limit that registers live reload moved: {report}"
        );
        assert_ne!(
            limit, TIGHT_DESCRIPTOR_LIMIT,
            "live reload was not disabled at the tight limit, so this is not the lowest limit \
             that registers it: {report}"
        );
        assert!(
            !contains_bytes(&stderr, b"reload ignored"),
            "the session registered for reload but could not reload: {report}"
        );
        assert!(
            contains_bytes(&stdout, b"mreloadedword"),
            "the reloaded rule did not color the word: {report}"
        );
        return;
    }
    panic!("no limit registered the session for live reload");
}

/// Closing the outer terminal (a window close, or a dropped ssh link) hangs
/// up the wrapper's controlling tty: stderr becomes unwritable and SIGHUP
/// arrives. Cleanup diagnostics must not panic there, so the wrapper still
/// reaps the wrapped child and exits 128+SIGHUP instead of aborting.
fn assert_hangup_exits_cleanly(script: &str, pending_input: usize) {
    let scratch = Scratch::new();
    let mut session = OnTerminal::start(&scratch, &[], script);
    let child_pid = wait_for_pid_file(&scratch.sessions(), Duration::from_secs(2));

    if pending_input > 0 {
        // Queue more input than the wrapped child's PTY holds, so the input
        // forwarder is blocked writing it when the hangup arrives.
        let master = session.master.as_ref().expect("terminal open");
        let master_fd = master.as_raw_fd().expect("PTY master fd");
        // Close-on-exec for the reason given in `CaptureTask::from_master`.
        // SAFETY: `master_fd` is the open PTY master; F_DUPFD_CLOEXEC returns a fresh descriptor
        // this test owns.
        let writer_fd = unsafe { libc::fcntl(master_fd, libc::F_DUPFD_CLOEXEC, 0) };
        assert!(writer_fd >= 0, "duplicate PTY master fd failed");
        // SAFETY: `writer_fd` is a freshly duplicated descriptor that nothing else owns or closes.
        let mut writer = unsafe { File::from_raw_fd(writer_fd) };
        // SAFETY: F_GETFL and F_SETFL take integer arguments and `writer_fd` is open.
        unsafe {
            let flags = libc::fcntl(writer_fd, libc::F_GETFL);
            libc::fcntl(writer_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let chunk = [b'y'; 4096];
        let mut written = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        while written < pending_input && Instant::now() < deadline {
            match writer.write(&chunk) {
                Ok(n) => written += n,
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
        thread::sleep(Duration::from_millis(200));
    }

    session.hang_up();

    assert_eq!(
        session
            .wrapper
            .wait_for_exit(Duration::from_secs(10))
            .and_then(|status| status.code()),
        Some(128 + libc::SIGHUP),
        "wrapper did not exit cleanly after a terminal hangup"
    );
    assert!(
        wait_for_condition(Duration::from_secs(5), || !process_exists(child_pid)),
        "wrapped child survived a terminal hangup"
    );
}

#[test]
fn terminal_hangup_exits_cleanly_and_reaps_child() {
    assert_hangup_exits_cleanly("echo READY; exec sleep 1000", 0);
}

#[test]
fn terminal_hangup_with_blocked_input_forwarder_still_terminates() {
    assert_hangup_exits_cleanly("stty raw -echo; echo READY; exec sleep 1000", 128 * 1024);
}

/// Opens the slave of the PTY that `master` belongs to as a new file
/// description with O_NONBLOCK set.
fn open_nonblocking_terminal(master: &dyn portable_pty::MasterPty) -> File {
    use std::os::unix::fs::OpenOptionsExt;

    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(master.tty_name().expect("outer PTY tty name"))
        .expect("open outer slave tty");
    // SAFETY: F_GETFL and F_SETFL take integer arguments; `tty` is a descriptor this test owns.
    unsafe {
        let flags = libc::fcntl(tty.as_raw_fd(), libc::F_GETFL);
        assert!(flags >= 0, "F_GETFL failed");
        assert_eq!(
            libc::fcntl(tty.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
            0,
            "F_SETFL failed"
        );
    }
    tty
}

/// Runs `ptty sh -c <script>` as the session leader of the PTY that `master`
/// belongs to, on a terminal file description with O_NONBLOCK set. The
/// wrapper's stdin, stdout and stderr all share that description, as they do
/// when it is started from a shell. It registers for reload in `runtime` and
/// reads an empty configuration written beside it.
fn spawn_ptty_on_nonblocking_terminal(
    master: &dyn portable_pty::MasterPty,
    script: &str,
    runtime: &std::path::Path,
) -> ProcessGuard {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let tty = open_nonblocking_terminal(master);
    let config = runtime.with_file_name("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ptty"));
    command
        .env("PRISMTTY_RUNTIME_DIR", runtime)
        .arg("-c")
        .arg(&config)
        .args(["sh", "-c", script])
        .stdin(Stdio::from(tty.try_clone().expect("stdin tty")))
        .stdout(Stdio::from(tty.try_clone().expect("stdout tty")))
        .stderr(Stdio::from(tty.try_clone().expect("stderr tty")));
    // SAFETY: setsid and ioctl are async-signal-safe and run in the forked child before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ProcessGuard::new(command.spawn().expect("spawn ptty"))
}

/// The terminal's open file description is shared by every process on it, so
/// another program (a libuv tool, a crashed TUI) can leave O_NONBLOCK set on
/// it. The stdin forwarder must wait for input instead of treating EAGAIN as
/// an input failure that kills the wrapped session.
#[test]
fn nonblocking_terminal_stdin_does_not_kill_the_session() {
    use std::os::unix::process::ExitStatusExt;

    let runtime = tempfile::tempdir().expect("runtime directory");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let capture = CaptureTask::from_master(&*pair.master);
    let mut ptty = spawn_ptty_on_nonblocking_terminal(
        &*pair.master,
        "echo READY; read x; echo got=$x",
        &runtime.path().join("runtime"),
    );

    let ready = capture.wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
    assert!(
        contains_bytes(&ready, b"READY"),
        "wrapped command never started: {:?}",
        String::from_utf8_lossy(&ready)
    );
    // Give the forwarder time to find the non-blocking stdin empty.
    thread::sleep(Duration::from_millis(300));
    let mut writer = pair.master.take_writer().expect("PTY master writer");
    writer.write_all(b"hello\r").expect("type into outer PTY");
    writer.flush().expect("flush outer PTY");

    let status = ptty
        .wait_for_exit(Duration::from_secs(10))
        .expect("wrapper exits after the child reads its line");
    let output = capture.wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"got=hello")
    });
    assert_eq!(
        status.signal(),
        None,
        "output: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        contains_bytes(&output, b"got=hello"),
        "wrapped session did not receive input: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(
        status.code(),
        Some(0),
        "output: {:?}",
        String::from_utf8_lossy(&output)
    );
}

/// The same description is the wrapper's stdout, so a burst of output that
/// the terminal does not drain at once fills its queue and a write reports
/// EAGAIN. The wrapper must wait for room instead of ending the session.
#[test]
fn nonblocking_terminal_output_does_not_kill_the_session() {
    let runtime = tempfile::tempdir().expect("runtime directory");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut ptty = spawn_ptty_on_nonblocking_terminal(
        &*pair.master,
        "i=0; while [ $i -lt 2000 ]; do echo \"burst line $i\"; i=$((i+1)); done; echo BURSTEND",
        &runtime.path().join("runtime"),
    );
    // Read nothing yet, so the burst fills the terminal's output queue.
    thread::sleep(Duration::from_millis(500));
    let capture = CaptureTask::from_master(&*pair.master);

    let status = ptty
        .wait_for_exit(Duration::from_secs(20))
        .expect("wrapper exits after the burst");
    let output = capture.wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"BURSTEND")
    });
    let tail = String::from_utf8_lossy(&output[output.len().saturating_sub(300)..]);
    assert_eq!(status.code(), Some(0), "output ends with: {tail:?}");
    assert!(
        contains_bytes(&output, b"BURSTEND"),
        "the burst did not reach the terminal; output ends with: {tail:?}"
    );
}

/// Stdin mode (`cmd | prismtty`) writes to the terminal through such a
/// description as well. A burst that the terminal does not drain at once must
/// wait for room there too instead of ending the run with an I/O error.
#[test]
fn nonblocking_terminal_output_does_not_end_stdin_mode() {
    use std::process::{Command, Stdio};

    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty = open_nonblocking_terminal(&*pair.master);
    let work = tempfile::tempdir().expect("work directory");
    let input = work.path().join("burst.txt");
    let mut burst: String = (0..2000).map(|i| format!("burst line {i}\n")).collect();
    burst.push_str("BURSTEND\n");
    std::fs::write(&input, burst).expect("write burst");
    let config = work.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("empty config");
    let mut ptty = ProcessGuard::new(
        Command::new(env!("CARGO_BIN_EXE_ptty"))
            .env("PRISMTTY_RUNTIME_DIR", work.path().join("runtime"))
            .arg("-c")
            .arg(&config)
            .stdin(File::open(&input).expect("open burst"))
            .stdout(Stdio::from(tty.try_clone().expect("stdout tty")))
            .stderr(Stdio::from(tty))
            .spawn()
            .expect("spawn ptty"),
    );
    // Read nothing yet, so the burst fills the terminal's output queue.
    thread::sleep(Duration::from_millis(500));
    let capture = CaptureTask::from_master(&*pair.master);

    let status = ptty
        .wait_for_exit(Duration::from_secs(20))
        .expect("prismtty exits after the burst");
    let output = capture.wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"BURSTEND")
    });
    let tail = String::from_utf8_lossy(&output[output.len().saturating_sub(300)..]);
    assert_eq!(status.code(), Some(0), "output ends with: {tail:?}");
    assert!(
        contains_bytes(&output, b"BURSTEND"),
        "the burst did not reach the terminal; output ends with: {tail:?}"
    );
}

/// A wrapped session puts the terminal in raw mode, where LF no longer returns
/// the cursor to the left edge. A diagnostic that ended in a bare LF left the
/// lines after it starting mid-screen.
#[test]
fn diagnostics_in_a_raw_terminal_end_in_cr_lf() {
    let home = tempfile::tempdir().expect("home");
    let config = home.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("config writes");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_ptty"));
    builder.env_clear();
    builder.env("HOME", home.path());
    builder.env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"));
    builder.env("PATH", "/usr/bin:/bin");
    builder.args(["--show-profile", "--benchmark", "--profile", "generic"]);
    builder.arg("--config");
    builder.arg(&config);
    builder.args(["--", "/bin/sh", "-c", "printf 'started\\n'"]);
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn interactive ptty");
    drop(pair.slave);
    let mut ptty = PtySession::new(child, &*pair.master);

    let status = ptty.wait_for_exit(Duration::from_secs(10));
    let output = ptty.capture().wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"Processed ")
    });

    assert_eq!(status, Some(0), "{:?}", String::from_utf8_lossy(&output));
    for line in [
        &b"prismtty: profiles selected: generic\r\n"[..],
        b"Benchmark results (time spent, match count):\r\n",
    ] {
        assert!(
            contains_bytes(&output, line),
            "{:?}",
            String::from_utf8_lossy(&output)
        );
    }
    let bare_lf = output
        .iter()
        .enumerate()
        .any(|(idx, byte)| *byte == b'\n' && (idx == 0 || output[idx - 1] != b'\r'));
    assert!(!bare_lf, "{:?}", String::from_utf8_lossy(&output));
}

/// Runs `ptty` on a fresh terminal whose slave has `outer_oflag` added to its
/// output flags, with the wrapped `script` and an optional shell redirection
/// for ptty's stdout. With `drawn_before_enter`, the script is expected to
/// wait for a line of input: the terminal must have received those bytes,
/// with the keyboard still read raw, before Enter is typed. Returns what the
/// terminal received and what the redirection saved in `$SAVED`.
fn run_on_terminal(
    outer_oflag: libc::tcflag_t,
    script: &str,
    redirect: &str,
    drawn_before_enter: Option<&[u8]>,
) -> (Vec<u8>, Option<Vec<u8>>) {
    use std::os::unix::fs::OpenOptionsExt;

    let home = tempfile::tempdir().expect("home");
    let config = home.path().join("empty.yml");
    std::fs::write(&config, "rules: []\n").expect("config writes");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty_path = pair.master.tty_name().expect("outer PTY tty name");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&tty_path)
        .expect("open outer slave tty");
    // SAFETY: termios is a plain C struct that tcgetattr fills before it is read.
    let mut attrs = unsafe { std::mem::zeroed::<libc::termios>() };
    // SAFETY: `tty` is an open terminal and `attrs` a valid termios for both calls.
    unsafe {
        assert_eq!(
            libc::tcgetattr(tty.as_raw_fd(), &mut attrs),
            0,
            "tcgetattr on the outer terminal {} (descriptor {}) before the shell starts: {}",
            tty_path.display(),
            tty.as_raw_fd(),
            std::io::Error::last_os_error()
        );
        attrs.c_oflag |= outer_oflag;
        assert_eq!(
            libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &attrs),
            0,
            "tcsetattr on the outer terminal {} (descriptor {}) before the shell starts: {}",
            tty_path.display(),
            tty.as_raw_fd(),
            std::io::Error::last_os_error()
        );
    }
    let mut builder = CommandBuilder::new("/bin/sh");
    builder.env_clear();
    builder.env("HOME", home.path());
    builder.env("PRISMTTY_RUNTIME_DIR", home.path().join("runtime"));
    builder.env("PATH", "/usr/bin:/bin");
    builder.env("PTTY", env!("CARGO_BIN_EXE_ptty"));
    builder.env("CONFIG", &config);
    builder.env("SCRIPT", script);
    builder.env("SAVED", home.path().join("saved.out"));
    builder.env("STATUS", home.path().join("status"));
    builder.args([
        "-c",
        &format!(
            "{{ \"$PTTY\" --config \"$CONFIG\" -- /bin/sh -c \"$SCRIPT\"; echo $? > \"$STATUS\"; }} {redirect}; \
             echo wrapper-status=$(cat \"$STATUS\")"
        ),
    ]);
    let child = pair.slave.spawn_command(builder).expect("spawn shell");
    drop(pair.slave);
    let mut shell = PtySession::new(child, &*pair.master);

    if let Some(drawn) = drawn_before_enter {
        let seen = shell
            .capture()
            .wait_until(Duration::from_secs(10), |out| contains_bytes(out, drawn));
        // SAFETY: `tty` is an open terminal and `attrs` a valid termios.
        let read = unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut attrs) };
        if read != 0 {
            // Read first: the calls below can change errno.
            let error = std::io::Error::last_os_error();
            let shell_pid = shell.pid();
            let shell_state = match shell.wait_for_exit(Duration::ZERO) {
                Some(code) => format!(
                    "had exited with exit code {code} (portable-pty reports 1 also for a death \
                     by signal)"
                ),
                None => "was still running".to_owned(),
            };
            panic!(
                "tcgetattr on the outer terminal {} (descriptor {}) after the wait for {:?}, \
                 which {}, failed: {error}; the shell (pid {shell_pid}, the terminal's session \
                 leader) {shell_state}; the wrapper's status file: {:?}; the terminal received: \
                 {:?}",
                tty_path.display(),
                tty.as_raw_fd(),
                String::from_utf8_lossy(drawn),
                if contains_bytes(&seen, drawn) {
                    "was drawn"
                } else {
                    "was not drawn within 10 s"
                },
                std::fs::read_to_string(home.path().join("status")).ok(),
                String::from_utf8_lossy(&seen)
            );
        }
        assert!(
            contains_bytes(&seen, drawn) && attrs.c_lflag & libc::ICANON == 0,
            "while the keyboard is read raw (ICANON {}): {:?}",
            attrs.c_lflag & libc::ICANON != 0,
            String::from_utf8_lossy(&seen)
        );
        // Not `take_writer`: dropping that writer types a newline and an end
        // of input of its own.
        let keyboard = pair.master.as_raw_fd().expect("outer PTY descriptor");
        // SAFETY: `keyboard` is the open PTY master and the buffer is one byte.
        let typed = unsafe { libc::write(keyboard, b"\n".as_ptr().cast(), 1) };
        assert_eq!(typed, 1, "type Enter");
    }
    let status = shell.wait_for_exit(Duration::from_secs(10));
    let output = shell.capture().wait_until(Duration::from_secs(2), |out| {
        contains_bytes(out, b"wrapper-status=0")
    });
    drop(tty);
    assert_eq!(status, Some(0), "{:?}", String::from_utf8_lossy(&output));
    assert!(
        contains_bytes(&output, b"wrapper-status=0"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    (output, std::fs::read(home.path().join("saved.out")).ok())
}

fn has_bare_lf(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .any(|(idx, byte)| *byte == b'\n' && (idx == 0 || bytes[idx - 1] != b'\r'))
}

/// The output flag that makes a terminal write spaces in place of a tab.
fn expand_tabs() -> libc::tcflag_t {
    use nix::sys::termios::OutputFlags;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flag = OutputFlags::TAB3;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flag = OutputFlags::OXTABS;
    flag.bits()
}

/// With the keyboard on a terminal and the output saved to a file, the wrapped
/// PTY starts from the terminal's settings. None of the terminal's output
/// conversions belong in the file: no CR in front of a LF, and no spaces in
/// place of a tab when the terminal expands tabs.
#[test]
fn output_saved_from_a_terminal_session_keeps_the_commands_bytes() {
    let (_, saved) = run_on_terminal(
        expand_tabs(),
        "printf 'a\\tb\\nx\\r\\ny\\rz\\n'",
        "> \"$SAVED\"",
        None,
    );
    let saved = saved.expect("saved output");

    assert_eq!(
        saved,
        b"a\tb\nx\r\ny\rz\n",
        "{:?}",
        String::from_utf8_lossy(&saved)
    );
}

/// `ptty cmd | tee log` typed at a terminal: the wrapper keeps that terminal
/// raw and the output comes back to it through `tee`, so the lines need the
/// CR the command's PTY puts in front of each LF, in the pipe too. The command
/// waits for a line of input, so the lines are drawn while the wrapper holds
/// the terminal, not after it gave it back.
#[test]
fn output_piped_back_to_the_terminal_does_not_stair_step() {
    let (terminal, saved) = run_on_terminal(
        0,
        "printf 'a\\nb\\nc\\n'; read line",
        "| tee \"$SAVED\"",
        Some(b"a\r\nb\r\nc\r\n"),
    );

    // The typed Enter is echoed by the command's PTY into the pipe as well.
    assert_eq!(saved.as_deref(), Some(&b"a\r\nb\r\nc\r\n\r\n"[..]));
    assert!(
        !has_bare_lf(&terminal),
        "{:?}",
        String::from_utf8_lossy(&terminal)
    );
}

/// A full-screen program turns its PTY's LF conversion off and writes a bare
/// LF to go one row down in the same column. Through `tee` that LF has to
/// reach the terminal bare; a CR in front of it would send the next
/// characters to the left edge.
#[test]
fn a_bare_line_feed_piped_back_to_the_terminal_stays_bare() {
    let (terminal, _) = run_on_terminal(
        0,
        "stty -opost; printf 'ab\\ncd\\n'; read line",
        "| tee \"$SAVED\"",
        Some(b"ab\ncd\n"),
    );

    assert!(
        !contains_bytes(&terminal, b"ab\r\ncd"),
        "{:?}",
        String::from_utf8_lossy(&terminal)
    );
}

/// On a terminal the wrapper keeps the outer terminal raw, so the wrapped PTY
/// still has to turn each LF into CR LF, as before.
#[test]
fn output_on_a_terminal_still_ends_lines_with_cr_lf() {
    let (output, _) = run_on_terminal(0, "printf 'a\\nb\\n'", "", None);

    assert!(
        contains_bytes(&output, b"a\r\nb\r\n"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

// A shell decides whether one Ctrl-C ends a loop or a script from how the
// command it waited for ended. An interactive shell stops when the job was
// killed by SIGINT; a script stops when the shell itself received SIGINT. The
// wrapper therefore ends by SIGINT when the command it wrapped was killed by
// SIGINT, so a loop typed at a prompt around `ptty cmd` stops as it does
// around `cmd`. Every wrapper below runs with its own HOME, configuration
// directory, runtime directory and an explicit empty config, and starts with
// SIGINT set the way the test says, so a disposition or mask the test runner
// inherited cannot decide the result.

/// How a test starts a process with respect to one signal.
#[derive(Clone, Copy)]
enum Entry {
    /// Default action and unblocked, as a shell starts a foreground command.
    Default,
    /// Ignored, as a non-interactive shell starts `cmd &`.
    Ignored,
    /// Blocked in the signal mask.
    Blocked,
}

/// Which session a process a test starts belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leader {
    /// The test's own, as a command run from a shell script is.
    Inherited,
    /// The test's own, in a process group of its own, as a job-control shell
    /// starts a job: its parent, this test, is in another group of the same
    /// session, so the group is one that can be continued.
    Job,
    /// A new session of its own, without a terminal.
    Session,
    /// A new session whose controlling terminal is the one on its stdin.
    SessionOnTerminal,
}

/// On macOS the first use of libnotify in a process sets up its globals once,
/// and a fork while another thread is inside that set-up aborts the child in
/// libnotify's fork handler, before exec ("os_once_t is corrupt", seen twice
/// in this suite). A spawn with `pre_exec` forks, so the set-up is finished
/// before the first one.
fn settle_fork_handlers() {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: a libSystem function that takes a plain int and only reads
        // libnotify's own state.
        unsafe extern "C" {
            fn notify_is_valid_token(token: libc::c_int) -> bool;
        }
        static SETTLED: std::sync::Once = std::sync::Once::new();
        // SAFETY: see the declaration above.
        SETTLED.call_once(|| unsafe {
            notify_is_valid_token(0);
        });
    }
}

/// Every signal the tests of 1.5.0's signal handling send or rely on. Each
/// wrapper they start gets them all at their default action and unblocked.
const TEST_SIGNALS: [libc::c_int; 11] = [
    libc::SIGINT,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGALRM,
    libc::SIGVTALRM,
    libc::SIGPROF,
    libc::SIGXCPU,
    libc::SIGXFSZ,
];

#[cfg(target_os = "macos")]
const FATAL_TEST_SIGNALS: [libc::c_int; 8] = [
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
const FATAL_TEST_SIGNALS: [libc::c_int; 7] = [
    libc::SIGBUS,
    libc::SIGSEGV,
    libc::SIGABRT,
    libc::SIGTRAP,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGSYS,
];

/// `signals`, each at its default action and unblocked.
fn at_default(signals: &[libc::c_int]) -> Vec<(libc::c_int, Entry)> {
    signals
        .iter()
        .map(|signal| (*signal, Entry::Default))
        .collect()
}

/// Starts the process `command` runs in the session `leader` names, with each
/// signal in `signals` set as its entry says, in that order, whatever this
/// test process inherited: a runner that ignores or blocks a signal (`nohup`,
/// a background job) must not decide a test. A test lists every signal it
/// sends or relies on.
fn start_with_signals(
    command: &mut std::process::Command,
    leader: Leader,
    signals: &[(libc::c_int, Entry)],
) {
    use std::os::unix::process::CommandExt;

    settle_fork_handlers();
    let signals = signals.to_vec();
    // SAFETY: the closure runs in the forked child before exec and only calls
    // async-signal-safe functions (setpgid, setsid, ioctl, signal,
    // sigemptyset, sigaddset, sigprocmask) on a stack-local signal set;
    // `signals` was allocated before the fork and is only read.
    unsafe {
        command.pre_exec(move || {
            if leader == Leader::Job && libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if matches!(leader, Leader::Session | Leader::SessionOnTerminal) && libc::setsid() == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            if leader == Leader::SessionOnTerminal && libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            for &(signal, entry) in &signals {
                let mut set = std::mem::zeroed::<libc::sigset_t>();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, signal);
                let (action, how) = match entry {
                    Entry::Default => (libc::SIG_DFL, libc::SIG_UNBLOCK),
                    Entry::Ignored => (libc::SIG_IGN, libc::SIG_UNBLOCK),
                    Entry::Blocked => (libc::SIG_DFL, libc::SIG_BLOCK),
                };
                libc::signal(signal, action);
                libc::sigprocmask(how, &set, std::ptr::null_mut());
            }
            Ok(())
        });
    }
}

/// A scratch HOME, configuration directory, runtime directory and config
/// for one test.
struct Scratch {
    dir: tempfile::TempDir,
    config: &'static str,
}

/// The word the cleanup tests leave as the command's last, unterminated
/// output, and the one rule of their config, which colours it.
const HELD_TAIL: &str = "heldtail";

impl Scratch {
    /// With an empty config.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("scratch directory");
        std::fs::write(dir.path().join("empty.yml"), "rules: []\n").expect("empty config");
        Self {
            dir,
            config: "empty.yml",
        }
    }

    /// With a config whose one rule colours `HELD_TAIL`, so a session that
    /// ends on it has a colour open to close.
    fn colouring_the_held_tail() -> Self {
        let mut scratch = Self::new();
        std::fs::write(
            scratch.path("tail.yml"),
            format!(
                "rules:\n  - description: held tail\n    regex: {HELD_TAIL}\n    color: f#ff0000\n"
            ),
        )
        .expect("config with one rule");
        scratch.config = "tail.yml";
        scratch
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self) -> std::path::PathBuf {
        self.path(self.config)
    }

    /// The pid file a wrapper with process id `pid` registers while it runs.
    fn pid_file(&self, pid: libc::pid_t) -> std::path::PathBuf {
        self.path("runtime").join("pids.d").join(pid.to_string())
    }

    /// Replaces the environment of `command` with the scratch one. The
    /// wrapper path and its config are in `PTTY` and `CONFIG` for shells.
    fn environment(&self, command: &mut std::process::Command) {
        command
            .env_clear()
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("PRISMTTY_RUNTIME_DIR", self.path("runtime"))
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("PTTY", env!("CARGO_BIN_EXE_ptty"))
            .env("CONFIG", self.config())
            .env("SCRATCH", self.dir.path())
            .env(TEST_TAG, test_tag());
    }

    /// The file in which the sessions a test's processes lead record their
    /// pid, for `SessionSweep`.
    fn sessions(&self) -> std::path::PathBuf {
        self.path("sessions")
    }

    /// `ptty -c <config> [extra] -- sh -c <script>`. The command first records
    /// its pid: under the wrapper it leads a session of its own.
    fn wrapper(&self, extra: &[&std::ffi::OsStr], script: &str) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ptty"));
        self.environment(&mut command);
        command.arg("-c").arg(self.config());
        command.args(extra);
        command.args([
            "--",
            "/bin/sh",
            "-c",
            &format!("echo $$ >> \"$SCRATCH/sessions\"; {script}"),
        ]);
        command
    }
}

/// Every process these tests start carries this variable, so a run can be
/// checked from outside for anything it left behind. Its value is the test
/// process's own value of it, or `pty2`.
const TEST_TAG: &str = "PTY2_TEST_TAG";

fn test_tag() -> String {
    std::env::var(TEST_TAG).unwrap_or_else(|_| "pty2".to_owned())
}

/// Kills, when it is dropped, every process left in the sessions a test
/// created, on return and on panic alike. Those are the sessions of the
/// processes in the tree under `root`, a process the test spawned, and the
/// sessions whose leaders wrote their pid to `marker`, one per line: a
/// command under the wrapper leads a session of its own, and is no longer in
/// the tree once the wrapper is gone. Processes are found by session id,
/// never by name, and the test's own session is never touched. Declare it
/// after the guard of `root`, so it runs first, while the tree is whole.
struct SessionSweep {
    root: libc::pid_t,
    marker: std::path::PathBuf,
}

impl SessionSweep {
    fn new(root: libc::pid_t, marker: std::path::PathBuf) -> Self {
        Self { root, marker }
    }
}

impl Drop for SessionSweep {
    fn drop(&mut self) {
        // SAFETY: getsid and getpid have no memory-safety preconditions.
        let (own_session, own_pid) = unsafe { (libc::getsid(0), libc::getpid()) };
        let mut swept = Vec::new();
        let mut killed = Vec::new();
        // A process that forked while it was being killed is caught by the
        // next pass.
        for _ in 0..3 {
            let processes = all_processes();
            let mut sessions: Vec<libc::pid_t> = process_tree(&processes, self.root)
                .into_iter()
                .filter_map(session_of)
                .collect();
            sessions.extend(
                std::fs::read_to_string(&self.marker)
                    .unwrap_or_default()
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<libc::pid_t>().ok()),
            );
            sessions.retain(|session| *session > 1 && *session != own_session);
            sessions.sort_unstable();
            sessions.dedup();
            let mut found = false;
            for (pid, _) in processes {
                if pid != own_pid
                    && session_of(pid).is_some_and(|session| sessions.contains(&session))
                {
                    // SAFETY: kill has no memory-safety preconditions; `pid` is in a session this
                    // test created.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    killed.push(pid);
                    found = true;
                }
            }
            swept.extend(sessions);
            if !found {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        swept.sort_unstable();
        swept.dedup();
        eprintln!("swept sessions {swept:?}, killed {killed:?}");
    }
}

/// Every process as (pid, parent pid).
fn all_processes() -> Vec<(libc::pid_t, libc::pid_t)> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect()
}

/// `root` and every process below it.
fn process_tree(processes: &[(libc::pid_t, libc::pid_t)], root: libc::pid_t) -> Vec<libc::pid_t> {
    let mut tree = vec![root];
    let mut next = 0;
    while next < tree.len() {
        let parent = tree[next];
        tree.extend(
            processes
                .iter()
                .filter(|(_, ppid)| *ppid == parent)
                .map(|(pid, _)| *pid),
        );
        next += 1;
    }
    tree
}

fn session_of(pid: libc::pid_t) -> Option<libc::pid_t> {
    // SAFETY: getsid has no memory-safety preconditions.
    let session = unsafe { libc::getsid(pid) };
    (session > 0).then_some(session)
}

/// The script the tests use to kill a command with SIGINT dies from it
/// without the wrapper too, so the wrapped result is compared with the
/// command's own.
fn assert_sh_dies_from_its_own_sigint() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    let mut bare = Command::new("/bin/sh");
    bare.args(["-c", "kill -INT $$; sleep 5"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    start_with_signals(
        &mut bare,
        Leader::Inherited,
        &[(libc::SIGINT, Entry::Default)],
    );
    let status = bare.status().expect("run sh without the wrapper");
    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "control: sh did not die from its own SIGINT ({status:?})"
    );
}

fn wait_for_file_containing(path: &std::path::Path, needle: &[u8], timeout: Duration) -> bool {
    wait_for_condition(timeout, || {
        std::fs::read(path).is_ok_and(|contents| contains_bytes(&contents, needle))
    })
}

/// The outer terminal's settings, read where they can still be read after
/// the wrapper, its session leader, has exited. macOS then revokes the slave
/// from every descriptor, but both ends share one set of settings there, so
/// they are read through the master. Linux keeps the slave usable and gives
/// the master settings of its own.
fn outer_terminal_settings(
    tty: &File,
    master: &dyn portable_pty::MasterPty,
) -> nix::sys::termios::Termios {
    #[cfg(target_os = "macos")]
    {
        let _ = tty;
        let fd = master.as_raw_fd().expect("outer PTY descriptor");
        // SAFETY: `fd` is the PTY master that `master` keeps open for this call.
        let master = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        nix::sys::termios::tcgetattr(master).expect("terminal settings")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = master;
        nix::sys::termios::tcgetattr(tty).expect("terminal settings")
    }
}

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

#[cfg(target_os = "macos")]
#[test]
fn raw_terminal_mode_comparison_ignores_only_pendin() {
    // Darwin calls this raw control bit CDTR_IFLOW, but the Rust libc crate does not export it.
    const RAW_ONLY_CFLAG: libc::tcflag_t = 0x0004_0000;

    let original = libc::termios {
        c_iflag: 0,
        c_oflag: 0,
        c_cflag: 0,
        c_lflag: 0,
        c_cc: [0; libc::NCCS],
        c_ispeed: 0,
        c_ospeed: 0,
    };
    let mut pendin = original;
    pendin.c_lflag ^= libc::PENDIN;
    assert!(same_terminal_mode(
        &Termios::from(original),
        &Termios::from(pendin)
    ));

    let mut pendin_and_cdtr_iflow = pendin;
    pendin_and_cdtr_iflow.c_cflag ^= RAW_ONLY_CFLAG;
    assert!(!same_terminal_mode(
        &Termios::from(original),
        &Termios::from(pendin_and_cdtr_iflow)
    ));

    let mut echo = original;
    echo.c_lflag ^= libc::ECHO;
    assert!(!same_terminal_mode(
        &Termios::from(original),
        &Termios::from(echo)
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn restored_terminal_mode_ignores_kernel_pendin() {
    use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};

    let pair = nix::pty::openpty(None, None).expect("open PTY");
    let original = tcgetattr(&pair.slave).expect("read original terminal mode");
    let mut raw = original.clone();
    cfmakeraw(&mut raw);
    tcsetattr(&pair.slave, SetArg::TCSANOW, &raw).expect("set raw terminal mode");
    tcsetattr(&pair.slave, SetArg::TCSANOW, &original).expect("restore terminal mode");
    let restored = tcgetattr(&pair.slave).expect("read restored terminal mode");

    let restored_raw = libc::termios::from(restored.clone());
    let original_raw = libc::termios::from(original.clone());
    assert!(same_terminal_mode(&restored, &original));
    if restored_raw != original_raw {
        assert_eq!(restored_raw.c_lflag ^ original_raw.c_lflag, libc::PENDIN);
    }
}

/// Whether `output` shows `HELD_TAIL` in a foreground colour that is closed
/// right after it, by a full reset or a foreground reset.
fn held_tail_coloured_and_closed(output: &[u8]) -> bool {
    let tail = HELD_TAIL.as_bytes();
    let Some(at) = output.windows(tail.len()).position(|window| window == tail) else {
        return false;
    };
    let before = &output[..at];
    let after = &output[at + tail.len()..];
    contains_bytes(&before[before.len().saturating_sub(24)..], b"\x1b[38;")
        && (after.starts_with(b"\x1b[0m") || after.starts_with(b"\x1b[39m"))
}

/// Whether the trace has drawn `HELD_TAIL` followed by its colour reset.
fn trace_has_closed_held_tail(trace: &str) -> bool {
    [b"\x1b[0m".as_slice(), b"\x1b[39m"]
        .iter()
        .any(|reset| trace_has(trace, "RENDER", &[HELD_TAIL.as_bytes(), reset].concat()))
}

/// Hex of `bytes` as `--trace-io` writes it.
fn trace_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the trace has a `direction` line whose bytes contain `bytes`.
fn trace_has(trace: &str, direction: &str, bytes: &[u8]) -> bool {
    let hex = trace_hex(bytes);
    trace
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(direction) && line.contains(&hex))
}

/// A wrapper run with stdin, stdout and stderr redirected: its real wait
/// status and what it wrote.
struct RedirectedRun {
    status: std::process::ExitStatus,
    output: String,
    pid: libc::pid_t,
}

/// Runs the wrapper on `script` with stdin from /dev/null and output to a
/// file. With `signal`, sends it to the wrapper once the script printed READY.
fn run_redirected(
    scratch: &Scratch,
    extra: &[&std::ffi::OsStr],
    script: &str,
    entry: Entry,
    signal: Option<libc::c_int>,
) -> RedirectedRun {
    use std::process::Stdio;

    let output_path = scratch.path("output");
    let mut command = scratch.wrapper(extra, script);
    command
        .stdin(Stdio::null())
        .stdout(File::create(&output_path).expect("output file"))
        .stderr(File::create(scratch.path("stderr")).expect("stderr file"));
    let mut signals = vec![(libc::SIGINT, entry)];
    signals.extend(
        signal
            .filter(|signal| *signal != libc::SIGINT)
            .map(|signal| (signal, Entry::Default)),
    );
    start_with_signals(&mut command, Leader::Inherited, &signals);
    let mut wrapper = ProcessGuard::new(command.spawn().expect("spawn ptty"));
    let pid = wrapper.pid();
    let _sweep = SessionSweep::new(pid, scratch.sessions());
    if let Some(signal) = signal {
        assert!(
            wait_for_file_containing(&output_path, b"READY", Duration::from_secs(10)),
            "the command never printed READY: {:?}",
            std::fs::read_to_string(&output_path)
        );
        // SAFETY: kill has no memory-safety preconditions; the target is the wrapper this test
        // spawned and has not reaped.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }
    // Long enough for a command killed by SIGQUIT on Linux, whose death runs
    // the core handler first: on one CI runner that took more than 6 s.
    let status = wrapper
        .wait_for_exit(Duration::from_secs(30))
        .expect("wrapper exits");
    let mut output = std::fs::read_to_string(&output_path).unwrap_or_default();
    output.push_str(&std::fs::read_to_string(scratch.path("stderr")).unwrap_or_default());
    RedirectedRun {
        status,
        output,
        pid,
    }
}

#[test]
fn wrapper_dies_from_sigint_after_cleanup_when_its_command_did() {
    use std::os::unix::process::ExitStatusExt;

    assert_sh_dies_from_its_own_sigint();
    let scratch = Scratch::colouring_the_held_tail();
    let trace = scratch.path("trace.log");
    let run = run_redirected(
        &scratch,
        &[std::ffi::OsStr::new("--trace-io"), trace.as_os_str()],
        "printf 'first line\\nheld''tail'; kill -INT $$; sleep 5",
        Entry::Default,
        None,
    );
    let trace = std::fs::read_to_string(&trace).expect("trace file");

    assert!(
        run.output.contains("first line\n") && held_tail_coloured_and_closed(run.output.as_bytes()),
        "the last, unterminated output was not written first with its colour closed: {:?}",
        run.output
    );
    assert!(
        trace_has(&trace, "OUT", HELD_TAIL.as_bytes()) && trace_has_closed_held_tail(&trace),
        "the trace does not end with the last output and its colour reset: {trace}"
    );
    assert!(
        scratch.path("runtime").join("pids.d").is_dir() && !scratch.pid_file(run.pid).exists(),
        "the session's pid file was not removed"
    );
    assert_eq!(
        (run.status.signal(), run.status.code()),
        (Some(libc::SIGINT), None),
        "wrapper of a command killed by SIGINT: {:?}",
        run.output
    );
}

#[test]
fn wrapper_on_a_terminal_dies_from_sigint_after_restoring_it_when_its_command_did() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::ExitStatusExt;

    assert_sh_dies_from_its_own_sigint();
    let scratch = Scratch::colouring_the_held_tail();
    let trace = scratch.path("trace.log");
    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(pair.master.tty_name().expect("outer PTY tty name"))
        .expect("open outer slave tty");
    drop(pair.slave);
    let cooked = outer_terminal_settings(&tty, &*pair.master);
    let capture = CaptureTask::from_master(&*pair.master);
    let mut command = scratch.wrapper(
        &[std::ffi::OsStr::new("--trace-io"), trace.as_os_str()],
        "printf 'first line\\nheld''tail'; kill -INT $$; sleep 5",
    );
    command
        .stdin(tty.try_clone().expect("stdin tty"))
        .stdout(tty.try_clone().expect("stdout tty"))
        .stderr(tty.try_clone().expect("stderr tty"));
    start_with_signals(
        &mut command,
        Leader::SessionOnTerminal,
        &[(libc::SIGINT, Entry::Default)],
    );
    let mut wrapper = ProcessGuard::new(command.spawn().expect("spawn ptty"));
    let pid = wrapper.pid();
    let _sweep = SessionSweep::new(pid, scratch.sessions());
    let status = wrapper
        .wait_for_exit(Duration::from_secs(10))
        .expect("wrapper exits");
    let output = capture.wait_until(Duration::from_secs(2), held_tail_coloured_and_closed);
    let trace = std::fs::read_to_string(&trace).expect("trace file");

    assert!(
        contains_bytes(&output, b"first line\r\n") && held_tail_coloured_and_closed(&output),
        "the last, unterminated output was not drawn first with its colour closed: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        trace_has_closed_held_tail(&trace),
        "the trace does not end with the last output and its colour reset: {trace}"
    );
    assert!(
        scratch.path("runtime").join("pids.d").is_dir() && !scratch.pid_file(pid).exists(),
        "the session's pid file was not removed"
    );
    assert!(
        same_terminal_mode(&outer_terminal_settings(&tty, &*pair.master), &cooked),
        "the terminal was not given back in its own settings"
    );
    assert_eq!(
        (status.signal(), status.code()),
        (Some(libc::SIGINT), None),
        "wrapper on a terminal of a command killed by SIGINT: {:?}",
        String::from_utf8_lossy(&output)
    );
}

/// What a shell prints for the loop typed at its prompt, from the typed line
/// until one Ctrl-C has either brought the prompt back or let the next round
/// start. `argv` starts the shell (or a wrapper around it) as the session
/// leader of a fresh terminal with SIGINT at its default action; with
/// `wrapped`, the loop runs its command under the wrapper. Each round's
/// command prints READY and then waits until it is killed, so Ctrl-C is typed
/// only once the first round's command runs, and no round can end on its own
/// however slow the machine is.
fn loop_after_one_ctrl_c(scratch: &Scratch, argv: &[&str], wrapped: bool) -> Vec<u8> {
    use std::os::unix::fs::OpenOptionsExt;

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 250,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(pair.master.tty_name().expect("outer PTY tty name"))
        .expect("open outer slave tty");
    drop(pair.slave);
    let capture = CaptureTask::from_master(&*pair.master);
    let mut command = std::process::Command::new(argv[0]);
    command.args(&argv[1..]);
    scratch.environment(&mut command);
    command
        .stdin(tty.try_clone().expect("stdin tty"))
        .stdout(tty.try_clone().expect("stdout tty"))
        .stderr(tty.try_clone().expect("stderr tty"));
    start_with_signals(
        &mut command,
        Leader::SessionOnTerminal,
        &[(libc::SIGINT, Entry::Default)],
    );
    let mut shell = ProcessGuard::new(command.spawn().expect("spawn interactive shell"));
    let _sweep = SessionSweep::new(shell.pid(), scratch.sessions());
    let keyboard = pair.master.as_raw_fd().expect("outer PTY descriptor");
    let type_text = |text: &[u8]| {
        // SAFETY: `keyboard` is the open PTY master and the buffer is valid for its length.
        let typed = unsafe { libc::write(keyboard, text.as_ptr().cast(), text.len()) };
        assert_eq!(typed, text.len() as isize, "type into the terminal");
    };
    let len_now = || capture.wait_until(Duration::ZERO, |_| true).len();
    let seen_after = |start: usize, needle: &[u8], timeout: Duration| {
        let output = capture.wait_until(timeout, |out| {
            out.len() > start && contains_bytes(&out[start..], needle)
        });
        output
            .get(start..)
            .is_some_and(|tail| contains_bytes(tail, needle))
    };
    let shown = || capture.wait_until(Duration::ZERO, |_| true);

    assert!(
        wait_for_condition(Duration::from_secs(10), || len_now() > 0),
        "the shell printed nothing"
    );
    // The shell records its session, for the sweep. The prompt it prints
    // differs from the typed text.
    type_text(b"echo $$ >> \"$SCRATCH/sessions\"; PS1='PRO''MPT> '\r");
    assert!(
        seen_after(0, b"PROMPT> ", Duration::from_secs(10)),
        "the prompt never appeared"
    );
    let prefix = if wrapped {
        "\"$PTTY\" -c \"$CONFIG\" -- "
    } else {
        ""
    };
    let start = len_now();
    type_text(
        format!(
            "for i in 1 2 3; do {prefix}sh -c 'echo $$ >> \"$SCRATCH/sessions\"; echo RE\"\"ADY; exec sleep 60'; echo IT\"\"ER $i; done; echo LOOP\"\"DONE\r"
        )
        .as_bytes(),
    );
    assert!(
        seen_after(start, b"READY", Duration::from_secs(10)),
        "the loop's first command never started"
    );
    let interrupted = len_now();
    type_text(b"\x03");
    // Whichever comes first: the prompt (the loop stopped) or the next
    // round's READY (it went on).
    let settled = wait_for_condition(Duration::from_secs(20), || {
        let output = shown();
        output
            .get(interrupted..)
            .is_some_and(|tail| contains_bytes(tail, b"PROMPT> ") || contains_bytes(tail, b"READY"))
    });
    let output = shown()[start..].to_vec();
    assert!(
        settled,
        "after Ctrl-C neither the prompt came back nor the next round started within 20 s: {:?}",
        String::from_utf8_lossy(&output)
    );
    if count_of(&output, b"READY") == 1 {
        type_text(b"exit\r");
        let _ = shell.wait_for_exit(Duration::from_secs(5));
    }
    output
}

fn count_of(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

fn assert_loop_stopped(output: &[u8], what: &str) {
    assert!(
        count_of(output, b"READY") == 1
            && contains_bytes(output, b"PROMPT> ")
            && !contains_bytes(output, b"ITER 2")
            && !contains_bytes(output, b"LOOPDONE"),
        "{what}: the loop went on after one Ctrl-C: {:?}",
        String::from_utf8_lossy(output)
    );
}

/// The first of `paths` that exists.
fn installed(paths: &[&'static str]) -> Option<&'static str> {
    paths
        .iter()
        .copied()
        .find(|path| std::path::Path::new(path).exists())
}

#[test]
fn one_ctrl_c_stops_a_loop_typed_at_an_interactive_zsh_prompt() {
    let Some(zsh) = installed(&["/bin/zsh", "/usr/bin/zsh"]) else {
        eprintln!("skipped: zsh is not installed");
        return;
    };
    let scratch = Scratch::new();
    let shell = [zsh, "-f", "-i"];

    assert_loop_stopped(
        &loop_after_one_ctrl_c(&scratch, &shell, false),
        "control without the wrapper",
    );
    assert_loop_stopped(
        &loop_after_one_ctrl_c(&scratch, &shell, true),
        "wrapped command",
    );
}

#[test]
fn one_ctrl_c_stops_a_loop_typed_at_an_interactive_bash_prompt() {
    let Some(bash) = installed(&["/bin/bash", "/usr/bin/bash"]) else {
        eprintln!("skipped: bash is not installed");
        return;
    };
    let scratch = Scratch::new();
    let shell = [bash, "--norc", "--noprofile", "-i"];

    assert_loop_stopped(
        &loop_after_one_ctrl_c(&scratch, &shell, false),
        "control without the wrapper",
    );
    assert_loop_stopped(
        &loop_after_one_ctrl_c(&scratch, &shell, true),
        "wrapped command",
    );
}

/// The wrapper around an interactive shell, as it is used all day, with a
/// second wrapper running the loop's command inside it.
#[test]
fn one_ctrl_c_stops_a_loop_typed_in_a_wrapped_interactive_shell() {
    let shell = match installed(&["/bin/zsh", "/usr/bin/zsh"]) {
        Some(zsh) => vec![zsh, "-f", "-i"],
        None => vec![
            installed(&["/bin/bash", "/usr/bin/bash"]).expect("bash is installed"),
            "--norc",
            "--noprofile",
            "-i",
        ],
    };
    let scratch = Scratch::new();
    let config = scratch.config();
    let mut argv = vec![
        env!("CARGO_BIN_EXE_ptty"),
        "-c",
        config.to_str().expect("UTF-8 scratch path"),
        "--",
    ];
    argv.extend(shell);

    assert_loop_stopped(
        &loop_after_one_ctrl_c(&scratch, &argv, false),
        "control with an unwrapped command",
    );
    assert_loop_stopped(
        &loop_after_one_ctrl_c(&scratch, &argv, true),
        "wrapped command",
    );
}

/// SIGINT sent to the wrapper is forwarded; when it kills the command, the
/// wrapper ends by it too.
#[test]
fn sigint_sent_to_the_wrapper_ends_it_by_sigint_when_it_kills_the_command() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let run = run_redirected(
        &scratch,
        &[],
        "echo READY; exec sleep 5",
        Entry::Default,
        Some(libc::SIGINT),
    );

    assert!(
        scratch.path("runtime").join("pids.d").is_dir() && !scratch.pid_file(run.pid).exists(),
        "the session's pid file was not removed"
    );
    assert_eq!(
        (run.status.signal(), run.status.code()),
        (Some(libc::SIGINT), None),
        "{:?}",
        run.output
    );
}

// The guards below held before and after the 1.4.0 change. 1.5.0 changes the
// wrapper half of the first one: see its comment.

/// A command that handles SIGINT and exits normally keeps its exit code, both
/// when it raised the signal itself and when the wrapper forwarded it. Until
/// 1.4.0 the wrapper exited with 130 in the second case.
#[test]
fn a_command_that_handles_sigint_keeps_its_exit_code() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let own = run_redirected(
        &scratch,
        &[],
        "trap 'exit 7' INT; kill -INT $$; sleep 5",
        Entry::Default,
        None,
    );
    assert_eq!(
        (own.status.signal(), own.status.code()),
        (None, Some(7)),
        "{:?}",
        own.output
    );

    let forwarded = run_redirected(
        &scratch,
        &[],
        "trap 'exit 0' INT; echo READY; while :; do sleep 0.1; done",
        Entry::Default,
        Some(libc::SIGINT),
    );
    assert_eq!(
        (forwarded.status.signal(), forwarded.status.code()),
        (None, Some(0)),
        "{:?}",
        forwarded.output
    );
}

/// Only SIGINT is passed on as a signal: a command killed by SIGTERM or
/// SIGQUIT is still reported as 128 plus the signal.
#[test]
fn a_command_killed_by_another_signal_still_reports_128_plus_the_signal() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    for (signal, name) in [(libc::SIGTERM, "TERM"), (libc::SIGQUIT, "QUIT")] {
        let run = run_redirected(
            &scratch,
            &[],
            &format!("kill -{name} $$; sleep 5"),
            Entry::Default,
            None,
        );
        assert_eq!(
            (run.status.signal(), run.status.code()),
            (None, Some(128 + signal)),
            "SIG{name}: {:?}",
            run.output
        );
    }
}

/// SIGTERM sent to the wrapper ends it with 143 even when the command is then
/// killed by SIGINT. The test sends SIGTERM once the command's READY has come
/// through the wrapper, which by then has registered the command and so
/// forwards the SIGTERM to it. The command answers that SIGTERM by recording
/// it and sending SIGINT to itself. Its two markers show that the forwarded
/// SIGTERM arrived and that the command did not run on past its own SIGINT;
/// with the control, which shows this shell dies from its own SIGINT, that is
/// the command dying from SIGINT while the wrapper waits for it. The
/// command's wait status itself only the wrapper can read.
#[test]
fn sigterm_to_the_wrapper_still_reports_143_when_the_command_then_dies_from_sigint() {
    use std::os::unix::process::ExitStatusExt;

    assert_sh_dies_from_its_own_sigint();
    let scratch = Scratch::new();
    let run = run_redirected(
        &scratch,
        &[],
        "trap 'echo seen > \"$SCRATCH/term-forwarded\"; kill -INT $$; echo on > \"$SCRATCH/ran-on\"' TERM; \
         echo READY; while :; do sleep 1; done",
        Entry::Default,
        Some(libc::SIGTERM),
    );

    assert!(
        scratch.path("term-forwarded").exists(),
        "the command never received the SIGTERM the wrapper forwards: {:?}",
        run.output
    );
    assert!(
        !scratch.path("ran-on").exists(),
        "the command ran on past its own SIGINT: {:?}",
        run.output
    );
    assert_eq!(
        (run.status.signal(), run.status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{:?}",
        run.output
    );
}

/// A caller that ignored or blocked SIGINT chose that the wrapper must not die
/// from it: the wrapper reports a command killed by SIGINT as 130, as before,
/// and leaves the caller's setting alone.
#[test]
fn sigint_ignored_or_blocked_by_the_caller_still_reports_130() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    for (entry, name) in [(Entry::Ignored, "ignored"), (Entry::Blocked, "blocked")] {
        let run = run_redirected(&scratch, &[], "kill -INT $$; sleep 5", entry, None);
        assert_eq!(
            (run.status.signal(), run.status.code()),
            (None, Some(128 + libc::SIGINT)),
            "SIGINT {name} at entry: {:?}",
            run.output
        );
    }
}

/// A script starts `cmd &` with SIGINT ignored, so a wrapper started that way
/// keeps 130 when its command is killed by SIGINT. The script's `$?` reads 130
/// both for an exit with 130 and for a death by SIGINT, so the real background
/// job pins only what the script sees. The wait status itself is read from a
/// wrapper that the shell started with SIGINT ignored by the shell itself
/// (`trap '' INT` before `exec`), the setting a background job inherits.
#[test]
fn a_wrapper_started_by_a_script_with_sigint_ignored_still_reports_130() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    let scratch = Scratch::new();
    let shell = |script: &str| {
        let output_path = scratch.path("job-output");
        let mut command = Command::new("/bin/sh");
        scratch.environment(&mut command);
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(File::create(&output_path).expect("output file"))
            .stderr(Stdio::null());
        start_with_signals(
            &mut command,
            Leader::Session,
            &[(libc::SIGINT, Entry::Default)],
        );
        let mut shell = ProcessGuard::new(command.spawn().expect("spawn sh"));
        let _sweep = SessionSweep::new(shell.pid(), scratch.sessions());
        let status = shell
            .wait_for_exit(Duration::from_secs(10))
            .expect("sh exits");
        (
            status,
            std::fs::read_to_string(&output_path).unwrap_or_default(),
        )
    };

    // Control: the shell starts its background job with SIGINT ignored.
    let (_, bare) = shell("sh -c 'kill -INT $$; echo SURVIVED' & wait $!; echo BG:$?");
    assert!(
        bare.contains("SURVIVED") && bare.contains("BG:0"),
        "control: the background job did not ignore SIGINT: {bare:?}"
    );

    let (_, job) = shell(
        "\"$PTTY\" -c \"$CONFIG\" -- sh -c 'echo $$ >> \"$SCRATCH/sessions\"; kill -INT $$; sleep 5' & \
         wait $!; echo BG:$?",
    );
    assert!(job.contains("BG:130"), "background job: {job:?}");

    let (status, output) = shell(
        "trap '' INT; exec \"$PTTY\" -c \"$CONFIG\" -- \
         sh -c 'echo $$ >> \"$SCRATCH/sessions\"; kill -INT $$; sleep 5'",
    );
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGINT)),
        "wrapper started with SIGINT ignored by its shell: {output:?}"
    );
}

// Signals sent to the wrapper, as 1.5.0 handles them. SIGUSR1 and SIGUSR2 are
// messages for the command the wrapper started; every other signal that ends
// the wrapper keeps the 1.4.0 teardown of the command's process group, and the
// wrapper returns the command's own exit code when the command exited by
// itself and the normal end of the session completes within its limit.

/// An idle loop for the scripts below. It ends by itself after about ten
/// seconds, so nothing a test starts outlives it for long even if the sweep
/// missed it.
const IDLE: &str = "i=0; while [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done";

/// How many lines `name` in the scratch directory holds.
fn lines_in(scratch: &Scratch, name: &str) -> usize {
    std::fs::read_to_string(scratch.path(name))
        .unwrap_or_default()
        .lines()
        .count()
}

/// Whether the process `pid`, a child of this test, has exited, without
/// reaping it: its pid cannot be reused until it is reaped.
fn has_exited(pid: libc::pid_t) -> bool {
    // SAFETY: siginfo_t is a plain C struct; all-zero bytes are a valid value that waitid
    // overwrites.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    // SAFETY: `info` is valid for the call; WNOWAIT leaves the child to be reaped by its guard.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    // SAFETY: waitid returned 0, so `info` is populated.
    result == 0 && unsafe { info.si_pid() } == pid
}

/// Sends `signal` to `pid`, a wrapper this test started and has not reaped.
fn send(pid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: kill has no memory-safety preconditions; the target is a wrapper this test spawned
    // and has not reaped, so its pid is not reused.
    let sent = unsafe { libc::kill(pid, signal) };
    assert_eq!(sent, 0, "send signal {signal}");
}

/// A wrapper started with stdin from /dev/null and its output in a file, for
/// a test that sends it signals of its own. It waits for the command's READY.
struct Redirected {
    // Declared first, so it is dropped first, while the wrapper's tree is whole.
    _sweep: SessionSweep,
    wrapper: ProcessGuard,
    pid: libc::pid_t,
    output: std::path::PathBuf,
    stderr: std::path::PathBuf,
}

impl Redirected {
    fn start(scratch: &Scratch, extra: &[&std::ffi::OsStr], script: &str) -> Self {
        let output = scratch.path("output");
        let mut command = scratch.wrapper(extra, script);
        command
            .stdin(std::process::Stdio::null())
            .stdout(File::create(&output).expect("output file"));
        Self::spawn(scratch, command, output)
    }

    /// With stdout already set on `command`; `output` is where READY shows.
    /// The wrapper starts with every one of `TEST_SIGNALS` at its default.
    fn spawn(
        scratch: &Scratch,
        command: std::process::Command,
        output: std::path::PathBuf,
    ) -> Self {
        Self::spawn_with(scratch, command, output, &at_default(&TEST_SIGNALS))
    }

    /// As `spawn`, with the wrapper's signals set as `entries` say.
    fn spawn_with(
        scratch: &Scratch,
        mut command: std::process::Command,
        output: std::path::PathBuf,
        entries: &[(libc::c_int, Entry)],
    ) -> Self {
        let stderr = scratch.path("stderr");
        command
            .stdin(std::process::Stdio::null())
            .stderr(File::create(&stderr).expect("stderr file"));
        start_with_signals(&mut command, Leader::Inherited, entries);
        let wrapper = ProcessGuard::new(command.spawn().expect("spawn ptty"));
        let pid = wrapper.pid();
        Self {
            _sweep: SessionSweep::new(pid, scratch.sessions()),
            wrapper,
            pid,
            output,
            stderr,
        }
    }

    fn wait_for_ready(&self) {
        assert!(
            wait_for_file_containing(&self.output, b"READY", Duration::from_secs(10)),
            "the command never printed READY: {:?}",
            self.output()
        );
    }

    fn alive(&mut self) -> bool {
        self.wrapper
            .child_mut()
            .try_wait()
            .expect("poll wrapper")
            .is_none()
    }

    fn wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        self.wrapper
            .wait_for_exit(timeout)
            .unwrap_or_else(|| panic!("the wrapper did not exit: {:?}", self.output()))
    }

    fn output(&self) -> String {
        let mut output = std::fs::read_to_string(&self.output).unwrap_or_default();
        output.push_str(&std::fs::read_to_string(&self.stderr).unwrap_or_default());
        output
    }
}

/// A terminal for `OnTerminal`: its master, the path of its slave, and the
/// slave, open. On macOS the master is open close-on-exec from the start:
/// one from portable-pty is not for a moment, and a command that another test
/// starts then keeps it open, so a hangup would not reach the wrapper.
#[cfg(target_os = "macos")]
fn open_terminal() -> (
    Box<dyn portable_pty::MasterPty + Send>,
    std::path::PathBuf,
    File,
) {
    use std::os::unix::fs::OpenOptionsExt;

    // std opens every file close-on-exec in the same call.
    let open = |path: &std::path::Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
    };
    let master = open("/dev/ptmx".as_ref()).expect("open /dev/ptmx");
    let fd = master.as_raw_fd();
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: `fd` is an open PTY master; TIOCPTYGNAME writes a NUL-terminated
    // name of at most 128 bytes into `name`.
    unsafe {
        assert_eq!(libc::grantpt(fd), 0, "grantpt failed");
        assert_eq!(libc::unlockpt(fd), 0, "unlockpt failed");
        assert_eq!(
            libc::ioctl(fd, libc::TIOCPTYGNAME.into(), name.as_mut_ptr()),
            0,
            "the terminal's name could not be read"
        );
    }
    // SAFETY: TIOCPTYGNAME wrote a NUL-terminated string into `name`.
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    let tty_path = std::path::PathBuf::from(name.to_str().expect("terminal name"));
    let tty = open(&tty_path).expect("open outer slave tty");
    // The size portable-pty gives a new terminal. A terminal takes a size only
    // while its slave is open, and drops it when the slave is last closed.
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `tty` is an open terminal; TIOCSWINSZ only reads `size`.
    let set = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    assert_eq!(
        set,
        0,
        "set the terminal's size: {}",
        std::io::Error::last_os_error()
    );
    let master = CloseOnExecMaster {
        master,
        tty_path: tty_path.clone(),
    };
    (Box::new(master), tty_path, tty)
}

#[cfg(not(target_os = "macos"))]
fn open_terminal() -> (
    Box<dyn portable_pty::MasterPty + Send>,
    std::path::PathBuf,
    File,
) {
    use std::os::unix::fs::OpenOptionsExt;

    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let tty_path = pair.master.tty_name().expect("outer PTY tty name");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&tty_path)
        .expect("open outer slave tty");
    (pair.master, tty_path, tty)
}

/// A PTY master that `open_terminal` opened. `OnTerminal` only reads its
/// descriptor and its slave's path.
#[cfg(target_os = "macos")]
struct CloseOnExecMaster {
    master: File,
    tty_path: std::path::PathBuf,
}

#[cfg(target_os = "macos")]
impl portable_pty::MasterPty for CloseOnExecMaster {
    fn resize(&self, _size: PtySize) -> anyhow::Result<()> {
        anyhow::bail!("OnTerminal does not resize its terminal")
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        anyhow::bail!("OnTerminal does not read its terminal's size")
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        anyhow::bail!("OnTerminal reads its terminal through CaptureTask")
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        anyhow::bail!("OnTerminal does not write to its terminal")
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        None
    }

    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        Some(self.master.as_raw_fd())
    }

    fn tty_name(&self) -> Option<std::path::PathBuf> {
        Some(self.tty_path.clone())
    }
}

/// A wrapper on a terminal of its own, as its controlling terminal, as a
/// shell runs a command at its prompt. It waits for READY and raw mode.
struct OnTerminal {
    // Declared first, so it is dropped first, while the wrapper's tree is whole.
    _sweep: SessionSweep,
    wrapper: ProcessGuard,
    pid: libc::pid_t,
    capture: CaptureTask,
    tty_path: std::path::PathBuf,
    tty: Option<File>,
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    cooked: nix::sys::termios::Termios,
}

impl OnTerminal {
    fn start(scratch: &Scratch, extra: &[&std::ffi::OsStr], script: &str) -> Self {
        Self::start_with(scratch, extra, script, &[])
    }

    /// As `start`, with each of `more` at its default action and unblocked
    /// too.
    fn start_with(
        scratch: &Scratch,
        extra: &[&std::ffi::OsStr],
        script: &str,
        more: &[libc::c_int],
    ) -> Self {
        let (master, tty_path, tty) = open_terminal();
        let cooked = outer_terminal_settings(&tty, &*master);
        let mut command = scratch.wrapper(extra, script);
        command
            .stdin(tty.try_clone().expect("stdin tty"))
            .stdout(tty.try_clone().expect("stdout tty"))
            .stderr(tty.try_clone().expect("stderr tty"));
        let mut signals = at_default(&TEST_SIGNALS);
        signals.extend(at_default(&FATAL_TEST_SIGNALS));
        signals.extend(at_default(more));
        start_with_signals(&mut command, Leader::SessionOnTerminal, &signals);
        let wrapper = ProcessGuard::new(command.spawn().expect("spawn ptty"));
        let pid = wrapper.pid();
        let capture = CaptureTask::from_master(&*master);
        let session = Self {
            _sweep: SessionSweep::new(pid, scratch.sessions()),
            wrapper,
            pid,
            capture,
            tty_path,
            tty: Some(tty),
            master: Some(master),
            cooked,
        };
        let ready = session
            .capture
            .wait_until(Duration::from_secs(10), |out| contains_bytes(out, b"READY"));
        assert!(
            contains_bytes(&ready, b"READY"),
            "the command never printed READY: {:?}",
            String::from_utf8_lossy(&ready)
        );
        assert!(
            wait_for_condition(Duration::from_secs(2), || session.is_raw()),
            "the wrapper never put its terminal in raw mode"
        );
        session
    }

    fn settings(&self) -> nix::sys::termios::Termios {
        outer_terminal_settings(
            self.tty.as_ref().expect("terminal open"),
            &**self.master.as_ref().expect("terminal open"),
        )
    }

    fn is_raw(&self) -> bool {
        !self
            .settings()
            .local_flags
            .contains(nix::sys::termios::LocalFlags::ICANON)
    }

    fn is_restored(&self) -> bool {
        same_terminal_mode(&self.settings(), &self.cooked)
    }

    fn alive(&mut self) -> bool {
        self.wrapper
            .child_mut()
            .try_wait()
            .expect("poll wrapper")
            .is_none()
    }

    fn wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        self.wrapper
            .wait_for_exit(timeout)
            .expect("the wrapper exits")
    }

    /// The wrapper's status, once it has exited.
    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.wrapper.child_mut().try_wait().expect("poll wrapper")
    }

    fn output(&self) -> Vec<u8> {
        self.capture.wait_until(Duration::ZERO, |_| true)
    }

    /// Closes every descriptor of the terminal this test holds, which hangs
    /// up the terminal the wrapper leads. On macOS no other process holds
    /// its master: `open_terminal` opens it close-on-exec there. Elsewhere
    /// the master is portable-pty's, which is not close-on-exec for a moment
    /// after it is opened.
    fn hang_up(&mut self) {
        self.capture.stop_bounded();
        drop(self.master.take());
        drop(self.tty.take());
    }

    /// Reads the terminal again after `capture.stop_bounded`.
    fn read_again(&mut self) {
        self.capture = CaptureTask::from_master(&**self.master.as_ref().expect("terminal open"));
    }
}

/// Fault and abort signals cannot use the deferred session teardown: a real
/// fault would return to the faulting instruction. Their last-chance handler
/// restores the complete saved termios and then preserves the signal death.
#[test]
fn fatal_signals_restore_the_terminal_and_keep_the_signal_status() {
    use std::os::unix::process::ExitStatusExt;

    for signal in FATAL_TEST_SIGNALS {
        let scratch = Scratch::new();
        let mut session = OnTerminal::start(&scratch, &[], &format!("echo READY; {IDLE}"));

        send(session.pid, signal);
        let status = session.wait(Duration::from_secs(5));

        assert_eq!(
            status.signal(),
            Some(signal),
            "signal {signal} changed status; output: {:?}",
            String::from_utf8_lossy(&session.output())
        );
        assert!(
            session.is_restored(),
            "signal {signal} did not restore the complete terminal mode"
        );
    }
}

/// A message reaches the command while the session stays live and raw, once
/// and again, and the session then ends as the command does.
fn assert_message_reaches_a_live_session(signal: libc::c_int, name: &str) {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut session = OnTerminal::start(
        &scratch,
        &[],
        &format!("trap 'echo {name} >> \"$SCRATCH/got\"' {name}; echo READY; {IDLE}"),
    );
    for round in 1..=2 {
        send(session.pid, signal);
        assert!(
            wait_for_condition(Duration::from_secs(5), || lines_in(&scratch, "got")
                == round),
            "SIG{name} number {round} never reached the command"
        );
        assert!(
            session.is_raw(),
            "the wrapper left raw mode after SIG{name}"
        );
        assert!(session.alive(), "SIG{name} ended the wrapper");
    }
    // The command does not handle SIGTERM, so it dies from it.
    send(session.pid, libc::SIGTERM);
    let status = session.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM))
    );
    assert!(
        wait_for_condition(Duration::from_secs(1), || session.is_restored()),
        "the terminal was not given back in its own settings"
    );
}

#[test]
fn usr1_reaches_the_command_and_the_session_stays_live_and_raw() {
    assert_message_reaches_a_live_session(libc::SIGUSR1, "USR1");
}

#[test]
fn usr2_reaches_the_command_and_the_session_stays_live_and_raw() {
    assert_message_reaches_a_live_session(libc::SIGUSR2, "USR2");
}

/// A message goes to the command the wrapper started and to nothing else in
/// its process group: a worker that handles SIGUSR1 while the command ignores
/// it gets nothing, as with `kill -USR1` of the command's own pid.
#[test]
fn a_message_goes_to_the_command_alone() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut run = Redirected::start(
        &scratch,
        &[],
        &format!(
            "sh -c 'trap \"echo worker >> \\\"$SCRATCH/got\\\"\" USR1; echo up > \"$SCRATCH/worker\"; {IDLE}' & \
             trap '' USR1; echo READY; {IDLE}"
        ),
    );
    run.wait_for_ready();
    assert!(
        wait_for_file_containing(&scratch.path("worker"), b"up", Duration::from_secs(5)),
        "the worker never started"
    );
    send(run.pid, libc::SIGUSR1);
    thread::sleep(Duration::from_millis(800));
    assert!(run.alive(), "SIGUSR1 ended the wrapper: {:?}", run.output());
    assert_eq!(
        lines_in(&scratch, "got"),
        0,
        "the worker got the message meant for the command"
    );
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{:?}",
        run.output()
    );
}

/// A command that leaves SIGUSR1 at its default action dies from it, and the
/// session ends as for any command death: 128 plus the signal, the terminal
/// given back, the pid file removed.
#[test]
fn an_unhandled_usr1_ends_the_command_and_the_session_as_any_command_death() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut session = OnTerminal::start(&scratch, &[], &format!("echo READY; {IDLE}"));
    send(session.pid, libc::SIGUSR1);
    let status = session.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGUSR1)),
        "{:?}",
        String::from_utf8_lossy(&session.output())
    );
    assert!(
        wait_for_condition(Duration::from_secs(1), || session.is_restored()),
        "the terminal was not given back in its own settings"
    );
    assert!(
        scratch.path("runtime").join("pids.d").is_dir() && !scratch.pid_file(session.pid).exists(),
        "the session's pid file was not removed"
    );
}

/// The command handles SIGUSR1 and SIGUSR2 by writing a line each, and
/// SIGTERM by writing `term`, then `exiting` as the last thing before its
/// `exit 7`. (Not an EXIT trap: bash 3.2, macOS's /bin/sh, skips that after
/// `exit` in a trap while signals flood it, and still exits 7.)
fn message_counting_script() -> String {
    format!(
        "trap 'echo x >> \"$SCRATCH/got\"' USR1; trap 'echo y >> \"$SCRATCH/got\"' USR2; \
         trap 'echo term > \"$SCRATCH/term\"; echo exiting > \"$SCRATCH/exiting\"; exit 7' TERM; \
         echo READY; {IDLE}"
    )
}

/// Sends SIGUSR1 and SIGUSR2 in turn to a wrapper as fast as it can, for at
/// most ten seconds. It is stopped, by `stop` or when it is dropped, before
/// the wrapper is reaped, so it never signals a pid that was reused.
struct Flood {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<u64>>,
}

impl Flood {
    /// Declare it after the wrapper's guard, so it is dropped first.
    fn start(pid: libc::pid_t) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let until = Instant::now() + Duration::from_secs(10);
                let mut sent = 0_u64;
                while !stop.load(Ordering::Acquire) && Instant::now() < until {
                    let signal = if sent % 2 == 0 {
                        libc::SIGUSR1
                    } else {
                        libc::SIGUSR2
                    };
                    // SAFETY: kill has no memory-safety preconditions; `pid` is a wrapper that
                    // is not reaped while this runs.
                    if unsafe { libc::kill(pid, signal) } != 0 {
                        break;
                    }
                    sent += 1;
                }
                sent
            })
        };
        Self {
            stop,
            thread: Some(thread),
        }
    }

    /// Stops it and returns how many signals it sent.
    fn stop(&mut self) -> u64 {
        self.stop.store(true, Ordering::Release);
        self.thread
            .take()
            .map_or(0, |thread| thread.join().unwrap_or(0))
    }
}

impl Drop for Flood {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Signals of one kind coalesce: a burst of messages reaches the command
/// fewer times than it was sent, and the session goes on.
#[test]
fn a_burst_of_messages_coalesces_and_the_session_goes_on() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut run = Redirected::start(&scratch, &[], &message_counting_script());
    run.wait_for_ready();
    for _ in 0..2000 {
        send(run.pid, libc::SIGUSR1);
    }
    assert!(
        wait_for_condition(Duration::from_secs(5), || lines_in(&scratch, "got") > 0),
        "no message reached the command"
    );
    thread::sleep(Duration::from_millis(500));
    assert!(
        run.alive(),
        "the burst ended the wrapper: {:?}",
        run.output()
    );
    let delivered = lines_in(&scratch, "got");
    eprintln!("{delivered} of 2000 messages reached the command");
    assert!(
        (1..2000).contains(&delivered),
        "{delivered} messages reached the command: none coalesced"
    );
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(7)),
        "{:?}",
        run.output()
    );
}

/// SIGTERM ends the session while messages keep arriving: the end is not
/// queued behind them. The command's one child, its idle `sleep`, dies from
/// the SIGTERM at once (no core dump), so the command runs its trap and
/// exits 7 well inside the wrapper's two-second grace, and the wrapper must
/// return that 7. The test checks each step and says which one failed.
#[test]
fn sigterm_ends_the_session_during_a_flood_of_messages() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut run = Redirected::start(&scratch, &[], &message_counting_script());
    run.wait_for_ready();
    let pid = run.pid;
    let mut flood = Flood::start(pid);
    thread::sleep(Duration::from_millis(500));
    let term_sent = Instant::now();
    send(pid, libc::SIGTERM);
    let mut trap_ran = None;
    let mut command_exited = None;
    let mut ended = None;
    let mut seen_markers = |at: Duration| {
        if trap_ran.is_none() && scratch.path("term").exists() {
            trap_ran = Some(at);
        }
        if command_exited.is_none() && scratch.path("exiting").exists() {
            command_exited = Some(at);
        }
    };
    while term_sent.elapsed() < Duration::from_secs(8) {
        seen_markers(term_sent.elapsed());
        if has_exited(pid) {
            let at = term_sent.elapsed();
            // A marker written just before this check is seen here, by `at`.
            seen_markers(at);
            ended = Some(at);
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let sent = flood.stop();
    let status = run.wait(Duration::from_secs(5));
    // Which end it was: no SIGTERM trap (the command never handled it), the
    // trap but not `exiting` (the command was killed or crashed in its
    // trap), or both (it exited 7, and any other code is the wrapper's).
    // A shell under a flood of signals can also crash: bash 3.2 on macOS
    // did, three times in three, with the messages sent to it directly.
    let seen = format!(
        "after {sent} messages ({} handled), the command's SIGTERM trap ran {trap_ran:?}, \
         it was about to exit 7 {command_exited:?}, and the wrapper ended {ended:?} after SIGTERM \
         with {status:?}: {:?}",
        lines_in(&scratch, "got"),
        run.output()
    );
    assert!(sent > 0, "the flood sent nothing");
    // A wrapper that died by a fault crashed: never an end the checks below
    // can explain away.
    {
        use std::os::unix::process::ExitStatusExt;
        let fault = [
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
                    .is_some_and(|signal| fault.contains(&signal)),
            "the wrapper crashed under the flood: {seen}"
        );
    }
    assert!(
        ended.is_some(),
        "the wrapper did not end during the flood: {seen}"
    );
    assert!(
        trap_ran.is_some(),
        "the command never ran its SIGTERM trap: {seen}"
    );
    assert!(
        trap_ran.is_some_and(|at| at < HANDLED_BY),
        "the command ran its SIGTERM trap too close to the wrapper's two-second grace \
         to owe its code: {seen}"
    );
    let returned_7 = (status.signal(), status.code()) == (None, Some(7));
    // A command that did not reach its own exit was killed, or crashed under
    // the flood: the wrapper then returns 128 plus the signal, as for any
    // command that dies during an end, and the run says nothing about it.
    assert!(
        returned_7 || command_exited.is_some(),
        "the command did not reach its own `exit 7` (it was killed or crashed in its trap), \
         so this is not the wrapper's failure: {seen}"
    );
    assert!(
        returned_7,
        "the command exited 7 by itself within {HANDLED_BY:?} of SIGTERM, and the wrapper \
         did not return that 7: {seen}"
    );
    assert!(
        ended.is_some_and(|at| at < Duration::from_secs(5)),
        "the end took too long during the flood: {seen}"
    );
}

/// Once the wrapper has begun to end the session, a message sent after the
/// ending signal is not passed on. Here the command notes SIGTERM and runs on
/// in its idle loop until the 1.4.0 teardown kills it after about two
/// seconds. A SIGUSR2 the test sends the command directly after the SIGUSR1
/// shows that the command still notes signals promptly then.
#[test]
fn a_message_sent_once_the_end_has_begun_is_not_delivered() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut run = Redirected::start(
        &scratch,
        &[],
        &format!(
            "trap 'echo usr1 >> \"$SCRATCH/got\"' USR1; trap 'echo usr2 >> \"$SCRATCH/got\"' USR2; \
             trap 'echo term >> \"$SCRATCH/got\"' TERM; echo READY; {IDLE}"
        ),
    );
    run.wait_for_ready();
    send(run.pid, libc::SIGTERM);
    assert!(
        wait_for_file_containing(&scratch.path("got"), b"term", Duration::from_secs(5)),
        "the command never handled SIGTERM"
    );
    send(run.pid, libc::SIGUSR1);
    let command: libc::pid_t = std::fs::read_to_string(scratch.sessions())
        .ok()
        .and_then(|pids| pids.split_whitespace().next()?.parse().ok())
        .expect("the command's pid");
    // SAFETY: kill has no memory-safety preconditions; the command is alive until the teardown
    // kills it, and its pid cannot be reused before the wrapper reaps it.
    assert_eq!(unsafe { libc::kill(command, libc::SIGUSR2) }, 0);
    let direct = wait_for_file_containing(&scratch.path("got"), b"usr2", Duration::from_secs(1));
    let status = run.wait(Duration::from_secs(10));
    let got = std::fs::read_to_string(scratch.path("got")).unwrap_or_default();
    assert!(
        direct,
        "control: the command did not note a SIGUSR2 sent to it: {got:?}"
    );
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{got:?} {:?}",
        run.output()
    );
    assert!(
        !got.contains("usr1"),
        "the late message was delivered: {got:?}"
    );
}

/// Reads `file` until `needle` shows or `timeout` passes.
fn read_until(file: &mut File, needle: &[u8], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    let mut buffer = [0_u8; 4096];
    while Instant::now() < deadline {
        let mut poll_fd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll_fd` is a valid, exclusively borrowed pollfd and the count matches.
        if unsafe { libc::poll(&mut poll_fd, 1, 50) } <= 0 {
            continue;
        }
        match file.read(&mut buffer) {
            Ok(read) if read > 0 => seen.extend_from_slice(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            _ => return contains_bytes(&seen, needle),
        }
        if contains_bytes(&seen, needle) {
            return true;
        }
    }
    false
}

/// Reads `file`, a non-blocking description, until nothing has come for
/// `quiet`, for five seconds at most.
fn read_until_quiet(file: &mut File, quiet: Duration) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buffer = [0_u8; 4096];
    let mut last = Instant::now();
    while Instant::now() < deadline && last.elapsed() < quiet {
        match file.read(&mut buffer) {
            Ok(read) if read > 0 => last = Instant::now(),
            _ => thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// How long `fill` must see every write refused before it takes the pipe or
/// terminal as full.
const FULL_QUIET: Duration = Duration::from_millis(500);

/// Writes to `file`, a non-blocking description of its own, until the pipe or
/// terminal behind it holds no more, and has held no more for `FULL_QUIET`.
/// A first refusal is not enough on Linux: a pty's writes go into a flip
/// buffer of 8 KiB that a kernel worker moves into the reading side's 4 KiB
/// buffer later, on its own schedule, so room can come back after the first
/// refusal (Linux 6.8: `pty_write_room` and `tty_buffer_set_limit(.., 8192)`
/// in drivers/tty/pty.c, `queue_work` and `flush_to_ldisc` in
/// drivers/tty/tty_buffer.c). Writing on until nothing has been taken for a
/// while fills what that move frees.
fn fill(file: &mut File) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_taken = Instant::now();
    while last_taken.elapsed() < FULL_QUIET {
        // Large writes first, then single bytes into what room a large
        // write could not use.
        for chunk in [&[b'f'; 4096][..], b"f"] {
            loop {
                match file.write(chunk) {
                    Ok(written) if written > 0 => last_taken = Instant::now(),
                    Ok(_) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => panic!("fill: {error}"),
                }
                assert!(Instant::now() < deadline, "fill never stayed full");
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether the pipe or terminal behind `file`, filled by `fill`, still holds
/// no more: a one-byte non-blocking write is refused.
fn still_full(file: &mut File) -> bool {
    matches!(file.write(b"f"), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
}

/// The command answers SIGTERM with one short line and exits 0, so it is
/// reaped at once and the wrapper's normal end then has that line to write.
/// It waits on a builtin: a foreground job killed by the SIGTERM would make
/// the shell report it, and on macOS a second write that the blocked wrapper
/// cannot read holds the command's own exit (it leads its terminal's session)
/// past the limit, which then ends the session as a command not collected.
fn short_line_on_term_script() -> String {
    "trap 'echo bye; exit 0' TERM; echo READY; sleep 30 & wait $!".to_owned()
}

/// The end of a session is limited to about four seconds from the ending
/// signal. Here the command exits by itself at once, but its last line cannot
/// be written to the full pipe: the limit ends the wrapper abruptly with 128
/// plus the signal, as 1.4.0 did, and not sooner (1.4.0 exited at once).
#[test]
fn the_end_is_limited_when_the_output_pipe_is_full() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let fifo = scratch.path("output.fifo");
    let path = std::ffi::CString::new(fifo.to_str().expect("UTF-8 path")).expect("fifo path");
    // SAFETY: `path` is a valid NUL-terminated string for the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");
    // Three descriptions of one pipe: the test reads READY from the first,
    // the wrapper writes to the second, which blocks, and the test fills the
    // pipe through the third, which does not.
    let mut read_end = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .expect("read end");
    let wrapper_end = OpenOptions::new()
        .write(true)
        .open(&fifo)
        .expect("wrapper end");
    let mut filler = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .expect("filler end");
    let mut command = scratch.wrapper(&[], &short_line_on_term_script());
    command.stdout(wrapper_end);
    let mut run = Redirected::spawn(&scratch, command, scratch.path("unused"));
    assert!(
        read_until(&mut read_end, b"READY", Duration::from_secs(10)),
        "the command never printed READY"
    );
    // Whatever the wrapper still writes after READY (a line end it held
    // back) is read first, so that the wrapper is idle when the pipe fills:
    // its next write is then the command's last line, which it has read.
    read_until_quiet(&mut read_end, Duration::from_millis(300));
    fill(&mut filler);
    let term_sent = Instant::now();
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(15));
    let took = term_sent.elapsed();
    // The run says something about the limit only if the pipe stayed full
    // until the session ended.
    let full = still_full(&mut filler);
    drop(read_end);
    assert!(
        full,
        "the pipe was not full when the session ended: {status:?} after {took:?}"
    );
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{:?}",
        run.output()
    );
    assert!(
        took >= Duration::from_secs(3) && took < Duration::from_secs(7),
        "the end took {took:?}"
    );
    assert!(
        !scratch.pid_file(run.pid).exists(),
        "the session's pid file was not removed"
    );
}

/// The same with a full terminal that nobody reads. A session leader's exit
/// waits for its terminal's output to drain on macOS (1.4.0 then stayed past
/// 15 s), so the test reads the terminal again six seconds after the signal:
/// by then the limit has decided the status, where a normal end that waited
/// for the terminal would have returned the command's 0.
#[test]
fn the_end_is_limited_when_the_terminal_is_full() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut session = OnTerminal::start(&scratch, &[], &short_line_on_term_script());
    session.capture.stop_bounded();
    let mut filler = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&session.tty_path)
        .expect("filler description of the terminal");
    fill(&mut filler);
    let pid_file = scratch.pid_file(session.pid);
    assert!(pid_file.is_file(), "the session did not register");
    let term_sent = Instant::now();
    send(session.pid, libc::SIGTERM);
    // The limit removes the pid file at about four seconds, just before its
    // abrupt exit; a normal end still blocked on the full terminal has not.
    let removed = wait_for_condition(Duration::from_millis(5500), || !pid_file.exists());
    let removed_after = term_sent.elapsed();
    thread::sleep(Duration::from_secs(6).saturating_sub(term_sent.elapsed()));
    // The run says something about the limit only if the terminal stayed
    // full until the session ended; reading it again ends that.
    let full = still_full(&mut filler);
    session.read_again();
    let status = session.wait(Duration::from_secs(10));
    assert!(
        full,
        "the terminal was not full when the session ended: {status:?}"
    );
    assert!(
        removed,
        "the pid file was still there {removed_after:?} after the signal"
    );
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM))
    );
}

/// A shell that answers SIGTERM by waiting for its worker reports the
/// worker's death by SIGKILL as its own exit status 137, an ordinary exit.
/// The wrapper returns the command's exit code, so it returns 137: the code
/// describes the command and says nothing about how its processes ended.
#[test]
fn a_shell_that_reports_its_killed_worker_with_137_gives_137() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut run = Redirected::start(
        &scratch,
        &[],
        &format!(
            "trap 'echo term >> \"$SCRATCH/got\"' TERM; \
             sh -c 'trap \"kill -KILL \\$\\$\" TERM; echo READY; {IDLE}'; exit $?"
        ),
    );
    run.wait_for_ready();
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(10));
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(137)),
        "{:?}",
        run.output()
    );
    assert_eq!(
        lines_in(&scratch, "got"),
        1,
        "the shell never handled SIGTERM"
    );
}

/// Around the two-second escalation the command either exits by itself or is
/// killed first. Either may win; the wrapper's status must say which did.
#[test]
fn near_the_escalation_the_status_says_whether_the_command_exited_by_itself() {
    use std::os::unix::process::ExitStatusExt;

    for delay in ["1.9", "1.95", "2.0", "2.05"] {
        let scratch = Scratch::new();
        let mut run = Redirected::start(
            &scratch,
            &[],
            &format!(
                "trap 'sleep {delay}; echo done >> \"$SCRATCH/got\"; exit 7' TERM; echo READY; {IDLE}"
            ),
        );
        run.wait_for_ready();
        send(run.pid, libc::SIGTERM);
        let status = run.wait(Duration::from_secs(10));
        let done = lines_in(&scratch, "got") == 1;
        match (status.signal(), status.code()) {
            (None, Some(7)) => assert!(done, "exit 7 without the command's own exit ({delay} s)"),
            (None, Some(code)) if code == 128 + libc::SIGTERM => {}
            other => panic!(
                "unexpected status {other:?} ({delay} s): {:?}",
                run.output()
            ),
        }
    }
}

/// A SIGTERM handler that writes a last, unterminated line and exits 7 gives
/// 7, and that line is drawn with its colour closed, on the screen and in the
/// trace. The terminal was given back when the wrapper took the signal.
#[test]
fn a_term_handler_that_exits_7_gives_7_after_its_last_line_is_drawn() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::colouring_the_held_tail();
    let trace = scratch.path("trace.log");
    let mut session = OnTerminal::start(
        &scratch,
        &[std::ffi::OsStr::new("--trace-io"), trace.as_os_str()],
        &format!("trap 'printf \"last line\\nheld\"\"tail\"; exit 7' TERM; echo READY; {IDLE}"),
    );
    send(session.pid, libc::SIGTERM);
    let status = session.wait(Duration::from_secs(10));
    let output = session
        .capture
        .wait_until(Duration::from_secs(2), held_tail_coloured_and_closed);
    let trace = std::fs::read_to_string(&trace).expect("trace file");
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(7)),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    // The wrapper gives the terminal back as soon as it takes the signal, as
    // 1.4.0 did, and draws the rest after that: the terminal's own output
    // processing then adds a carriage return to the PTY's CR LF.
    assert!(
        (contains_bytes(&output, b"last line\r\n") || contains_bytes(&output, b"last line\r\r\n"))
            && held_tail_coloured_and_closed(&output),
        "the last, unterminated line was not drawn with its colour closed: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        trace_has_closed_held_tail(&trace),
        "the trace does not end with the last line and its colour reset: {trace}"
    );
    assert!(
        wait_for_condition(Duration::from_secs(1), || session.is_restored()),
        "the terminal was not given back in its own settings"
    );
    assert!(
        !scratch.pid_file(session.pid).exists(),
        "the session's pid file was not removed"
    );
}

#[test]
fn a_term_handler_that_exits_7_gives_7_after_its_last_line_is_written() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::colouring_the_held_tail();
    let mut run = Redirected::start(
        &scratch,
        &[],
        &format!("trap 'printf \"last line\\nheld\"\"tail\"; exit 7' TERM; echo READY; {IDLE}"),
    );
    run.wait_for_ready();
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(10));
    let output = run.output();
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(7)),
        "{output:?}"
    );
    assert!(
        output.contains("last line\n") && held_tail_coloured_and_closed(output.as_bytes()),
        "the last, unterminated line was not written with its colour closed: {output:?}"
    );
}

/// At the escalation boundary PrismTTY gives a shell one short chance to
/// hang up jobs in other process groups. The helper models a shell that
/// ignores TERM, forwards HUP to its job, and exits 1 after that HUP. The job
/// must stop, but the wrapper must still report the TERM sent to it.
#[test]
fn a_late_hangup_ends_a_shells_other_process_groups_and_keeps_143() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let output = scratch.path("output");
    let beat = scratch.path("beat");
    let worker_status = scratch.path("worker-status");
    let mut command = scratch.wrapper(
        &[],
        "exec \"$PTY3_HANGUP_SHELL_BIN\" --exact hangup_forwarding_shell --nocapture --test-threads=1",
    );
    command
        .env("PTY3_HANGUP_SHELL_BEAT", &beat)
        .env("PTY3_HANGUP_WORKER_STATUS", &worker_status)
        .env(
            "PTY3_HANGUP_SHELL_BIN",
            std::env::current_exe().expect("test binary"),
        )
        .stdout(File::create(&output).expect("output file"));
    let mut run = Redirected::spawn(&scratch, command, output);
    run.wait_for_ready();
    assert!(
        wait_for_condition(Duration::from_secs(2), || lines_in(&scratch, "beat") > 0),
        "the shell's job never started"
    );

    let sent = Instant::now();
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(6));
    let took = sent.elapsed();
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{:?}",
        run.output()
    );
    assert!(
        took >= Duration::from_millis(1500) && took < Duration::from_secs(5),
        "the bounded teardown took {took:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&worker_status).expect("worker wait status"),
        format!("signal={:?} code=None\n", Some(libc::SIGHUP)),
        "the shell's separate-process-group job did not die from SIGHUP"
    );
    let beats_at_exit = lines_in(&scratch, "beat");
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        lines_in(&scratch, "beat"),
        beats_at_exit,
        "the shell's separate-process-group job survived the wrapper"
    );
}

/// SIGINT and SIGQUIT sent to the wrapper keep the 1.4.0 teardown: a command
/// that ignores them is killed after about two seconds and the wrapper exits
/// with 128 plus the signal.
#[test]
fn int_and_quit_sent_to_the_wrapper_keep_the_bounded_teardown() {
    use std::os::unix::process::ExitStatusExt;

    for (signal, name) in [(libc::SIGINT, "INT"), (libc::SIGQUIT, "QUIT")] {
        let scratch = Scratch::new();
        let mut run = Redirected::start(
            &scratch,
            &[],
            &format!("trap '' {name}; echo READY; {IDLE}"),
        );
        run.wait_for_ready();
        let sent = Instant::now();
        send(run.pid, signal);
        let status = run.wait(Duration::from_secs(10));
        let took = sent.elapsed();
        assert_eq!(
            (status.signal(), status.code()),
            (None, Some(128 + signal)),
            "SIG{name}: {:?}",
            run.output()
        );
        assert!(
            took >= Duration::from_millis(1500) && took < Duration::from_secs(5),
            "SIG{name}: the teardown took {took:?}"
        );
    }
}

/// When the normal end cannot write the command's last output, the end is
/// abrupt after all: 128 plus the signal, without an error message, and the
/// group that was already torn down is not signalled again.
#[test]
fn an_output_failure_after_a_handled_term_ends_with_143() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let (mut read_end, write_end) = pipe_files();
    let mut command = scratch.wrapper(
        &[],
        // The command writes for a second while it is still running, so
        // the wrapper has output to write, and its write fails, while the
        // teardown of its group is under way. Output the command wrote only
        // just before it exited can be discarded on macOS before the wrapper
        // reads it, and the normal end then has nothing left to write.
        &format!(
            "trap 'j=0; while [ $j -lt 10 ]; do echo bye; sleep 0.1; j=$((j+1)); done; exit 0' TERM; \
             echo READY; {IDLE}"
        ),
    );
    command.stdout(write_end);
    let mut run = Redirected::spawn(&scratch, command, scratch.path("unused"));
    assert!(
        read_until(&mut read_end, b"READY", Duration::from_secs(10)),
        "the command never printed READY"
    );
    drop(read_end);
    send(run.pid, libc::SIGTERM);
    let status = run.wait(Duration::from_secs(10));
    let stderr = std::fs::read_to_string(scratch.path("stderr")).unwrap_or_default();
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGTERM)),
        "{stderr:?}"
    );
    assert!(!stderr.contains("prismtty:"), "{stderr:?}");
}

/// A hangup of the terminal while the command handles SIGHUP: the normal end
/// races the hangup, so the wrapper returns 129, or the command's own 0 when
/// the end had nothing left to draw.
#[test]
fn a_terminal_hangup_the_command_handles_ends_with_129_or_its_code() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut session = OnTerminal::start(
        &scratch,
        &[],
        &format!("trap 'sleep 0.3; echo bye; exit 0' HUP; echo READY; {IDLE}"),
    );
    session.hang_up();
    let status = session.wait(Duration::from_secs(10));
    assert!(
        matches!(
            (status.signal(), status.code()),
            (None, Some(0)) | (None, Some(129))
        ),
        "{status:?}"
    );
    assert!(
        !scratch.pid_file(session.pid).exists(),
        "the session's pid file was not removed"
    );
}

/// A message that kills the command ends the session at once even while a
/// worker that ignores the hangup keeps the terminal open (on Linux the
/// terminal is not hung up when its session leader exits).
#[test]
fn a_message_that_kills_the_command_ends_the_session_while_its_worker_holds_the_terminal() {
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let mut run = Redirected::start(
        &scratch,
        &[],
        &format!("( trap '' HUP INT TERM USR1 USR2; {IDLE} ) & echo READY; {IDLE}"),
    );
    run.wait_for_ready();
    let sent = Instant::now();
    send(run.pid, libc::SIGUSR1);
    let status = run.wait(Duration::from_secs(10));
    let took = sent.elapsed();
    assert_eq!(
        (status.signal(), status.code()),
        (None, Some(128 + libc::SIGUSR1)),
        "{:?}",
        run.output()
    );
    assert!(
        took < Duration::from_secs(3),
        "the session ended after {took:?}"
    );
}

static CAUGHT_USR1: AtomicBool = AtomicBool::new(false);
static CAUGHT_HANGUP: AtomicBool = AtomicBool::new(false);

extern "C" fn note_usr1(_: libc::c_int) {
    CAUGHT_USR1.store(true, Ordering::SeqCst);
}

extern "C" fn note_hangup(_: libc::c_int) {
    CAUGHT_HANGUP.store(true, Ordering::SeqCst);
}

/// The separate-process-group job of `hangup_forwarding_shell`. It leaves a
/// frequent marker and ends by itself after six seconds if no hangup reaches
/// it, so a failing test leaves no lasting process.
#[test]
fn hangup_heartbeat_worker() {
    let Some(beat) = std::env::var_os("PTY3_HANGUP_WORKER_BEAT") else {
        return;
    };
    let until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < until {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&beat)
            .expect("heartbeat file");
        writeln!(file, "beat").expect("write heartbeat");
        thread::sleep(Duration::from_millis(50));
    }
}

/// The command of the late-hangup test. It models the part of an interactive
/// shell relevant to teardown: TERM is ignored, its job has another process
/// group, and a received HUP is passed to that job before the shell exits 1.
#[test]
fn hangup_forwarding_shell() {
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;

    let Some(beat) = std::env::var_os("PTY3_HANGUP_SHELL_BEAT") else {
        return;
    };
    let worker_status = std::env::var_os("PTY3_HANGUP_WORKER_STATUS").expect("worker status path");
    CAUGHT_HANGUP.store(false, Ordering::SeqCst);
    let handler: extern "C" fn(libc::c_int) = note_hangup;
    // SAFETY: the handler is an `extern "C" fn(c_int)` that only stores to an atomic; the set
    // is a stack-local sigset_t initialized before use.
    unsafe {
        libc::signal(libc::SIGHUP, handler as libc::sighandler_t);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let mut signals = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGHUP);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
    }

    settle_fork_handlers();
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--exact",
            "hangup_heartbeat_worker",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PTY3_HANGUP_WORKER_BEAT", &beat)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: the closure runs in the forked child before exec and only calls async-signal-safe
    // functions on a stack-local signal set.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            let mut hangup = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut hangup);
            libc::sigaddset(&mut hangup, libc::SIGHUP);
            libc::sigprocmask(libc::SIG_UNBLOCK, &hangup, std::ptr::null_mut());
            Ok(())
        });
    }
    let mut worker = command.spawn().expect("spawn heartbeat worker");
    assert!(
        wait_for_condition(Duration::from_secs(2), || {
            std::fs::metadata(&beat).is_ok_and(|metadata| metadata.len() > 0)
        }),
        "heartbeat worker did not start"
    );
    println!("READY");
    std::io::stdout().flush().expect("flush READY");

    while !CAUGHT_HANGUP.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: kill has no memory-safety preconditions; the process group is the worker this
    // helper started and has not reaped.
    unsafe {
        libc::kill(-(worker.id() as libc::pid_t), libc::SIGHUP);
    }
    let status = worker.wait().expect("wait for heartbeat worker");
    std::fs::write(
        &worker_status,
        format!("signal={:?} code={:?}\n", status.signal(), status.code()),
    )
    .expect("write worker wait status");
    // SAFETY: _exit reports the ordinary status a zsh-style HUP path produces and skips the
    // test harness, which has already served its helper role.
    unsafe {
        libc::_exit(1);
    }
}

/// Command used by the reopen and revoked-tail tests. It writes directly to
/// the terminal descriptors and calls _exit so the test harness cannot add
/// output after the measured lines. Without its environment selector it is an
/// empty test.
#[test]
fn reopened_pty_output_helper() {
    let Some(mode) = std::env::var_os("PTY3_REOPEN_MODE") else {
        return;
    };
    let mode = mode.to_string_lossy();

    fn write_fd(fd: libc::c_int, bytes: &[u8]) -> bool {
        let mut written = 0;
        while written < bytes.len() {
            // SAFETY: `bytes[written..]` is readable for the length passed;
            // write reports a bad descriptor or other failure without touching
            // memory outside it.
            let result =
                unsafe { libc::write(fd, bytes[written..].as_ptr().cast(), bytes.len() - written) };
            if result > 0 {
                written += result as usize;
            } else if result < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            } else {
                return false;
            }
        }
        true
    }

    // SAFETY: ttyname returns a process-owned NUL-terminated path while the
    // descriptor is open; copying it immediately makes it independent of the
    // later revoke or closes.
    let tty = unsafe { libc::ttyname(libc::STDOUT_FILENO) };
    if tty.is_null() {
        // SAFETY: the helper owns no Rust cleanup that must run.
        unsafe { libc::_exit(70) };
    }
    // SAFETY: `tty` was checked non-null and ttyname returned a NUL-terminated
    // string.
    let tty = unsafe { std::ffi::CStr::from_ptr(tty) }.to_owned();
    if !write_fd(libc::STDOUT_FILENO, b"READY\n") {
        // SAFETY: the helper owns no Rust cleanup that must run.
        unsafe { libc::_exit(71) };
    }
    thread::sleep(Duration::from_millis(250));
    let initial_output: &[u8] = if mode == "tail" {
        b"PRE\nstatus fail"
    } else {
        b"PRE\n"
    };
    if !write_fd(libc::STDOUT_FILENO, initial_output) {
        // SAFETY: the helper owns no Rust cleanup that must run.
        unsafe { libc::_exit(71) };
    }

    if mode == "revoke" || mode == "tail" {
        #[cfg(target_os = "macos")]
        {
            // A revoke sends SIGHUP through the terminal; the helper must stay
            // alive long enough to reopen it, like a login-style program.
            // SAFETY: SIG_IGN is a valid disposition and `tty` is a copied,
            // NUL-terminated terminal path.
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                if revoke_terminal(tty.as_ptr()) != 0 {
                    let error = std::io::Error::last_os_error();
                    let _ = std::fs::write(
                        std::env::var_os("SCRATCH")
                            .map(std::path::PathBuf::from)
                            .unwrap_or_default()
                            .join("reopen-error"),
                        format!(
                            "revoke_errno={} {error}\n",
                            error.raw_os_error().unwrap_or(-1)
                        ),
                    );
                    libc::_exit(72);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        // SAFETY: this helper mode is unsupported off macOS.
        unsafe {
            libc::_exit(73);
        }
    } else if mode == "close" {
        // SAFETY: the helper intentionally gives up its three slave
        // descriptors and does not use them again before open/dup2 below.
        unsafe {
            libc::close(libc::STDIN_FILENO);
            libc::close(libc::STDOUT_FILENO);
            libc::close(libc::STDERR_FILENO);
        }
    } else {
        // SAFETY: this is an invalid private helper invocation.
        unsafe { libc::_exit(74) };
    }

    if mode == "tail" {
        let marker = std::env::var_os("SCRATCH")
            .map(std::path::PathBuf::from)
            .unwrap_or_default()
            .join("tail-revoked");
        if std::fs::write(marker, b"revoked\n").is_err() {
            // SAFETY: the helper owns no Rust cleanup that must run.
            unsafe { libc::_exit(78) };
        }
        thread::sleep(Duration::from_secs(3));
        // SAFETY: direct exit keeps the helper's output exact.
        unsafe { libc::_exit(17) };
    }

    thread::sleep(Duration::from_millis(200));
    // SAFETY: `tty` is a copied, NUL-terminated terminal path.
    let reopened = unsafe { libc::open(tty.as_ptr(), libc::O_RDWR) };
    if reopened < 0 {
        // SAFETY: the helper owns no Rust cleanup that must run.
        unsafe { libc::_exit(75) };
    }
    for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: `reopened` is open and target is a standard descriptor.
        if unsafe { libc::dup2(reopened, target) } < 0 {
            // SAFETY: the helper owns no Rust cleanup that must run.
            unsafe { libc::_exit(76) };
        }
    }
    if reopened > libc::STDERR_FILENO {
        // SAFETY: the duplicate descriptors now own the terminal.
        unsafe { libc::close(reopened) };
    }
    if !write_fd(libc::STDOUT_FILENO, b"POST-0\nPOST-1\nPOST-2\n") {
        // SAFETY: the helper owns no Rust cleanup that must run.
        unsafe { libc::_exit(77) };
    }
    // SAFETY: direct exit keeps the helper's output exact.
    unsafe { libc::_exit(23) };
}

/// The command of the test below, when PTY3_USR1_CATCHER names a marker file;
/// as an ordinary test it does nothing. It catches SIGUSR1 whatever it
/// inherited, which a shell cannot, writes a line to the marker for each one,
/// and ends by itself after ten seconds.
#[test]
fn usr1_catcher() {
    let Some(marker) = std::env::var_os("PTY3_USR1_CATCHER") else {
        return;
    };
    let handler: extern "C" fn(libc::c_int) = note_usr1;
    // SAFETY: the handler is an `extern "C" fn(c_int)` that only stores to an atomic; the set
    // is a stack-local sigset_t initialized before use.
    unsafe {
        libc::signal(libc::SIGUSR1, handler as libc::sighandler_t);
        let mut usr1 = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut usr1);
        libc::sigaddset(&mut usr1, libc::SIGUSR1);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &usr1, std::ptr::null_mut());
    }
    println!("READY");
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if CAUGHT_USR1.swap(false, Ordering::SeqCst) {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&marker)
                .expect("catcher marker");
            writeln!(file, "usr1").expect("note SIGUSR1");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// PrismTTY leaves a signal it inherited as ignored or blocked as the caller
/// set it, as 1.4.1 did: it installs no handler for an ignored one, and a
/// blocked one stays blocked. SIGUSR1 sent to it then reaches nothing, here
/// a command that catches SIGUSR1 whatever it inherited; with SIGUSR1 at its
/// default, the same command gets it.
#[test]
fn an_inherited_ignored_or_blocked_usr1_is_not_passed_on() {
    use std::os::unix::process::ExitStatusExt;

    for (entry, name, passed_on) in [
        (Entry::Default, "default", true),
        (Entry::Ignored, "ignored", false),
        (Entry::Blocked, "blocked", false),
    ] {
        let scratch = Scratch::new();
        let output = scratch.path("output");
        let mut command = scratch.wrapper(
            &[],
            "exec \"$PTY3_CATCHER_BIN\" --exact usr1_catcher --nocapture --test-threads=1",
        );
        command
            .env("PTY3_USR1_CATCHER", scratch.path("caught"))
            .env(
                "PTY3_CATCHER_BIN",
                std::env::current_exe().expect("test binary"),
            )
            .stdout(File::create(&output).expect("output file"));
        let mut entries = at_default(&TEST_SIGNALS);
        entries.push((libc::SIGUSR1, entry));
        let mut run = Redirected::spawn_with(&scratch, command, output, &entries);
        run.wait_for_ready();
        send(run.pid, libc::SIGUSR1);
        let wait = if passed_on { 5 } else { 1 };
        let caught = wait_for_condition(Duration::from_secs(wait), || {
            lines_in(&scratch, "caught") > 0
        });
        assert_eq!(caught, passed_on, "SIGUSR1 {name} at entry");
        assert!(run.alive(), "SIGUSR1 {name} at entry ended the wrapper");
        send(run.pid, libc::SIGTERM);
        let status = run.wait(Duration::from_secs(10));
        assert_eq!(
            (status.signal(), status.code()),
            (None, Some(128 + libc::SIGTERM)),
            "SIGUSR1 {name} at entry: {:?}",
            run.output()
        );
    }
}
