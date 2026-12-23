use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use nix::{errno::Errno, libc};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

use crate::terminal_text::{escape_untrusted, escape_untrusted_path};

const PID_DIR_NAME: &str = "pids.d";
const PID_DIR_CSTR: &CStr = c"pids.d";
const RELOAD_CSTR: &CStr = c"reload";
const REMOVED_DIR_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const RUNTIME_ENTRY_RETRIES: usize = 16;
const ACTED_ON_MARKER_HISTORY_LEN: usize = 16;
const RELOAD_MARKER_MAX_LEN: usize = 1024;

/// The pid file of this process's live registration, for an exit that skips
/// `RuntimeRegistration`'s destructor: PTY mode ends a session on a
/// terminating signal with `_exit`.
static REGISTERED_PID_FILE: Mutex<Option<RegisteredPidFile>> = Mutex::new(None);

#[derive(Debug)]
struct Directory {
    file: File,
    path: PathBuf,
}

#[derive(Clone, Debug)]
struct RegisteredPidFile {
    pid_dir: Arc<Directory>,
    name: CString,
}

impl RegisteredPidFile {
    #[cfg(test)]
    fn path(&self) -> PathBuf {
        self.pid_dir
            .path
            .join(std::ffi::OsStr::from_bytes(self.name.as_bytes()))
    }
}

/// Registers this session for `prismtty --reload`, which is all registration
/// is for. A runtime directory that cannot be used (another user created it
/// first, it is not a directory, TMPDIR is read-only) therefore disables
/// reload for the session with one warning instead of stopping the
/// highlighting. The reload marker in such a directory is never watched,
/// since whoever controls the directory could keep touching it.
pub(super) fn register_for_reload(baseline: ReloadBaseline) -> Option<ReloadWatcher> {
    match ReloadWatcher::register(baseline) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            super::diagnostic(format_args!(
                "prismtty: live reload disabled for this session: {}",
                escape_untrusted(&error.to_string())
            ));
            None
        }
    }
}

/// The reload marker as it was before the session read its config. A
/// request made after it, even before the session registers, is owed.
pub(super) struct ReloadBaseline {
    marker: Option<ReloadMarker>,
    /// The device and inode of the directory the marker was looked for in.
    /// The baseline counts only for a session that registers in that same
    /// directory: another one can bring an older marker of its own.
    dir: Option<(u64, u64)>,
}

impl ReloadBaseline {
    const NONE: Self = Self {
        marker: None,
        dir: None,
    };
}

fn directory_identity(dir: &Directory) -> Option<(u64, u64)> {
    let metadata = dir.file.metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Takes the baseline. Call it before the config is read. A directory that
/// cannot be used gives none; registration then reports why.
pub(super) fn reload_baseline() -> ReloadBaseline {
    let (dir, origin) = runtime_dir();
    reload_baseline_in(&dir, origin)
}

fn reload_baseline_in(dir: &Path, origin: DirOrigin) -> ReloadBaseline {
    // A directory that is not there holds no marker. Creating it is left to
    // registration, which a bad config never reaches.
    if fs::symlink_metadata(dir).is_err() {
        return ReloadBaseline::NONE;
    }
    match open_runtime_dir(dir, origin) {
        // On Linux a directory its owner cannot search still opens, and the
        // marker in it cannot be looked for: that is no baseline.
        Ok(runtime_dir) => match stat_at(&runtime_dir, RELOAD_CSTR) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => ReloadBaseline::NONE,
            _ => ReloadBaseline {
                marker: reload_marker(&runtime_dir),
                dir: directory_identity(&runtime_dir),
            },
        },
        Err(_) => ReloadBaseline::NONE,
    }
}

pub(super) struct RuntimeRegistration {
    dir: PathBuf,
    origin: DirOrigin,
    runtime_dir: Arc<Directory>,
    pid_file: RegisteredPidFile,
    registered_at: SystemTime,
}

impl RuntimeRegistration {
    fn register() -> io::Result<(Self, RuntimeDirRemovalMonitor, bool)> {
        let (dir, origin) = runtime_dir();
        let pid = std::process::id();
        let candidate = monitored_registration_candidate(&dir, origin, pid, None)?;
        let RegistrationCandidate {
            runtime_dir,
            pid_file,
            removal_monitor,
            registered_at,
            path_is_current,
        } = candidate;
        *registered_pid_file() = Some(pid_file.clone());
        Ok((
            Self {
                dir,
                origin,
                runtime_dir,
                pid_file,
                registered_at,
            },
            removal_monitor,
            path_is_current,
        ))
    }

    fn replacement_after_removal(&self) -> io::Result<RegistrationCandidate> {
        monitored_registration_candidate(
            &self.dir,
            self.origin,
            std::process::id(),
            Some(&self.pid_file),
        )
    }

    fn commit_replacement(&mut self, runtime_dir: Arc<Directory>, pid_file: RegisteredPidFile) {
        let pid_dirs_are_distinct =
            directories_are_proven_distinct(&self.pid_file.pid_dir, &pid_file.pid_dir);
        *registered_pid_file() = Some(pid_file.clone());
        let old_pid_file = std::mem::replace(&mut self.pid_file, pid_file);
        self.runtime_dir = runtime_dir;
        if pid_dirs_are_distinct {
            let _ = unlink_entry(&old_pid_file.pid_dir, &old_pid_file.name);
        }
    }
}

impl Drop for RuntimeRegistration {
    fn drop(&mut self) {
        *registered_pid_file() = None;
        let _ = unlink_entry(&self.pid_file.pid_dir, &self.pid_file.name);
    }
}

/// Removes this process's pid file ahead of an exit that skips destructors.
/// Not async-signal-safe: call it from a thread, not a signal handler.
pub(super) fn unregister_before_exit() {
    let pid_file = registered_pid_file().take();
    if let Some(pid_file) = pid_file {
        let _ = unlink_entry(&pid_file.pid_dir, &pid_file.name);
    }
}

fn registered_pid_file() -> MutexGuard<'static, Option<RegisteredPidFile>> {
    REGISTERED_PID_FILE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct ReloadWatcher {
    registration: RuntimeRegistration,
    last_seen: Option<ReloadMarker>,
    acted_on_markers: VecDeque<ReloadMarker>,
    minimum_marker_time: SystemTime,
    next_removed_check: Instant,
    next_reopen_attempt: Instant,
    runtime_removed: bool,
    removal_monitor: Option<RuntimeDirRemovalMonitor>,
}

impl ReloadWatcher {
    fn register(baseline: ReloadBaseline) -> io::Result<Self> {
        let (registration, removal_monitor, path_is_current) = RuntimeRegistration::register()?;
        Ok(Self::new(
            registration,
            removal_monitor,
            path_is_current,
            baseline,
        ))
    }

    fn new(
        registration: RuntimeRegistration,
        removal_monitor: RuntimeDirRemovalMonitor,
        path_is_current: bool,
        baseline: ReloadBaseline,
    ) -> Self {
        let minimum_marker_time = registration.registered_at;
        // Without a baseline taken in this very directory, the marker found
        // now is the one already seen: an older one must not count as a
        // request.
        let last_seen = if baseline.dir.is_some()
            && baseline.dir == directory_identity(&registration.runtime_dir)
        {
            baseline.marker
        } else {
            reload_marker(&registration.runtime_dir)
        };
        Self {
            registration,
            last_seen,
            acted_on_markers: VecDeque::with_capacity(ACTED_ON_MARKER_HISTORY_LEN),
            minimum_marker_time,
            next_removed_check: Instant::now(),
            next_reopen_attempt: Instant::now(),
            runtime_removed: !path_is_current,
            removal_monitor: path_is_current.then_some(removal_monitor),
        }
    }

    pub(super) fn reload_requested(&mut self) -> bool {
        let mut current = reload_marker(&self.registration.runtime_dir);
        let mut found_at_recovery = false;
        if self.runtime_removed || current.is_none() {
            let now = Instant::now();
            if (self.runtime_removed || self.runtime_dir_was_removed(now))
                && self.reopen_removed_dir(now)
            {
                current = reload_marker(&self.registration.runtime_dir);
                found_at_recovery = true;
            }
        }
        let Some(current) = current else {
            return false;
        };
        if self.last_seen == Some(current) {
            return false;
        }
        self.last_seen = Some(current);
        // Only the marker found in a directory opened again is checked for
        // its age: a directory moved into the place can bring an old one. In
        // the directory this session holds, any marker but one of the last 16
        // acted on is a request, so a clock set back does not hide one.
        let brought_along = found_at_recovery && current.modified < self.minimum_marker_time;
        if self.acted_on_markers.contains(&current) || brought_along {
            return false;
        }
        if self.acted_on_markers.len() == ACTED_ON_MARKER_HISTORY_LEN {
            self.acted_on_markers.pop_front();
        }
        self.acted_on_markers.push_back(current);
        self.minimum_marker_time = current.modified;
        true
    }

    fn runtime_dir_was_removed(&mut self, now: Instant) -> bool {
        if now < self.next_removed_check {
            return false;
        }
        self.next_removed_check = now + REMOVED_DIR_CHECK_INTERVAL;
        let removed = self
            .removal_monitor
            .as_mut()
            .is_some_and(|monitor| monitor.was_removed(&self.registration.runtime_dir));
        if removed {
            self.runtime_removed = true;
            self.removal_monitor = None;
            self.next_reopen_attempt = now;
        }
        removed
    }

    fn reopen_removed_dir(&mut self, now: Instant) -> bool {
        if now < self.next_reopen_attempt {
            return false;
        }
        self.next_reopen_attempt = now + REMOVED_DIR_CHECK_INTERVAL;
        let Ok(candidate) = self.registration.replacement_after_removal() else {
            return false;
        };
        if !candidate.path_is_current {
            if directories_are_proven_distinct(
                &self.registration.pid_file.pid_dir,
                &candidate.pid_file.pid_dir,
            ) {
                let _ = unlink_entry(&candidate.pid_file.pid_dir, &candidate.pid_file.name);
            }
            return false;
        }
        let RegistrationCandidate {
            runtime_dir,
            pid_file,
            removal_monitor,
            ..
        } = candidate;
        self.registration.commit_replacement(runtime_dir, pid_file);
        self.removal_monitor = Some(removal_monitor);
        self.runtime_removed = false;
        self.next_removed_check = now + REMOVED_DIR_CHECK_INTERVAL;
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReloadMarker {
    device: libc::dev_t,
    inode: libc::ino_t,
    modified: SystemTime,
    /// Tells apart two markers that share inode and time; see
    /// `request_reload_in_dir`.
    size: libc::off_t,
}

fn directories_are_proven_distinct(left: &Directory, right: &Directory) -> bool {
    matches!(directories_have_same_identity(left, right), Some(false))
}

fn directories_have_same_identity(left: &Directory, right: &Directory) -> Option<bool> {
    #[cfg(test)]
    if DIRECTORY_IDENTITY_UNREADABLE.with(std::cell::Cell::get) {
        return None;
    }
    let (Ok(left), Ok(right)) = (left.file.metadata(), right.file.metadata()) else {
        return None;
    };
    Some(left.dev() == right.dev() && left.ino() == right.ino())
}

struct RuntimeDirRemovalMonitor {
    #[cfg(target_os = "macos")]
    kqueue: File,
}

impl RuntimeDirRemovalMonitor {
    fn new(runtime_dir: &Directory) -> io::Result<Self> {
        #[cfg(test)]
        if removal_monitor_fails_for_test() {
            return Err(io::Error::other("runtime removal monitor test failure"));
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: kqueue takes no arguments and returns a newly owned descriptor.
            let kqueue = file_from_raw_fd(unsafe { libc::kqueue() })?;
            // SAFETY: the descriptor is valid, and setting FD_CLOEXEC changes only its flags.
            if unsafe { libc::fcntl(kqueue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: zero is a valid starting state for every field, which is filled before use.
            let mut change = unsafe { std::mem::zeroed::<libc::kevent>() };
            change.ident = runtime_dir.file.as_raw_fd() as libc::uintptr_t;
            change.filter = libc::EVFILT_VNODE;
            change.flags = libc::EV_ADD | libc::EV_CLEAR;
            change.fflags = libc::NOTE_DELETE;
            // SAFETY: `change` describes one vnode filter, the queue is valid, and no event output
            // is requested while registering it.
            if unsafe {
                libc::kevent(
                    kqueue.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { kqueue })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = runtime_dir;
            Ok(Self {})
        }
    }

    fn was_removed(&mut self, _runtime_dir: &Directory) -> bool {
        #[cfg(target_os = "macos")]
        {
            let kqueue = &self.kqueue;
            let timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
            // SAFETY: the queue is valid, `event` has room for one result, and the zero timeout
            // makes this a non-blocking poll.
            let count = unsafe {
                libc::kevent(
                    kqueue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    event.as_mut_ptr(),
                    1,
                    &timeout,
                )
            };
            if count != 1 {
                return false;
            }
            // SAFETY: kevent returned one event and initialized the output.
            let event = unsafe { event.assume_init() };
            event.fflags & libc::NOTE_DELETE != 0
        }
        #[cfg(not(target_os = "macos"))]
        {
            _runtime_dir
                .file
                .metadata()
                .is_ok_and(|metadata| metadata.nlink() == 0)
        }
    }
}

pub(super) fn request_reload() -> io::Result<usize> {
    let (dir, origin) = runtime_dir();
    request_reload_in_dir(&dir, origin, process_is_alive)
}

fn request_reload_in_dir<F>(dir: &Path, origin: DirOrigin, is_alive: F) -> io::Result<usize>
where
    F: FnMut(u32) -> bool,
{
    let runtime_dir = open_runtime_dir(dir, origin)?;
    // A file system can give the new marker the inode and, within one tick
    // of its clock, the time of the one it replaces (ext4 does). A session
    // also compares the size, so each marker is one byte longer than the one
    // it replaces, until that would pass the limit.
    let replaced_len = stat_at(&runtime_dir, RELOAD_CSTR)
        .ok()
        .and_then(|metadata| usize::try_from(metadata.st_size).ok())
        .unwrap_or(0);
    let mut marker = format!("{:?}\n", SystemTime::now()).into_bytes();
    if marker.len() <= replaced_len && replaced_len < RELOAD_MARKER_MAX_LEN {
        marker.resize(replaced_len + 1, b' ');
    }
    write_private_file_at(
        &runtime_dir,
        RELOAD_CSTR,
        &runtime_dir.path.join("reload"),
        &marker,
    )?;

    let pid_dir = open_private_pid_dir(&runtime_dir)?;
    #[cfg(test)]
    pid_dir_ready_for_test();
    prune_pid_dir(&pid_dir, is_alive)
}

/// Removes the pid files of sessions that are gone, and anything else that is
/// not a pid file, and returns how many live sessions remain.
fn prune_pid_dir<F>(pid_dir: &Directory, mut is_alive: F) -> io::Result<usize>
where
    F: FnMut(u32) -> bool,
{
    let mut count = 0usize;
    let mut entries = DirectoryEntries::open(pid_dir)?;
    while let Some(name) = entries.next_name()? {
        let metadata = match stat_at(pid_dir, &name) {
            Ok(metadata) => metadata,
            // Another session removed its own file between the listing and
            // this look.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !stat_is_regular(&metadata) {
            continue;
        }
        let pid = std::str::from_utf8(name.to_bytes())
            .ok()
            .and_then(|name| name.parse::<u32>().ok());
        let Some(pid) = pid else {
            let _ = unlink_entry(pid_dir, &name);
            continue;
        };
        if is_alive(pid) {
            count += 1;
        } else {
            let _ = unlink_entry(pid_dir, &name);
        }
    }

    Ok(count)
}

struct RegistrationCandidate {
    runtime_dir: Arc<Directory>,
    pid_file: RegisteredPidFile,
    removal_monitor: RuntimeDirRemovalMonitor,
    registered_at: SystemTime,
    path_is_current: bool,
}

fn monitored_registration_candidate(
    dir: &Path,
    origin: DirOrigin,
    pid: u32,
    replacement: Option<&RegisteredPidFile>,
) -> io::Result<RegistrationCandidate> {
    let runtime_dir = Arc::new(open_runtime_dir(dir, origin)?);
    let removal_monitor = RuntimeDirRemovalMonitor::new(&runtime_dir)?;
    let (pid_file, registered_at) = register_pid_file_in_runtime(&runtime_dir, pid, replacement)?;
    // A session killed outright, or ended by a signal in pipe mode, never
    // removes its file. Clear those here to keep pids.d bounded by the live
    // sessions.
    let _ = prune_pid_dir(&pid_file.pid_dir, process_is_alive);
    #[cfg(test)]
    removal_monitor_step_for_test();
    let path_is_current = runtime_dir_path_is_current(&runtime_dir);
    Ok(RegistrationCandidate {
        runtime_dir,
        pid_file,
        removal_monitor,
        registered_at,
        path_is_current,
    })
}

#[cfg(test)]
fn register_pid_file(
    dir: &Path,
    origin: DirOrigin,
    pid: u32,
) -> io::Result<(Arc<Directory>, RegisteredPidFile)> {
    let runtime_dir = Arc::new(open_runtime_dir(dir, origin)?);
    let (pid_file, _) = register_pid_file_in_runtime(&runtime_dir, pid, None)?;
    Ok((runtime_dir, pid_file))
}

fn register_pid_file_in_runtime(
    runtime_dir: &Arc<Directory>,
    pid: u32,
    replacement: Option<&RegisteredPidFile>,
) -> io::Result<(RegisteredPidFile, SystemTime)> {
    let pid_dir = Arc::new(open_private_pid_dir(runtime_dir)?);
    #[cfg(test)]
    pid_dir_ready_for_test();
    let name = CString::new(pid.to_string()).expect("a decimal process id contains no NUL");
    if let Some(replacement) = replacement {
        match directories_have_same_identity(&replacement.pid_dir, &pid_dir) {
            // The two may be one directory: the writer below would unlink the
            // published entry before it creates the new one. Leave the entry
            // and let a later attempt decide.
            None => {
                return Err(io::Error::other(
                    "the identity of the pid directory could not be read",
                ));
            }
            Some(true)
                if stat_at(&pid_dir, &name).is_ok_and(|metadata| stat_is_regular(&metadata)) =>
            {
                return Ok((RegisteredPidFile { pid_dir, name }, SystemTime::now()));
            }
            Some(_) => {}
        }
    }
    let path = pid_dir
        .path
        .join(std::ffi::OsStr::from_bytes(name.as_bytes()));
    let registered_at = write_private_file_at_with_time(&pid_dir, &name, &path, b"")?;
    Ok((RegisteredPidFile { pid_dir, name }, registered_at))
}

#[cfg(test)]
std::thread_local! {
    static PID_DIR_READY_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static PRIVATE_FILE_STEP_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static PRIVATE_FILE_AFTER_CREATE_FAILURE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static REMOVAL_MONITOR_STEP_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static REMOVAL_MONITOR_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DIRECTORY_IDENTITY_UNREADABLE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static RUNTIME_DIR_MISSING_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn set_pid_dir_ready_hook_for_test(hook: impl FnOnce() + 'static) {
    PID_DIR_READY_HOOK.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

#[cfg(test)]
fn pid_dir_ready_for_test() {
    let hook = PID_DIR_READY_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_runtime_dir_missing_hook_for_test(hook: impl FnOnce() + 'static) {
    RUNTIME_DIR_MISSING_HOOK.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

#[cfg(test)]
fn runtime_dir_missing_for_test() {
    let hook = RUNTIME_DIR_MISSING_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_private_file_step_hook_for_test(hook: impl FnOnce() + 'static) {
    PRIVATE_FILE_STEP_HOOK.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

#[cfg(test)]
fn private_file_step_for_test() {
    let hook = PRIVATE_FILE_STEP_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn clear_private_file_step_hook_for_test() {
    PRIVATE_FILE_STEP_HOOK.with(|slot| {
        slot.borrow_mut().take();
    });
}

#[cfg(test)]
fn set_directory_identity_unreadable_for_test(unreadable: bool) {
    DIRECTORY_IDENTITY_UNREADABLE.with(|slot| slot.set(unreadable));
}

#[cfg(test)]
fn fail_next_private_file_after_create_for_test() {
    PRIVATE_FILE_AFTER_CREATE_FAILURE.with(|failure| {
        assert!(!failure.replace(true));
    });
}

#[cfg(test)]
fn private_file_after_create_for_test() -> io::Result<()> {
    PRIVATE_FILE_AFTER_CREATE_FAILURE.with(|failure| {
        if failure.replace(false) {
            Err(io::Error::other("private file post-create test failure"))
        } else {
            Ok(())
        }
    })
}

#[cfg(test)]
fn set_removal_monitor_step_hook_for_test(hook: impl FnOnce() + 'static) {
    REMOVAL_MONITOR_STEP_HOOK.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

#[cfg(test)]
fn removal_monitor_step_for_test() {
    let hook = REMOVAL_MONITOR_STEP_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn fail_next_removal_monitor_for_test() {
    REMOVAL_MONITOR_FAILURE.with(|failure| {
        assert!(!failure.replace(true));
    });
}

#[cfg(test)]
fn removal_monitor_fails_for_test() -> bool {
    REMOVAL_MONITOR_FAILURE.with(|failure| failure.replace(false))
}

/// Who chose the runtime directory, which decides whether PrismTTY may change
/// its permissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirOrigin {
    /// PrismTTY's own per-user directory under the temp dir.
    Default,
    /// A directory the user named through `PRISMTTY_RUNTIME_DIR`.
    Override,
}

fn runtime_dir() -> (PathBuf, DirOrigin) {
    if let Some(path) = std::env::var_os("PRISMTTY_RUNTIME_DIR") {
        return (runtime_dir_override(&path), DirOrigin::Override);
    }
    (
        std::env::temp_dir().join(format!("prismtty-{}", current_uid())),
        DirOrigin::Default,
    )
}

/// The directory `PRISMTTY_RUNTIME_DIR` names, written without final or
/// repeated slashes and without `.` components. They do not change which
/// directory is meant, but after a final slash or `/.` the system follows a
/// symbolic link at the last name, where `O_NOFOLLOW` and `lstat` then see
/// no link. A `..` stays: it names another directory.
fn runtime_dir_override(value: &std::ffi::OsStr) -> PathBuf {
    Path::new(value).components().collect()
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn create_private_runtime_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(create_dir_error(dir, error)),
    }
    Ok(())
}

fn open_runtime_dir(dir: &Path, origin: DirOrigin) -> io::Result<Directory> {
    if origin == DirOrigin::Override && dir.as_os_str().is_empty() {
        // An empty value names no directory. Looked up, it fails with an
        // error that has no path to show and does not mention the variable.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PRISMTTY_RUNTIME_DIR is set but empty (unset it or set it to a directory)",
        ));
    }
    if !dir.is_absolute() {
        // A relative path is looked up from the current directory of each
        // process, so a reload request typed in another directory would not
        // reach the session, and each would create a directory where it runs.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            match origin {
                DirOrigin::Override => {
                    "PRISMTTY_RUNTIME_DIR is not an absolute path (unset it or set it to an absolute path)"
                }
                DirOrigin::Default => {
                    "TMPDIR is not an absolute path (set TMPDIR or PRISMTTY_RUNTIME_DIR to an absolute path)"
                }
            },
        ));
    }

    let (file, tighten) = match origin {
        DirOrigin::Default => {
            create_private_runtime_dir(dir)?;
            (
                open_directory_path_for_searching(dir)
                    .map_err(|error| runtime_open_error(dir, error))?,
                true,
            )
        }
        DirOrigin::Override => match open_directory_path_for_searching(dir) {
            Ok(file) => (file, false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = dir.parent() {
                    fs::create_dir_all(parent).map_err(|error| create_dir_error(parent, error))?;
                }
                // Only a directory this mkdir makes is PrismTTY's to set to
                // mode 0700. A name that exists by now, because it was put
                // there after the look above or because that look failed on
                // a missing name in front of a `..`, is an existing
                // directory: it keeps its mode and is checked as one.
                #[cfg(test)]
                runtime_dir_missing_for_test();
                let created = match fs::DirBuilder::new().mode(0o700).create(dir) {
                    Ok(()) => true,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                    Err(error) => return Err(create_dir_error(dir, error)),
                };
                (
                    open_directory_path_for_searching(dir)
                        .map_err(|error| runtime_open_error(dir, error))?,
                    created,
                )
            }
            Err(error) => return Err(runtime_open_error(dir, error)),
        },
    };

    let metadata = file.metadata()?;
    ensure_owned_dir(dir, &metadata)?;
    let mode = metadata.permissions().mode() & 0o777;
    if tighten {
        if mode != 0o700 {
            set_private_directory_permissions(&file)
                .map_err(|error| runtime_directory_repair_error(dir, error))?;
        }
        #[cfg(target_os = "macos")]
        super::acl::remove_allow_entries(file.as_raw_fd())
            .map_err(|error| runtime_directory_acl_removal_error(dir, error))?;
    } else {
        let writable_by_others = mode & 0o022 != 0;
        #[cfg(target_os = "macos")]
        let writable_by_others = writable_by_others
            || super::acl::allows_directory_write_by_other_principal(
                file.as_raw_fd(),
                metadata.uid(),
            )
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "cannot inspect runtime directory ACL {}: {error}",
                        escape_untrusted_path(dir)
                    ),
                )
            })?;
        if writable_by_others {
            return Err(runtime_writable_by_other_users_error(dir));
        }
    }

    Ok(Directory {
        file,
        path: dir.to_path_buf(),
    })
}

fn runtime_writable_by_other_users_error(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "runtime directory is writable by other users: {} (set PRISMTTY_RUNTIME_DIR to a private directory)",
            escape_untrusted_path(dir)
        ),
    )
}

fn runtime_dir_path_is_current(runtime_dir: &Directory) -> bool {
    let Ok(held) = runtime_dir.file.metadata() else {
        return false;
    };
    let Ok(named) = fs::symlink_metadata(&runtime_dir.path) else {
        return false;
    };
    named.file_type().is_dir() && named.dev() == held.dev() && named.ino() == held.ino()
}

fn open_directory_path_for_searching(path: &Path) -> io::Result<File> {
    let path = path_to_cstring(path)?;
    // SAFETY: `path` is NUL-terminated. The flags open only the named directory for relative
    // lookup and return a new descriptor on success.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            directory_search_flags() | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    file_from_raw_fd(fd)
}

#[cfg(target_os = "linux")]
fn directory_search_flags() -> libc::c_int {
    libc::O_PATH | libc::O_DIRECTORY
}

#[cfg(target_os = "macos")]
fn directory_search_flags() -> libc::c_int {
    libc::O_SEARCH | libc::O_DIRECTORY
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn directory_search_flags() -> libc::c_int {
    libc::O_RDONLY | libc::O_DIRECTORY
}

fn runtime_open_error(path: &Path, error: io::Error) -> io::Error {
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOTDIR) | Some(libc::ELOOP)
    ) {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "runtime path is not a directory: {}",
                escape_untrusted_path(path)
            ),
        )
    } else if error.kind() == io::ErrorKind::PermissionDenied {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.uid() != current_uid() => runtime_not_owned_error(path),
            Ok(metadata) if metadata.file_type().is_dir() => {
                runtime_directory_unreadable_error(path)
            }
            _ => io::Error::new(
                error.kind(),
                format!(
                    "cannot open runtime directory {}: {error}",
                    escape_untrusted_path(path)
                ),
            ),
        }
    } else {
        io::Error::new(
            error.kind(),
            format!(
                "cannot open runtime directory {}: {error}",
                escape_untrusted_path(path)
            ),
        )
    }
}

fn runtime_directory_unreadable_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "runtime directory is not readable by you: {} (run chmod 700 on it, or remove it)",
            escape_untrusted_path(path)
        ),
    )
}

fn runtime_directory_repair_error(path: &Path, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::PermissionDenied {
        io::Error::new(
            error.kind(),
            format!(
                "runtime directory is not readable by you: {} (run chmod 700 on it, or remove it): {error}",
                escape_untrusted_path(path)
            ),
        )
    } else {
        io::Error::new(
            error.kind(),
            format!(
                "cannot set permissions on runtime directory {}: {error}",
                escape_untrusted_path(path)
            ),
        )
    }
}

#[cfg(target_os = "macos")]
fn runtime_directory_acl_removal_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot remove allow ACL entries from runtime directory {}: {error}",
            escape_untrusted_path(path)
        ),
    )
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "runtime path contains a NUL byte: {}",
                escape_untrusted_path(path)
            ),
        )
    })
}

fn file_from_raw_fd(fd: libc::c_int) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful open returned this new descriptor, and `File` takes sole ownership.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn ensure_owned_dir(dir: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    if !metadata.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "runtime path is not a directory: {}",
                escape_untrusted_path(dir)
            ),
        ));
    }
    if metadata.uid() != current_uid() {
        return Err(runtime_not_owned_error(dir));
    }
    Ok(())
}

fn runtime_not_owned_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "runtime directory is not owned by the current user: {}",
            escape_untrusted_path(path)
        ),
    )
}

#[cfg(target_os = "linux")]
fn set_private_directory_permissions(file: &File) -> io::Result<()> {
    match file.set_permissions(fs::Permissions::from_mode(0o700)) {
        Err(error) if error.raw_os_error() == Some(libc::EBADF) => {
            let proc_fd = PathBuf::from("/proc/self/fd").join(file.as_raw_fd().to_string());
            fs::set_permissions(proc_fd, fs::Permissions::from_mode(0o700))
        }
        result => result,
    }
}

#[cfg(not(target_os = "linux"))]
fn set_private_directory_permissions(file: &File) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o700))
}

fn create_dir_error(dir: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot create runtime directory {}: {error}",
            escape_untrusted_path(dir)
        ),
    )
}

fn open_private_pid_dir(runtime_dir: &Directory) -> io::Result<Directory> {
    let path = runtime_dir.path.join(PID_DIR_NAME);
    for _ in 0..RUNTIME_ENTRY_RETRIES {
        match open_directory_at_for_searching(runtime_dir, PID_DIR_CSTR) {
            Ok(search_file) => {
                let metadata = search_file.metadata()?;
                ensure_owned_dir(&path, &metadata)?;
                let mode = metadata.permissions().mode() & 0o777;
                if mode != 0o700 {
                    set_private_directory_permissions(&search_file)
                        .map_err(|error| runtime_pid_directory_repair_error(&path, error))?;
                }
                #[cfg(target_os = "macos")]
                super::acl::remove_allow_entries(search_file.as_raw_fd())
                    .map_err(|error| runtime_pid_directory_acl_removal_error(&path, error))?;
                let file = open_directory_for_reading(&search_file)
                    .map_err(|error| runtime_pid_directory_open_error(&path, error))?;
                return Ok(Directory { file, path });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match mkdir_at(runtime_dir, PID_DIR_CSTR, 0o700) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTDIR) | Some(libc::ELOOP)
                ) =>
            {
                let metadata = match stat_at(runtime_dir, PID_DIR_CSTR) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if stat_is_regular(&metadata) {
                    if metadata.st_uid != current_uid() {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "legacy pid file is not owned by the current user: {}",
                                escape_untrusted_path(&path)
                            ),
                        ));
                    }
                    match unlink_entry(runtime_dir, PID_DIR_CSTR) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                    continue;
                }
                if stat_is_directory(&metadata) {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "runtime pid path is not a directory: {}",
                        escape_untrusted_path(&path)
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(runtime_pid_directory_unreadable_error(&path));
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        format!(
            "runtime pid path changed while it was opened: {}",
            escape_untrusted_path(&path)
        ),
    ))
}

fn runtime_pid_directory_unreadable_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "runtime pid directory is not readable by you: {} (run chmod 700 on it, or remove it)",
            escape_untrusted_path(path)
        ),
    )
}

fn runtime_pid_directory_repair_error(path: &Path, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::PermissionDenied {
        io::Error::new(
            error.kind(),
            format!(
                "runtime pid directory is not readable by you: {} (run chmod 700 on it, or remove it): {error}",
                escape_untrusted_path(path)
            ),
        )
    } else {
        io::Error::new(
            error.kind(),
            format!(
                "cannot set permissions on runtime pid directory {}: {error}",
                escape_untrusted_path(path)
            ),
        )
    }
}

#[cfg(target_os = "macos")]
fn runtime_pid_directory_acl_removal_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot remove allow ACL entries from runtime pid directory {}: {error}",
            escape_untrusted_path(path)
        ),
    )
}

fn runtime_pid_directory_open_error(path: &Path, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::PermissionDenied {
        runtime_pid_directory_unreadable_error(path)
    } else {
        error
    }
}

fn open_directory_at_for_searching(dir: &Directory, name: &CStr) -> io::Result<File> {
    // SAFETY: `dir` owns a valid descriptor and `name` is NUL-terminated. The flags return a new
    // descriptor only for a directory entry that is not a symbolic link.
    let fd = unsafe {
        libc::openat(
            dir.file.as_raw_fd(),
            name.as_ptr(),
            directory_search_flags() | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    file_from_raw_fd(fd)
}

fn open_directory_for_reading(dir: &File) -> io::Result<File> {
    // SAFETY: `dir` is an open directory and "." names that same directory. The flags return a new
    // readable descriptor without following a user-controlled entry.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    file_from_raw_fd(fd)
}

fn mkdir_at(dir: &Directory, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: `dir` owns a valid directory descriptor and `name` is NUL-terminated.
    if unsafe { libc::mkdirat(dir.file.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn stat_at(dir: &Directory, name: &CStr) -> io::Result<libc::stat> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir` and `name` are valid, and `metadata` points to writable storage for one stat.
    let result = unsafe {
        libc::fstatat(
            dir.file.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        // SAFETY: fstatat returned success and initialized the output stat.
        Ok(unsafe { metadata.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

fn stat_is_regular(metadata: &libc::stat) -> bool {
    metadata.st_mode & libc::S_IFMT == libc::S_IFREG
}

fn stat_is_directory(metadata: &libc::stat) -> bool {
    metadata.st_mode & libc::S_IFMT == libc::S_IFDIR
}

fn unlink_entry(dir: &Directory, name: &CStr) -> io::Result<()> {
    // SAFETY: `dir` owns a valid directory descriptor and `name` is NUL-terminated. Flags zero
    // requests removal of a non-directory entry only.
    if unsafe { libc::unlinkat(dir.file.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_file_at(dir: &Directory, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: `dir` owns a valid directory descriptor and `name` is NUL-terminated. The mode is
    // supplied for O_CREAT and is ignored otherwise.
    let fd = unsafe {
        libc::openat(
            dir.file.as_raw_fd(),
            name.as_ptr(),
            flags,
            0o600 as libc::c_uint,
        )
    };
    file_from_raw_fd(fd)
}

fn write_private_file_at(
    dir: &Directory,
    name: &CStr,
    path: &Path,
    contents: &[u8],
) -> io::Result<()> {
    write_private_file_at_with_time(dir, name, path, contents).map(|_| ())
}

fn write_private_file_at_with_time(
    dir: &Directory,
    name: &CStr,
    path: &Path,
    contents: &[u8],
) -> io::Result<SystemTime> {
    for _ in 0..RUNTIME_ENTRY_RETRIES {
        match stat_at(dir, name) {
            Ok(metadata) if !stat_is_regular(&metadata) => {
                return Err(runtime_not_regular_file(path));
            }
            Ok(_) => match unlink_entry(dir, name) {
                Ok(()) => {
                    #[cfg(test)]
                    private_file_step_for_test();
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error)
                    if matches!(error.raw_os_error(), Some(libc::EISDIR) | Some(libc::EPERM)) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        match open_file_at(dir, name, flags) {
            Ok(mut file) => {
                let result = (|| {
                    #[cfg(test)]
                    private_file_after_create_for_test()?;
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                    file.write_all(contents)?;
                    file.metadata()?.modified()
                })();
                if result.is_err() {
                    let _ = unlink_entry(dir, name);
                }
                return result;
            }
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => continue,
            #[cfg(target_os = "macos")]
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                return Err(runtime_not_regular_file(path));
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        format!(
            "runtime path changed while it was written: {}",
            escape_untrusted_path(path)
        ),
    ))
}

fn runtime_not_regular_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "runtime path is not a regular file: {}",
            escape_untrusted_path(path)
        ),
    )
}

/// One look at the marker through the directory this session checked, with
/// no open: every chunk of output asks. An empty marker is no marker:
/// `--reload` creates it empty and then writes the text, one request.
fn reload_marker(runtime_dir: &Directory) -> Option<ReloadMarker> {
    let metadata = stat_at(runtime_dir, RELOAD_CSTR).ok()?;
    if !stat_is_regular(&metadata) || metadata.st_uid != current_uid() || metadata.st_size == 0 {
        return None;
    }
    Some(ReloadMarker {
        device: metadata.st_dev,
        inode: metadata.st_ino,
        modified: stat_modified_time(&metadata)?,
        size: metadata.st_size,
    })
}

fn stat_modified_time(metadata: &libc::stat) -> Option<SystemTime> {
    let seconds = u64::try_from(metadata.st_mtime).ok()?;
    let nanoseconds = u32::try_from(metadata.st_mtime_nsec).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanoseconds))
}

struct DirectoryEntries(*mut libc::DIR);

impl DirectoryEntries {
    fn open(dir: &Directory) -> io::Result<Self> {
        // SAFETY: F_DUPFD_CLOEXEC duplicates the valid descriptor into a new owned descriptor.
        let fd = unsafe { libc::fcntl(dir.file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new directory descriptor. fdopendir takes ownership on success.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so this code still owns `fd`.
            unsafe {
                libc::close(fd);
            }
            return Err(error);
        }
        // SAFETY: `stream` is a valid directory stream. A duplicated descriptor shares its
        // offset, so every new scan rewinds before reading.
        unsafe {
            libc::rewinddir(stream);
        }
        Ok(Self(stream))
    }

    fn next_name(&mut self) -> io::Result<Option<CString>> {
        Errno::clear();
        // SAFETY: `self.0` remains a valid directory stream until Drop closes it.
        let entry = unsafe { libc::readdir(self.0) };
        if entry.is_null() {
            let errno = Errno::last_raw();
            return if errno == 0 {
                Ok(None)
            } else {
                Err(io::Error::from_raw_os_error(errno))
            };
        }
        // SAFETY: readdir returned a valid entry whose d_name is NUL-terminated. Copying it before
        // the next readdir call makes the returned name independent of the stream buffer.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_owned();
        Ok(Some(name))
    }
}

impl Drop for DirectoryEntries {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned by this value and has not been closed elsewhere.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

fn process_is_alive(pid: u32) -> bool {
    // A value that does not fit a `pid_t` is no process id. Cast, it would be
    // negative, and a negative id asks about a process group or, for -1,
    // about every process.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: kill with signal 0 has no memory-safety preconditions and only checks that the
    // process exists.
    let result = unsafe { libc::kill(pid, 0) };
    let errno = (result != 0)
        .then(|| io::Error::last_os_error().raw_os_error())
        .flatten();
    process_is_alive_from_kill_result(result, errno)
}

fn process_is_alive_from_kill_result(result: libc::c_int, errno: Option<libc::c_int>) -> bool {
    result == 0 || errno == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[cfg(unix)]
    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path)
            .expect("metadata reads")
            .permissions()
            .mode()
            & 0o777
    }

    #[cfg(unix)]
    fn create_victim_dir(parent: &std::path::Path) -> std::path::PathBuf {
        let victim = parent.join("victim");
        std::fs::create_dir(&victim).expect("victim directory creates");
        std::fs::write(victim.join("notes.txt"), "keep\n").expect("victim file writes");
        victim
    }

    #[cfg(unix)]
    fn assert_victim_is_unchanged(victim: &std::path::Path) {
        assert_eq!(
            std::fs::read_to_string(victim.join("notes.txt")).expect("victim file reads"),
            "keep\n"
        );
    }

    #[cfg(unix)]
    fn open_default_runtime(path: &std::path::Path) -> super::Directory {
        super::open_runtime_dir(path, super::DirOrigin::Default).expect("runtime dir opens")
    }

    #[cfg(unix)]
    fn create_runtime_with_pid_dir(path: &std::path::Path) {
        let runtime = open_default_runtime(path);
        super::open_private_pid_dir(&runtime).expect("pid directory creates");
    }

    #[cfg(unix)]
    fn watcher_for_runtime(path: &std::path::Path) -> super::ReloadWatcher {
        watcher_with_baseline(path, None)
    }

    /// Without a baseline, the watcher takes the marker its registration
    /// finds, as main did before sessions took a baseline.
    #[cfg(unix)]
    fn watcher_with_baseline(
        path: &std::path::Path,
        baseline: Option<super::ReloadBaseline>,
    ) -> super::ReloadWatcher {
        watcher_with_origin(path, super::DirOrigin::Default, baseline)
    }

    #[cfg(unix)]
    fn watcher_with_origin(
        path: &std::path::Path,
        origin: super::DirOrigin,
        baseline: Option<super::ReloadBaseline>,
    ) -> super::ReloadWatcher {
        let candidate =
            super::monitored_registration_candidate(path, origin, std::process::id(), None)
                .expect("pid file registers with a removal monitor");
        let super::RegistrationCandidate {
            runtime_dir,
            pid_file,
            removal_monitor,
            registered_at,
            path_is_current,
        } = candidate;
        let baseline = baseline.unwrap_or(super::ReloadBaseline::NONE);
        super::ReloadWatcher::new(
            super::RuntimeRegistration {
                dir: path.to_path_buf(),
                origin,
                runtime_dir,
                pid_file,
                registered_at,
            },
            removal_monitor,
            path_is_current,
            baseline,
        )
    }

    /// Writes new text into the marker in place and puts back `modified`,
    /// so its device, inode and time stay what they were.
    #[cfg(unix)]
    fn rewrite_marker_keeping_its_stat(
        marker: &std::path::Path,
        text: &[u8],
        modified: std::time::SystemTime,
    ) {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(marker)
            .expect("marker opens in place");
        std::io::Write::write_all(&mut file, text).expect("marker text writes");
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("marker time is put back");
    }

    // ext4 gives a new file the inode number freed just before, and a time
    // that moves once per clock tick, so two requests in one tick leave
    // markers with the same device, inode and time. Here the second request
    // is written as usual, then given the inode and time of the first.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_takes_a_request_with_the_inode_and_time_of_the_last() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        let first_inode = temp.path().join("first-marker");
        let mut watcher = watcher_for_runtime(&runtime);
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("first reload marker writes");
        assert!(watcher.reload_requested());
        let first = std::fs::metadata(&marker).expect("first marker stats");
        let first_time = first.modified().expect("first marker has a time");

        // A second name keeps the first marker's inode while the second
        // request replaces it.
        std::fs::hard_link(&marker, &first_inode).expect("first marker links");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("second reload marker writes");
        let second_text = std::fs::read(&marker).expect("second marker reads");
        rewrite_marker_keeping_its_stat(&first_inode, &second_text, first_time);
        std::fs::rename(&first_inode, &marker).expect("first inode takes the marker's name");
        let second = std::fs::metadata(&marker).expect("second marker stats");
        assert_eq!(
            (second.dev(), second.ino(), second.modified().ok()),
            (first.dev(), first.ino(), Some(first_time))
        );

        assert!(watcher.reload_requested());
        assert!(!watcher.reload_requested());
    }

    /// Creates the marker empty, as `--reload` does before it writes the
    /// text, and returns its time.
    #[cfg(unix)]
    fn create_empty_marker(marker: &std::path::Path) -> std::time::SystemTime {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(marker)
            .expect("empty marker creates")
            .metadata()
            .expect("empty marker stats")
            .modified()
            .expect("empty marker has a time")
    }

    const MARKER_TEXT: &[u8] = b"SystemTime { tv_sec: 1765000000, tv_nsec: 1 }\n";

    // A session can look at the marker after `--reload` created it and
    // before it wrote the text. That one request is taken once, at the full
    // marker, even when the text lands in the same tick of the file clock.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_takes_a_request_seen_half_written_once() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        let mut watcher = watcher_for_runtime(&runtime);
        let created = create_empty_marker(&marker);
        let first = watcher.reload_requested();
        rewrite_marker_keeping_its_stat(&marker, MARKER_TEXT, created);
        let second = watcher.reload_requested();
        let third = watcher.reload_requested();

        assert_eq!((first, second, third), (false, true, false));
    }

    // An empty marker present when the session starts is noted as no marker,
    // and the text written into it is one request. The count was one before
    // the empty marker was ignored too: what this guards is the noted value.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_takes_a_request_half_written_when_the_session_starts_once() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        open_default_runtime(&runtime);
        let created = create_empty_marker(&marker);
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);
        let noted_none = baseline.marker.is_none();
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));
        let first = watcher.reload_requested();
        rewrite_marker_keeping_its_stat(&marker, MARKER_TEXT, created);
        let second = watcher.reload_requested();
        let third = watcher.reload_requested();

        assert_eq!(
            (noted_none, first, second, third),
            (true, false, true, false)
        );
    }

    // Each marker is one byte longer than the one it replaces, up to a limit
    // that keeps the file small.
    #[cfg(unix)]
    #[test]
    fn reload_marker_is_longer_than_the_one_it_replaces_up_to_a_limit() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        open_default_runtime(&runtime);
        let marker_len = || std::fs::metadata(&marker).expect("marker stats").len();

        std::fs::write(&marker, [b'x'; 200]).expect("a long marker writes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes");
        assert_eq!(marker_len(), 201);

        std::fs::write(&marker, [b'x'; 1023]).expect("a marker below the limit writes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes");
        assert_eq!(marker_len(), 1024);

        std::fs::write(&marker, [b'x'; 1024]).expect("a marker at the limit writes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes");
        assert!(marker_len() < 100, "{}", marker_len());
        assert!(
            std::fs::read_to_string(&marker)
                .expect("marker reads")
                .starts_with("SystemTime")
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_and_files_are_user_private() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let pids = runtime.join(super::PID_DIR_NAME).join("123");
        let reload = runtime.join("reload");

        let runtime_dir = open_default_runtime(&runtime);
        super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");
        super::write_private_file_at(&runtime_dir, c"reload", &reload, b"now\n")
            .expect("reload writes");

        assert_eq!(mode(&runtime), 0o700);
        assert_eq!(mode(&runtime.join(super::PID_DIR_NAME)), 0o700);
        assert_eq!(mode(&pids), 0o600);
        assert_eq!(mode(&reload), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn existing_runtime_dir_is_tightened() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime dir creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755))
            .expect("mode set");

        super::open_runtime_dir(&runtime, super::DirOrigin::Default).expect("runtime dir tightens");

        assert_eq!(mode(&runtime), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn searchable_default_runtime_dir_is_repaired_before_reading() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime dir creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o300))
            .expect("mode set");

        super::open_runtime_dir(&runtime, super::DirOrigin::Default)
            .expect("searchable runtime dir repairs");

        assert_eq!(mode(&runtime), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn user_supplied_runtime_dir_keeps_its_mode() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("home");
        std::fs::create_dir(&runtime).expect("runtime dir creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755))
            .expect("mode set");

        super::register_pid_file(&runtime, super::DirOrigin::Override, 123)
            .expect("a directory only its owner can write to is accepted");

        assert_eq!(mode(&runtime), 0o755);
        assert_eq!(mode(&runtime.join(super::PID_DIR_NAME)), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn user_supplied_searchable_runtime_dir_does_not_need_owner_read() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime dir creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o300))
            .expect("mode set");

        super::register_pid_file(&runtime, super::DirOrigin::Override, 123)
            .expect("a searchable owner-only directory is accepted");

        assert_eq!(mode(&runtime), 0o300);
        assert_eq!(mode(&runtime.join(super::PID_DIR_NAME)), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn user_supplied_shared_runtime_dir_is_refused_untouched() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("shared");
        std::fs::create_dir(&runtime).expect("runtime dir creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o1777))
            .expect("mode set");

        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("a directory others can write to is refused");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let full_mode = std::fs::metadata(&runtime)
            .expect("metadata reads")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(full_mode, 0o1777);
        assert!(!runtime.join("reload").exists());
        assert!(!runtime.join(super::PID_DIR_NAME).exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_runtime_override_refuses_only_other_principals_write_access() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let writable = temp.path().join("writable");
        std::fs::create_dir(&writable).expect("writable directory creates");
        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o700))
            .expect("writable directory mode sets");
        crate::cli::acl::add_entry_for_test(&writable, "everyone allow add_file");

        let error = super::request_reload_in_dir(&writable, super::DirOrigin::Override, |_| true)
            .expect_err("an ACL-writable directory is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("writable by other users"));
        assert!(!writable.join("reload").exists());
        let writable_acl = crate::cli::acl::listing_for_test(&writable);
        assert!(writable_acl.contains(" allow add_file"), "{writable_acl}");

        let deny_only = temp.path().join("deny-only");
        std::fs::create_dir(&deny_only).expect("deny-only directory creates");
        std::fs::set_permissions(&deny_only, std::fs::Permissions::from_mode(0o700))
            .expect("deny-only directory mode sets");
        crate::cli::acl::add_entry_for_test(&deny_only, "everyone deny delete");
        super::request_reload_in_dir(&deny_only, super::DirOrigin::Override, |_| true)
            .expect("a deny-only ACL is accepted");
        crate::cli::acl::remove_acl_for_test(&deny_only);

        let read_only = temp.path().join("read-only");
        std::fs::create_dir(&read_only).expect("read-only directory creates");
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o700))
            .expect("read-only directory mode sets");
        crate::cli::acl::add_entry_for_test(&read_only, "everyone allow list,search,read");
        super::request_reload_in_dir(&read_only, super::DirOrigin::Override, |_| true)
            .expect("a read-only allow ACL is accepted");

        let directory_write_attributes = temp.path().join("directory-write-attributes");
        std::fs::create_dir(&directory_write_attributes)
            .expect("directory-write-attributes directory creates");
        std::fs::set_permissions(
            &directory_write_attributes,
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("directory-write-attributes directory mode sets");
        crate::cli::acl::add_entry_for_test(
            &directory_write_attributes,
            "everyone allow writeattr",
        );
        super::request_reload_in_dir(
            &directory_write_attributes,
            super::DirOrigin::Override,
            |_| true,
        )
        .expect("write attributes on the directory is accepted");
        let directory_write_attributes_acl =
            crate::cli::acl::listing_for_test(&directory_write_attributes);
        assert!(
            directory_write_attributes_acl.contains(" allow writeattr"),
            "expected ACL changed: {directory_write_attributes_acl}"
        );

        let owner = temp.path().join("owner");
        std::fs::create_dir(&owner).expect("owner directory creates");
        std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700))
            .expect("owner directory mode sets");
        let output = std::process::Command::new("/usr/bin/id")
            .arg("-un")
            .output()
            .expect("/usr/bin/id -un runs");
        assert!(
            output.status.success(),
            "/usr/bin/id -un failed: {output:?}"
        );
        let owner_name = String::from_utf8(output.stdout)
            .expect("user name is UTF-8")
            .trim()
            .to_owned();
        crate::cli::acl::add_entry_for_test(&owner, &format!("{owner_name} allow add_file"));
        super::request_reload_in_dir(&owner, super::DirOrigin::Override, |_| true)
            .expect("the owner's allow ACL is accepted");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_runtime_override_refuses_file_inherit_write_attributes() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime directory creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("runtime directory mode sets");
        crate::cli::acl::add_entry_for_test(
            &runtime,
            "everyone allow search,writeattr,file_inherit",
        );

        let before = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            before.contains(" allow search,writeattr,file_inherit"),
            "expected ACL missing: {before}"
        );
        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("file-inherited write attributes is refused");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("writable by other users"));
        assert_eq!(crate::cli::acl::listing_for_test(&runtime), before);
        assert!(!runtime.join("reload").exists());
        assert!(!runtime.join(super::PID_DIR_NAME).exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_runtime_override_refuses_file_inherit_delete() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime directory creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("runtime directory mode sets");
        crate::cli::acl::add_entry_for_test(&runtime, "everyone allow delete,file_inherit");

        let before = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            before.contains(" allow delete,file_inherit"),
            "expected ACL missing: {before}"
        );
        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("file-inherited delete is refused");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("writable by other users"));
        assert_eq!(crate::cli::acl::listing_for_test(&runtime), before);
        assert!(!runtime.join("reload").exists());
        assert!(!runtime.join(super::PID_DIR_NAME).exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_runtime_override_refuses_file_inherit_write_extended_attributes() {
        // Writing a resource fork through an extended attribute changes a
        // file's modification time, which a session reads from the marker.
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime directory creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("runtime directory mode sets");
        crate::cli::acl::add_entry_for_test(
            &runtime,
            "everyone allow list,search,writeextattr,file_inherit",
        );

        let before = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            before.contains(" allow list,search,writeextattr,file_inherit"),
            "expected ACL missing: {before}"
        );
        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("file-inherited write extended attributes is refused");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("writable by other users"));
        assert_eq!(crate::cli::acl::listing_for_test(&runtime), before);
        assert!(!runtime.join("reload").exists());
        assert!(!runtime.join(super::PID_DIR_NAME).exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_runtime_override_refuses_only_inherit_file_write_attributes() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime directory creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("runtime directory mode sets");
        crate::cli::acl::add_entry_for_test(
            &runtime,
            "everyone allow writeattr,file_inherit,only_inherit",
        );

        let before = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            before.contains(" allow writeattr,file_inherit,only_inherit"),
            "expected ACL missing: {before}"
        );
        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("only-inherit file write attributes is refused");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("writable by other users"));
        assert_eq!(crate::cli::acl::listing_for_test(&runtime), before);
        assert!(!runtime.join("reload").exists());
        assert!(!runtime.join(super::PID_DIR_NAME).exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_runtime_override_accepts_directory_only_inherit() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime directory creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("runtime directory mode sets");
        crate::cli::acl::add_entry_for_test(
            &runtime,
            "everyone allow add_file,directory_inherit,only_inherit",
        );
        let before = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            before.contains(" allow add_file,directory_inherit,only_inherit"),
            "expected ACL missing: {before}"
        );

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Override, 123)
            .expect("directory-only inheritance is accepted");

        let runtime_acl = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            runtime_acl.contains(" allow add_file,directory_inherit,only_inherit"),
            "expected ACL changed: {runtime_acl}"
        );
        for path in [&runtime.join(super::PID_DIR_NAME), &pid_file.path()] {
            let acl = crate::cli::acl::listing_for_test(path);
            assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_default_runtime_pid_dir_and_pid_file_remove_inherited_allow() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        crate::cli::acl::add_entry_for_test(
            temp.path(),
            "everyone allow list,search,read,add_file,add_subdirectory,delete_child,file_inherit,directory_inherit",
        );
        let runtime = temp.path().join("runtime");

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");

        for path in [
            &runtime,
            &runtime.join(super::PID_DIR_NAME),
            &pid_file.path(),
        ] {
            let acl = crate::cli::acl::listing_for_test(path);
            assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn user_supplied_runtime_dir_symlink_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let target = temp.path().join("target");
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&target).expect("target directory creates");
        symlink(&target, &runtime).expect("runtime symlink creates");

        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("a symbolic-link runtime directory is refused");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!target.join("reload").exists());
        assert!(!target.join(super::PID_DIR_NAME).exists());
    }

    // A final slash or `/.` names the same directory, but in front of one
    // the system follows a symbolic link, and the open that refuses a link
    // sees none. The value is used without them.
    #[cfg(unix)]
    #[test]
    fn runtime_dir_override_is_used_without_final_slashes_and_dots() {
        for (value, used) in [
            ("/t/rt", "/t/rt"),
            ("/t/rt/", "/t/rt"),
            ("/t/rt//", "/t/rt"),
            ("/t/rt/.", "/t/rt"),
            ("/t/rt/./", "/t/rt"),
            ("/t/rt/.//.", "/t/rt"),
            // In the middle they name the same path too, and go as well.
            ("/t//./rt", "/t/rt"),
            // The root stays the root.
            ("/", "/"),
            ("///", "/"),
            ("/.", "/"),
            // A final `..` is another directory, the one the user wrote.
            ("/t/rt/..", "/t/rt/.."),
            ("/t/rt/../", "/t/rt/.."),
            // An empty and a relative value stay what they are, and are
            // refused as such.
            ("", ""),
            ("rt/", "rt"),
            (".", "."),
            ("./", "."),
        ] {
            assert_eq!(
                super::runtime_dir_override(value.as_ref()).as_os_str(),
                std::ffi::OsStr::new(used),
                "{value:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn user_supplied_runtime_dir_symlink_with_a_final_slash_or_dot_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let target = temp.path().join("target");
        let missing = temp.path().join("missing");
        std::fs::create_dir(&target).expect("target directory creates");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
            .expect("mode set");

        for (name, to) in [("runtime", &target), ("dangling", &missing)] {
            let link = temp.path().join(name);
            symlink(to, &link).expect("runtime symlink creates");
            let expected = format!("runtime path is not a directory: {}", link.display());
            for suffix in ["", "/", "//", "/.", "/./", "/.//."] {
                let mut value = link.clone().into_os_string();
                value.push(suffix);
                let runtime = super::runtime_dir_override(&value);

                let reload =
                    super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
                        .map_err(|error| error.to_string());
                assert_eq!(reload, Err(expected.clone()), "--reload with {value:?}");
                let session = super::register_pid_file(&runtime, super::DirOrigin::Override, 42)
                    .map(|_| ())
                    .map_err(|error| error.to_string());
                assert_eq!(session, Err(expected.clone()), "a session with {value:?}");
            }
        }

        assert!(!target.join("reload").exists());
        assert!(!target.join(super::PID_DIR_NAME).exists());
        assert!(std::fs::symlink_metadata(&missing).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn missing_user_supplied_runtime_dir_is_created_private() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("parent").join("runtime");

        super::register_pid_file(&runtime, super::DirOrigin::Override, 123)
            .expect("pid file registers");

        assert_eq!(mode(&runtime), 0o700);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_missing_override_runtime_dir_is_created_without_inherited_allow() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let parent = temp.path().join("parent");
        std::fs::create_dir(&parent).expect("runtime parent creates");
        crate::cli::acl::add_entry_for_test(
            &parent,
            "everyone allow list,search,read,add_file,add_subdirectory,delete_child,file_inherit,directory_inherit",
        );
        let runtime = parent.join("runtime");

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Override, 123)
            .expect("pid file registers");

        assert_eq!(mode(&runtime), 0o700);
        for path in [
            &runtime,
            &runtime.join(super::PID_DIR_NAME),
            &pid_file.path(),
        ] {
            let acl = crate::cli::acl::listing_for_test(path);
            assert!(!acl.contains(" allow "), "allow ACL remains: {acl}");
        }
    }

    // The first look at `missing/../behind` finds nothing, because `missing`
    // is not there, although `behind` exists. Such a directory was taken for
    // one made here: set to mode 0700 and then used, even one that others
    // could write to. Only a directory this call made is tightened; any
    // other is checked like the same directory named directly.
    #[cfg(unix)]
    #[test]
    fn existing_user_supplied_runtime_dir_behind_a_missing_name_keeps_its_mode() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let full_mode = |path: &std::path::Path| {
            let metadata = std::fs::metadata(path).expect("metadata reads");
            format!("{:o}", metadata.permissions().mode() & 0o7777)
        };
        let direct = temp.path().join("direct");
        let behind = temp.path().join("behind");
        let shared = temp.path().join("shared");
        for (dir, mode) in [(&direct, 0o755), (&behind, 0o755), (&shared, 0o1777)] {
            std::fs::create_dir(dir).expect("directory creates");
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).expect("mode set");
        }

        super::register_pid_file(&direct, super::DirOrigin::Override, 123)
            .expect("a directory only its owner can write to is accepted");
        super::register_pid_file(
            &temp.path().join("missing").join("..").join("behind"),
            super::DirOrigin::Override,
            123,
        )
        .expect("the same kind of directory behind a missing name is accepted");
        let shared_reload = super::request_reload_in_dir(
            &temp.path().join("gone").join("..").join("shared"),
            super::DirOrigin::Override,
            |_| true,
        )
        .map_err(|error| error.kind());

        assert_eq!(
            (
                full_mode(&direct),
                full_mode(&behind),
                full_mode(&behind.join(super::PID_DIR_NAME)),
                shared_reload,
                full_mode(&shared),
                shared.join("reload").exists(),
                shared.join(super::PID_DIR_NAME).exists(),
            ),
            (
                "755".to_string(),
                "755".to_string(),
                "700".to_string(),
                Err(std::io::ErrorKind::PermissionDenied),
                "1777".to_string(),
                false,
                false,
            )
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_existing_override_runtime_dir_behind_a_missing_name_keeps_its_allow_entry() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        crate::cli::acl::remove_acl_for_test(temp.path());
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime directory creates");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755))
            .expect("runtime directory mode sets");
        crate::cli::acl::add_entry_for_test(&runtime, "everyone allow list,search");

        super::register_pid_file(
            &temp.path().join("missing").join("..").join("runtime"),
            super::DirOrigin::Override,
            123,
        )
        .expect("an entry that only lets others look is accepted");

        let acl = crate::cli::acl::listing_for_test(&runtime);
        assert!(
            acl.contains(" allow list,search"),
            "expected ACL changed: {acl}"
        );
        assert_eq!(mode(&runtime), 0o755);
    }

    // Another program can make the name between the look that finds nothing
    // and the mkdir. Such a directory was not made here: it keeps its mode
    // and is checked like one that was there from the start. A file or a
    // link put there is refused.
    #[cfg(unix)]
    #[test]
    fn user_supplied_runtime_dir_made_between_the_look_and_the_mkdir_keeps_its_mode() {
        use std::path::Path;

        // What puts something at the name of the directory.
        type Make = Box<dyn FnOnce(&Path)>;

        let temp = tempfile::tempdir().expect("tempdir creates");
        let full_mode = |path: &Path| {
            let metadata = std::fs::metadata(path).expect("metadata reads");
            format!("{:o}", metadata.permissions().mode() & 0o7777)
        };
        // Registers a session in a directory that is missing at the look;
        // `make` puts something at its name before the mkdir.
        let register = |runtime: &Path, make: Make| {
            let made = std::rc::Rc::new(std::cell::Cell::new(false));
            super::set_runtime_dir_missing_hook_for_test({
                let (runtime, made) = (runtime.to_path_buf(), made.clone());
                move || {
                    make(&runtime);
                    made.set(true);
                }
            });
            let result = super::register_pid_file(runtime, super::DirOrigin::Override, 123)
                .map(|_| ())
                .map_err(|error| error.to_string());
            assert!(
                made.get(),
                "nothing was made between the look and the mkdir"
            );
            result
        };

        for (name, mode, accepted) in [
            ("private", 0o700, true),
            ("readable", 0o755, true),
            ("shared", 0o777, false),
            ("sticky", 0o1777, false),
        ] {
            let runtime = temp.path().join(name);
            let result = register(
                &runtime,
                Box::new(move |path| {
                    std::fs::create_dir(path).expect("directory creates");
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                        .expect("mode set");
                }),
            );
            let refused = format!(
                "runtime directory is writable by other users: {} (set PRISMTTY_RUNTIME_DIR to a private directory)",
                runtime.display()
            );
            assert_eq!(
                result,
                if accepted { Ok(()) } else { Err(refused) },
                "{name}"
            );
            assert_eq!(full_mode(&runtime), format!("{mode:o}"), "{name}");
            assert_eq!(
                runtime.join(super::PID_DIR_NAME).exists(),
                accepted,
                "{name}"
            );
        }

        let target = temp.path().join("target");
        std::fs::create_dir(&target).expect("target directory creates");
        let link_target = target.clone();
        let makers: [(&str, Make); 2] = [
            (
                "file",
                Box::new(|path| std::fs::write(path, "").expect("file writes")),
            ),
            (
                "link",
                Box::new(move |path| symlink(&link_target, path).expect("link creates")),
            ),
        ];
        for (name, make) in makers {
            let runtime = temp.path().join(name);
            assert_eq!(
                register(&runtime, make),
                Err(format!(
                    "runtime path is not a directory: {}",
                    runtime.display()
                )),
                "{name}"
            );
        }
        assert!(
            std::fs::read_dir(&target)
                .expect("target directory reads")
                .next()
                .is_none()
        );
    }

    // An empty override is no directory at all. Both the session and the
    // reload request say so instead of passing on the error of a path lookup
    // that has no path to name.
    #[cfg(unix)]
    #[test]
    fn empty_user_supplied_runtime_dir_is_refused_by_name() {
        let expected = "PRISMTTY_RUNTIME_DIR is set but empty (unset it or set it to a directory)";

        let error = super::register_pid_file("".as_ref(), super::DirOrigin::Override, 42)
            .expect_err("an empty path is refused");
        assert_eq!(error.to_string(), expected);
        let error = super::request_reload_in_dir("".as_ref(), super::DirOrigin::Override, |_| true)
            .expect_err("an empty path is refused");
        assert_eq!(error.to_string(), expected);
    }

    // A relative override was looked up from the current directory of each
    // process: a session and a reload request typed in another directory used
    // two directories, and each created one where it ran.
    #[cfg(unix)]
    #[test]
    fn relative_user_supplied_runtime_dir_is_refused_by_name() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = relative_path_to(&temp.path().join("runtime"));
        let expected =
            "PRISMTTY_RUNTIME_DIR is not an absolute path (unset it or set it to an absolute path)";

        let error = super::register_pid_file(&runtime, super::DirOrigin::Override, 42)
            .expect_err("a relative path is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), expected);
        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Override, |_| true)
            .expect_err("a relative path is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), expected);
        assert!(!temp.path().join("runtime").exists());
    }

    // An empty or relative TMPDIR made the default runtime directory relative
    // the same way.
    #[cfg(unix)]
    #[test]
    fn relative_default_runtime_dir_is_refused_naming_tmpdir() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = relative_path_to(&temp.path().join("runtime"));
        let expected = "TMPDIR is not an absolute path (set TMPDIR or PRISMTTY_RUNTIME_DIR to an absolute path)";

        let error = super::register_pid_file(&runtime, super::DirOrigin::Default, 42)
            .expect_err("a relative path is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), expected);
        let error = super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect_err("a relative path is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), expected);
        assert!(!temp.path().join("runtime").exists());
    }

    /// A relative path to `path`: up from the current directory to the root,
    /// then down. A build that still takes it creates nothing outside `path`.
    #[cfg(unix)]
    fn relative_path_to(path: &std::path::Path) -> std::path::PathBuf {
        let mut relative: std::path::PathBuf = std::env::current_dir()
            .expect("current directory reads")
            .components()
            .skip(1)
            .map(|_| std::path::Component::ParentDir)
            .collect();
        relative.push(path.strip_prefix("/").expect("path is absolute"));
        assert!(relative.is_relative());
        relative
    }

    // An unusable TMPDIR used to surface as a bare "Permission denied" with
    // nothing to say which path was refused.
    #[cfg(unix)]
    #[test]
    fn runtime_dir_create_error_names_the_path() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let file = temp.path().join("file");
        std::fs::write(&file, "").expect("file writes");
        let runtime = file.join("runtime");

        let error = super::open_runtime_dir(&runtime, super::DirOrigin::Default)
            .expect_err("a directory cannot be created under a file");

        assert!(
            error.to_string().contains(&runtime.display().to_string()),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owned_runtime_dir_permission_error_uses_plain_message() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).expect("runtime dir creates");

        let error =
            super::runtime_open_error(&runtime, std::io::Error::from_raw_os_error(libc::EACCES));

        assert_eq!(
            error.to_string(),
            format!(
                "runtime directory is not readable by you: {} (run chmod 700 on it, or remove it)",
                runtime.display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_repair_errors_keep_the_path_and_system_cause() {
        let runtime = std::path::Path::new("/test/runtime");
        let pid_dir = runtime.join(super::PID_DIR_NAME);

        let runtime_error = super::runtime_directory_repair_error(
            runtime,
            std::io::Error::from_raw_os_error(libc::EROFS),
        );
        assert!(runtime_error.to_string().contains("/test/runtime"));
        assert!(runtime_error.to_string().contains("Read-only file system"));
        assert!(!runtime_error.to_string().contains("chmod"));

        let pid_error = super::runtime_pid_directory_repair_error(
            &pid_dir,
            std::io::Error::from_raw_os_error(libc::EROFS),
        );
        assert!(pid_error.to_string().contains("/test/runtime/pids.d"));
        assert!(pid_error.to_string().contains("Read-only file system"));
        assert!(!pid_error.to_string().contains("chmod"));

        #[cfg(target_os = "macos")]
        {
            let runtime_acl_error = super::runtime_directory_acl_removal_error(
                runtime,
                std::io::Error::from_raw_os_error(libc::EACCES),
            );
            assert_eq!(
                runtime_acl_error.to_string(),
                "cannot remove allow ACL entries from runtime directory /test/runtime: Permission denied (os error 13)"
            );

            let pid_acl_error = super::runtime_pid_directory_acl_removal_error(
                &pid_dir,
                std::io::Error::from_raw_os_error(libc::EACCES),
            );
            assert_eq!(
                pid_acl_error.to_string(),
                "cannot remove allow ACL entries from runtime pid directory /test/runtime/pids.d: Permission denied (os error 13)"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn runtime_repair_permission_errors_keep_the_chmod_advice() {
        let runtime = std::path::Path::new("/test/runtime");
        let pid_dir = runtime.join(super::PID_DIR_NAME);

        let runtime_cause = std::io::Error::from_raw_os_error(libc::EACCES);
        let runtime_cause_text = runtime_cause.to_string();
        let runtime_error = super::runtime_directory_repair_error(runtime, runtime_cause);
        assert!(runtime_error.to_string().contains("run chmod 700"));
        assert!(runtime_error.to_string().contains(&runtime_cause_text));

        let pid_cause = std::io::Error::from_raw_os_error(libc::EACCES);
        let pid_cause_text = pid_cause.to_string();
        let pid_error = super::runtime_pid_directory_repair_error(&pid_dir, pid_cause);
        assert!(pid_error.to_string().contains("run chmod 700"));
        assert!(pid_error.to_string().contains(&pid_cause_text));
    }

    #[cfg(unix)]
    #[test]
    fn runtime_write_file_rejects_symlink_target() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let target = temp.path().join("target.txt");
        let reload = runtime.join("reload");
        std::fs::write(&target, "original\n").expect("target writes");
        let runtime_dir = open_default_runtime(&runtime);
        symlink(&target, &reload).expect("reload symlink creates");

        let error = super::write_private_file_at(&runtime_dir, c"reload", &reload, b"updated\n")
            .expect_err("reload symlink should be rejected");

        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "original\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_write_only_changes_a_file_it_created() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let target = temp.path().join("precious.txt");
        let reload = runtime.join("reload");
        std::fs::write(&target, "precious content\n").expect("target writes");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("target mode sets");
        let runtime_dir = open_default_runtime(&runtime);
        std::fs::hard_link(&target, &reload).expect("hard link creates");
        super::set_private_file_step_hook_for_test({
            let reload = reload.clone();
            move || {
                let _ = std::fs::remove_file(&reload);
            }
        });

        super::write_private_file_at(&runtime_dir, c"reload", &reload, b"updated\n")
            .expect("reload marker writes");

        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "precious content\n"
        );
        assert_eq!(mode(&target), 0o644);
        assert_eq!(
            std::fs::read_to_string(&reload).expect("reload marker reads"),
            "updated\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_write_retries_if_the_name_reappears_before_create() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let target = temp.path().join("precious.txt");
        let reload = runtime.join("reload");
        std::fs::write(&target, "precious content\n").expect("target writes");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("target mode sets");
        let runtime_dir = open_default_runtime(&runtime);
        std::fs::hard_link(&target, &reload).expect("hard link creates");
        super::set_private_file_step_hook_for_test({
            let target = target.clone();
            let reload = reload.clone();
            move || {
                std::fs::hard_link(&target, &reload).expect("racing hard link creates");
            }
        });

        super::write_private_file_at(&runtime_dir, c"reload", &reload, b"updated\n")
            .expect("reload marker writes after retry");

        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "precious content\n"
        );
        assert_eq!(mode(&target), 0o644);
        assert_eq!(
            std::fs::read_to_string(&reload).expect("reload marker reads"),
            "updated\n"
        );
    }

    // Opening a FIFO for writing blocks until something reads it. A FIFO in
    // place of the reload marker must be refused, not waited on forever.
    #[cfg(unix)]
    #[test]
    fn runtime_write_file_refuses_a_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let reload = runtime.join("reload");
        let runtime_dir = open_default_runtime(&runtime);
        let fifo_path =
            std::ffi::CString::new(reload.as_os_str().as_bytes()).expect("path has no NUL");
        // SAFETY: `fifo_path` is a valid NUL-terminated path; mkfifo only
        // creates the FIFO there.
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer_path = reload.clone();
        let writer = std::thread::spawn(move || {
            let result =
                super::write_private_file_at(&runtime_dir, c"reload", &writer_path, b"now\n");
            let _ = done_tx.send(result);
        });
        let result = done_rx.recv_timeout(std::time::Duration::from_secs(5));
        let rescue = result.is_err().then(|| {
            // Give a blocked writer a reader without waiting for that writer
            // to still be present.
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&reload)
                .expect("FIFO rescue opens")
        });
        writer.join().expect("writer thread ends");
        drop(rescue);

        result
            .expect("opening the FIFO blocked")
            .expect_err("a FIFO is not a runtime file");
    }

    #[cfg(unix)]
    #[test]
    fn pid_dir_swap_does_not_redirect_registration_prune() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        create_runtime_with_pid_dir(&runtime);
        let victim = create_victim_dir(temp.path());
        let replacement = temp.path().join("replacement-pids");
        symlink(&victim, &replacement).expect("replacement symlink creates");
        let original = temp.path().join("original-pids");
        let pid_dir = runtime.join(super::PID_DIR_NAME);
        super::set_pid_dir_ready_hook_for_test({
            let pid_dir = pid_dir.clone();
            move || {
                std::fs::rename(&pid_dir, &original).expect("pid directory moves aside");
                std::fs::rename(&replacement, &pid_dir).expect("replacement moves into place");
            }
        });

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");
        super::prune_pid_dir(&pid_file.pid_dir, |_| false).expect("pid directory prunes");

        assert_victim_is_unchanged(&victim);
    }

    #[cfg(unix)]
    #[test]
    fn pid_dir_swap_does_not_redirect_reload_prune() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        create_runtime_with_pid_dir(&runtime);
        let victim = create_victim_dir(temp.path());
        let replacement = temp.path().join("replacement-pids");
        symlink(&victim, &replacement).expect("replacement symlink creates");
        let original = temp.path().join("original-pids");
        let pid_dir = runtime.join(super::PID_DIR_NAME);
        super::set_pid_dir_ready_hook_for_test({
            let pid_dir = pid_dir.clone();
            move || {
                std::fs::rename(&pid_dir, &original).expect("pid directory moves aside");
                std::fs::rename(&replacement, &pid_dir).expect("replacement moves into place");
            }
        });

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| false)
            .expect("reload request completes");

        assert_victim_is_unchanged(&victim);
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_swap_does_not_redirect_registration_prune() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        create_runtime_with_pid_dir(&runtime);
        let victim = create_victim_dir(temp.path());
        let replacement = temp.path().join("replacement-runtime");
        std::fs::create_dir(&replacement).expect("replacement runtime creates");
        symlink(&victim, replacement.join(super::PID_DIR_NAME))
            .expect("replacement pid symlink creates");
        let original = temp.path().join("original-runtime");
        super::set_pid_dir_ready_hook_for_test({
            let runtime = runtime.clone();
            move || {
                std::fs::rename(&runtime, &original).expect("runtime directory moves aside");
                std::fs::rename(&replacement, &runtime)
                    .expect("replacement runtime moves into place");
            }
        });

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");
        super::prune_pid_dir(&pid_file.pid_dir, |_| false).expect("pid directory prunes");

        assert_victim_is_unchanged(&victim);
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_swap_does_not_redirect_reload_prune() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        create_runtime_with_pid_dir(&runtime);
        let victim = create_victim_dir(temp.path());
        let replacement = temp.path().join("replacement-runtime");
        std::fs::create_dir(&replacement).expect("replacement runtime creates");
        symlink(&victim, replacement.join(super::PID_DIR_NAME))
            .expect("replacement pid symlink creates");
        let original = temp.path().join("original-runtime");
        super::set_pid_dir_ready_hook_for_test({
            let runtime = runtime.clone();
            move || {
                std::fs::rename(&runtime, &original).expect("runtime directory moves aside");
                std::fs::rename(&replacement, &runtime)
                    .expect("replacement runtime moves into place");
            }
        });

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| false)
            .expect("reload request completes");

        assert_victim_is_unchanged(&victim);
    }

    #[cfg(unix)]
    #[test]
    fn pid_registration_does_not_change_swapped_hard_link_target() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        create_runtime_with_pid_dir(&runtime);
        let target = temp.path().join("precious.txt");
        std::fs::write(&target, "precious content\n").expect("target writes");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("target mode sets");
        let replacement = temp.path().join("replacement-pids");
        std::fs::create_dir(&replacement).expect("replacement pid directory creates");
        std::fs::hard_link(&target, replacement.join("123")).expect("hard link creates");
        let original = temp.path().join("original-pids");
        let pid_dir = runtime.join(super::PID_DIR_NAME);
        super::set_pid_dir_ready_hook_for_test({
            let pid_dir = pid_dir.clone();
            move || {
                std::fs::rename(&pid_dir, &original).expect("pid directory moves aside");
                std::fs::rename(&replacement, &pid_dir).expect("replacement moves into place");
            }
        });

        let _pid_file = super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");

        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "precious content\n"
        );
        assert_eq!(mode(&target), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn pid_registration_replaces_existing_hard_link_without_changing_target() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        create_runtime_with_pid_dir(&runtime);
        let target = temp.path().join("precious.txt");
        std::fs::write(&target, "precious content\n").expect("target writes");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("target mode sets");
        std::fs::hard_link(&target, runtime.join(super::PID_DIR_NAME).join("123"))
            .expect("hard link creates");

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("a hard-linked pid name is replaced");

        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "precious content\n"
        );
        assert_eq!(mode(&target), 0o644);
        assert_eq!(mode(&pid_file.path()), 0o600);
        assert_eq!(
            std::fs::metadata(pid_file.path())
                .expect("pid metadata reads")
                .len(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn reload_replaces_existing_hard_link_without_changing_target() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        open_default_runtime(&runtime);
        let target = temp.path().join("precious.txt");
        std::fs::write(&target, "precious content\n").expect("target writes");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("target mode sets");
        std::fs::hard_link(&target, runtime.join("reload")).expect("hard link creates");

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("a hard-linked reload name is replaced");

        assert_eq!(
            std::fs::read_to_string(&target).expect("target reads"),
            "precious content\n"
        );
        assert_eq!(mode(&target), 0o644);
        assert_eq!(mode(&runtime.join("reload")), 0o600);
        assert!(
            std::fs::read_to_string(runtime.join("reload"))
                .expect("reload marker reads")
                .starts_with("SystemTime")
        );
        assert!(runtime.join(super::PID_DIR_NAME).is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_stays_with_opened_runtime_dir() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let mut watcher = watcher_for_runtime(&runtime);
        let original = temp.path().join("original-runtime");
        std::fs::rename(&runtime, &original).expect("runtime directory moves aside");
        std::fs::create_dir(&runtime).expect("replacement runtime creates");
        std::fs::write(runtime.join("reload"), "replacement\n").expect("replacement marker writes");

        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_recovers_when_runtime_is_deleted_during_first_registration() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        super::set_removal_monitor_step_hook_for_test({
            let runtime = runtime.clone();
            move || std::fs::remove_dir_all(runtime).expect("registered runtime removes")
        });
        let mut watcher = watcher_for_runtime(&runtime);
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in recreated directory");

        assert!(watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_recovers_when_replacement_is_deleted_during_registration() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let mut watcher = watcher_for_runtime(&runtime);
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in first recreated directory");
        super::set_removal_monitor_step_hook_for_test({
            let runtime = runtime.clone();
            move || std::fs::remove_dir_all(runtime).expect("replacement runtime removes")
        });

        assert!(!watcher.reload_requested());

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in second recreated directory");
        watcher.next_removed_check = std::time::Instant::now();
        watcher.next_reopen_attempt = std::time::Instant::now();
        assert!(watcher.reload_requested());
    }

    // A session started with a directory named with a final slash; the
    // directory is deleted and a link to another directory is put at its
    // name. Through 1.7.4 the session registered again behind the link,
    // because the name it kept still ended in the slash. The name is kept
    // without it, so this later look sees the link as well and refuses it.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_does_not_reopen_a_user_supplied_runtime_dir_through_a_link() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let target = temp.path().join("target");
        std::fs::create_dir(&target).expect("target directory creates");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
            .expect("mode set");
        let place = temp.path().join("runtime");
        let mut value = place.clone().into_os_string();
        value.push("/");
        let runtime = super::runtime_dir_override(&value);
        let mut watcher = watcher_with_origin(&runtime, super::DirOrigin::Override, None);
        assert!(place.join(super::PID_DIR_NAME).is_dir());

        std::fs::remove_dir_all(&place).expect("runtime directory removes");
        symlink(&target, &place).expect("link creates");
        watcher.next_removed_check = std::time::Instant::now();

        assert!(!watcher.reload_requested());
        assert!(
            std::fs::read_dir(&target)
                .expect("target directory reads")
                .next()
                .is_none(),
            "the session registered behind the link"
        );
        assert!(watcher.runtime_removed, "the removal was not seen");
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_reopens_a_deleted_runtime_dir() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let pid = std::process::id();
        let mut watcher = watcher_for_runtime(&runtime);
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in recreated directory");

        assert!(watcher.reload_requested());
        assert!(
            runtime
                .join(super::PID_DIR_NAME)
                .join(pid.to_string())
                .is_file()
        );
        let first_time = std::fs::metadata(runtime.join("reload"))
            .expect("first reload marker stats")
            .modified()
            .expect("first reload marker has a time");

        std::fs::remove_dir_all(&runtime).expect("recreated runtime directory removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("second reload marker writes in recreated directory");
        // A file system can give the second marker the inode of the first,
        // removed with its directory, and within one tick of its clock the
        // same time. A later time keeps the two apart there too.
        std::fs::OpenOptions::new()
            .write(true)
            .open(runtime.join("reload"))
            .expect("second reload marker opens")
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(first_time + std::time::Duration::from_secs(1)),
            )
            .expect("second reload marker time sets");
        watcher.next_removed_check = std::time::Instant::now();

        assert!(watcher.reload_requested());
        drop(watcher);
        assert!(
            !runtime
                .join(super::PID_DIR_NAME)
                .join(pid.to_string())
                .exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_does_not_repeat_an_acted_on_marker_after_recovery() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        let saved_marker = temp.path().join("acted-on-reload");
        let mut watcher = watcher_for_runtime(&runtime);
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes");
        assert!(watcher.reload_requested());
        std::fs::rename(&marker, &saved_marker).expect("acted-on marker moves aside");
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::create_dir(&runtime).expect("replacement runtime creates");
        std::fs::rename(&saved_marker, &marker).expect("acted-on marker moves back");
        watcher.next_removed_check = std::time::Instant::now();

        assert!(!watcher.reload_requested());
        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_accepts_a_new_same_time_marker_written_while_runtime_is_gone() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        let saved_marker = temp.path().join("acted-on-reload");
        let mut watcher = watcher_for_runtime(&runtime);
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("first reload marker writes");
        assert!(watcher.reload_requested());
        std::fs::rename(&marker, &saved_marker).expect("acted-on marker moves aside");
        let acted_on_metadata = std::fs::metadata(&saved_marker).expect("acted-on marker stats");
        let acted_on_time = acted_on_metadata
            .modified()
            .expect("acted-on marker has a time");
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("new reload marker writes while the runtime is gone");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&marker)
            .expect("new reload marker opens")
            .set_times(std::fs::FileTimes::new().set_modified(acted_on_time))
            .expect("new reload marker time sets");
        let new_metadata = std::fs::metadata(&marker).expect("new reload marker stats");
        assert_ne!(acted_on_metadata.ino(), new_metadata.ino());
        assert_eq!(
            acted_on_time,
            new_metadata.modified().expect("new marker has a time")
        );
        watcher.next_removed_check = std::time::Instant::now();

        assert!(watcher.reload_requested());
        assert!(!watcher.reload_requested());
    }

    // A clock set back gives a new request an older time than the last one.
    // In the directory the session holds it is still a request.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_takes_an_older_marker_in_the_held_directory_as_a_request() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        let mut watcher = watcher_for_runtime(&runtime);
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("first reload marker writes");
        assert!(watcher.reload_requested());
        let acted_on_time = std::fs::metadata(&marker)
            .expect("acted-on marker stats")
            .modified()
            .expect("acted-on marker has a time");

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("second reload marker writes");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&marker)
            .expect("second reload marker opens")
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(acted_on_time - std::time::Duration::from_secs(3600)),
            )
            .expect("second reload marker time sets");

        assert!(watcher.reload_requested());
        assert!(!watcher.reload_requested());
    }

    // A directory of the same owner moved into the place of the deleted one
    // can hold a marker older than anything this session acted on. That is
    // not a request; the next one written there is.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_ignores_an_older_marker_a_moved_in_directory_brings() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let other = temp.path().join("other");
        let mut watcher = watcher_for_runtime(&runtime);
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("first reload marker writes");
        assert!(watcher.reload_requested());
        let acted_on_time = std::fs::metadata(runtime.join("reload"))
            .expect("acted-on marker stats")
            .modified()
            .expect("acted-on marker has a time");

        super::request_reload_in_dir(&other, super::DirOrigin::Default, |_| true)
            .expect("the other directory gets a marker");
        std::fs::OpenOptions::new()
            .write(true)
            .open(other.join("reload"))
            .expect("the other marker opens")
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(acted_on_time - std::time::Duration::from_secs(3600)),
            )
            .expect("the other marker time sets");
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::rename(&other, &runtime).expect("the other directory moves into the place");
        watcher.next_removed_check = std::time::Instant::now();

        assert!(!watcher.reload_requested());
        assert!(!watcher.reload_requested());

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("a new reload marker writes");
        // A file system can give the new marker the inode of the first one,
        // removed with the old directory, and within one tick of its clock
        // the same time. A later time keeps the two apart there too.
        std::fs::OpenOptions::new()
            .write(true)
            .open(runtime.join("reload"))
            .expect("the new marker opens")
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(acted_on_time + std::time::Duration::from_secs(1)),
            )
            .expect("the new marker time sets");
        assert!(watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_does_not_replay_an_earlier_equal_time_marker() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let marker = runtime.join("reload");
        let saved_marker = temp.path().join("saved-reload");
        let mut watcher = watcher_for_runtime(&runtime);

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("first marker writes");
        assert!(watcher.reload_requested());
        let first_time = std::fs::metadata(&marker)
            .expect("first marker stats")
            .modified()
            .expect("first marker has a time");
        std::fs::rename(&marker, &saved_marker).expect("first marker moves aside");

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("second marker writes");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&marker)
            .expect("second marker opens")
            .set_times(std::fs::FileTimes::new().set_modified(first_time))
            .expect("second marker time sets");
        assert!(watcher.reload_requested());

        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::create_dir(&runtime).expect("replacement runtime creates");
        std::fs::rename(&saved_marker, &marker).expect("first marker returns");
        watcher.next_removed_check = std::time::Instant::now();
        assert!(
            !watcher.reload_requested(),
            "handled marker must not replay"
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_after_clock_rollback_accepts_request_newer_than_last_acted() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let mut watcher = watcher_for_runtime(&runtime);
        let a_time = std::time::SystemTime::now() + std::time::Duration::from_secs(7200);
        let b_time = a_time - std::time::Duration::from_secs(7200);
        let c_time = a_time - std::time::Duration::from_secs(3600);
        for time in [a_time, b_time] {
            super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
                .expect("marker writes in held directory");
            std::fs::File::options()
                .write(true)
                .open(runtime.join("reload"))
                .expect("marker opens")
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .expect("marker time sets");
            assert!(watcher.reload_requested());
        }
        std::fs::remove_dir_all(&runtime).expect("old runtime removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("new marker writes");
        std::fs::File::options()
            .write(true)
            .open(runtime.join("reload"))
            .expect("new marker opens")
            .set_times(std::fs::FileTimes::new().set_modified(c_time))
            .expect("new marker time sets");
        watcher.next_removed_check = std::time::Instant::now();
        assert!(
            watcher.reload_requested(),
            "new request after rollback must be taken"
        );
    }

    // A session reads its config before it registers. A request made in
    // between, here right after registration wrote the pid file, comes after
    // the config the session loaded, so the session still owes the reload.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_takes_a_request_made_while_the_session_started() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("an earlier reload marker writes");
        // An hour back, so the request below differs in time even where the
        // file system reuses the inode within one tick.
        std::fs::File::open(runtime.join("reload"))
            .expect("earlier marker opens")
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
                ),
            )
            .expect("earlier marker time sets");
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);
        let counted = std::rc::Rc::new(std::cell::Cell::new(None));
        super::set_removal_monitor_step_hook_for_test({
            let runtime = runtime.clone();
            let counted = std::rc::Rc::clone(&counted);
            move || {
                let count =
                    super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |pid| {
                        pid == std::process::id()
                    })
                    .expect("reload marker writes while the session starts");
                counted.set(Some(count));
            }
        });
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));

        assert_eq!(counted.get(), Some(1));
        assert!(watcher.reload_requested());
        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_does_not_take_a_request_made_before_the_session_started() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("an earlier reload marker writes");
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));

        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_baseline_does_not_create_the_runtime_dir() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");

        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);

        assert!(baseline.marker.is_none());
        assert!(!runtime.exists());
    }

    #[cfg(unix)]
    fn runtime_dir_with_an_old_marker(path: &std::path::Path, hours: u64) {
        super::request_reload_in_dir(path, super::DirOrigin::Default, |_| true)
            .expect("old marker writes");
        std::fs::File::open(path.join("reload"))
            .expect("old marker opens")
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(3600 * hours),
            ))
            .expect("old marker time sets");
    }

    // The baseline is of one directory. A session that registers in another
    // one, here an older directory put in its place, owes nothing for the
    // older marker that directory brings.
    #[cfg(unix)]
    #[test]
    fn reload_watcher_does_not_take_the_older_marker_of_a_directory_put_in_place_at_start() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let other = temp.path().join("other");
        runtime_dir_with_an_old_marker(&runtime, 1);
        runtime_dir_with_an_old_marker(&other, 2);
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);
        assert!(baseline.marker.is_some());
        std::fs::rename(&runtime, temp.path().join("aside")).expect("first directory moves aside");
        std::fs::rename(&other, &runtime).expect("the other directory moves into the place");
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));

        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_does_not_take_the_older_marker_of_a_directory_made_at_start() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let other = temp.path().join("other");
        runtime_dir_with_an_old_marker(&other, 2);
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);
        assert!(baseline.marker.is_none());
        std::fs::rename(&other, &runtime).expect("the other directory moves into the place");
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));

        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_takes_a_request_after_the_marker_of_its_baseline_is_removed() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        runtime_dir_with_an_old_marker(&runtime, 1);
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Default);
        assert!(baseline.marker.is_some());
        std::fs::remove_file(runtime.join("reload")).expect("marker removes");
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));

        assert!(!watcher.reload_requested());
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("new marker writes");
        assert!(watcher.reload_requested());
        assert!(!watcher.reload_requested());
    }

    // Linux opens an override directory its owner cannot search; the marker
    // in it cannot be looked for until the owner makes it searchable.
    #[cfg(target_os = "linux")]
    #[test]
    fn reload_watcher_does_not_take_the_older_marker_of_a_directory_made_searchable_at_start() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        runtime_dir_with_an_old_marker(&runtime, 1);
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o600))
            .expect("search permission removes");
        let baseline = super::reload_baseline_in(&runtime, super::DirOrigin::Override);
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("search permission restores");
        let mut watcher = watcher_with_baseline(&runtime, Some(baseline));

        assert!(!watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_keeps_pid_when_initial_path_returns() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let moved = temp.path().join("moved-runtime");
        super::set_removal_monitor_step_hook_for_test({
            let runtime = runtime.clone();
            let moved = moved.clone();
            move || std::fs::rename(runtime, moved).expect("runtime moves away")
        });
        let mut watcher = watcher_for_runtime(&runtime);
        assert!(watcher.runtime_removed);
        std::fs::rename(&moved, &runtime).expect("runtime returns");

        assert!(!watcher.reload_requested());
        assert!(
            runtime
                .join(super::PID_DIR_NAME)
                .join(std::process::id().to_string())
                .is_file(),
            "registered pid file must remain after recovery"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_keeps_pid_when_pid_directory_is_moved_into_replacement() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let moved_pid_dir = temp.path().join("moved-pids");
        let mut watcher = watcher_for_runtime(&runtime);
        let pid_file = runtime
            .join(super::PID_DIR_NAME)
            .join(std::process::id().to_string());
        let original_inode = std::fs::metadata(&pid_file)
            .expect("registered pid file stats")
            .ino();
        let writer_ran = std::rc::Rc::new(std::cell::Cell::new(false));
        std::fs::rename(runtime.join(super::PID_DIR_NAME), &moved_pid_dir)
            .expect("pid directory moves aside");
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::create_dir(&runtime).expect("replacement runtime creates");
        std::fs::rename(&moved_pid_dir, runtime.join(super::PID_DIR_NAME))
            .expect("pid directory moves into replacement");
        super::set_private_file_step_hook_for_test({
            let writer_ran = std::rc::Rc::clone(&writer_ran);
            move || writer_ran.set(true)
        });
        watcher.next_removed_check = std::time::Instant::now();

        let reload_requested = watcher.reload_requested();
        super::clear_private_file_step_hook_for_test();
        assert!(!reload_requested);
        assert!(!watcher.runtime_removed, "recovery must commit");
        assert!(
            !writer_ran.get(),
            "recovery must reuse the published pid file"
        );
        assert!(
            pid_file.is_file(),
            "registered pid file must remain after recovery"
        );
        assert_eq!(
            std::fs::metadata(&pid_file)
                .expect("registered pid file stats after recovery")
                .ino(),
            original_inode,
            "recovery must keep the same pid file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_waits_while_the_pid_directory_identity_cannot_be_read() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let moved_pid_dir = temp.path().join("moved-pids");
        let mut watcher = watcher_for_runtime(&runtime);
        let pid_file = runtime
            .join(super::PID_DIR_NAME)
            .join(std::process::id().to_string());
        let inode = || {
            std::fs::metadata(&pid_file)
                .expect("registered pid file stats")
                .ino()
        };
        let original_inode = inode();
        let writer_ran = std::rc::Rc::new(std::cell::Cell::new(false));
        std::fs::rename(runtime.join(super::PID_DIR_NAME), &moved_pid_dir)
            .expect("pid directory moves aside");
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::create_dir(&runtime).expect("replacement runtime creates");
        std::fs::rename(&moved_pid_dir, runtime.join(super::PID_DIR_NAME))
            .expect("pid directory moves into replacement");
        super::set_private_file_step_hook_for_test({
            let writer_ran = std::rc::Rc::clone(&writer_ran);
            move || writer_ran.set(true)
        });
        super::set_directory_identity_unreadable_for_test(true);
        watcher.next_removed_check = std::time::Instant::now();

        let reload_requested = watcher.reload_requested();
        super::set_directory_identity_unreadable_for_test(false);
        super::clear_private_file_step_hook_for_test();
        assert!(!reload_requested);
        assert!(
            watcher.runtime_removed,
            "recovery must not commit while the identity cannot be read"
        );
        assert!(
            !writer_ran.get(),
            "the published pid file must not be replaced"
        );
        assert_eq!(inode(), original_inode, "the pid file must be untouched");

        watcher.next_reopen_attempt = std::time::Instant::now();
        assert!(!watcher.reload_requested());
        assert!(!watcher.runtime_removed, "retry must commit");
        assert_eq!(inode(), original_inode, "retry must keep the same pid file");
    }

    #[cfg(unix)]
    #[test]
    fn failed_recovery_removes_a_new_pid_file_before_retry() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let mut watcher = watcher_for_runtime(&runtime);
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in replacement runtime");
        let pid_file = runtime
            .join(super::PID_DIR_NAME)
            .join(std::process::id().to_string());
        super::fail_next_private_file_after_create_for_test();
        watcher.next_removed_check = std::time::Instant::now();

        assert!(!watcher.reload_requested());
        assert!(watcher.runtime_removed);
        assert!(
            !pid_file.exists(),
            "failed recovery must remove the pid file it created"
        );

        watcher.next_reopen_attempt = std::time::Instant::now();
        assert!(watcher.reload_requested());
        assert!(!watcher.runtime_removed, "retry must commit");
        assert!(pid_file.is_file(), "retry must publish the pid file");
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_keeps_published_pid_when_recovery_candidate_is_unstable() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let moved_pid_dir = temp.path().join("moved-pids");
        let moved_runtime = temp.path().join("moved-runtime");
        let mut watcher = watcher_for_runtime(&runtime);
        std::fs::rename(runtime.join(super::PID_DIR_NAME), &moved_pid_dir)
            .expect("pid directory moves aside");
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::create_dir(&runtime).expect("replacement runtime creates");
        std::fs::rename(&moved_pid_dir, runtime.join(super::PID_DIR_NAME))
            .expect("pid directory moves into replacement");
        super::set_removal_monitor_step_hook_for_test({
            let runtime = runtime.clone();
            let moved_runtime = moved_runtime.clone();
            move || std::fs::rename(runtime, moved_runtime).expect("replacement moves aside")
        });
        watcher.next_removed_check = std::time::Instant::now();

        assert!(!watcher.reload_requested());
        assert!(watcher.runtime_removed);
        assert!(
            moved_runtime
                .join(super::PID_DIR_NAME)
                .join(std::process::id().to_string())
                .is_file(),
            "published pid file must survive an unstable candidate"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_retries_after_a_deleted_runtime_dir_is_temporarily_unusable() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let pid = std::process::id();
        let mut watcher = watcher_for_runtime(&runtime);
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        std::fs::write(&runtime, "temporarily unavailable\n")
            .expect("temporary runtime file writes");

        assert!(!watcher.reload_requested());

        std::fs::remove_file(&runtime).expect("temporary runtime file removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in recreated directory");
        watcher.next_reopen_attempt = std::time::Instant::now();

        assert!(watcher.reload_requested());
        assert!(
            runtime
                .join(super::PID_DIR_NAME)
                .join(pid.to_string())
                .is_file()
        );
    }

    #[cfg(unix)]
    #[test]
    fn reload_watcher_commits_recovery_only_with_a_new_removal_monitor() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let mut watcher = watcher_for_runtime(&runtime);
        let original_inode = watcher
            .registration
            .runtime_dir
            .file
            .metadata()
            .expect("runtime metadata reads")
            .ino();
        std::fs::remove_dir_all(&runtime).expect("runtime directory removes");
        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect("reload marker writes in recreated directory");
        super::fail_next_removal_monitor_for_test();

        assert!(!watcher.reload_requested());
        assert_eq!(
            watcher
                .registration
                .runtime_dir
                .file
                .metadata()
                .expect("held runtime metadata reads")
                .ino(),
            original_inode
        );

        watcher.next_reopen_attempt = std::time::Instant::now();
        assert!(watcher.reload_requested());
    }

    #[cfg(unix)]
    #[test]
    fn pid_registration_preserves_legacy_shared_pid_file_for_older_binaries() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let runtime_dir = open_default_runtime(&runtime);
        super::write_private_file_at(&runtime_dir, c"pids", &runtime.join("pids"), b"999\n")
            .expect("legacy pids file writes");

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");

        assert!(runtime.join("pids").is_file());
        assert_eq!(
            std::fs::read_to_string(runtime.join("pids")).expect("legacy pids file reads"),
            "999\n"
        );
        assert!(runtime.join(super::PID_DIR_NAME).is_dir());
        assert_eq!(
            pid_file.path(),
            runtime.join(super::PID_DIR_NAME).join("123")
        );
        assert!(pid_file.path().is_file());
    }

    #[cfg(unix)]
    #[test]
    fn legacy_regular_file_named_pid_dir_is_replaced() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        open_default_runtime(&runtime);
        std::fs::write(runtime.join(super::PID_DIR_NAME), "123\n").expect("legacy pid file writes");

        let (_, pid_file) = super::register_pid_file(&runtime, super::DirOrigin::Default, 456)
            .expect("pid file registers");

        assert!(runtime.join(super::PID_DIR_NAME).is_dir());
        assert!(pid_file.path().is_file());
    }

    #[cfg(unix)]
    #[test]
    fn existing_pid_dir_is_tightened() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        open_default_runtime(&runtime);
        let pid_dir = runtime.join(super::PID_DIR_NAME);
        std::fs::create_dir(&pid_dir).expect("pid directory creates");
        std::fs::set_permissions(&pid_dir, std::fs::Permissions::from_mode(0o755))
            .expect("pid directory mode sets");

        super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("pid file registers");

        assert_eq!(mode(&pid_dir), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn searchable_pid_dir_is_repaired_before_reading() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        open_default_runtime(&runtime);
        let pid_dir = runtime.join(super::PID_DIR_NAME);
        std::fs::create_dir(&pid_dir).expect("pid directory creates");
        std::fs::set_permissions(&pid_dir, std::fs::Permissions::from_mode(0o300))
            .expect("pid directory mode sets");

        super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
            .expect("searchable pid directory repairs");

        assert_eq!(mode(&pid_dir), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn reload_marker_must_be_a_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        open_default_runtime(&runtime);
        std::fs::create_dir(runtime.join("reload")).expect("reload directory creates");

        super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |_| true)
            .expect_err("a reload directory is refused");

        assert!(runtime.join("reload").is_dir());
        assert!(!runtime.join(super::PID_DIR_NAME).exists());
    }

    #[cfg(unix)]
    #[test]
    fn registration_drop_uses_pid_dir_descriptor() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        let (runtime_dir, pid_file) =
            super::register_pid_file(&runtime, super::DirOrigin::Default, 123)
                .expect("pid file registers");
        let registered_at = std::fs::metadata(pid_file.path())
            .expect("pid file stats")
            .modified()
            .expect("pid file has a time");
        let registration = super::RuntimeRegistration {
            dir: runtime.clone(),
            origin: super::DirOrigin::Default,
            runtime_dir,
            pid_file,
            registered_at,
        };
        let original = temp.path().join("original-pids");
        std::fs::rename(runtime.join(super::PID_DIR_NAME), &original)
            .expect("pid directory moves aside");
        let victim = temp.path().join("victim");
        std::fs::create_dir(&victim).expect("victim directory creates");
        std::fs::write(victim.join("123"), "keep\n").expect("victim file writes");
        symlink(&victim, runtime.join(super::PID_DIR_NAME)).expect("replacement symlink creates");

        drop(registration);

        assert!(!original.join("123").exists());
        assert_eq!(
            std::fs::read_to_string(victim.join("123")).expect("victim file reads"),
            "keep\n"
        );
    }

    #[test]
    fn request_reload_prunes_dead_pid_files_without_rewriting_live_entries() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let runtime = temp.path().join("runtime");
        super::register_pid_file(&runtime, super::DirOrigin::Default, 101)
            .expect("live pid registers");
        super::register_pid_file(&runtime, super::DirOrigin::Default, 202)
            .expect("dead pid registers");

        let count =
            super::request_reload_in_dir(&runtime, super::DirOrigin::Default, |pid| pid == 101)
                .expect("reload marker writes and pids prune");

        assert_eq!(count, 1);
        assert!(runtime.join(super::PID_DIR_NAME).join("101").exists());
        assert!(!runtime.join(super::PID_DIR_NAME).join("202").exists());
    }

    #[test]
    fn process_liveness_treats_permission_denied_as_alive() {
        assert!(super::process_is_alive_from_kill_result(
            -1,
            Some(nix::libc::EPERM)
        ));
        assert!(!super::process_is_alive_from_kill_result(
            -1,
            Some(nix::libc::ESRCH)
        ));
    }
}
