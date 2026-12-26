use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use paseo_core::{
    PidLockInfo, PidLockStatus, is_locked, is_same_pid_lock, resolve_paseo_home_with,
};

const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DAEMON_READY_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetError {
    pub code: String,
    pub message: String,
}

impl TargetError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for TargetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TargetError {}

#[derive(Clone, Eq, PartialEq)]
pub enum DaemonTarget {
    Instance { home: PathBuf },
    Endpoint { host: String },
}

#[derive(Clone, Eq, PartialEq)]
pub struct DaemonConnectionTarget {
    pub listen: String,
    pub client_home: PathBuf,
}

// Both host and listen may still carry a password query for DaemonClient::connect.
impl fmt::Debug for DaemonTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Instance { home } => f.debug_struct("Instance").field("home", home).finish(),
            Self::Endpoint { .. } => f.debug_struct("Endpoint").finish_non_exhaustive(),
        }
    }
}

impl fmt::Debug for DaemonConnectionTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonConnectionTarget")
            .field("client_home", &self.client_home)
            .finish_non_exhaustive()
    }
}

pub fn select_daemon_target(
    home: Option<&str>,
    host: Option<&str>,
    local_only: bool,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<DaemonTarget, TargetError> {
    validate_selector("home", home)?;
    validate_selector("host", host)?;
    if home.is_some() && host.is_some() {
        return Err(target_ambiguous(
            "Choose either --home or --host, not both.",
        ));
    }

    if local_only {
        if host.is_some() {
            return Err(TargetError::new(
                "LOCAL_OPERATION",
                "This is a local operation; use --home. --host is not supported.",
            ));
        }
        let home = match home {
            Some(home) => resolve_home(Some(home)),
            None => resolve_home(env_var("PASEO_HOME").as_deref()),
        };
        return Ok(DaemonTarget::Instance { home });
    }

    if let Some(home) = home {
        return Ok(DaemonTarget::Instance {
            home: resolve_home(Some(home)),
        });
    }
    if let Some(host) = host {
        return Ok(DaemonTarget::Endpoint {
            host: normalize_host_target(host)?,
        });
    }

    let env_home = env_var("PASEO_HOME");
    let env_host = env_var("PASEO_HOST").filter(|value| !value.is_empty());
    if env_home.as_deref().is_some_and(|value| !value.is_empty()) && env_host.is_some() {
        return Err(target_ambiguous(
            "PASEO_HOME and PASEO_HOST are both set. Choose --home or --host explicitly.",
        ));
    }
    if let Some(host) = env_host {
        return Ok(DaemonTarget::Endpoint {
            host: normalize_host_target(&host)?,
        });
    }
    Ok(DaemonTarget::Instance {
        home: resolve_home(env_home.as_deref()),
    })
}

fn validate_selector(name: &str, value: Option<&str>) -> Result<(), TargetError> {
    if value.is_some_and(|value| value.trim().is_empty()) {
        return Err(TargetError::new(
            "TARGET_INVALID",
            format!("--{name} requires a non-empty value."),
        ));
    }
    Ok(())
}

fn target_ambiguous(message: &str) -> TargetError {
    TargetError::new("TARGET_AMBIGUOUS", message)
}

fn user_home() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn resolve_home(raw: Option<&str>) -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let home = user_home();
    resolve_paseo_home_with(raw.map(OsStr::new), &home, &cwd).into_path()
}

pub fn expand_user_path(value: &str) -> String {
    if value == "~" {
        return user_home().to_string_lossy().into_owned();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return user_home().join(rest).to_string_lossy().into_owned();
    }
    value.to_owned()
}

pub fn normalize_host_target(raw: &str) -> Result<String, TargetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TargetError::new(
            "TARGET_INVALID",
            "--host requires a non-empty value.",
        ));
    }
    let endpoint = parse_daemon_endpoint(trimmed)?;
    // Preserve the original host:port API for simple TCP endpoints. Keep the
    // full target whenever shortening it would discard connection options.
    if let DaemonTransport::Tcp {
        authority,
        path,
        tls: false,
    } = endpoint.transport
        && endpoint.password.is_none()
        && endpoint.invite.is_none()
        && path == "/ws"
        && parse_authority(&authority)?.1.is_some()
    {
        return Ok(authority);
    }
    Ok(trimmed.to_owned())
}

pub fn daemon_not_running(home: &Path) -> TargetError {
    TargetError::new(
        "DAEMON_NOT_RUNNING",
        format!("daemon is not running (home: {})", home.display()),
    )
}

pub fn read_running_lock(home: &Path) -> Result<PidLockInfo, TargetError> {
    let status = is_locked(home).map_err(|error| {
        TargetError::new(
            error.code().unwrap_or("DAEMON_STATE_READ_FAILED"),
            error.to_string(),
        )
    })?;
    match status {
        PidLockStatus::Locked(info) => Ok(info),
        PidLockStatus::Unlocked | PidLockStatus::Abandoned(_) => Err(daemon_not_running(home)),
    }
}

pub fn running_daemon_listen(home: &Path) -> Result<(PidLockInfo, String), TargetError> {
    let deadline = Instant::now() + DAEMON_CONNECT_TIMEOUT;
    let mut expected_instance: Option<PidLockInfo> = None;
    loop {
        let info = read_running_lock(home)?;
        if let Some(expected) = &expected_instance {
            if !is_same_pid_lock(expected, &info) {
                return Err(TargetError::new(
                    "DAEMON_REPLACED",
                    format!(
                        "supervisor changed for {}; refusing to follow PID {}",
                        home.display(),
                        info.pid
                    ),
                ));
            }
        } else {
            expected_instance = Some(info.clone());
        }
        if let Some(listen) = info.listen.clone() {
            let listen = normalize_host_target(&listen)?;
            return Ok((info, listen));
        }
        if Instant::now() >= deadline {
            return Err(TargetError::new(
                "DAEMON_NOT_READY",
                format!(
                    "daemon pid {} remains running but is not ready (home: {})",
                    info.pid,
                    home.display()
                ),
            ));
        }
        thread::sleep(DAEMON_READY_POLL_INTERVAL);
    }
}

pub fn resolve_connection_target(
    target: &DaemonTarget,
) -> Result<DaemonConnectionTarget, TargetError> {
    resolve_connection_target_with_env(target, |name| env::var(name).ok())
}

pub fn resolve_connection_target_with_env(
    target: &DaemonTarget,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<DaemonConnectionTarget, TargetError> {
    match target {
        DaemonTarget::Endpoint { host } => Ok(DaemonConnectionTarget {
            listen: normalize_host_target(host)?,
            client_home: resolve_home(env_var("PASEO_HOME").as_deref()),
        }),
        DaemonTarget::Instance { home } => {
            let (_info, listen) = running_daemon_listen(home)?;
            Ok(DaemonConnectionTarget {
                listen,
                client_home: home.clone(),
            })
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum DaemonTransport {
    /// WebSocket authority and request path (including any remaining query).
    Tcp {
        authority: String,
        path: String,
        tls: bool,
    },
    /// WebSocket over a Unix socket at request path /ws.
    Unix { socket_path: PathBuf },
    /// WebSocket over a Windows named pipe at request path /ws.
    Pipe { path: String },
    /// WebSocket over an SSH stdio tunnel.
    Ssh {
        user: Option<String>,
        host: String,
        ssh_port: Option<u16>,
        daemon_port: u16,
    },
    /// End-to-end encrypted WebSocket over the relay of a pairing link.
    Relay(Box<paseo_relay::Offer>),
}

#[derive(Clone, PartialEq, Eq)]
pub struct DaemonEndpoint {
    pub transport: DaemonTransport,
    pub password: Option<String>,
    /// The token of an invitation to redeem.
    pub invite: Option<String>,
    pub local: bool,
}

impl fmt::Debug for DaemonTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Other query parameters and SSH usernames may also contain secrets.
        f.write_str(match self {
            Self::Tcp { .. } => "Tcp",
            Self::Unix { .. } => "Unix",
            Self::Pipe { .. } => "Pipe",
            Self::Ssh { .. } => "Ssh",
            Self::Relay(_) => "Relay",
        })
    }
}

impl fmt::Debug for DaemonEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonEndpoint")
            .field("transport", &self.transport)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("invite", &self.invite.as_ref().map(|_| "[REDACTED]"))
            .field("local", &self.local)
            .finish()
    }
}

fn invalid_endpoint() -> TargetError {
    TargetError::new("TARGET_INVALID", "Invalid daemon endpoint")
}

fn port_number(raw: &str) -> Result<u16, TargetError> {
    if raw.len() > 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_endpoint());
    }
    raw.parse()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(invalid_endpoint)
}

fn decode_component(raw: &str, query: bool) -> Result<String, TargetError> {
    let mut bytes = raw.bytes();
    let mut result = Vec::with_capacity(raw.len());
    while let Some(b) = bytes.next() {
        match b {
            b'+' if query => result.push(b' '),
            b'%' => {
                let mut digit = || {
                    bytes
                        .next()
                        .and_then(|c| char::from(c).to_digit(16))
                        .ok_or_else(invalid_endpoint)
                };
                result.push((digit()? * 16 + digit()?) as u8);
            }
            _ => result.push(b),
        }
    }
    String::from_utf8(result).map_err(|_| invalid_endpoint())
}

fn parse_authority(raw: &str) -> Result<(String, Option<u16>), TargetError> {
    if let Some(rest) = raw.strip_prefix('[') {
        let (ip, suffix) = rest.split_once(']').ok_or_else(invalid_endpoint)?;
        let ip = ip
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| invalid_endpoint())?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(port_number(
                suffix.strip_prefix(':').ok_or_else(invalid_endpoint)?,
            )?)
        };
        return Ok((format!("[{ip}]"), port));
    }
    let (host, port) = match raw.split_once(':') {
        Some((host, port)) => (host, Some(port_number(port)?)),
        None => (raw, None),
    };
    if host.is_empty()
        || host.starts_with(['-', '.'])
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(invalid_endpoint());
    }
    if host.contains('.')
        && host.bytes().all(|b| b == b'.' || b.is_ascii_digit())
        && host.parse::<std::net::Ipv4Addr>().is_err()
    {
        return Err(invalid_endpoint());
    }
    Ok((host.to_owned(), port))
}

/// A daemon target as others may see it: without credentials, or what else a pairing link holds.
pub fn describe_target(target: &str) -> String {
    match paseo_relay::Offer::parse(target) {
        Some(Ok((offer, _))) => offer.description(),
        Some(Err(_)) => "<invalid endpoint>".to_owned(),
        None => target.split('?').next().unwrap_or_default().to_owned(),
    }
}

/// The target with the password its daemon asks for. A password in the target itself wins.
pub fn target_with_password(target: &str, password: &str) -> String {
    let has_own = || parse_daemon_endpoint(target).is_ok_and(|own| own.password.is_some());
    if password.is_empty() || has_own() {
        return target.to_owned();
    }
    if let Some(Ok((offer, _))) = paseo_relay::Offer::parse(target) {
        return offer.uri(Some(password));
    }
    let separator = if target.contains('?') { '&' } else { '?' };
    let mut target = format!("{target}{separator}password=");
    for byte in password.bytes() {
        if byte.is_ascii_alphanumeric() || b"*-._".contains(&byte) {
            target.push(byte as char);
        } else {
            target.push_str(&format!("%{byte:02X}"));
        }
    }
    target
}

/// Parse a daemon target without resolving DNS or opening a connection.
pub fn parse_daemon_endpoint(input: &str) -> Result<DaemonEndpoint, TargetError> {
    parse_endpoint_with_home(input, user_home)
}

fn parse_endpoint_with_home(
    input: &str,
    home: impl FnOnce() -> PathBuf,
) -> Result<DaemonEndpoint, TargetError> {
    let input = input.trim();
    if input.contains(['\0', '\r', '\n']) {
        return Err(invalid_endpoint());
    }
    if let Some(offer) = paseo_relay::Offer::parse(input) {
        let (mut offer, password) = offer.map_err(|_| invalid_endpoint())?;
        return Ok(DaemonEndpoint {
            invite: offer.invite.take(),
            transport: DaemonTransport::Relay(Box::new(offer)),
            password,
            local: false,
        });
    }
    if input.starts_with('/') || input.starts_with("~/") || input.starts_with("unix://") {
        let path = input.strip_prefix("unix://").unwrap_or(input);
        if path.is_empty() || path == "~" {
            return Err(invalid_endpoint());
        }
        return Ok(DaemonEndpoint {
            transport: DaemonTransport::Unix {
                socket_path: match path.strip_prefix("~/") {
                    Some(rest) => home().join(rest.trim_start_matches('/')),
                    None => PathBuf::from(path),
                },
            },
            password: None,
            invite: None,
            local: true,
        });
    }
    if input.starts_with("pipe://") || input.starts_with(r"\\.\pipe\") {
        let path = input.strip_prefix("pipe://").unwrap_or(input);
        if path.is_empty() {
            return Err(invalid_endpoint());
        }
        return Ok(DaemonEndpoint {
            transport: DaemonTransport::Pipe {
                path: path.to_owned(),
            },
            password: None,
            invite: None,
            local: true,
        });
    }
    if input.contains('#') {
        return Err(invalid_endpoint());
    }
    let (scheme, rest) = input.split_once("://").unwrap_or(("", input));
    if !matches!(scheme, "" | "tcp" | "ws" | "wss" | "ssh") || input.starts_with("://") {
        return Err(invalid_endpoint());
    }
    let websocket = matches!(scheme, "ws" | "wss");
    let mut tcp_ssl = None;
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = address.split_at(address.find('/').unwrap_or(address.len()));
    if (scheme.is_empty() && !path.is_empty()) || (!websocket && !matches!(path, "" | "/")) {
        return Err(invalid_endpoint());
    }

    let mut password = None;
    let mut invite: Option<String> = None;
    let mut daemon_port = None;
    let mut retained = Vec::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match decode_component(key, true)?.as_str() {
            "password" if password.is_none() => password = Some(decode_component(value, true)?),
            "invite" if invite.is_none() => invite = Some(decode_component(value, true)?),
            "daemonPort" if scheme == "ssh" && daemon_port.is_none() => {
                daemon_port = Some(port_number(&decode_component(value, true)?)?)
            }
            _ if matches!(scheme, "ssh" | "") => return Err(invalid_endpoint()),
            "password" => {}
            "ssl" if scheme == "tcp" && tcp_ssl.is_none() => {
                tcp_ssl = Some(decode_component(value, true)? == "true");
            }
            _ if websocket => retained.push(pair),
            _ => {}
        }
    }
    if !websocket {
        password = password.filter(|s| !s.is_empty())
    }
    let invite = invite.filter(|s| !s.is_empty());
    if scheme == "ssh" {
        let (user, server) = if let Some((name, server)) = authority.split_once('@') {
            if name.contains(':') {
                return Err(invalid_endpoint());
            }
            let user = decode_component(name, false)?;
            if user.is_empty()
                || user.starts_with('-')
                || user.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(invalid_endpoint());
            }
            (Some(user), server)
        } else {
            (None, authority)
        };
        let (host, ssh_port) = parse_authority(server)?;
        return Ok(DaemonEndpoint {
            transport: DaemonTransport::Ssh {
                user,
                host: host.trim_matches(['[', ']']).to_owned(),
                ssh_port,
                daemon_port: daemon_port.unwrap_or(6767),
            },
            password,
            invite,
            local: false,
        });
    }

    let (host, port) = if authority.bytes().all(|b| b.is_ascii_digit()) {
        ("127.0.0.1".to_owned(), Some(port_number(authority)?))
    } else {
        parse_authority(authority)?
    };
    let host = host.to_ascii_lowercase();
    let local = host == "localhost"
        || host.ends_with(".localhost")
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    let tls = scheme == "wss" || tcp_ssl == Some(true);
    let authority = match port {
        Some(443) if tls => host,
        Some(port) => format!("{host}:{port}"),
        None if websocket => host,
        None => return Err(invalid_endpoint()),
    };
    let mut path = if matches!(path, "" | "/") {
        "/ws".to_owned()
    } else {
        path.to_owned()
    };
    if !retained.is_empty() {
        path.push('?');
        path.push_str(&retained.join("&"))
    }
    Ok(DaemonEndpoint {
        transport: DaemonTransport::Tcp {
            authority,
            path,
            tls,
        },
        password,
        invite,
        local,
    })
}

/// Arguments following the ssh executable for a parsed SSH target.
pub fn ssh_tunnel_args(
    user: Option<&str>,
    host: &str,
    ssh_port: Option<u16>,
    daemon_port: u16,
) -> Vec<String> {
    let mut args = [
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ExitOnForwardFailure=yes",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if let Some(port) = ssh_port {
        args.extend(["-p".into(), port.to_string()])
    }
    args.extend([
        "-W".into(),
        format!("127.0.0.1:{daemon_port}"),
        match user {
            Some(user) => format!("{user}@{host}"),
            None => host.to_owned(),
        },
    ]);
    args
}

// Listener equivalence is narrower than locality, but includes wildcard binds.
fn listener_key(authority: &str, tls: bool) -> Option<(String, u16)> {
    let (host, port) = parse_authority(authority).ok()?;
    let host = match host.as_str() {
        "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]" => "localhost".to_owned(),
        _ => host,
    };
    Some((host, port.unwrap_or(if tls { 443 } else { 80 })))
}

/// Compare with the daemon's published paseo.pid listen value.
pub fn endpoint_matches_published_listen(
    endpoint: &DaemonEndpoint,
    published_listen: &str,
) -> bool {
    let listen = published_listen.trim();
    if listen.starts_with("ws://") || listen.starts_with("wss://") {
        return false;
    }
    let Ok(published) = parse_daemon_endpoint(listen) else {
        return false;
    };
    match (&endpoint.transport, &published.transport) {
        (DaemonTransport::Unix { socket_path: a }, DaemonTransport::Unix { socket_path: b }) => {
            matches!(
                (std::path::absolute(a), std::path::absolute(b)),
                (Ok(a), Ok(b)) if a == b
            )
        }
        // Windows compares the names of pipes without case.
        (DaemonTransport::Pipe { path: a }, DaemonTransport::Pipe { path: b }) => {
            a.eq_ignore_ascii_case(b)
        }
        (
            DaemonTransport::Tcp {
                authority: a,
                tls: at,
                ..
            },
            DaemonTransport::Tcp {
                authority: b,
                tls: bt,
                ..
            },
        ) => listener_key(a, *at) == listener_key(b, *bt),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_endpoints_preserve_connection_options_without_logging_secrets() {
        let home = tempfile::tempdir().unwrap();
        for raw in [
            "host:42?password=secret",
            "tcp://host:42?password=secret",
            "ws://host/custom?password=secret",
            "ws://host",
            "ssh://user@host?daemonPort=42&password=secret",
            "unix://relative",
        ] {
            let target = select_daemon_target(None, None, false, |key| {
                (key == "PASEO_HOST").then(|| raw.to_owned())
            })
            .unwrap();
            let resolved = resolve_connection_target_with_env(&target, |key| {
                (key == "PASEO_HOME").then(|| home.path().to_str().unwrap().to_owned())
            })
            .unwrap();
            assert_eq!(
                parse_daemon_endpoint(&resolved.listen),
                parse_daemon_endpoint(raw)
            );
            assert!(!format!("{target:?} {resolved:?}").contains("secret"));
        }
        assert_eq!(normalize_host_target("ws://host:42").unwrap(), "host:42");
        assert_eq!(normalize_host_target("42").unwrap(), "127.0.0.1:42");
    }

    #[test]
    fn tcp_and_ws_forms() {
        for (raw, authority, path, local) in [
            (" 4321 ", "127.0.0.1:4321", "/ws", true),
            (
                "build-box.example.:6767",
                "build-box.example.:6767",
                "/ws",
                false,
            ),
            ("[::1]:4321", "[::1]:4321", "/ws", true),
            (
                "tcp://[2001:db8::1]:443/?ssl=false",
                "[2001:db8::1]:443",
                "/ws",
                false,
            ),
            ("tcp://localhost:6767", "localhost:6767", "/ws", true),
            ("ws://Host", "host", "/ws", false),
            ("ws://[::1]/", "[::1]", "/ws", true),
            (
                "ws://x.LOCALHOST:22/custom?a=1&password=test&b=2",
                "x.localhost:22",
                "/custom?a=1&b=2",
                true,
            ),
            ("127.0.1.2:42", "127.0.1.2:42", "/ws", true),
            ("192.168.1.12:6767", "192.168.1.12:6767", "/ws", false),
            ("notlocalhost:22", "notlocalhost:22", "/ws", false),
        ] {
            let endpoint = parse_daemon_endpoint(raw).unwrap();
            assert_eq!(endpoint.local, local, "{raw}");
            assert_eq!(
                endpoint.transport,
                DaemonTransport::Tcp {
                    authority: authority.into(),
                    path: path.into(),
                    tls: false,
                },
                "{raw}"
            );
        }
    }

    #[test]
    fn named_pipes() {
        for raw in [r"\\.\pipe\paseo", r"pipe://\\.\pipe\paseo"] {
            let endpoint = parse_daemon_endpoint(raw).unwrap();
            let path = r"\\.\pipe\paseo".to_owned();
            assert_eq!(endpoint.transport, DaemonTransport::Pipe { path }, "{raw}");
            assert!(endpoint.local, "{raw}");
            assert_eq!(normalize_host_target(raw).unwrap(), raw);
            let same = |listen| endpoint_matches_published_listen(&endpoint, listen);
            assert!(same(r"\\.\pipe\Paseo"), "{raw}");
            assert!(!same(r"\\.\pipe\other"), "{raw}");
        }
        assert!(parse_daemon_endpoint("pipe://").is_err());
    }

    #[test]
    fn credentials_are_decoded_and_redacted() {
        for base in ["tcp://host:42", "ws://host/custom", "ssh://deploy@host"] {
            let endpoint =
                parse_daemon_endpoint(&format!("{base}?pass%77ord=+secret+%2B%26%3D%C3%A9%0A"))
                    .unwrap();
            assert_eq!(endpoint.password.as_deref(), Some(" secret +&=é\n"));
            assert!(!format!("{endpoint:?}").contains("secret"));
            assert!(!format!("{:?}", endpoint.transport).contains("secret"));
        }
    }

    #[test]
    fn ssh_target_and_argv() {
        let endpoint = parse_daemon_endpoint(
            "ssh://first.last%2Bci@[2001:db8::1]:2222/?daemonPort=7777&password=test",
        )
        .unwrap();
        assert!(!endpoint.local);
        assert_eq!(
            endpoint.transport,
            DaemonTransport::Ssh {
                user: Some("first.last+ci".into()),
                host: "2001:db8::1".into(),
                ssh_port: Some(2222),
                daemon_port: 7777
            }
        );
        let endpoint = parse_daemon_endpoint("ssh://localhost").unwrap();
        assert!(!endpoint.local);
        assert_eq!(
            endpoint.transport,
            DaemonTransport::Ssh {
                user: None,
                host: "localhost".into(),
                ssh_port: None,
                daemon_port: 6767
            }
        );
        let prefix = "-T -o BatchMode=yes -o ConnectTimeout=10 -o ClearAllForwardings=yes -o ExitOnForwardFailure=yes";
        assert_eq!(
            ssh_tunnel_args(Some("deploy"), "build-box", Some(2222), 7777),
            format!("{prefix} -p 2222 -W 127.0.0.1:7777 deploy@build-box")
                .split_whitespace()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            ssh_tunnel_args(None, "my_ssh-alias", None, 6767),
            format!("{prefix} -W 127.0.0.1:6767 my_ssh-alias")
                .split_whitespace()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rejects_invalid_targets_without_echoing_input() {
        for raw in [
            "",
            "host",
            "0",
            "host:65536",
            "host:+1",
            "-host:1",
            "host:000001",
            "[xyz]:1",
            "::1:42",
            "999.0.0.1:1",
            "host/path:42",
            "host?password=secret:42",
            "host#secret:42",
            "alice:secret@localhost:6767",
            "unix://",
            "~",
            "pipe://",
            r"C:\Users\socket",
            "relay://host:42/server?password=secret",
            "https://app.paseo.sh/#offer=secret",
            "ws://host#connect=secret",
            "http://host:42",
            "tcp://host",
            "tcp://host:0",
            "tcp://host:1/path",
            "tcp://host:1#secret",
            "tcp://user@host:1",
            "ws://user:secret@host",
            "ws:///ws",
            "ws://host:65536",
            "ws://host#secret",
            "ssh://",
            "ssh://-bad",
            "ssh://user:secret@host",
            "ssh://user@-bad",
            "ssh://%2Dbad@host",
            "ssh://bad%20user@host",
            "ssh://bad host",
            "ssh://host/path",
            "ssh://host#secret",
            "ssh://host?unknown=secret",
            "ssh://host:0",
            "ssh://host:65536",
            "ssh://host?daemonPort=0",
            "ssh://host?daemonPort=65536",
            "ssh://host?daemonPort=1&daemonPort=2",
            "ssh://host?password=&password=secret",
        ] {
            let err = parse_daemon_endpoint(raw).expect_err(raw);
            assert!(!format!("{err:?}").contains("secret"));
        }
    }

    #[test]
    fn tls_targets_round_trip() {
        for (raw, authority, path, password) in [
            ("wss://host", "host", "/ws", None),
            ("tcp://host:6767?ssl=true", "host:6767", "/ws", None),
            (
                "tcp://host:443?password=test&ssl=true",
                "host",
                "/ws",
                Some("test"),
            ),
            (
                "wss://host:8443/custom?password=test&x=1",
                "host:8443",
                "/custom?x=1",
                Some("test"),
            ),
        ] {
            let endpoint = parse_daemon_endpoint(raw).unwrap();
            assert_eq!(
                endpoint.transport,
                DaemonTransport::Tcp {
                    authority: authority.into(),
                    path: path.into(),
                    tls: true
                }
            );
            assert_eq!(endpoint.password.as_deref(), password);
            assert_eq!(
                parse_daemon_endpoint(&normalize_host_target(raw).unwrap()).unwrap(),
                endpoint
            );
        }
        for raw in [
            "host:443",
            "tcp://host:443?ssl=1",
            "tcp://host:443?ssl=True",
            "tcp://host:443?ssl=false&ssl=true",
            "ws://host:443",
        ] {
            assert!(matches!(
                parse_daemon_endpoint(raw).unwrap().transport,
                DaemonTransport::Tcp { tls: false, .. }
            ));
        }
        let endpoint = parse_daemon_endpoint("wss://localhost").unwrap();
        assert!(endpoint_matches_published_listen(&endpoint, "443"));
        assert!(!endpoint_matches_published_listen(&endpoint, "80"));
    }

    #[test]
    fn published_tcp_listener() {
        for raw in [
            "127.0.0.1:6767",
            "localhost:6767",
            "tcp://127.0.0.1:6767",
            "ws://[::1]:6767/custom?password=secret",
        ] {
            let endpoint = parse_daemon_endpoint(raw).unwrap();
            for listen in [
                "6767",
                "127.0.0.1:6767",
                "localhost:6767",
                "tcp://127.0.0.1:6767",
                "[::1]:6767",
                "0.0.0.0:6767",
                "[::]:6767",
            ] {
                assert!(endpoint_matches_published_listen(&endpoint, listen));
            }
            for listen in [
                "6768",
                "example.com:6767",
                "127.0.0.2:6767",
                "a.localhost:6767",
                "unix://foo",
                "invalid",
            ] {
                assert!(!endpoint_matches_published_listen(&endpoint, listen));
            }
        }
        assert!(endpoint_matches_published_listen(
            &parse_daemon_endpoint("ws://localhost").unwrap(),
            "80"
        ));
        assert!(!endpoint_matches_published_listen(
            &parse_daemon_endpoint("ssh://localhost").unwrap(),
            "6767"
        ));
    }

    #[test]
    fn unix_paths_preserve_fragment_and_query_characters() {
        let listen = "/tmp/paseo#dev.sock";
        let target = normalize_host_target(listen).unwrap();
        let endpoint = parse_daemon_endpoint(&target).unwrap();
        assert!(endpoint_matches_published_listen(&endpoint, listen));
        assert!(!endpoint_matches_published_listen(&endpoint, "/tmp/paseo"));

        for input in [
            "/tmp/p#dev?password=x",
            "~/p#dev?password=x",
            "unix:///tmp/p#dev?password=x",
        ] {
            let endpoint = parse_endpoint_with_home(input, || "/tmp".into()).unwrap();
            assert_eq!(endpoint.password, None);
            assert_eq!(
                endpoint.transport,
                DaemonTransport::Unix {
                    socket_path: "/tmp/p#dev?password=x".into()
                }
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_unix_endpoint_matches_absolute_published_path() {
        let endpoint = parse_daemon_endpoint("unix://p.sock").unwrap();
        let published = env::current_dir().unwrap().join("p.sock");
        assert!(endpoint_matches_published_listen(
            &endpoint,
            published.to_str().unwrap()
        ));
    }

    #[test]
    fn unix_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.sock");
        let raw = path.to_str().unwrap();
        let uri = format!("unix://{raw}");
        for input in [raw, &uri] {
            let endpoint = parse_daemon_endpoint(input).unwrap();
            assert!(endpoint.local);
            assert_eq!(
                endpoint.transport,
                DaemonTransport::Unix {
                    socket_path: path.clone()
                }
            );
            assert!(endpoint_matches_published_listen(&endpoint, raw));
            assert!(endpoint_matches_published_listen(&endpoint, &uri));
            assert!(!endpoint_matches_published_listen(
                &endpoint,
                "unix://other"
            ));
        }
        for input in ["~/p.sock", "unix://~/p.sock"] {
            assert_eq!(
                parse_endpoint_with_home(input, || dir.path().to_owned())
                    .unwrap()
                    .transport,
                DaemonTransport::Unix {
                    socket_path: path.clone()
                }
            );
        }
        assert_eq!(
            parse_daemon_endpoint("unix://relative").unwrap().transport,
            DaemonTransport::Unix {
                socket_path: "relative".into()
            }
        );
    }
}
