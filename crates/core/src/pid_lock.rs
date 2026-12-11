use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::private_files::ensure_private_directory;

pub const PID_LOCK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub const PID_LOCK_READ_RETRY_ATTEMPTS: usize = 10;
pub const PID_LOCK_READ_RETRY_DELAY: Duration = Duration::from_millis(50);
const BOOT_INSTANT_TOLERANCE_MS: i64 = 5_000;

#[derive(Clone, Debug, PartialEq)]
pub struct PidLockInfo {
    pub pid: u64,
    pub started_at: String,
    pub hostname: String,
    pub uid: f64,
    /// `None` represents JSON null. The field itself is required by the schema.
    pub listen: Option<String>,
    /// Outer `None` means absent; `Some(None)` means explicit JSON null.
    pub server_id: Option<Option<String>>,
    pub desktop_managed: Option<bool>,
    /// The schema permits only the literal true.
    pub heartbeat: Option<bool>,
    pub boot_id: Option<String>,
}

impl PidLockInfo {
    pub fn compact_json(&self) -> String {
        serde_json::to_string(self).expect("pid lock schema is always JSON serializable")
    }
}

struct JavaScriptNumber(f64);

impl Serialize for JavaScriptNumber {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = self.0;
        if value.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(&value) {
            serializer.serialize_u64(value as u64)
        } else if value.fract() == 0.0 && (-9_007_199_254_740_992.0..0.0).contains(&value) {
            serializer.serialize_i64(value as i64)
        } else {
            serializer.serialize_f64(value)
        }
    }
}

impl Serialize for PidLockInfo {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut len = 5;
        if self.server_id.is_some() {
            len += 1;
        }
        if self.desktop_managed.is_some() {
            len += 1;
        }
        if self.heartbeat.is_some() {
            len += 1;
        }
        if self.boot_id.is_some() {
            len += 1;
        }
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("pid", &self.pid)?;
        map.serialize_entry("startedAt", &self.started_at)?;
        map.serialize_entry("hostname", &self.hostname)?;
        map.serialize_entry("uid", &JavaScriptNumber(self.uid))?;
        map.serialize_entry("listen", &self.listen)?;
        if let Some(heartbeat) = &self.heartbeat {
            map.serialize_entry("heartbeat", heartbeat)?;
        }
        if let Some(boot_id) = &self.boot_id {
            map.serialize_entry("bootId", boot_id)?;
        }
        if let Some(desktop_managed) = &self.desktop_managed {
            map.serialize_entry("desktopManaged", desktop_managed)?;
        }
        if let Some(server_id) = &self.server_id {
            map.serialize_entry("serverId", server_id)?;
        }
        map.end()
    }
}

pub fn parse_pid_lock_info(raw: &str) -> Option<PidLockInfo> {
    parse_pid_lock_info_result(raw).ok()
}

fn parse_pid_lock_info_result(raw: &str) -> Result<PidLockInfo, String> {
    let value = serde_json::from_str::<Value>(raw).map_err(|error| error.to_string())?;
    parse_pid_lock_value(&value).ok_or_else(|| "Invalid lock shape".to_owned())
}

fn parse_pid_lock_value(value: &Value) -> Option<PidLockInfo> {
    let record = value.as_object()?;
    let pid_value = record.get("pid")?;
    let pid = pid_value
        .as_u64()
        .or_else(|| {
            pid_value.as_f64().and_then(|pid| {
                (pid.fract() == 0.0 && pid >= 0.0 && pid <= u64::MAX as f64).then_some(pid as u64)
            })
        })
        .filter(|pid| *pid > 0)?;
    let started_at = record.get("startedAt")?.as_str()?.to_owned();
    let hostname = record.get("hostname")?.as_str()?.to_owned();
    let uid = record.get("uid")?.as_f64()?;
    let listen = match record.get("listen") {
        Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        _ => return None,
    };
    let server_id = match record.get("serverId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(value)) => Some(Some(value.clone())),
        _ => return None,
    };
    let desktop_managed = match record.get("desktopManaged") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        _ => return None,
    };
    let heartbeat = match record.get("heartbeat") {
        None => None,
        Some(Value::Bool(true)) => Some(true),
        _ => return None,
    };
    let boot_id = match record.get("bootId") {
        None => None,
        Some(Value::String(value)) => Some(value.clone()),
        _ => return None,
    };
    Some(PidLockInfo {
        pid,
        started_at,
        hostname,
        uid,
        listen,
        server_id,
        desktop_managed,
        heartbeat,
        boot_id,
    })
}

#[derive(Debug)]
pub enum PidLockError {
    Io(io::Error),
    State {
        message: String,
        existing_lock: Option<Box<PidLockInfo>>,
        code: Option<&'static str>,
    },
}

impl PidLockError {
    fn state(message: impl Into<String>, existing_lock: Option<PidLockInfo>) -> Self {
        Self::State {
            message: message.into(),
            existing_lock: existing_lock.map(Box::new),
            code: None,
        }
    }

    fn state_read_failed(message: impl Into<String>) -> Self {
        Self::State {
            message: message.into(),
            existing_lock: None,
            code: Some("DAEMON_STATE_READ_FAILED"),
        }
    }

    pub fn existing_lock(&self) -> Option<&PidLockInfo> {
        match self {
            Self::Io(_) => None,
            Self::State { existing_lock, .. } => existing_lock.as_deref(),
        }
    }

    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Io(_) => None,
            Self::State { code, .. } => *code,
        }
    }
}

impl fmt::Display for PidLockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::State { message, .. } => formatter.write_str(message),
        }
    }
}

impl Error for PidLockError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::State { .. } => None,
        }
    }
}

impl From<io::Error> for PidLockError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Operating-system facts needed by the pid lifecycle. Production uses
/// [`NativePidLockSystem`]; tests provide deterministic implementations and do
/// not signal real unrelated processes.
pub trait PidLockSystem {
    fn current_pid(&self) -> u64;
    fn current_uid(&self) -> f64;
    fn hostname(&self) -> String;
    fn now_unix_ms(&self) -> i64;
    fn uptime_ms(&self) -> u64;
    fn current_boot_id(&self) -> Option<String>;
    fn pid_running(&self, pid: u64) -> bool;
    fn sleep(&self, duration: Duration);
    fn desktop_managed(&self) -> bool;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NativePidLockSystem;

impl PidLockSystem for NativePidLockSystem {
    fn current_pid(&self) -> u64 {
        u64::from(std::process::id())
    }

    fn current_uid(&self) -> f64 {
        native_uid()
    }

    fn hostname(&self) -> String {
        native_hostname()
    }

    fn now_unix_ms(&self) -> i64 {
        system_time_unix_ms(SystemTime::now())
    }

    fn uptime_ms(&self) -> u64 {
        native_uptime_ms()
    }

    fn current_boot_id(&self) -> Option<String> {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    fn pid_running(&self, pid: u64) -> bool {
        native_pid_running(pid)
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }

    fn desktop_managed(&self) -> bool {
        std::env::var("PASEO_DESKTOP_MANAGED").ok().as_deref() == Some("1")
    }
}

#[cfg(unix)]
fn native_uid() -> f64 {
    f64::from(rustix::process::getuid().as_raw())
}

#[cfg(not(unix))]
fn native_uid() -> f64 {
    0.0
}

#[cfg(target_os = "macos")]
fn native_hostname() -> String {
    let computer_name = std::process::Command::new("/usr/sbin/scutil")
        .arg("--get")
        .arg("ComputerName")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    computer_name.unwrap_or_else(unix_hostname)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn native_hostname() -> String {
    unix_hostname()
}

#[cfg(unix)]
fn unix_hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

#[cfg(not(unix))]
fn native_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_owned())
}

#[cfg(target_os = "linux")]
fn native_uptime_ms() -> u64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|contents| {
            contents
                .split_whitespace()
                .next()
                .and_then(|seconds| seconds.parse::<f64>().ok())
        })
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| (seconds * 1_000.0) as u64)
        // If the uptime source itself fails, do not classify every existing
        // lock as pre-boot; fall back to process liveness alone.
        .unwrap_or(u64::MAX)
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn native_uptime_ms() -> u64 {
    let output = ["/usr/sbin/sysctl", "/sbin/sysctl"]
        .iter()
        .find_map(|program| {
            std::process::Command::new(program)
                .arg("-n")
                .arg("kern.boottime")
                .output()
                .ok()
                .filter(|output| output.status.success())
        })
        .and_then(|output| String::from_utf8(output.stdout).ok());
    let Some(boot_seconds) = output.and_then(|output| parse_sysctl_boot_seconds(&output)) else {
        return u64::MAX;
    };
    let now_seconds = system_time_unix_ms(SystemTime::now()).max(0) as u64 / 1_000;
    now_seconds
        .saturating_sub(boot_seconds)
        .saturating_mul(1_000)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
)))]
fn native_uptime_ms() -> u64 {
    0
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn parse_sysctl_boot_seconds(output: &str) -> Option<u64> {
    if let Some(marker) = output.find("sec = ") {
        let start = marker + "sec = ".len();
        let digits: String = output[start..]
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        return digits.parse().ok();
    }
    output
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
}

#[cfg(unix)]
fn native_pid_running(pid: u64) -> bool {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = rustix::process::Pid::from_raw(raw_pid) else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(rustix::io::Errno::PERM) => true,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn native_pid_running(_pid: u64) -> bool {
    false
}

pub fn is_same_pid_lock(left: &PidLockInfo, right: &PidLockInfo) -> bool {
    left.pid == right.pid && left.started_at == right.started_at
}

pub fn written_during_this_boot(lock: &PidLockInfo, system: &dyn PidLockSystem) -> bool {
    if let (Some(recorded), Some(current)) = (&lock.boot_id, system.current_boot_id()) {
        return recorded == &current;
    }
    !precedes_this_boot(&lock.started_at, system)
}

fn precedes_this_boot(started_at: &str, system: &dyn PidLockSystem) -> bool {
    let Some(stamped) = parse_rfc3339_unix_ms(started_at) else {
        return false;
    };
    let boot_instant = system
        .now_unix_ms()
        .saturating_sub(system.uptime_ms().min(i64::MAX as u64) as i64);
    stamped < boot_instant.saturating_sub(BOOT_INSTANT_TOLERANCE_MS)
}

pub fn is_pid_lock_owner_running(lock: &PidLockInfo, system: &dyn PidLockSystem) -> bool {
    written_during_this_boot(lock, system) && system.pid_running(lock.pid)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcquirePidLockOutcome {
    Acquired,
    ReusedExisting,
}

pub fn acquire_pid_lock(
    paseo_home: impl AsRef<Path>,
    listen: Option<&str>,
    owner_pid: Option<u64>,
) -> Result<AcquirePidLockOutcome, PidLockError> {
    acquire_pid_lock_with(paseo_home, listen, owner_pid, &NativePidLockSystem)
}

pub fn acquire_pid_lock_with(
    paseo_home: impl AsRef<Path>,
    listen: Option<&str>,
    owner_pid: Option<u64>,
    system: &dyn PidLockSystem,
) -> Result<AcquirePidLockOutcome, PidLockError> {
    acquire_pid_lock_with_remove_file(paseo_home, listen, owner_pid, system, |path| {
        fs::remove_file(path)
    })
}

fn acquire_pid_lock_with_remove_file(
    paseo_home: impl AsRef<Path>,
    listen: Option<&str>,
    owner_pid: Option<u64>,
    system: &dyn PidLockSystem,
    remove_file: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<AcquirePidLockOutcome, PidLockError> {
    let pid_path = pid_file_path(paseo_home.as_ref());
    ensure_private_directory(paseo_home.as_ref())?;
    let owner_pid = resolve_owner_pid(owner_pid, system);

    if let Some(existing_lock) = read_pid_lock(&pid_path, system)? {
        if clear_existing_pid_lock(&pid_path, &existing_lock, owner_pid, system)?
            == ClearExistingOutcome::AlreadyOwned
        {
            return Ok(AcquirePidLockOutcome::ReusedExisting);
        }
    } else {
        remove_empty_pid_lock(&pid_path, remove_file)?;
    }

    let lock_info = PidLockInfo {
        pid: owner_pid,
        started_at: format_unix_ms_iso8601(system.now_unix_ms()),
        hostname: system.hostname(),
        uid: system.current_uid(),
        listen: listen.map(str::to_owned),
        server_id: None,
        desktop_managed: system.desktop_managed().then_some(true),
        heartbeat: Some(true),
        boot_id: system.current_boot_id(),
    };
    write_new_pid_lock(&pid_path, &lock_info, system)?;
    Ok(AcquirePidLockOutcome::Acquired)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClearExistingOutcome {
    AlreadyOwned,
    Cleared,
}

fn clear_existing_pid_lock(
    pid_path: &Path,
    existing_lock: &PidLockInfo,
    lock_owner_pid: u64,
    system: &dyn PidLockSystem,
) -> Result<ClearExistingOutcome, PidLockError> {
    let lock_owner_running = is_pid_lock_owner_running(existing_lock, system);
    if existing_lock.pid == lock_owner_pid && lock_owner_running {
        touch_pid_lock_file(pid_path, system)?;
        return Ok(ClearExistingOutcome::AlreadyOwned);
    }
    if lock_owner_running {
        return Err(PidLockError::state(
            format!(
                "Another Paseo daemon is already running (PID {}, started {})",
                existing_lock.pid, existing_lock.started_at
            ),
            Some(existing_lock.clone()),
        ));
    }

    let confirmed_lock = read_pid_lock(pid_path, system)?;
    if confirmed_lock.as_ref().is_none_or(|confirmed| {
        !is_same_pid_lock(existing_lock, confirmed) || is_pid_lock_owner_running(confirmed, system)
    }) {
        return Err(PidLockError::state(
            "PID lock changed while checking whether it was abandoned",
            None,
        ));
    }

    let _ = fs::remove_file(pid_path);
    Ok(ClearExistingOutcome::Cleared)
}

fn remove_empty_pid_lock(
    pid_path: &Path,
    remove_file: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), PidLockError> {
    let result = fs::metadata(pid_path).and_then(|metadata| {
        if metadata.len() == 0 {
            remove_file(pid_path)
        } else {
            Ok(())
        }
    });
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_new_pid_lock(
    pid_path: &Path,
    lock_info: &PidLockInfo,
    system: &dyn PidLockSystem,
) -> Result<(), PidLockError> {
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(pid_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let race_lock = read_pid_lock(pid_path, system)?;
            if let Some(race_lock) = race_lock {
                return Err(PidLockError::state(
                    format!(
                        "Another Paseo daemon is already running (PID {})",
                        race_lock.pid
                    ),
                    Some(race_lock),
                ));
            }
            return Err(PidLockError::state(
                "Failed to acquire PID lock due to race condition",
                None,
            ));
        }
        Err(error) => return Err(error.into()),
    };
    file.write_all(lock_info.compact_json().as_bytes())?;
    Ok(())
}

fn resolve_owner_pid(owner_pid: Option<u64>, system: &dyn PidLockSystem) -> u64 {
    owner_pid
        .filter(|pid| *pid > 0)
        .unwrap_or_else(|| system.current_pid())
}

pub fn refresh_pid_lock(
    paseo_home: impl AsRef<Path>,
    owner_pid: Option<u64>,
) -> Result<(), PidLockError> {
    refresh_pid_lock_with(paseo_home, owner_pid, &NativePidLockSystem)
}

pub fn refresh_pid_lock_with(
    paseo_home: impl AsRef<Path>,
    owner_pid: Option<u64>,
    system: &dyn PidLockSystem,
) -> Result<(), PidLockError> {
    let pid_path = pid_file_path(paseo_home.as_ref());
    let lock_owner_pid = resolve_owner_pid(owner_pid, system);
    let mut file = match OpenOptions::new().read(true).write(true).open(&pid_path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(PidLockError::state(
                "Cannot refresh PID lock: lock file is missing",
                None,
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let Some(lock) = read_pid_lock_from_handle_with_retry(&mut file, system) else {
        return Err(PidLockError::state(
            "Cannot refresh PID lock: invalid lock file",
            None,
        ));
    };
    if lock.pid != lock_owner_pid {
        return Err(PidLockError::state(
            format!("Cannot refresh PID lock owned by PID {}", lock.pid),
            Some(lock),
        ));
    }
    let now = system_time_from_unix_ms(system.now_unix_ms());
    file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))?;
    Ok(())
}

pub enum PidLockUpdate {
    Ready { listen: String, server_id: String },
    Cleared,
}

pub fn update_pid_lock(
    paseo_home: impl AsRef<Path>,
    patch: PidLockUpdate,
    owner_pid: Option<u64>,
) -> Result<(), PidLockError> {
    update_pid_lock_with(paseo_home, patch, owner_pid, &NativePidLockSystem)
}

pub fn update_pid_lock_with(
    paseo_home: impl AsRef<Path>,
    patch: PidLockUpdate,
    owner_pid: Option<u64>,
    system: &dyn PidLockSystem,
) -> Result<(), PidLockError> {
    let pid_path = pid_file_path(paseo_home.as_ref());
    let lock_owner_pid = resolve_owner_pid(owner_pid, system);
    let mut file = OpenOptions::new().read(true).write(true).open(&pid_path)?;
    let Some(mut existing_lock) = read_pid_lock_from_handle_with_retry(&mut file, system) else {
        return Err(PidLockError::state(
            "Cannot update PID lock: invalid lock file",
            None,
        ));
    };
    if existing_lock.pid != lock_owner_pid {
        return Err(PidLockError::state(
            format!("Cannot update PID lock owned by PID {}", existing_lock.pid),
            Some(existing_lock),
        ));
    }

    match patch {
        PidLockUpdate::Ready { listen, server_id } => {
            existing_lock.listen = Some(listen);
            existing_lock.server_id = Some(Some(server_id));
        }
        PidLockUpdate::Cleared => {
            existing_lock.listen = None;
            existing_lock.server_id = Some(None);
        }
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(existing_lock.compact_json().as_bytes())?;
    Ok(())
}

pub fn release_pid_lock(
    paseo_home: impl AsRef<Path>,
    owner_pid: Option<u64>,
    started_at: Option<&str>,
) {
    release_pid_lock_with(paseo_home, owner_pid, started_at, &NativePidLockSystem);
}

pub fn release_pid_lock_with(
    paseo_home: impl AsRef<Path>,
    owner_pid: Option<u64>,
    started_at: Option<&str>,
    system: &dyn PidLockSystem,
) {
    let pid_path = pid_file_path(paseo_home.as_ref());
    let lock_owner_pid = resolve_owner_pid(owner_pid, system);
    let Ok(bytes) = fs::read(&pid_path) else {
        return;
    };
    let content = String::from_utf8_lossy(&bytes);
    let Some(lock) = parse_pid_lock_info(&content) else {
        return;
    };
    if lock.pid == lock_owner_pid
        && started_at.is_none_or(|started_at| lock.started_at == started_at)
    {
        let _ = fs::remove_file(pid_path);
    }
}

pub fn get_pid_lock_info(
    paseo_home: impl AsRef<Path>,
) -> Result<Option<PidLockInfo>, PidLockError> {
    get_pid_lock_info_with(paseo_home, &NativePidLockSystem)
}

pub fn get_pid_lock_info_with(
    paseo_home: impl AsRef<Path>,
    system: &dyn PidLockSystem,
) -> Result<Option<PidLockInfo>, PidLockError> {
    read_pid_lock(&pid_file_path(paseo_home.as_ref()), system)
}

#[derive(Clone, Debug, PartialEq)]
pub enum PidLockStatus {
    Unlocked,
    Abandoned(PidLockInfo),
    Locked(PidLockInfo),
}

pub fn is_locked(paseo_home: impl AsRef<Path>) -> Result<PidLockStatus, PidLockError> {
    is_locked_with(paseo_home, &NativePidLockSystem)
}

pub fn is_locked_with(
    paseo_home: impl AsRef<Path>,
    system: &dyn PidLockSystem,
) -> Result<PidLockStatus, PidLockError> {
    let Some(info) = get_pid_lock_info_with(paseo_home, system)? else {
        return Ok(PidLockStatus::Unlocked);
    };
    if !is_pid_lock_owner_running(&info, system) {
        return Ok(PidLockStatus::Abandoned(info));
    }
    Ok(PidLockStatus::Locked(info))
}

pub struct PidLockHeartbeat {
    stop: mpsc::Sender<()>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PidLockHeartbeat {
    pub fn stop(mut self) {
        let _ = self.stop.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PidLockHeartbeat {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Start a heartbeat thread. The first refresh occurs after `interval`, matching
/// `setInterval`; stopping the guard stops future refreshes.
pub fn start_pid_lock_heartbeat<S, F>(
    paseo_home: impl AsRef<Path>,
    owner_pid: Option<u64>,
    interval: Option<Duration>,
    system: Arc<S>,
    on_error: F,
) -> PidLockHeartbeat
where
    S: PidLockSystem + Send + Sync + 'static,
    F: Fn(&PidLockError) + Send + 'static,
{
    let interval = interval.unwrap_or(PID_LOCK_HEARTBEAT_INTERVAL);
    let home = paseo_home.as_ref().to_path_buf();
    let (stop, stopped) = mpsc::channel();
    let handle = thread::spawn(move || {
        while stopped.recv_timeout(interval).is_err() {
            if let Err(error) = refresh_pid_lock_with(&home, owner_pid, system.as_ref()) {
                on_error(&error);
            }
        }
    });
    PidLockHeartbeat {
        stop,
        handle: Some(handle),
    }
}

fn read_pid_lock(
    pid_path: &Path,
    system: &dyn PidLockSystem,
) -> Result<Option<PidLockInfo>, PidLockError> {
    let mut last_error = "Invalid lock shape".to_owned();
    let mut empty = false;
    for _attempt in 0..PID_LOCK_READ_RETRY_ATTEMPTS {
        match fs::read(pid_path) {
            Ok(bytes) => {
                let content = String::from_utf8_lossy(&bytes);
                empty = content.is_empty();
                if !empty {
                    match parse_pid_lock_info_result(&content) {
                        Ok(lock) => return Ok(Some(lock)),
                        Err(error) => last_error = error,
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                empty = false;
                last_error = error.to_string();
            }
        }
        system.sleep(PID_LOCK_READ_RETRY_DELAY);
    }
    if empty {
        return Ok(None);
    }
    Err(PidLockError::state_read_failed(format!(
        "Cannot read daemon state at {}: {last_error}",
        pid_path.display()
    )))
}

fn read_pid_lock_from_handle(file: &mut File) -> Option<PidLockInfo> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let content = String::from_utf8_lossy(&bytes);
    parse_pid_lock_info(&content)
}

fn read_pid_lock_from_handle_with_retry(
    file: &mut File,
    system: &dyn PidLockSystem,
) -> Option<PidLockInfo> {
    for attempt in 0..PID_LOCK_READ_RETRY_ATTEMPTS {
        if let Some(lock) = read_pid_lock_from_handle(file) {
            return Some(lock);
        }
        if attempt + 1 < PID_LOCK_READ_RETRY_ATTEMPTS {
            system.sleep(PID_LOCK_READ_RETRY_DELAY);
        }
    }
    None
}

fn touch_pid_lock_file(pid_path: &Path, system: &dyn PidLockSystem) -> io::Result<()> {
    let now = system_time_from_unix_ms(system.now_unix_ms());
    fs::set_times(
        pid_path,
        fs::FileTimes::new().set_accessed(now).set_modified(now),
    )
}

fn pid_file_path(paseo_home: &Path) -> PathBuf {
    paseo_home.join("paseo.pid")
}

fn system_time_unix_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

fn system_time_from_unix_ms(milliseconds: i64) -> SystemTime {
    if milliseconds >= 0 {
        UNIX_EPOCH + Duration::from_millis(milliseconds as u64)
    } else {
        UNIX_EPOCH - Duration::from_millis(milliseconds.unsigned_abs())
    }
}

fn format_unix_ms_iso8601(milliseconds: i64) -> String {
    let nanos = i128::from(milliseconds) * 1_000_000;
    let datetime =
        OffsetDateTime::from_unix_timestamp_nanos(nanos).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        datetime.year(),
        u8::from(datetime.month()),
        datetime.day(),
        datetime.hour(),
        datetime.minute(),
        datetime.second(),
        datetime.millisecond()
    )
}

fn parse_rfc3339_unix_ms(value: &str) -> Option<i64> {
    let datetime = OffsetDateTime::parse(value, &Rfc3339).ok()?;
    Some((datetime.unix_timestamp_nanos() / 1_000_000) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::io::ErrorKind;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;

    const TEST_NOW_MS: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00.000Z
    const TEST_STARTED_AT: &str = "2026-01-01T00:00:00.000Z";

    struct FakeSystem {
        current_pid: u64,
        now: AtomicI64,
        uptime_ms: u64,
        boot_id: Option<String>,
        running: Mutex<HashSet<u64>>,
        sleeps: Mutex<Vec<Duration>>,
    }

    impl FakeSystem {
        fn new(current_pid: u64) -> Self {
            Self {
                current_pid,
                now: AtomicI64::new(TEST_NOW_MS),
                uptime_ms: 1_000,
                boot_id: Some("boot-test".to_owned()),
                running: Mutex::new(HashSet::new()),
                sleeps: Mutex::new(Vec::new()),
            }
        }

        fn set_running(&self, pid: u64, running: bool) {
            let mut processes = self.running.lock().expect("running mutex");
            if running {
                processes.insert(pid);
            } else {
                processes.remove(&pid);
            }
        }

        fn sleep_count(&self) -> usize {
            self.sleeps.lock().expect("sleeps mutex").len()
        }
    }

    impl PidLockSystem for FakeSystem {
        fn current_pid(&self) -> u64 {
            self.current_pid
        }

        fn current_uid(&self) -> f64 {
            501.0
        }

        fn hostname(&self) -> String {
            "host".to_owned()
        }

        fn now_unix_ms(&self) -> i64 {
            self.now.load(Ordering::SeqCst)
        }

        fn uptime_ms(&self) -> u64 {
            self.uptime_ms
        }

        fn current_boot_id(&self) -> Option<String> {
            self.boot_id.clone()
        }

        fn pid_running(&self, pid: u64) -> bool {
            self.running.lock().expect("running mutex").contains(&pid)
        }

        fn sleep(&self, duration: Duration) {
            self.sleeps.lock().expect("sleeps mutex").push(duration);
        }

        fn desktop_managed(&self) -> bool {
            false
        }
    }

    fn pid_fixture(name: &str) -> String {
        fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/state/pid")
                .join(name),
        )
        .expect("pid fixture must be readable")
    }

    #[test]
    fn parses_golden_lock_shape_and_rejects_invalid_optional_heartbeat() {
        let lock = parse_pid_lock_info(&pid_fixture("live-owner.json")).expect("golden lock");
        assert_eq!(lock.pid, 12_345);
        assert_eq!(lock.started_at, TEST_STARTED_AT);
        assert_eq!(lock.hostname, "host");
        assert_eq!(lock.uid, 501.0);
        assert_eq!(lock.listen.as_deref(), Some("127.0.0.1:6767"));
        assert_eq!(lock.server_id, Some(Some("srv_1".to_owned())));
        assert_eq!(lock.heartbeat, Some(true));
        assert_eq!(lock.compact_json(), pid_fixture("live-owner.json"));

        assert!(parse_pid_lock_info(&pid_fixture("wrong-heartbeat.json")).is_none());
        assert!(parse_pid_lock_info(&pid_fixture("malformed.txt")).is_none());
    }

    #[test]
    fn acquisition_creates_compact_private_owner_lock_without_newline() {
        let temp = tempfile::tempdir().expect("tempdir");
        let system = FakeSystem::new(111);
        let outcome = acquire_pid_lock_with(temp.path(), None, Some(111), &system)
            .expect("first acquisition");
        assert_eq!(outcome, AcquirePidLockOutcome::Acquired);
        let written = fs::read_to_string(temp.path().join("paseo.pid")).expect("pid file");
        assert_eq!(
            written,
            format!(
                "{{\"pid\":111,\"startedAt\":\"{TEST_STARTED_AT}\",\"hostname\":\"host\",\"uid\":501,\"listen\":null,\"heartbeat\":true,\"bootId\":\"boot-test\"}}"
            )
        );
        assert!(!written.ends_with('\n'));
    }

    #[test]
    fn same_live_owner_reuses_lock_and_live_other_owner_blocks_acquisition() {
        let temp = tempfile::tempdir().expect("tempdir");
        let system = FakeSystem::new(111);
        system.set_running(111, true);
        acquire_pid_lock_with(temp.path(), None, Some(111), &system).expect("initial lock");
        let before = fs::read_to_string(temp.path().join("paseo.pid")).expect("initial bytes");
        assert_eq!(
            acquire_pid_lock_with(temp.path(), None, Some(111), &system).expect("same owner"),
            AcquirePidLockOutcome::ReusedExisting
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("paseo.pid")).expect("bytes"),
            before
        );

        system.set_running(222, true);
        let error = acquire_pid_lock_with(temp.path(), None, Some(222), &system)
            .expect_err("live different owner must block");
        assert!(
            error
                .to_string()
                .contains("Another Paseo daemon is already running")
        );
        assert_eq!(error.existing_lock().map(|lock| lock.pid), Some(111));
    }

    #[test]
    fn abandoned_lock_is_reread_and_replaced_by_a_new_owner() {
        let temp = tempfile::tempdir().expect("tempdir");
        let system = FakeSystem::new(111);
        acquire_pid_lock_with(temp.path(), None, Some(222), &system).expect("stale seed");
        system.set_running(111, true);
        let outcome = acquire_pid_lock_with(temp.path(), None, Some(111), &system)
            .expect("stale lock replacement");
        assert_eq!(outcome, AcquirePidLockOutcome::Acquired);
        let lock = get_pid_lock_info_with(temp.path(), &system)
            .expect("readable replacement")
            .expect("replacement exists");
        assert_eq!(lock.pid, 111);
    }

    #[test]
    fn malformed_nonempty_lock_errors_after_ten_reads_and_is_preserved() {
        let temp = tempfile::tempdir().expect("tempdir");
        let malformed = pid_fixture("malformed.txt");
        let pid_path = temp.path().join("paseo.pid");
        fs::write(&pid_path, &malformed).expect("seed malformed lock");
        let system = FakeSystem::new(111);
        let error = acquire_pid_lock_with(temp.path(), None, Some(111), &system)
            .expect_err("malformed lock must be fatal");
        assert_eq!(error.code(), Some("DAEMON_STATE_READ_FAILED"));
        assert!(error.to_string().contains("Cannot read daemon state"));
        assert_eq!(system.sleep_count(), PID_LOCK_READ_RETRY_ATTEMPTS);
        assert_eq!(
            fs::read_to_string(&pid_path).expect("preserved lock"),
            malformed
        );
    }

    #[test]
    fn empty_lock_is_treated_as_abandoned_and_replaced() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_path = temp.path().join("paseo.pid");
        fs::write(&pid_path, "").expect("empty seed");
        let system = FakeSystem::new(111);
        acquire_pid_lock_with(temp.path(), None, Some(111), &system).expect("replace empty");
        let lock = parse_pid_lock_info(&fs::read_to_string(&pid_path).expect("replacement bytes"))
            .expect("replacement shape");
        assert_eq!(lock.pid, 111);
    }

    #[test]
    fn empty_lock_disappearing_during_cleanup_is_replaced() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_path = temp.path().join("paseo.pid");
        fs::write(&pid_path, "").expect("empty seed");
        let system = FakeSystem::new(111);
        let outcome = acquire_pid_lock_with_remove_file(
            temp.path(),
            None,
            Some(111),
            &system,
            |path| -> std::io::Result<()> {
                fs::remove_file(path)?;
                Err(std::io::Error::new(
                    ErrorKind::NotFound,
                    "injected concurrent removal",
                ))
            },
        )
        .expect("disappearing empty lock must not block acquisition");
        assert_eq!(outcome, AcquirePidLockOutcome::Acquired);
        let lock = parse_pid_lock_info(&fs::read_to_string(&pid_path).expect("replacement bytes"))
            .expect("replacement shape");
        assert_eq!(lock.pid, 111);
    }

    #[test]
    fn empty_lock_cleanup_propagates_non_not_found_remove_errors() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_path = temp.path().join("paseo.pid");
        fs::write(&pid_path, "").expect("empty seed");
        let system = FakeSystem::new(111);
        let error = acquire_pid_lock_with_remove_file(
            temp.path(),
            None,
            Some(111),
            &system,
            |_path| -> std::io::Result<()> {
                Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "injected removal failure",
                ))
            },
        )
        .expect_err("non-NotFound removal failure must surface");
        match error {
            PidLockError::Io(error) => assert_eq!(error.kind(), ErrorKind::PermissionDenied),
            error => panic!("expected I/O error, got {error}"),
        }
        assert_eq!(
            fs::read_to_string(&pid_path).expect("preserved empty lock"),
            ""
        );
    }

    #[test]
    fn ownership_checked_update_writes_ready_and_cleared_compact_shapes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let system = FakeSystem::new(111);
        acquire_pid_lock_with(temp.path(), None, Some(111), &system).expect("initial lock");
        let wrong_owner = update_pid_lock_with(
            temp.path(),
            PidLockUpdate::Ready {
                listen: "127.0.0.1:6767".to_owned(),
                server_id: "srv_1".to_owned(),
            },
            Some(222),
            &system,
        )
        .expect_err("wrong owner cannot update");
        assert!(wrong_owner.to_string().contains("owned by PID 111"));

        update_pid_lock_with(
            temp.path(),
            PidLockUpdate::Ready {
                listen: "127.0.0.1:6767".to_owned(),
                server_id: "srv_1".to_owned(),
            },
            Some(111),
            &system,
        )
        .expect("owner update");
        let written = fs::read_to_string(temp.path().join("paseo.pid")).expect("updated bytes");
        assert_eq!(
            written,
            format!(
                "{{\"pid\":111,\"startedAt\":\"{TEST_STARTED_AT}\",\"hostname\":\"host\",\"uid\":501,\"listen\":\"127.0.0.1:6767\",\"heartbeat\":true,\"bootId\":\"boot-test\",\"serverId\":\"srv_1\"}}"
            )
        );

        update_pid_lock_with(temp.path(), PidLockUpdate::Cleared, Some(111), &system)
            .expect("clear update");
        let lock = get_pid_lock_info_with(temp.path(), &system)
            .expect("read clear")
            .expect("lock present");
        assert_eq!(lock.listen, None);
        assert_eq!(lock.server_id, Some(None));
    }

    #[test]
    fn refresh_requires_owner_and_release_only_removes_matching_owner_and_start_time() {
        let temp = tempfile::tempdir().expect("tempdir");
        let system = FakeSystem::new(111);
        acquire_pid_lock_with(temp.path(), None, Some(111), &system).expect("initial lock");
        let pid_path = temp.path().join("paseo.pid");

        let error = refresh_pid_lock_with(temp.path(), Some(222), &system)
            .expect_err("wrong owner cannot refresh");
        assert!(error.to_string().contains("owned by PID 111"));
        refresh_pid_lock_with(temp.path(), Some(111), &system).expect("owner refresh");

        release_pid_lock_with(temp.path(), Some(222), None, &system);
        assert!(pid_path.exists(), "wrong owner release is a no-op");
        release_pid_lock_with(temp.path(), Some(111), Some("different"), &system);
        assert!(pid_path.exists(), "wrong startedAt release is a no-op");
        release_pid_lock_with(temp.path(), Some(111), Some(TEST_STARTED_AT), &system);
        assert!(!pid_path.exists(), "owner release removes the lock");
    }

    #[test]
    fn boot_identity_and_boot_instant_gate_pid_liveness() {
        let system = FakeSystem::new(111);
        let mut lock = PidLockInfo {
            pid: 111,
            started_at: TEST_STARTED_AT.to_owned(),
            hostname: "host".to_owned(),
            uid: 501.0,
            listen: None,
            server_id: None,
            desktop_managed: None,
            heartbeat: Some(true),
            boot_id: Some("other-boot".to_owned()),
        };
        system.set_running(111, true);
        assert!(!is_pid_lock_owner_running(&lock, &system));

        lock.boot_id = Some("boot-test".to_owned());
        assert!(is_pid_lock_owner_running(&lock, &system));

        let mut no_boot_system = FakeSystem::new(111);
        no_boot_system.boot_id = None;
        no_boot_system.now.store(100_000, Ordering::SeqCst);
        no_boot_system.uptime_ms = 5_000;
        no_boot_system.set_running(111, true);
        lock.boot_id = None;
        lock.started_at = "1970-01-01T00:01:20.000Z".to_owned();
        assert!(
            !is_pid_lock_owner_running(&lock, &no_boot_system),
            "a lock written before this boot cannot belong to a live current-boot process"
        );
        lock.started_at = "1970-01-01T00:01:35.000Z".to_owned();
        assert!(is_pid_lock_owner_running(&lock, &no_boot_system));
    }
}
