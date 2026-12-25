use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_core::pid_lock::{PidLockInfo, get_pid_lock_info, is_same_pid_lock, release_pid_lock};
use paseo_core::process::{process_exists, signal_process};
use paseo_protocol::SessionOutboundMessage;
use serde_json::json;
use tokio::time::sleep;

use super::daemon::live_lock;
use crate::client::{ClientError, DaemonClient};
use crate::home::{
    DaemonTarget, GlobalOptions, display_host, resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, QuietId, print_output};

const POLL: Duration = Duration::from_millis(100);

fn remaining_until(deadline: Instant, now: Instant) -> Duration {
    deadline.saturating_duration_since(now)
}

/// RPC timeouts share one deadline and never go below 1 ms, like upstream `remaining()`.
fn rpc_remaining(deadline: Instant, now: Instant) -> Duration {
    remaining_until(deadline, now).max(Duration::from_millis(1))
}

fn deadline_after(limit: Duration) -> Result<Instant, CliError> {
    Instant::now()
        .checked_add(limit)
        .ok_or_else(|| CliError::new("INVALID_TIMEOUT", "Timeout is too large."))
}

fn supervisor_changed_message(home: &Path) -> String {
    format!("Supervisor exited or was replaced for {}.", home.display())
}

fn supervisor_refusing_stop_message(home: &Path, pid: u64) -> String {
    format!(
        "Supervisor changed for {}; refusing to stop PID {pid}.",
        home.display()
    )
}

fn supervisor_refusing_follow_message(home: &Path, pid: u64) -> String {
    format!(
        "Supervisor changed for {}; refusing to follow PID {pid}.",
        home.display()
    )
}

fn supervisor_stop_unconfirmed_message(home: &Path, pid: u64) -> String {
    format!(
        "Supervisor changed for {}; stop of PID {pid} was not confirmed.",
        home.display()
    )
}

fn stop_not_confirmed_message(home: &Path, pid: u32, force: bool) -> String {
    format!(
        "Timed out waiting for supervisor PID {pid} in {} to exit{}.",
        home.display(),
        if force {
            ""
        } else {
            "; use --force to permit forced cleanup"
        }
    )
}

fn daemon_not_running_message(home: &Path) -> String {
    let quoted = serde_json::to_string(home.to_string_lossy().as_ref())
        .unwrap_or_else(|_| format!("{:?}", home.display().to_string()));
    format!(
        "Daemon is not running for {}. Start with: paseo daemon start --home {quoted}",
        home.display()
    )
}

fn supervisor_matches(original: &PidLockInfo, current: Option<&PidLockInfo>) -> bool {
    current.is_some_and(|lock| is_same_pid_lock(original, lock))
}

fn ensure_same_supervisor(home: &Path, original: &PidLockInfo) -> Result<(), CliError> {
    let current = live_lock(home)?;
    if supervisor_matches(original, current.as_ref()) {
        Ok(())
    } else {
        Err(CliError::new(
            "DAEMON_REPLACED",
            supervisor_changed_message(home),
        ))
    }
}

// Upstream `stopDaemonInstance` refuses a captured supervisor that the lock has replaced
// before touching the process.
fn refuse_replaced_supervisor(home: &Path, original: &PidLockInfo) -> Result<(), CliError> {
    if let Some(current) = live_lock(home)?
        && !is_same_pid_lock(original, &current)
    {
        return Err(CliError::new(
            "DAEMON_REPLACED",
            supervisor_refusing_stop_message(home, current.pid),
        ));
    }
    Ok(())
}

// Upstream `waitForDaemonReady(home, { instance })` checks the pinned instance before
// connecting to the daemon that carries the shutdown request.
fn ensure_followed_supervisor(home: &Path, original: &PidLockInfo) -> Result<(), CliError> {
    match live_lock(home)? {
        None => Err(CliError::new(
            "DAEMON_NOT_RUNNING",
            daemon_not_running_message(home),
        )),
        Some(current) if is_same_pid_lock(original, &current) => Ok(()),
        Some(current) => Err(CliError::new(
            "DAEMON_REPLACED",
            supervisor_refusing_follow_message(home, current.pid),
        )),
    }
}

pub(super) fn seconds(name: &'static str, default: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("seconds")
        .allow_negative_numbers(true)
        .default_value(default)
}

pub(super) fn start_command() -> Command {
    Command::new("start")
        .about("Start the local daemon from persistent configuration")
        .arg(seconds("timeout", "600"))
}

pub(super) fn restart_command() -> Command {
    Command::new("restart")
        .about("Restart the selected daemon worker, retaining its supervisor launch")
        .arg(seconds("timeout", "600").help("Replacement readiness deadline"))
        .arg(
            Arg::new("kill-terminals")
                .long("kill-terminals")
                .action(ArgAction::SetTrue)
                .help("Close every terminal instead of keeping them across the restart"),
        )
}

pub(super) fn stop_command() -> Command {
    Command::new("stop")
        .about("Stop the selected daemon")
        .arg(seconds("timeout", "15"))
        .arg(seconds("kill-timeout", "3"))
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("Permit forced local process cleanup"),
        )
        .arg(
            Arg::new("keep-terminals")
                .long("keep-terminals")
                .action(ArgAction::SetTrue)
                .help("Leave terminals running; the next daemon started for this home takes them back"),
        )
}

pub(super) fn timeout(args: &ArgMatches, name: &str) -> Result<Duration, CliError> {
    let seconds = args
        .get_one::<String>(name)
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .ok_or_else(|| {
            CliError::new(
                "INVALID_TIMEOUT",
                "Timeout must be a positive number of seconds.",
            )
        })?;
    Ok(Duration::from_millis((seconds * 1000.0).ceil() as u64))
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn detach_session(command: &mut Process) {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: pre_exec runs in the child after fork; setsid is async-signal-safe
    // and replaces the inherited process group with a new session.
    unsafe {
        command.pre_exec(|| {
            // SAFETY: setsid takes no arguments and needs no pointers.
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn spawn(home: &Path, path: &Path) -> std::io::Result<Child> {
    fs::create_dir_all(home)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log = options.open(path)?;
    let mut command = Process::new(std::env::current_exe()?);
    #[cfg(unix)]
    detach_session(&mut command);
    command
        .args(["daemon", "run", "--managed", "--home"])
        .arg(home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .env_remove("PASEO_LISTEN")
        .env_remove("PORT")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_DESKTOP_MANAGED")
        .env("PASEO_HOME", home)
        .spawn()
}

/// Starts the daemon of `home` unless one runs, and tells whether it did.
/// The one that already ran may still have no listener.
pub(super) async fn ensure_started(
    home: &Path,
    limit: Duration,
) -> Result<(PidLockInfo, bool), CliError> {
    if let Some(lock) = live_lock(home)? {
        return Ok((lock, false));
    }
    let path = home.join("daemon.log");
    let failed = |reason: String| {
        let log = fs::read_to_string(&path).unwrap_or_default();
        let mut tail = log.lines().rev().take(30).collect::<Vec<_>>();
        tail.reverse();
        CliError::new(
            "DAEMON_START_FAILED",
            format!(
                "Daemon failed to start ({reason}). Logs: {}\n{}",
                path.display(),
                tail.join("\n")
            ),
        )
    };
    let mut child = spawn(home, &path).map_err(|e| failed(e.to_string()))?;
    let started_at = Instant::now();
    loop {
        let lock = live_lock(home)?;
        if let Some(other) = lock.as_ref().filter(|r| r.pid != u64::from(child.id())) {
            return Ok((other.clone(), false));
        }
        if let Some(exit) = child.try_wait().map_err(|e| failed(e.to_string()))? {
            return Err(failed(format!("exit {}", exit.code().unwrap_or(1))));
        }
        if let Some(ready) = lock.filter(|r| r.listen.as_ref().is_some_and(|s| !s.is_empty())) {
            return Ok((ready, true));
        }
        if started_at.elapsed() >= limit {
            return Err(not_ready(home, u64::from(child.id())));
        }
        sleep(POLL).await;
    }
}

fn not_ready(home: &Path, pid: u64) -> CliError {
    CliError::new(
        "DAEMON_NOT_READY",
        format!(
            "Daemon PID {pid} is still running but not ready for {}. Logs: {}",
            home.display(),
            home.join("daemon.log").display()
        ),
    )
}

/// Returns where the running daemon of `home` listens.
pub(super) async fn wait_until_listening(home: &Path, limit: Duration) -> Result<String, CliError> {
    let started_at = Instant::now();
    loop {
        let lock = live_lock(home)?
            .ok_or_else(|| CliError::new("DAEMON_NOT_RUNNING", daemon_not_running_message(home)))?;
        if let Some(listen) = lock.listen.filter(|listen| !listen.is_empty()) {
            return Ok(listen);
        }
        if started_at.elapsed() >= limit {
            return Err(not_ready(home, lock.pid));
        }
        sleep(POLL).await;
    }
}

pub(super) async fn start(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let DaemonTarget::Instance { home } = select_daemon_target(global, true)? else {
        return Err(CliError::new(
            "LOCAL_OPERATION",
            "Start requires a local home",
        ));
    };
    let (lock, started) = ensure_started(&home, timeout(args, "timeout")?).await?;
    let path = home.join("daemon.log");
    let (action, label) = if started {
        ("started", "Started")
    } else {
        ("already_running", "Already running")
    };
    let data =
        json!({"action":action,"home":home,"pid":lock.pid,"listen":lock.listen,"logPath":path});
    print_output(&data, QuietId::Values(vec![lock.pid.to_string()]), || {
        let state = lock
            .listen
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(
                || "not ready".to_owned(),
                |listen| format!("listening on {listen}"),
            );
        println!(
            "{label}: PID {}, {state}\nLogs: {}",
            lock.pid,
            path.display()
        );
    })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn native_process_start(pid: u64) -> Option<String> {
    use std::ffi::c_void;

    const PROC_PIDTBSDINFO: i32 = 3;
    // sys/proc_info.h: proc_bsdinfo, with MAXCOMLEN = 16.
    #[repr(C)]
    #[derive(Default)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    unsafe extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    }

    let pid = i32::try_from(pid).ok()?;
    let mut info = ProcBsdInfo::default();
    let size = size_of::<ProcBsdInfo>() as i32;
    // SAFETY: info is writable for exactly size bytes and matches PROC_PIDTBSDINFO.
    let written = unsafe { proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (written == size).then(|| format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(target_os = "linux")]
fn native_process_start(pid: u64) -> Option<String> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    // The command can contain ')' and non-UTF8 bytes. Field 3 follows the last ')'.
    let end = stat.iter().rposition(|&byte| byte == b')')?;
    let fields = std::str::from_utf8(&stat[end + 1..]).ok()?;
    Some(fields.split_ascii_whitespace().nth(22 - 3)?.to_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_process_start(_: u64) -> Option<String> {
    None
}

fn process_start(pid: u64) -> Option<String> {
    #[cfg(debug_assertions)]
    if let Some(command) = std::env::var_os("PASEO_TEST_PS_COMMAND") {
        return if command.is_empty() {
            native_process_start(pid)
        } else {
            ps_process_start(pid, Path::new(&command))
        };
    }
    native_process_start(pid)
        .or_else(|| ps_process_start(pid, Path::new("/bin/ps")))
        .or_else(|| ps_process_start(pid, Path::new("ps")))
}

fn ps_process_start(pid: u64, command: &Path) -> Option<String> {
    let output = Process::new(command)
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let start = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !start.trim().is_empty()).then(|| start.trim().to_owned())
}

async fn worker_status(
    client: &mut DaemonClient,
    limit: Duration,
) -> Result<Box<paseo_protocol::DaemonGetStatusResponsePayload>, CliError> {
    let id = paseo_client::new_request_id();
    match client
        .request_with_timeout(paseo_client::daemon_status_request(&id, true), &id, limit)
        .await
        .map_err(ClientError::into_cli_error)?
    {
        SessionOutboundMessage::DaemonGetStatusResponse { payload } => Ok(payload),
        _ => Err(CliError::unknown("Unexpected daemon status response")),
    }
}

/// Fails with what the daemon or this process could not confirm gone.
fn confirm_terminal_cleanup(
    unconfirmed: Option<&serde_json::Value>,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    let Some(unconfirmed) = unconfirmed
        .and_then(serde_json::Value::as_array)
        .filter(|entries| !entries.is_empty())
    else {
        return Ok(());
    };
    let details = unconfirmed
        .iter()
        .map(|entry| {
            format!(
                "  pid {} ({}): {} ({})",
                entry["pid"],
                entry["role"].as_str().unwrap_or_default(),
                entry["reason"].as_str().unwrap_or_default(),
                entry["detail"].as_str().unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let error = CliError::new(
        "TERMINAL_CLEANUP_NOT_CONFIRMED",
        format!(
            "Terminal cleanup was not confirmed.\nThese processes may still be running:\n{details}\nTheir record is kept; the next `paseo daemon stop` retries the cleanup."
        ),
    );
    Err(if global.json {
        error.with_details(details)
    } else {
        error
    })
}

pub(super) async fn restart(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let target = select_daemon_target(global, false)?;
    let limit = timeout(args, "timeout")?;
    let (label, supervisor) = match &target {
        DaemonTarget::Instance { home } => {
            let lock = live_lock(home)?.ok_or_else(|| {
                CliError::new(
                    "DAEMON_NOT_RUNNING",
                    format!("Daemon is not running for {}.", home.display()),
                )
            })?;
            (format!("home {}", home.display()), Some((home, lock)))
        }
        DaemonTarget::Endpoint { host } => (display_host(host), None),
    };
    let supervisor_pid = supervisor.as_ref().map(|(_, lock)| lock.pid);
    let supervisor_start = supervisor_pid.and_then(process_start);
    let kill_terminals = args.get_flag("kill-terminals");
    let supervisor_changed = |home: &Path| supervisor_changed_message(home);
    let peer = resolve_connection_target(&target)?;
    let mut acknowledged = false;
    let mut last = "No replacement worker observed".to_owned();
    let unconfirmed = |acknowledged: bool, last: &str| {
        CliError::new(
            "RESTART_NOT_CONFIRMED",
            format!(
                "Replacement was not confirmed for {label}. Restart acknowledged: {acknowledged}. Last observation: {last}"
            ),
        )
    };
    let restart_worker = async {
        let mut client = DaemonClient::connect(&peer.listen, &peer.client_home, limit)
            .await
            .map_err(ClientError::into_cli_error)?;
        let server_id = client.server_info().server_id.clone();
        let previous = worker_status(&mut client, limit).await?;
        let id = paseo_client::new_request_id();
        if let Some((home, original)) = &supervisor {
            ensure_same_supervisor(home, original)?;
        }
        let request = paseo_client::restart_server_request(
            &id,
            Some("cli_restart".into()),
            kill_terminals.then_some(true),
        );
        match client
            .request_with_timeout(request, &id, limit)
            .await
            .map_err(ClientError::into_cli_error)
        {
            Ok(SessionOutboundMessage::OtherStatus { payload })
                if matches!(payload.restart_requested(), Some(Ok(_))) =>
            {
                acknowledged = true
            }
            Ok(_) => return Err(CliError::unknown("Unexpected daemon restart response")),
            Err(e) if e.code == "DAEMON_UNREACHABLE" => last = e.message,
            Err(e) => return Err(e),
        }
        client.close().await;
        loop {
            // Shutdown removes the lock before startup republishes the listener.
            let listen = match &target {
                DaemonTarget::Instance { home } => {
                    let Some(address) = live_lock(home)?.and_then(|lock| lock.listen) else {
                        sleep(POLL).await;
                        continue;
                    };
                    crate::home::normalize_host_target(&address)?
                }
                DaemonTarget::Endpoint { .. } => peer.listen.clone(),
            };
            let probe = async {
                let mut client =
                    DaemonClient::connect(&listen, &peer.client_home, Duration::from_secs(1))
                        .await
                        .map_err(ClientError::into_cli_error)?;
                if client.server_info().server_id != server_id {
                    return Err(CliError::new(
                        "DAEMON_REPLACED",
                        "Connected peer identity changed",
                    ));
                }
                let status = worker_status(&mut client, limit).await;
                client.close().await;
                status
            };
            match probe.await {
                // In-process restarts retain the PID. Reject a probe racing the old worker.
                Ok(current)
                    if current.pid != previous.pid
                        || current.started_at.as_value() != previous.started_at.as_value()
                        || previous.started_at.as_value().is_none() =>
                {
                    if let Some((home, original)) = &supervisor {
                        let retained = live_lock(home)?.is_some_and(|lock| {
                            // paseo-rs renews the lock in-process. Both worker statuses
                            // must identify their respective locks for this exception.
                            is_same_pid_lock(original, &lock)
                                || (original.pid == lock.pid
                                    && original.pid == u64::from(previous.pid)
                                    && previous.pid == current.pid
                                    && previous.started_at.as_value() == Some(&original.started_at)
                                    && current.started_at.as_value() == Some(&lock.started_at)
                                    && supervisor_start.is_some()
                                    && process_start(lock.pid) == supervisor_start)
                        });
                        if !retained {
                            last = format!("Error: {}", supervisor_changed(home));
                            return Err(unconfirmed(acknowledged, &last));
                        }
                    }
                    if kill_terminals {
                        let unconfirmed = current.terminal_cleanup_unconfirmed.as_ref();
                        confirm_terminal_cleanup(unconfirmed, global)?;
                    }
                    return Ok((previous.pid, current.pid));
                }
                Ok(_) => (),
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "DAEMON_UNREACHABLE" | "DAEMON_REQUEST_TIMEOUT" | "DAEMON_CONNECTION_LOST"
                    ) =>
                {
                    last = e.message
                }
                Err(e) => return Err(e),
            }
            sleep(POLL).await;
        }
    };
    let (previous, current) = tokio::time::timeout(limit, restart_worker)
        .await
        .map_err(|_| unconfirmed(acknowledged, &last))??;
    let data = json!({"action":"restarted","target":label,"supervisorPid":supervisor_pid,
        "previousWorkerPid":previous,"workerPid":current,"acknowledged":acknowledged});
    print_output(&data, QuietId::Field("action"), || {
        println!("Restarted worker {previous} → {current} at {label}. Supervisor launch retained.");
    })
}

fn terminal_keep_unsupported_error(target: &str, version: Option<&str>) -> CliError {
    let label = version
        .filter(|version| !version.is_empty())
        .map_or_else(String::new, |version| format!(" (v{version})"));
    CliError::new(
        "TERMINALS_KEEP_UNSUPPORTED",
        format!(
            "The daemon at {target}{label} closes terminals when it stops. Update it first, or run `paseo daemon stop` to stop it and close them."
        ),
    )
    .with_json_field("version", json!(version))
}

fn require_terminal_keep_capability(client: &DaemonClient, target: &str) -> Result<(), CliError> {
    let server_info = client.server_info();
    if paseo_client::supports_terminal_keep(server_info) {
        return Ok(());
    }
    Err(terminal_keep_unsupported_error(
        target,
        server_info.version.as_deref(),
    ))
}

async fn request_shutdown(
    listen: &str,
    client_home: &Path,
    target: &str,
    keep_terminals: bool,
    deadline: Instant,
    expected_supervisor: Option<(&Path, &PidLockInfo)>,
) -> Result<(), CliError> {
    if let Some((home, original)) = expected_supervisor {
        ensure_followed_supervisor(home, original)?;
    }
    let id = paseo_client::new_request_id();
    let response = tokio::time::timeout(rpc_remaining(deadline, Instant::now()), async {
        let mut client =
            DaemonClient::connect(listen, client_home, rpc_remaining(deadline, Instant::now()))
                .await
                .map_err(ClientError::into_cli_error)?;
        if let Some((home, original)) = expected_supervisor
            && let Err(error) = ensure_followed_supervisor(home, original)
        {
            client.close().await;
            return Err(error);
        }
        if keep_terminals && let Err(error) = require_terminal_keep_capability(&client, target) {
            client.close().await;
            return Err(error);
        }
        let result = client
            .request(
                paseo_client::shutdown_server_request(&id, keep_terminals),
                &id,
            )
            .await
            .map_err(ClientError::into_cli_error);
        client.close().await;
        result
    })
    .await
    .map_err(|_| CliError::new("DAEMON_REQUEST_TIMEOUT", "Shutdown request timed out"))??;
    if !matches!(response,SessionOutboundMessage::OtherStatus{payload} if matches!(payload.shutdown_requested(),Some(Ok(_))))
    {
        return Err(CliError::unknown("Unexpected daemon shutdown response"));
    }
    Ok(())
}

pub(super) async fn stop(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let target = select_daemon_target(global, false)?;
    let deadline = deadline_after(timeout(args, "timeout")?)?;
    let force = args.get_flag("force");
    let keep_terminals = args.get_flag("keep-terminals");
    let home = match &target {
        DaemonTarget::Instance { home } => home.clone(),
        DaemonTarget::Endpoint { host } => {
            if force {
                return Err(CliError::new(
                    "INVALID_OPTIONS",
                    "--force requires a local --home; an endpoint gives no remote process authority.",
                ));
            }
            let connection = resolve_connection_target(&target)?;
            request_shutdown(
                &connection.listen,
                &connection.client_home,
                &crate::home::display_host(host),
                keep_terminals,
                deadline,
                None,
            )
            .await?;
            return print_output(
                &json!({"action":"shutdown_requested","host":crate::home::display_host(host)}),
                QuietId::Field("action"),
                || println!("Shutdown requested; remote process exit was not verified."),
            );
        }
    };
    if force && keep_terminals {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "--force kills terminals; it cannot be combined with --keep-terminals.",
        ));
    }
    let kill_limit = timeout(args, "kill-timeout")?;
    let lock = live_lock(&home)?;
    let mut forced = false;
    let mut used_lifecycle_rpc = false;
    if let Some(record) = &lock {
        refuse_replaced_supervisor(&home, record)?;
        let pid = u32::try_from(record.pid)
            .ok()
            .filter(|p| *p > 1 && *p != std::process::id())
            .ok_or_else(|| {
                CliError::new("INVALID_PID", "Refusing to stop invalid supervisor PID")
            })?;
        if record.desktop_managed == Some(true) {
            return Err(CliError::new(
                "DESKTOP_MANAGED_DAEMON",
                "The daemon runs inside the Paseo.rs desktop app. Quit the app to stop it. The daemon shares the app's process, so signalling it would terminate the app.",
            ));
        }
        if keep_terminals {
            let listen = record
                .listen
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CliError::new(
                        "STOP_NO_GRACEFUL_CHANNEL",
                        format!(
                            "PID {} for {} has no listen address, so it cannot be asked to keep its terminals.",
                            record.pid,
                            home.display()
                        ),
                    )
                })?;
            request_shutdown(
                &crate::home::normalize_host_target(listen)?,
                &home,
                &format!("home {}", home.display()),
                true,
                deadline,
                Some((home.as_path(), record)),
            )
            .await?;
            used_lifecycle_rpc = true;
            if !wait_exit(&home, record, pid, deadline).await? {
                return Err(CliError::new(
                    "STOP_NOT_CONFIRMED",
                    stop_not_confirmed_message(&home, pid, false),
                ));
            }
        } else {
            loop {
                let wait_deadline = if forced {
                    deadline_after(kill_limit)?
                } else {
                    deadline
                };
                if !signal_process(pid, forced)
                    .map_err(|e| CliError::new("STOP_NOT_CONFIRMED", e.to_string()))?
                    || wait_exit(&home, record, pid, wait_deadline).await?
                {
                    break;
                }
                if forced || !force {
                    return Err(CliError::new(
                        "STOP_NOT_CONFIRMED",
                        stop_not_confirmed_message(&home, pid, forced),
                    ));
                }
                forced = true;
            }
        }
        release_pid_lock(&home, Some(record.pid), Some(&record.started_at));
    }
    // A daemon that was killed, or told to keep them, left its terminals to nobody.
    #[cfg(unix)]
    if !keep_terminals {
        let home = home.clone();
        let unconfirmed =
            tokio::task::spawn_blocking(move || paseo_daemon::close_leftover_terminals(&home))
                .await
                .unwrap_or_default();
        confirm_terminal_cleanup(Some(&json!(unconfirmed)), global)?;
    }
    let action = if lock.is_some() {
        "stopped"
    } else {
        "not_running"
    };
    let data = json!({"action":action,"pid":lock.map(|r|r.pid),"forced":forced,"usedLifecycleRpc":used_lifecycle_rpc,"home":home});
    print_output(&data, QuietId::Field("action"), || {
        println!("{}: {}", action.replace('_', " "), home.display())
    })
}

async fn wait_exit(
    home: &Path,
    record: &PidLockInfo,
    pid: u32,
    deadline: Instant,
) -> Result<bool, CliError> {
    while process_exists(pid) {
        let current = get_pid_lock_info(home)
            .map_err(|e| CliError::new("DAEMON_STATE_READ_FAILED", e.to_string()))?;
        if current.is_some_and(|r| !is_same_pid_lock(&r, record)) {
            return Err(CliError::new(
                "DAEMON_REPLACED",
                supervisor_stop_unconfirmed_message(home, u64::from(pid)),
            ));
        }
        let remaining = remaining_until(deadline, Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        sleep(POLL.min(remaining)).await;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(pid: u64, started_at: &str) -> PidLockInfo {
        PidLockInfo {
            pid,
            started_at: started_at.to_owned(),
            hostname: "localhost".into(),
            uid: 501.0,
            listen: Some("127.0.0.1:1".into()),
            server_id: None,
            desktop_managed: None,
            heartbeat: None,
            boot_id: None,
        }
    }

    #[test]
    fn stop_timeout_is_shared_between_rpc_and_wait_exit() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(15);
        assert_eq!(remaining_until(deadline, start), Duration::from_secs(15));
        // The RPC consumes 10s; wait_exit only gets the remaining 5s.
        let after_rpc = start + Duration::from_secs(10);
        assert_eq!(remaining_until(deadline, after_rpc), Duration::from_secs(5));
        assert_eq!(rpc_remaining(deadline, after_rpc), Duration::from_secs(5));
        // Past the deadline the wait sees zero and the RPC clamps to 1 ms.
        let expired = deadline + Duration::from_secs(1);
        assert_eq!(remaining_until(deadline, expired), Duration::ZERO);
        assert_eq!(rpc_remaining(deadline, expired), Duration::from_millis(1));
    }

    #[test]
    fn supervisor_match_rejects_replaced_or_missing_lock() {
        let original = lock(10, "started-a");
        assert!(supervisor_matches(&original, Some(&lock(10, "started-a"))));
        assert!(!supervisor_matches(&original, Some(&lock(11, "started-a"))));
        assert!(!supervisor_matches(&original, Some(&lock(10, "started-b"))));
        assert!(!supervisor_matches(&original, None));
    }

    #[test]
    fn stop_supervisor_messages_match_upstream_stages() {
        let home = Path::new("/tmp/paseo-home");
        assert_eq!(
            supervisor_changed_message(home),
            "Supervisor exited or was replaced for /tmp/paseo-home."
        );
        assert_eq!(
            supervisor_refusing_stop_message(home, 4321),
            "Supervisor changed for /tmp/paseo-home; refusing to stop PID 4321."
        );
        assert_eq!(
            supervisor_refusing_follow_message(home, 4321),
            "Supervisor changed for /tmp/paseo-home; refusing to follow PID 4321."
        );
        assert_eq!(
            supervisor_stop_unconfirmed_message(home, 4321),
            "Supervisor changed for /tmp/paseo-home; stop of PID 4321 was not confirmed."
        );
        assert_eq!(
            daemon_not_running_message(home),
            "Daemon is not running for /tmp/paseo-home. Start with: paseo daemon start --home \"/tmp/paseo-home\""
        );
    }

    #[test]
    fn stop_not_confirmed_message_matches_upstream() {
        let home = Path::new("/tmp/paseo-home");
        assert_eq!(
            stop_not_confirmed_message(home, 4321, false),
            "Timed out waiting for supervisor PID 4321 in /tmp/paseo-home to exit; use --force to permit forced cleanup."
        );
        assert_eq!(
            stop_not_confirmed_message(home, 4321, true),
            "Timed out waiting for supervisor PID 4321 in /tmp/paseo-home to exit."
        );
    }

    #[test]
    fn terminal_keep_unsupported_json_carries_version() {
        let error = terminal_keep_unsupported_error("home /tmp/h", Some("0.11.0"));
        assert_eq!(error.code, "TERMINALS_KEEP_UNSUPPORTED");
        assert!(error.message.contains("(v0.11.0)"));
        assert_eq!(error.extra.as_ref().unwrap()["version"], json!("0.11.0"));

        let error = terminal_keep_unsupported_error("home /tmp/h", None);
        assert!(!error.message.contains("(v"));
        assert_eq!(
            error.extra.as_ref().unwrap()["version"],
            serde_json::Value::Null
        );
    }
}
