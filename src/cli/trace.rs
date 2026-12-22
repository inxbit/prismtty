use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, RawFd};

#[cfg(unix)]
use nix::libc;

use crate::terminal_text::{escape_untrusted, escape_untrusted_path};

#[derive(Clone)]
pub(super) struct IoTrace {
    inner: Option<Arc<TraceInner>>,
}

/// Upper bound on a trace file's size. I/O traces are a debugging aid; this
/// keeps a long-running or noisy session from filling the disk.
const MAX_TRACE_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// How long one trace line waits for another session that is writing to the
/// same file before it is written without the file lock.
const TRACE_LOCK_WAIT: Duration = Duration::from_millis(50);

struct TraceInner {
    file: Mutex<File>,
    /// Named in the warning for a write that failed.
    path: PathBuf,
    start: Instant,
    written: AtomicU64,
    limit: u64,
    /// Set once the file lock could not be taken, so a lock that another
    /// session holds for good costs this one a single wait.
    without_file_lock: AtomicBool,
}

impl IoTrace {
    pub(super) fn open(path: Option<&Path>) -> io::Result<Self> {
        Self::open_with_limit(path, trace_limit(file_size_limit()))
    }

    fn open_with_limit(path: Option<&Path>, limit: u64) -> io::Result<Self> {
        let inner = match path {
            Some(path) => {
                let named = |error| name_trace_file(path, error);
                let file = open_trace_file(path).map_err(named)?;
                let written = file.metadata().map_err(named)?.len().min(limit);
                Some(Arc::new(TraceInner {
                    file: Mutex::new(file),
                    path: path.to_path_buf(),
                    start: Instant::now(),
                    written: AtomicU64::new(written),
                    limit,
                    without_file_lock: AtomicBool::new(false),
                }))
            }
            None => None,
        };
        Ok(Self { inner })
    }

    pub(super) fn log(&self, direction: &str, bytes: &[u8]) {
        if let Some(warning) = self.append(direction, bytes) {
            super::diagnostic(format_args!("{warning}"));
        }
    }

    /// Appends one line to the trace. A write that fails returns the warning
    /// for it, which `log` prints once the file and its lock are free again:
    /// standard error can block, and must not hold up another session that
    /// traces to the same file.
    fn append(&self, direction: &str, bytes: &[u8]) -> Option<String> {
        let inner = self.inner.as_ref()?;
        if inner.written.load(Ordering::Relaxed) >= inner.limit {
            return None;
        }
        let elapsed = inner.start.elapsed();
        let line = format!(
            "{:>4}.{:06} {direction} {}\n",
            elapsed.as_secs(),
            elapsed.subsec_micros(),
            trace_hex(bytes),
        );
        let Ok(mut file) = inner.file.lock() else {
            return None;
        };
        // Another session may be appending to the same file, so count what
        // is in it, not only what this session wrote, and hold the file lock
        // from the count to the write.
        //
        // Known limit: a session that could not take the lock counts and
        // writes without it, so two sessions can both pass the count and one
        // write can cross the limit. So can a write after another program
        // appended to the file. Where the limit is the caller's file size
        // limit, macOS lets that write through and the file ends past the
        // limit; Linux cuts it at the limit and answers the rest with
        // SIGXFSZ, which ends the session. No margin below the limit closes
        // this: the other session's count can be older than any number of
        // lines, and its line can have any length.
        #[cfg(unix)]
        let _file_lock = if inner.without_file_lock.load(Ordering::Relaxed) {
            None
        } else {
            let file_lock = TraceFileLock::acquire(&file);
            inner
                .without_file_lock
                .store(file_lock.is_none(), Ordering::Relaxed);
            file_lock
        };
        let on_disk = file.metadata().map_or(0, |metadata| metadata.len());
        let previous = inner.written.load(Ordering::Relaxed).max(on_disk);
        if previous >= inner.limit {
            inner.written.store(inner.limit, Ordering::Relaxed);
            return None;
        }
        let line_len = line.len() as u64;
        if previous.saturating_add(line_len) > inner.limit {
            // The marker is terminal for every session: the file is filled
            // up to the limit, with the marker last when it fits, so the
            // count above closes the trace for the others too and no shorter
            // line lands below the marker.
            let marker = format!("---- trace truncated at {} bytes ----\n", inner.limit);
            let remaining = (inner.limit - previous) as usize;
            let mut end = vec![b'-'; remaining.checked_sub(marker.len()).unwrap_or(remaining)];
            if let Some(last) = end.last_mut() {
                *last = b'\n';
            }
            if remaining >= marker.len() {
                end.extend_from_slice(marker.as_bytes());
            }
            let ended = file.write_all(&end);
            inner.written.store(inner.limit, Ordering::Relaxed);
            return ended.err().map(|error| inner.write_failure(&error));
        }
        if let Err(error) = file.write_all(line.as_bytes()) {
            // The failed write may have left a part of the line. Counting
            // the trace as full ends it for this session, so that no later
            // line is joined to that part.
            inner.written.store(inner.limit, Ordering::Relaxed);
            return Some(inner.write_failure(&error));
        }
        inner.written.store(previous + line_len, Ordering::Relaxed);
        None
    }
}

impl TraceInner {
    /// The one warning of a session whose trace write failed, as on a full
    /// disk. The session itself goes on.
    fn write_failure(&self, error: &io::Error) -> String {
        format!(
            "prismtty: tracing stopped; cannot write to trace file {}: {}",
            escape_untrusted_path(&self.path),
            escape_untrusted(&error.to_string())
        )
    }
}

/// An advisory lock on the trace file, held from the count of its bytes to
/// the write of one line and released on drop, so two sessions tracing to one
/// file cannot both take the last bytes below the limit.
#[cfg(unix)]
struct TraceFileLock(RawFd);

#[cfg(unix)]
impl TraceFileLock {
    /// Waits no longer than [`TRACE_LOCK_WAIT`]: the trace is written from
    /// the read loop, and a session stopped while it holds the lock must not
    /// stall another one.
    fn acquire(file: &File) -> Option<Self> {
        let fd = file.as_raw_fd();
        let deadline = Instant::now() + TRACE_LOCK_WAIT;
        loop {
            // SAFETY: `fd` is the open descriptor owned by `file`; flock only
            // changes the lock on its open file description.
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Some(Self(fd));
            }
            let busy = matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
            if !busy || Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(unix)]
impl Drop for TraceFileLock {
    fn drop(&mut self) {
        // SAFETY: the lock is only held while the `File` it was taken on is
        // borrowed by `IoTrace::log`, so the descriptor is still open.
        unsafe {
            libc::flock(self.0, libc::LOCK_UN);
        }
    }
}

/// Names the trace file in an error the system gave while it was opened,
/// such as a missing directory or a refused permission. The errors that
/// `open_trace_file` makes itself name it already.
fn name_trace_file(path: &Path, error: io::Error) -> io::Error {
    if error.raw_os_error().is_none() {
        return error;
    }
    io::Error::new(
        error.kind(),
        format!(
            "cannot open trace file {}: {error}",
            escape_untrusted_path(path)
        ),
    )
}

#[cfg(unix)]
fn open_trace_file(path: &Path) -> io::Result<File> {
    let not_regular_file = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "trace path is not a regular file: {}",
                escape_untrusted_path(path)
            ),
        )
    };
    // O_NONBLOCK keeps a FIFO with no reader from blocking the open forever:
    // it fails with ENXIO instead, and one with a reader is rejected below.
    let options = || {
        let mut options = OpenOptions::new();
        options
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        options
    };
    // The umask takes bits off the mode a new file is created with, so a file
    // created here is set to 0600 on its descriptor. A path that already
    // exists, a symbolic link included, fails the exclusive create. It is
    // opened as it is, never changed, and the checks below decide on it. That
    // open creates nothing: a path that went away in between is an error.
    let opened = match options().create_new(true).open(path) {
        Ok(file) => {
            file.set_permissions(Permissions::from_mode(0o600))?;
            Ok(file)
        }
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => options().open(path),
        Err(error) => Err(error),
    };
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
            return Err(not_regular_file());
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(not_regular_file());
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    if metadata.uid() != unsafe { libc::getuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "trace file is not owned by the current user: {}",
                escape_untrusted_path(path)
            ),
        ));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "trace file permissions must be 0600, found {mode:03o}: {}",
                escape_untrusted_path(path)
            ),
        ));
    }
    // A second hard link is a second name for the same file: the trace would
    // be appended to whatever else that name is used for.
    if metadata.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "trace file has more than one hard link: {}",
                escape_untrusted_path(path)
            ),
        ));
    }
    let fd = file.as_raw_fd();
    #[cfg(target_os = "macos")]
    super::acl::remove_allow_entries(fd).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot remove allow ACL entries from trace file {}: {error}",
                escape_untrusted_path(path)
            ),
        )
    })?;
    // Writes keep their usual blocking semantics; O_APPEND is preserved.
    // SAFETY: `fd` is the open descriptor owned by `file`; F_GETFL only reads
    // its status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above; F_SETFL only changes the descriptor's status flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// The caller's soft file size limit (RLIMIT_FSIZE, which a shell sets with
/// `ulimit -f`) in bytes. Without a limit it is a number above any file
/// size.
#[cfg(unix)]
fn file_size_limit() -> u64 {
    let mut limit = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: `limit` is a valid, exclusively borrowed rlimit for the call.
    // A call that fails leaves it as it is: no limit.
    unsafe {
        libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit);
    }
    limit.rlim_cur
}

/// The size at which the trace ends for a caller with this file size limit.
/// A write past the caller's limit fails and raises SIGXFSZ, which would end
/// the session that is being recorded, so the trace never asks for one.
fn trace_limit(file_size_limit: u64) -> u64 {
    MAX_TRACE_FILE_BYTES.min(file_size_limit)
}

fn trace_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut output = String::with_capacity(bytes.len().saturating_mul(3).saturating_sub(1));
    for (idx, byte) in bytes.iter().enumerate() {
        if idx > 0 {
            output.push(' ');
        }
        let _ = write!(output, "{byte:02x}");
    }
    output
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn trace_hex_encodes_bytes_for_diagnostics() {
        assert_eq!(super::trace_hex(b"echo\r\n"), "65 63 68 6f 0d 0a");
    }

    #[cfg(unix)]
    #[test]
    fn trace_file_stops_growing_past_its_limit() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        let trace = super::IoTrace::open_with_limit(Some(&path), 128).expect("trace opens");
        for _ in 0..1000 {
            trace.log("OUT", b"some representative payload bytes");
        }
        drop(trace);

        let size = std::fs::metadata(&path).expect("trace metadata").len();
        assert!(size <= 128, "trace should stay within its byte limit");
    }

    // Two sessions can trace to one file. Each counted only its own lines,
    // so together they wrote up to twice the limit.
    #[test]
    fn two_sessions_tracing_to_one_file_share_its_limit() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        let first = super::IoTrace::open_with_limit(Some(&path), 256).expect("trace opens");
        let second = super::IoTrace::open_with_limit(Some(&path), 256).expect("trace opens");
        for _ in 0..100 {
            first.log("OUT", b"some representative payload bytes");
            second.log("OUT", b"some representative payload bytes");
        }
        drop((first, second));

        let size = std::fs::metadata(&path).expect("trace metadata").len();
        assert!(
            size <= 256,
            "two traces wrote {size} bytes past a 256 byte limit"
        );
    }

    // The truncation marker must be the last thing in the file: once it is
    // written, no shorter line may slip in below it and it must not repeat.
    #[cfg(unix)]
    #[test]
    fn trace_truncation_marker_is_terminal() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        // Three 37-byte lines (111), then a line too long to fit: the 39-byte
        // marker lands at 150. An 18-byte line and another long line would
        // then still fit in the bytes left before 210.
        let trace = super::IoTrace::open_with_limit(Some(&path), 210).expect("trace opens");
        for _ in 0..3 {
            trace.log("OUT", b"payload");
        }
        trace.log("OUT", &[b'x'; 200]);
        trace.log("IN", b"a");
        trace.log("OUT", &[b'x'; 200]);
        trace.log("IN", b"a");
        drop(trace);

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        let marker = "---- trace truncated at 210 bytes ----\n";
        assert_eq!(
            contents.matches(marker).count(),
            1,
            "marker must appear exactly once: {contents:?}"
        );
        assert!(
            contents.ends_with(marker),
            "marker must be the last line: {contents:?}"
        );
    }

    // Each session ended its own trace only: after one wrote the marker,
    // another still added the lines that fitted below it and then a marker of
    // its own, and so did a session started later on the same file.
    #[cfg(unix)]
    #[test]
    fn truncation_closes_the_trace_for_every_session() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");
        let marker = "---- trace truncated at 210 bytes ----\n";

        // Three 37-byte lines (111), then a line too long to fit. An 18-byte
        // line and a second 39-byte marker would both still fit below 210.
        let first = super::IoTrace::open_with_limit(Some(&path), 210).expect("trace opens");
        let second = super::IoTrace::open_with_limit(Some(&path), 210).expect("trace opens");
        for _ in 0..3 {
            first.log("OUT", b"payload");
        }
        first.log("OUT", &[b'x'; 200]);
        second.log("IN", b"a");
        second.log("OUT", &[b'y'; 200]);
        first.log("IN", b"a");
        let third = super::IoTrace::open_with_limit(Some(&path), 210).expect("trace opens");
        third.log("IN", b"a");
        third.log("OUT", &[b'z'; 200]);
        drop((first, second, third));

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        assert_eq!(
            contents.matches(marker).count(),
            1,
            "marker must appear exactly once: {contents:?}"
        );
        assert!(
            contents.ends_with(marker),
            "marker must be the last line: {contents:?}"
        );
        assert_eq!(contents.len(), 210, "{contents:?}");
        assert_eq!(
            contents.matches(" OUT 70 61 79 6c 6f 61 64\n").count(),
            3,
            "{contents:?}"
        );
        assert!(!contents.contains(" IN "), "{contents:?}");
    }

    // With less room left than the marker needs, the first session used to
    // stop without a trace of it, and the next one went on writing.
    #[cfg(unix)]
    #[test]
    fn truncation_without_room_for_the_marker_still_closes_the_trace() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        // Three 37-byte lines (111) leave 29 bytes: less than the 39-byte
        // marker, more than an 18-byte line.
        let first = super::IoTrace::open_with_limit(Some(&path), 140).expect("trace opens");
        let second = super::IoTrace::open_with_limit(Some(&path), 140).expect("trace opens");
        for _ in 0..3 {
            first.log("OUT", b"payload");
        }
        first.log("OUT", &[b'x'; 200]);
        second.log("IN", b"a");
        let third = super::IoTrace::open_with_limit(Some(&path), 140).expect("trace opens");
        third.log("IN", b"a");
        drop((first, second, third));

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        assert_eq!(contents.len(), 140, "{contents:?}");
        assert!(contents.ends_with('\n'), "{contents:?}");
        assert!(!contents.contains("truncated"), "{contents:?}");
        assert!(!contents.contains(" IN "), "{contents:?}");
    }

    // The lock keeps a second session out while one counts and writes, and a
    // session that cannot get it gives up after a bounded wait.
    #[cfg(unix)]
    #[test]
    fn trace_file_lock_excludes_another_session_and_never_waits_long() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");
        let first = super::open_trace_file(&path).expect("trace opens");
        let second = super::open_trace_file(&path).expect("trace opens");

        let held = super::TraceFileLock::acquire(&first).expect("free lock is taken");
        let started = std::time::Instant::now();
        assert!(super::TraceFileLock::acquire(&second).is_none());
        let waited = started.elapsed();
        assert!(waited >= super::TRACE_LOCK_WAIT, "gave up after {waited:?}");
        assert!(
            waited < std::time::Duration::from_secs(5),
            "waited {waited:?}"
        );

        drop(held);
        assert!(super::TraceFileLock::acquire(&second).is_some());
    }

    // A session stopped while it holds the lock must not stop another one
    // from tracing, or from running: the line is written without the lock,
    // and later lines do not wait for it again.
    #[cfg(unix)]
    #[test]
    fn trace_goes_on_when_another_session_keeps_the_file_lock() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");
        let stopped = super::open_trace_file(&path).expect("trace opens");
        let _held = super::TraceFileLock::acquire(&stopped).expect("free lock is taken");

        let trace = super::IoTrace::open_with_limit(Some(&path), 4096).expect("trace opens");
        trace.log("OUT", b"payload");
        let started = std::time::Instant::now();
        for _ in 0..40 {
            trace.log("OUT", b"payload");
        }
        let later_lines = started.elapsed();
        drop(trace);

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        assert_eq!(
            contents.matches(" OUT 70 61 79 6c 6f 61 64\n").count(),
            41,
            "{contents:?}"
        );
        assert!(
            later_lines < 40 * super::TRACE_LOCK_WAIT,
            "40 lines took {later_lines:?}: each one waited for the lock"
        );
    }

    // A line that ends exactly at the limit is still written, and nothing
    // follows it.
    #[cfg(unix)]
    #[test]
    fn a_line_that_ends_at_the_limit_is_the_last_one() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        let first = super::IoTrace::open_with_limit(Some(&path), 111).expect("trace opens");
        let second = super::IoTrace::open_with_limit(Some(&path), 111).expect("trace opens");
        for _ in 0..3 {
            first.log("OUT", b"payload");
        }
        second.log("IN", b"a");
        first.log("IN", b"a");
        drop((first, second));

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        assert_eq!(contents.len(), 111, "{contents:?}");
        assert_eq!(
            contents.matches(" OUT 70 61 79 6c 6f 61 64\n").count(),
            3,
            "{contents:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn trace_file_limit_counts_existing_bytes() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");
        std::fs::write(&path, vec![b'x'; 128]).expect("existing trace writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("trace permissions set");

        let trace = super::IoTrace::open_with_limit(Some(&path), 128).expect("trace opens");
        trace.log("OUT", b"new sensitive bytes");
        drop(trace);

        assert_eq!(std::fs::metadata(&path).expect("trace metadata").len(), 128);
    }

    // The caller's file size limit is in bytes, and "no limit" is a number
    // far above 64 MiB: the largest i64 on macOS, the largest u64 on Linux.
    #[cfg(unix)]
    #[test]
    fn trace_limit_is_the_smaller_of_64_mib_and_the_callers_file_size_limit() {
        const OWN: u64 = super::MAX_TRACE_FILE_BYTES;

        assert_eq!(super::trace_limit(nix::libc::RLIM_INFINITY), OWN);
        assert_eq!(super::trace_limit(i64::MAX as u64), OWN);
        assert_eq!(super::trace_limit(u64::MAX), OWN);
        assert_eq!(super::trace_limit(OWN + 1), OWN);
        assert_eq!(super::trace_limit(OWN), OWN);
        assert_eq!(super::trace_limit(OWN - 1), OWN - 1);
        assert_eq!(super::trace_limit(4096), 4096);
        assert_eq!(super::trace_limit(20), 20);
        assert_eq!(super::trace_limit(0), 0);
    }

    // Under a caller's limit the trace ends as it does at its own: filled up
    // to the limit and no further, with a marker that names that limit.
    #[cfg(unix)]
    #[test]
    fn trace_under_a_callers_limit_ends_at_it_with_a_marker_that_names_it() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        // 35 lines of 115 bytes (4025) leave room for the 39-byte marker.
        let limit = super::trace_limit(4096);
        let trace = super::IoTrace::open_with_limit(Some(&path), limit).expect("trace opens");
        for _ in 0..1000 {
            trace.log("OUT", b"some representative payload bytes");
        }
        drop(trace);

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        let marker = "---- trace truncated at 4096 bytes ----\n";
        assert_eq!(contents.len(), 4096, "{contents:?}");
        assert_eq!(contents.matches(marker).count(), 1, "{contents:?}");
        assert!(contents.ends_with(marker), "{contents:?}");
        assert_eq!(contents.matches(" OUT ").count(), 35, "{contents:?}");
    }

    // A caller's limit can be shorter than the marker, or leave no room for
    // one byte. Nothing is written past it, and no marker is cut to fit.
    #[cfg(unix)]
    #[test]
    fn trace_under_a_limit_shorter_than_the_marker_stays_within_it() {
        for (file_size_limit, expected) in [(20, "-------------------\n"), (1, "\n"), (0, "")] {
            let dir = tempfile::tempdir().expect("tempdir creates");
            let path = dir.path().join("trace.log");

            // A 37-byte line, too long for each limit, then an 18-byte one.
            let limit = super::trace_limit(file_size_limit);
            let trace = super::IoTrace::open_with_limit(Some(&path), limit).expect("trace opens");
            trace.log("OUT", b"payload");
            trace.log("IN", b"a");
            drop(trace);

            let contents = std::fs::read_to_string(&path).expect("trace reads");
            assert_eq!(contents, expected, "file size limit {file_size_limit}");
        }
    }

    // A file that already holds as many bytes as the caller's limit allows,
    // or more, takes no write at all.
    #[cfg(unix)]
    #[test]
    fn trace_file_at_or_above_a_callers_limit_is_left_as_it_is() {
        for existing in [4096, 5000] {
            let dir = tempfile::tempdir().expect("tempdir creates");
            let path = dir.path().join("trace.log");
            std::fs::write(&path, vec![b'x'; existing]).expect("existing trace writes");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("trace permissions set");

            let limit = super::trace_limit(4096);
            let trace = super::IoTrace::open_with_limit(Some(&path), limit).expect("trace opens");
            trace.log("OUT", b"payload");
            trace.log("IN", b"a");
            drop(trace);

            let contents = std::fs::read(&path).expect("trace reads");
            assert!(
                contents == vec![b'x'; existing],
                "a trace of {existing} bytes changed: {} bytes",
                contents.len()
            );
        }
    }

    // A failed write, as on a full disk, was dropped without a word, and
    // the next line was written all the same: the trace could hold a cut
    // line with later lines joined to it. The first failed write now gives
    // one warning and ends the trace for the session.
    #[cfg(unix)]
    #[test]
    fn a_failed_trace_write_gives_one_warning_and_ends_the_trace() {
        // Under the first limit the second line fits and its write fails,
        // under the second it does not fit and the marker's write fails.
        for limit in [4096, 60] {
            let dir = tempfile::tempdir().expect("tempdir creates");
            // The warning names the file, so it must not carry the control.
            let path = dir.path().join("trace\x1b[31m.log");
            let trace = super::IoTrace::open_with_limit(Some(&path), limit).expect("trace opens");
            let inner = trace.inner.as_ref().expect("trace is on");
            assert_eq!(trace.append("OUT", b"payload"), None, "limit {limit}");

            // A descriptor opened for reading: every write to it fails.
            let read_only = std::fs::File::open(&path).expect("trace opens for reading");
            let writable = std::mem::replace(&mut *inner.file.lock().expect("file"), read_only);
            let first = trace.append("OUT", b"lost");
            let second = trace.append("OUT", b"lost");
            // Writes work again, for the other thread of the session too.
            *inner.file.lock().expect("file") = writable;
            let third = trace.clone().append("IN", b"joined");

            let warning = first.unwrap_or_else(|| panic!("limit {limit}: no warning"));
            let named = "prismtty: tracing stopped; cannot write to trace file ";
            assert!(warning.starts_with(named), "limit {limit}: {warning:?}");
            assert!(
                warning.contains("trace\\x1b[31m.log: "),
                "limit {limit}: {warning:?}"
            );
            assert!(!warning.contains('\x1b'), "limit {limit}: {warning:?}");
            assert_eq!((second, third), (None, None), "limit {limit}");
            let contents = std::fs::read_to_string(&path).expect("trace reads");
            assert!(
                contents.ends_with(" OUT 70 61 79 6c 6f 61 64\n") && contents.len() == 37,
                "limit {limit}: {contents:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn trace_file_is_user_private() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");

        let trace = super::IoTrace::open(Some(&path)).expect("trace opens");
        trace.log("OUT", b"secret-token\n");
        drop(trace);

        let mode = std::fs::metadata(&path)
            .expect("trace metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_trace_created_with_inherited_allow_is_private() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(dir.path());
        crate::cli::acl::add_entry_for_test(dir.path(), "everyone allow read,file_inherit");
        let path = dir.path().join("trace.log");

        let trace = super::IoTrace::open(Some(&path)).expect("trace opens");
        trace.log("OUT", b"secret-token\n");
        drop(trace);

        let mode = std::fs::metadata(&path)
            .expect("trace metadata")
            .permissions()
            .mode()
            & 0o777;
        let contents = std::fs::read_to_string(&path).expect("trace reads");
        let acl = crate::cli::acl::listing_for_test(&path);
        assert_eq!(mode, 0o600);
        assert!(contents.contains("73 65 63 72 65 74 2d 74 6f 6b 65 6e 0a"));
        assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_existing_trace_is_appended_and_allow_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(dir.path());
        let path = dir.path().join("trace.log");
        std::fs::write(&path, "existing\n").expect("existing trace writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("trace mode sets");
        crate::cli::acl::add_entry_for_test(&path, "everyone allow read");

        let trace = super::IoTrace::open(Some(&path)).expect("existing trace opens");
        trace.log("OUT", b"appended\n");
        drop(trace);

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        let acl = crate::cli::acl::listing_for_test(&path);
        assert!(contents.starts_with("existing\n"), "{contents:?}");
        assert!(contents.contains("61 70 70 65 6e 64 65 64 0a"));
        assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_two_trace_sessions_remove_allow_and_both_write() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(dir.path());
        let path = dir.path().join("trace.log");
        std::fs::write(&path, "existing\n").expect("existing trace writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("trace mode sets");
        crate::cli::acl::add_entry_for_test(&path, "everyone allow read");

        let first = super::IoTrace::open(Some(&path)).expect("first trace opens");
        let second = super::IoTrace::open(Some(&path)).expect("second trace opens");
        first.log("OUT", b"first\n");
        second.log("OUT", b"second\n");
        drop((first, second));

        let contents = std::fs::read_to_string(&path).expect("trace reads");
        let acl = crate::cli::acl::listing_for_test(&path);
        assert!(contents.contains("66 69 72 73 74 0a"), "{contents:?}");
        assert!(contents.contains("73 65 63 6f 6e 64 0a"), "{contents:?}");
        assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_trace_keeps_deny_only_acl() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(dir.path());
        let path = dir.path().join("trace.log");
        std::fs::write(&path, "existing\n").expect("existing trace writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("trace mode sets");
        crate::cli::acl::add_entry_for_test(&path, "everyone deny delete");
        let before = crate::cli::acl::listing_for_test(&path);

        let trace = super::IoTrace::open(Some(&path)).expect("trace with deny ACL opens");
        trace.log("OUT", b"appended\n");
        drop(trace);

        let after = crate::cli::acl::listing_for_test(&path);
        crate::cli::acl::remove_acl_for_test(&path);
        assert!(
            before.contains(" deny delete"),
            "deny ACL missing: {before}"
        );
        assert!(after.contains(" deny delete"), "deny ACL changed: {after}");
        assert!(!after.contains(" allow "), "unexpected allow ACL: {after}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_trace_removes_allow_entries_and_keeps_deny_entries() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(dir.path());
        let path = dir.path().join("trace.log");
        std::fs::write(&path, "existing\n").expect("existing trace writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("trace mode sets");
        // Entries on both sides of the deny entry: removal must not stop at
        // the first allow entry or skip one after a deletion.
        crate::cli::acl::add_entry_for_test(&path, "everyone allow read");
        crate::cli::acl::add_entry_for_test(&path, "everyone deny delete");
        crate::cli::acl::add_entry_for_test(&path, "staff allow read");
        crate::cli::acl::add_entry_for_test(&path, "admin allow read");

        let trace = super::IoTrace::open(Some(&path)).expect("trace opens");
        trace.log("OUT", b"appended\n");
        drop(trace);

        let acl = crate::cli::acl::listing_for_test(&path);
        crate::cli::acl::remove_acl_for_test(&path);
        assert!(acl.contains(" deny delete"), "deny ACL changed: {acl}");
        assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
    }

    #[cfg(unix)]
    #[test]
    fn trace_file_rejects_symlink_target() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let target = dir.path().join("target.log");
        let path = dir.path().join("trace.log");
        std::fs::write(&target, "original\n").expect("target writes");
        symlink(&target, &path).expect("trace symlink creates");

        let error = super::IoTrace::open(Some(&path))
            .err()
            .expect("trace symlink should be rejected");

        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "original\n"
        );
    }

    // A second name for a file is a second way to reach it: the trace must
    // not be appended to whatever else the path was hard-linked to.
    #[cfg(unix)]
    #[test]
    fn trace_file_rejects_a_hard_linked_target() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let target = dir.path().join("target.log");
        let path = dir.path().join("trace.log");
        std::fs::write(&target, "original\n").expect("target writes");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
            .expect("mode sets");
        std::fs::hard_link(&target, &path).expect("hard link creates");

        let trace = super::IoTrace::open(Some(&path));
        if let Ok(trace) = &trace {
            trace.log("OUT", b"secret");
        }

        assert!(trace.is_err(), "a hard-linked trace file was accepted");
        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "original\n"
        );
    }

    // Opening a FIFO for writing blocks until a reader appears, which would
    // hang startup before the non-regular-file check could reject it.
    #[cfg(unix)]
    #[test]
    fn trace_file_rejects_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.fifo");
        let c_path = CString::new(path.as_os_str().as_bytes()).expect("path has no NUL");
        // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { nix::libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let (tx, rx) = mpsc::channel();
        let thread_path = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(
                super::IoTrace::open(Some(&thread_path))
                    .err()
                    .map(|error| error.kind()),
            );
        });
        let Ok(result) = rx.recv_timeout(Duration::from_secs(5)) else {
            // Open the read end so the stuck writer returns and the test can exit.
            let _ = std::fs::File::open(&path);
            panic!("IoTrace::open blocked on a FIFO with no reader");
        };
        assert_eq!(result, Some(std::io::ErrorKind::InvalidInput));
    }

    #[cfg(unix)]
    #[test]
    fn trace_file_rejects_existing_loose_permissions() {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let path = dir.path().join("trace.log");
        std::fs::write(&path, "existing\n").expect("trace writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("trace mode set");

        let error = super::IoTrace::open(Some(&path))
            .err()
            .expect("loose trace permissions should be rejected");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
