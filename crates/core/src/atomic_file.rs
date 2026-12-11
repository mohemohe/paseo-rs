use std::env;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomicPlatform {
    Windows,
    Macos,
    Linux,
    Other,
}

impl AtomicPlatform {
    pub fn current() -> Self {
        match env::consts::OS {
            "windows" => Self::Windows,
            "macos" => Self::Macos,
            "linux" => Self::Linux,
            _ => Self::Other,
        }
    }
}

/// Runtime operations used by the generic atomic writer. Tests can inject
/// rename failures and a deterministic clock/sleeper without touching clocks or
/// depending on operating-system timing.
pub trait AtomicFileOperations {
    fn platform(&self) -> AtomicPlatform;
    fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()>;
    /// Publish `source` at `destination` without replacing an existing
    /// destination.
    /// Implementations may move or hard-link `source`; the caller removes any
    /// remaining source path after success.
    fn rename_no_replace(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
        system_rename_no_replace(source, destination)
    }
    fn now_ms(&mut self) -> u64;
    fn sleep_ms(&mut self, milliseconds: u64);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AtomicPublication {
    Replace,
    NoReplace,
}

pub struct SystemAtomicFileOperations {
    started: Instant,
}

impl SystemAtomicFileOperations {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl Default for SystemAtomicFileOperations {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomicFileOperations for SystemAtomicFileOperations {
    fn platform(&self) -> AtomicPlatform {
        AtomicPlatform::current()
    }

    fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
        fs::rename(source, destination)
    }

    fn now_ms(&mut self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn sleep_ms(&mut self, milliseconds: u64) {
        thread::sleep(Duration::from_millis(milliseconds));
    }
}

/// Write bytes through a sibling temporary file and replace `file_path` with a
/// rename. Windows EPERM/EACCES/EBUSY-style replacement failures are retried
/// for one second with 10ms exponential backoff capped at 100ms, as upstream.
///
/// This writer does not impose private permissions; use the private-file module
/// for daemon state that requires 0700/0600 handling.
pub fn write_file_atomic(file_path: &Path, data: impl AsRef<[u8]>) -> io::Result<()> {
    let mut operations = SystemAtomicFileOperations::new();
    write_file_atomic_with(file_path, data, &mut operations)
}

pub fn write_file_atomic_with(
    file_path: &Path,
    data: impl AsRef<[u8]>,
    operations: &mut dyn AtomicFileOperations,
) -> io::Result<()> {
    write_file_atomic_with_publication_check(file_path, data, operations, |_| {
        Ok(AtomicPublication::Replace)
    })
}

/// Write a complete sibling temporary file first, then run `check` at the
/// latest supported point before publication. The first check selects the
/// publication operation and, for replacement publication, is also the check
/// before the first rename attempt. After a retryable Windows replacement
/// failure and its backoff, `check` runs again before the next rename attempt;
/// it does not run after a successful rename. If a retry check changes the
/// selected publication operation, publication aborts rather than replacing
/// the destination. `NoReplace` publication uses a
/// no-replace rename where the operating system provides one and otherwise
/// uses hard-link creation, which also fails rather than replacing an existing
/// destination. Any remaining temporary link is best-effort removed after
/// publication.
pub(crate) fn write_file_atomic_with_publication_check(
    file_path: &Path,
    data: impl AsRef<[u8]>,
    operations: &mut dyn AtomicFileOperations,
    mut check: impl FnMut(&Path) -> io::Result<AtomicPublication>,
) -> io::Result<()> {
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = temporary_path(file_path);
    let result = (|| {
        fs::File::create(&temporary)?.write_all(data.as_ref())?;
        let publication = check(&temporary)?;
        publish_file(&temporary, file_path, operations, publication, &mut check)
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

fn temporary_path(file_path: &Path) -> PathBuf {
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    let basename = file_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);
    parent.join(format!(
        ".{}.{}.{}.{}.tmp",
        basename,
        std::process::id(),
        epoch_ms,
        Uuid::new_v4()
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn renameat_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    match rustix::fs::renameat_with(
        rustix::fs::CWD,
        source,
        rustix::fs::CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(()),
        Err(error) => Err(io::Error::from(error)),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn renameat_no_replace(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "no-replace rename is not supported on this platform",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn renameat_no_replace_is_unsupported(error: &io::Error) -> bool {
    error.kind() == ErrorKind::Unsupported
        || is_errno(error, rustix::io::Errno::NOSYS)
        || is_errno(error, rustix::io::Errno::NOTSUP)
        || is_errno(error, rustix::io::Errno::OPNOTSUPP)
        || is_errno(error, rustix::io::Errno::INVAL)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn renameat_no_replace_is_unsupported(error: &io::Error) -> bool {
    error.kind() == ErrorKind::Unsupported
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_errno(error: &io::Error, expected: rustix::io::Errno) -> bool {
    rustix::io::Errno::from_io_error(error) == Some(expected)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn system_rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    match renameat_no_replace(source, destination) {
        Err(error) if is_errno(&error, rustix::io::Errno::NOSYS) => {
            fs::hard_link(source, destination)
        }
        result => result,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn system_rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(source, destination)
}

fn publish_file<C>(
    source: &Path,
    destination: &Path,
    operations: &mut dyn AtomicFileOperations,
    publication: AtomicPublication,
    check: &mut C,
) -> io::Result<()>
where
    C: FnMut(&Path) -> io::Result<AtomicPublication>,
{
    match publication {
        AtomicPublication::Replace => replace_file(source, destination, operations, check),
        AtomicPublication::NoReplace => {
            operations.rename_no_replace(source, destination)?;
            let _ = fs::remove_file(source);
            Ok(())
        }
    }
}

fn replace_file<C>(
    source: &Path,
    destination: &Path,
    operations: &mut dyn AtomicFileOperations,
    check: &mut C,
) -> io::Result<()>
where
    C: FnMut(&Path) -> io::Result<AtomicPublication>,
{
    let deadline = operations.now_ms().saturating_add(1_000);
    let mut delay = 10_u64;
    loop {
        match operations.rename(source, destination) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if !is_retriable_windows_replace_failure(operations.platform(), &error) {
                    return Err(error);
                }
                let now = operations.now_ms();
                let remaining = deadline.saturating_sub(now);
                if remaining == 0 {
                    return Err(error);
                }
                operations.sleep_ms(delay.min(remaining));
                if operations.now_ms() >= deadline {
                    return Err(error);
                }
                delay = delay.saturating_mul(2).min(100);
                revalidate_replacement_retry(source, check)?;
                if operations.now_ms() >= deadline {
                    return Err(error);
                }
            }
        }
    }
}

fn revalidate_replacement_retry<C>(source: &Path, check: &mut C) -> io::Result<()>
where
    C: FnMut(&Path) -> io::Result<AtomicPublication>,
{
    match check(source)? {
        AtomicPublication::Replace => Ok(()),
        AtomicPublication::NoReplace => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "publication check changed from replace to no-replace before a replacement retry",
        )),
    }
}

fn is_retriable_windows_replace_failure(platform: AtomicPlatform, error: &io::Error) -> bool {
    platform == AtomicPlatform::Windows
        && matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ResourceBusy
        )
}

/// Serialize JSON with two-space indentation and atomically write it.
///
/// Unlike `config.json` persistence, this generic helper does **not** append a
/// trailing newline; it matches upstream `JSON.stringify(value, null, 2)`.
pub fn write_json_file_atomic<T>(file_path: &Path, value: &T) -> io::Result<()>
where
    T: Serialize + ?Sized,
{
    let mut operations = SystemAtomicFileOperations::new();
    write_json_file_atomic_with(file_path, value, &mut operations)
}

pub fn write_json_file_atomic_with<T>(
    file_path: &Path,
    value: &T,
    operations: &mut dyn AtomicFileOperations,
) -> io::Result<()>
where
    T: Serialize + ?Sized,
{
    let data = serde_json::to_string_pretty(value)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    write_file_atomic_with(file_path, data, operations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use serde_json::json;

    struct FakeOperations {
        platform: AtomicPlatform,
        now: u64,
        waits: Vec<u64>,
        attempts: Vec<u64>,
        remaining_failures: usize,
        failure_kind: ErrorKind,
    }

    impl FakeOperations {
        fn new(platform: AtomicPlatform, failure_kind: ErrorKind, failures: usize) -> Self {
            Self {
                platform,
                now: 0,
                waits: Vec::new(),
                attempts: Vec::new(),
                remaining_failures: failures,
                failure_kind,
            }
        }
    }

    impl AtomicFileOperations for FakeOperations {
        fn platform(&self) -> AtomicPlatform {
            self.platform
        }

        fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
            self.attempts.push(self.now);
            if self.remaining_failures > 0 {
                self.remaining_failures -= 1;
                return Err(io::Error::new(self.failure_kind, "destination held open"));
            }
            fs::rename(source, destination)
        }

        fn now_ms(&mut self) -> u64 {
            self.now
        }

        fn sleep_ms(&mut self, milliseconds: u64) {
            self.waits.push(milliseconds);
            self.now += milliseconds;
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn no_replace_rename_unsupported_errors_cover_platform_errno_values() {
        for errno in [
            rustix::io::Errno::NOSYS,
            rustix::io::Errno::NOTSUP,
            rustix::io::Errno::OPNOTSUPP,
            rustix::io::Errno::INVAL,
        ] {
            assert!(renameat_no_replace_is_unsupported(&io::Error::from(errno)));
        }
        assert!(!renameat_no_replace_is_unsupported(&io::Error::from(
            rustix::io::Errno::PERM
        )));
    }

    #[test]
    fn windows_replace_failures_use_exact_upstream_backoff_and_preserve_old_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("receipt.json");
        fs::write(&file, "{\n  \"state\": \"pending\"\n}").expect("seed receipt");
        let mut operations = FakeOperations::new(
            AtomicPlatform::Windows,
            ErrorKind::PermissionDenied,
            usize::MAX,
        );
        let value = json!({"state":"completed"});
        let error = write_json_file_atomic_with(&file, &value, &mut operations)
            .expect_err("persistent replacement failure must surface");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(operations.now, 1_000);
        assert_eq!(&operations.waits[..5], &[10, 20, 40, 80, 100]);
        assert_eq!(operations.waits.iter().max(), Some(&100));
        assert!(operations.attempts.iter().all(|attempt| *attempt < 1_000));
        assert_eq!(
            fs::read_to_string(&file).expect("old receipt"),
            "{\n  \"state\": \"pending\"\n}"
        );
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("receipt.json")]
        );
    }

    #[test]
    fn transient_windows_failure_commits_new_bytes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("receipt.json");
        fs::write(&file, "pending").expect("seed receipt");
        let mut operations =
            FakeOperations::new(AtomicPlatform::Windows, ErrorKind::ResourceBusy, 3);
        write_file_atomic_with(&file, "completed", &mut operations).expect("transient retries");
        assert_eq!(
            fs::read_to_string(&file).expect("replaced receipt"),
            "completed"
        );
        assert_eq!(operations.attempts.len(), 4);
        assert!(operations.now > 0);
    }

    #[test]
    fn replacement_check_runs_after_backoff_before_each_retry() {
        use std::cell::RefCell;
        use std::rc::Rc;

        struct EventOperations {
            events: Rc<RefCell<Vec<&'static str>>>,
            remaining_failures: usize,
            now: u64,
        }

        impl AtomicFileOperations for EventOperations {
            fn platform(&self) -> AtomicPlatform {
                AtomicPlatform::Windows
            }

            fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
                self.events.borrow_mut().push("rename");
                if self.remaining_failures > 0 {
                    self.remaining_failures -= 1;
                    return Err(io::Error::new(ErrorKind::ResourceBusy, "destination busy"));
                }
                fs::rename(source, destination)
            }

            fn now_ms(&mut self) -> u64 {
                self.now
            }

            fn sleep_ms(&mut self, milliseconds: u64) {
                self.events.borrow_mut().push("sleep");
                self.now += milliseconds;
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("receipt.json");
        fs::write(&file, "pending").expect("seed receipt");
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut operations = EventOperations {
            events: Rc::clone(&events),
            remaining_failures: 2,
            now: 0,
        };
        let check_events = Rc::clone(&events);
        write_file_atomic_with_publication_check(&file, "completed", &mut operations, move |_| {
            check_events.borrow_mut().push("check");
            Ok(AtomicPublication::Replace)
        })
        .expect("transient retries");

        assert_eq!(
            events.borrow().as_slice(),
            &[
                "check", "rename", "sleep", "check", "rename", "sleep", "check", "rename",
            ][..]
        );
        assert_eq!(
            fs::read_to_string(&file).expect("replaced receipt"),
            "completed"
        );
    }

    #[test]
    fn validation_that_consumes_retry_budget_prevents_retry_rename_and_cleans_temp() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        struct ValidationClockOperations {
            clock: Rc<Cell<u64>>,
            events: Rc<RefCell<Vec<&'static str>>>,
            remaining_failures: usize,
        }

        impl AtomicFileOperations for ValidationClockOperations {
            fn platform(&self) -> AtomicPlatform {
                AtomicPlatform::Windows
            }

            fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
                self.events.borrow_mut().push("rename");
                if self.remaining_failures > 0 {
                    self.remaining_failures -= 1;
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "destination held open",
                    ));
                }
                fs::rename(source, destination)
            }

            fn now_ms(&mut self) -> u64 {
                self.clock.get()
            }

            fn sleep_ms(&mut self, milliseconds: u64) {
                self.events.borrow_mut().push("sleep");
                self.clock.set(self.clock.get() + milliseconds);
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("state");
        fs::write(&file, "old").expect("seed");
        let clock = Rc::new(Cell::new(0));
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut operations = ValidationClockOperations {
            clock: Rc::clone(&clock),
            events: Rc::clone(&events),
            remaining_failures: 1,
        };
        let check_clock = Rc::clone(&clock);
        let check_events = Rc::clone(&events);
        let mut checks = 0;
        let error =
            write_file_atomic_with_publication_check(&file, "new", &mut operations, move |_| {
                check_events.borrow_mut().push("check");
                checks += 1;
                if checks == 2 {
                    check_clock.set(check_clock.get() + 1_000);
                }
                Ok(AtomicPublication::Replace)
            })
            .expect_err("validation consumed the retry deadline");

        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(clock.get(), 1_010);
        assert_eq!(
            events.borrow().as_slice(),
            &["check", "rename", "sleep", "check"][..]
        );
        assert_eq!(operations.remaining_failures, 0);
        assert_eq!(fs::read_to_string(&file).expect("preserved bytes"), "old");
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("state")]
        );
    }

    #[test]
    fn nonwindows_and_nonretriable_windows_errors_have_one_attempt() {
        for (platform, kind) in [
            (AtomicPlatform::Linux, ErrorKind::PermissionDenied),
            (AtomicPlatform::Macos, ErrorKind::PermissionDenied),
            (AtomicPlatform::Linux, ErrorKind::ResourceBusy),
            (AtomicPlatform::Windows, ErrorKind::NotFound),
            (AtomicPlatform::Windows, ErrorKind::OutOfMemory),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let file = temp.path().join("state");
            fs::write(&file, "old").expect("seed");
            let mut operations = FakeOperations::new(platform, kind, usize::MAX);
            assert!(write_file_atomic_with(&file, "new", &mut operations).is_err());
            assert_eq!(operations.attempts.len(), 1);
            assert!(operations.waits.is_empty());
            assert_eq!(fs::read_to_string(&file).expect("preserved"), "old");
        }
    }

    #[test]
    fn rename_that_consumes_retry_budget_is_not_retried() {
        struct SlowOperations {
            now: u64,
            waits: Vec<u64>,
        }
        impl AtomicFileOperations for SlowOperations {
            fn platform(&self) -> AtomicPlatform {
                AtomicPlatform::Windows
            }
            fn rename(&mut self, _source: &Path, _destination: &Path) -> io::Result<()> {
                self.now += 1_000;
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "slow rename failed",
                ))
            }
            fn now_ms(&mut self) -> u64 {
                self.now
            }
            fn sleep_ms(&mut self, milliseconds: u64) {
                self.waits.push(milliseconds);
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("state");
        let mut operations = SlowOperations {
            now: 0,
            waits: Vec::new(),
        };
        assert!(write_file_atomic_with(&file, "new", &mut operations).is_err());
        assert!(operations.waits.is_empty());
    }

    #[test]
    fn generic_json_atomic_write_has_no_trailing_newline() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("nested").join("receipt.json");
        write_json_file_atomic(&file, &json!({"state":"completed"})).expect("json write");
        assert_eq!(
            fs::read_to_string(&file).expect("json bytes"),
            "{\n  \"state\": \"completed\"\n}"
        );
    }

    #[test]
    fn publication_check_observes_complete_temp_before_publish() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("state");
        fs::write(&file, "old").expect("seed");
        let destination = file.clone();
        let mut operations = SystemAtomicFileOperations::new();
        write_file_atomic_with_publication_check(&file, "new", &mut operations, move |temporary| {
            assert_eq!(fs::read_to_string(temporary).expect("temp bytes"), "new");
            assert_eq!(
                fs::read_to_string(&destination).expect("destination before publish"),
                "old"
            );
            Ok(AtomicPublication::Replace)
        })
        .expect("publication");
        assert_eq!(fs::read_to_string(&file).expect("published bytes"), "new");
    }

    #[test]
    fn no_replace_publication_creates_absent_destination_and_cleans_temp() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("state");
        let mut operations = SystemAtomicFileOperations::new();
        write_file_atomic_with_publication_check(&file, "new", &mut operations, |_| {
            Ok(AtomicPublication::NoReplace)
        })
        .expect("no-replace publication");
        assert_eq!(fs::read_to_string(&file).expect("published bytes"), "new");
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("state")]
        );
    }

    #[test]
    fn no_replace_publication_preserves_existing_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("state");
        fs::write(&file, "external").expect("seed external state");
        let mut operations = SystemAtomicFileOperations::new();
        let error = write_file_atomic_with_publication_check(&file, "new", &mut operations, |_| {
            Ok(AtomicPublication::NoReplace)
        })
        .expect_err("existing destination must not be replaced");
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&file).expect("preserved bytes"),
            "external"
        );
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("state")]
        );
    }
}
