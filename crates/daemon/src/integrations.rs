//! External tools and services the daemon reads workspace and account state
//! from, injectable so tests never touch the network, the real GitHub CLI login
//! or the user's Claude credentials.
//!
//! Production uses [`DaemonIntegrations::default`]: `gh` from `PATH`, a 5 s git
//! re-check cadence and [`SystemClaudeUsageBackend`], which reads Claude Code's
//! OAuth login the way upstream's `claude-usage-source` plugin does and calls
//! the OAuth usage endpoint through `curl`.

use futures_util::future::BoxFuture;
use paseo_protocol::{TunnelAvailability, TunnelStability, TunnelTarget};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::agent::AttentionNotification;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::services::process::run_bounded;

/// Upstream `CLAUDE_KEYCHAIN_SERVICE`.
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// Upstream `CLAUDE_KEYCHAIN_FALLBACK_ACCOUNT`.
const CLAUDE_KEYCHAIN_FALLBACK_ACCOUNT: &str = "claude-code-user";
/// Upstream `CLAUDE_KEYCHAIN_TIMEOUT_MS`.
const CLAUDE_KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Upstream `CLAUDE_OAUTH_BETA`.
const CLAUDE_OAUTH_BETA: &str = "oauth-2025-04-20";
/// Upstream aborts each OAuth API call after 15 s.
const CLAUDE_OAUTH_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_GIT_POLL_INTERVAL: Duration = Duration::from_secs(5);

pub use crate::services::structured_generation::GenerationSelection;

pub struct CommitMessageRequest {
    pub cwd: PathBuf,
    pub prompt: String,
    /// Automatic-generation fallback from the connection's focused agent when
    /// its cwd matches the request's cwd (upstream `currentSelection`).
    pub selection: Option<GenerationSelection>,
}

#[derive(Debug)]
pub struct CommitMessageError(pub String);

impl fmt::Display for CommitMessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CommitMessageError {}

pub trait CommitMessageGenerator: Send + Sync {
    fn generate(&self, request: CommitMessageRequest) -> Result<String, CommitMessageError>;

    /// The production CLI also honors per-daemon provider overrides.
    fn generate_in_daemon(
        &self,
        request: CommitMessageRequest,
        _home: &Path,
    ) -> Result<String, CommitMessageError> {
        self.generate(request)
    }
}

pub struct ClaudeCliCommitMessageGenerator;
pub struct OfflineCommitMessageGenerator;

impl CommitMessageGenerator for OfflineCommitMessageGenerator {
    fn generate(&self, _: CommitMessageRequest) -> Result<String, CommitMessageError> {
        Err(CommitMessageError(
            "Commit message generation disabled".into(),
        ))
    }
}

/// Receives agent alerts after push lease and preference filtering.
/// Implementations should queue any blocking network work off the runtime.
pub trait PushSender: Send + Sync {
    fn send(&self, tokens: &[String], notification: &AttentionNotification);

    /// Transports with delivery tickets can report permanently invalid tokens.
    fn send_with_revocation(
        &self,
        tokens: &[String],
        notification: &AttentionNotification,
        _revoke: Arc<dyn Fn(&str) + Send + Sync>,
    ) {
        self.send(tokens, notification);
    }
}

pub struct NoopPushSender;

impl PushSender for NoopPushSender {
    fn send(&self, _: &[String], _: &AttentionNotification) {}
}

const EXPO_PUSH_URL: &str = "https://exp.host/--/api/v2/push/send";
const EXPO_BATCH_SIZE: usize = 100;
const EXPO_TIMEOUT: Duration = Duration::from_secs(15);

struct ExpoPushSender;

impl PushSender for ExpoPushSender {
    fn send(&self, tokens: &[String], notification: &AttentionNotification) {
        self.send_with_revocation(tokens, notification, Arc::new(|_| {}));
    }

    fn send_with_revocation(
        &self,
        tokens: &[String],
        notification: &AttentionNotification,
        revoke: Arc<dyn Fn(&str) + Send + Sync>,
    ) {
        for batch in tokens.chunks(EXPO_BATCH_SIZE) {
            let batch = batch.to_vec();
            let notification = notification.clone();
            let revoke = Arc::clone(&revoke);
            tokio::task::spawn_blocking(move || {
                if let Err(error) = send_expo_batch(&batch, &notification, &*revoke) {
                    tracing::error!(%error, "Failed to send Expo push notifications");
                }
            });
        }
    }
}

fn expo_body(tokens: &[String], notification: &AttentionNotification) -> Value {
    Value::Array(
        tokens
            .iter()
            .map(|token| {
                json!({
                    "to": token,
                    "title": notification.title,
                    "body": notification.body,
                    "data": notification.data,
                    "sound": "default",
                    "priority": "high",
                })
            })
            .collect(),
    )
}

fn send_expo_batch(
    tokens: &[String],
    notification: &AttentionNotification,
    revoke: &dyn Fn(&str),
) -> Result<(), String> {
    // Keep push tokens and notification content out of argv.
    let body = expo_body(tokens, notification).to_string();
    let output = run_bounded(
        Path::new("curl"),
        &[
            "--disable",
            "--silent",
            "--max-time",
            &EXPO_TIMEOUT.as_secs().to_string(),
            "--header",
            "Content-Type: application/json",
            "--header",
            "Accept: application/json",
            "--data-binary",
            "@-",
            "--suppress-connect-headers",
            "--dump-header",
            "-",
            EXPO_PUSH_URL,
        ],
        Path::new("/"),
        &[],
        Some(body.as_bytes()),
        EXPO_TIMEOUT + Duration::from_secs(5),
    )
    .map_err(|error| error.to_string())?;
    if !output.success {
        return Err(format!("curl failed with exit code {:?}", output.code));
    }
    let response = parse_http_response(&output.stdout).ok_or("Missing Expo HTTP response")?;
    if !(200..300).contains(&response.status) {
        return Err(format!("Expo returned HTTP {}", response.status));
    }
    let result: Value = serde_json::from_str(&response.body).map_err(|error| error.to_string())?;
    let tickets = result["data"].as_array().ok_or("Missing Expo tickets")?;
    for (token, ticket) in tokens.iter().zip(tickets) {
        if ticket["status"] == "error" {
            let code = ticket["details"]["error"].as_str().unwrap_or("unknown");
            tracing::error!(code, "Expo rejected a push notification");
            if matches!(code, "DeviceNotRegistered" | "InvalidCredentials") {
                revoke(token);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub enum TunnelEvent {
    Connecting {
        detail: Option<String>,
    },
    Ready {
        url: String,
        stability: Option<TunnelStability>,
        detail: Option<String>,
    },
    Reconnecting {
        reason: Option<String>,
    },
    Error {
        message: String,
        recoverable: bool,
    },
    Closed {
        reason: Option<String>,
    },
}
pub type TunnelSink = Arc<dyn Fn(TunnelEvent) + Send + Sync>;

pub trait TunnelHandle: Send + Sync {
    fn close(&self) -> BoxFuture<'_, Result<(), String>>;
}

pub trait TunnelProvider: Send + Sync {
    fn id(&self) -> &str;
    fn plugin_id(&self) -> &str;
    fn label(&self) -> &str;
    fn description(&self) -> Option<&str> {
        None
    }
    fn docs_url(&self) -> Option<&str> {
        None
    }
    fn status(&self) -> BoxFuture<'_, Result<TunnelAvailability, String>>;
    fn open<'a>(
        &'a self,
        id: &'a str,
        target: &'a TunnelTarget,
        sink: TunnelSink,
    ) -> BoxFuture<'a, Result<Box<dyn TunnelHandle>, String>>;
}

/// Deterministic offline provider. Each open replays the configured sequence.
pub struct FakeTunnelProvider {
    id: String,
    status: TunnelAvailability,
    events: Vec<TunnelEvent>,
    opens: Mutex<Vec<(String, TunnelTarget)>>,
    closes: Arc<Mutex<Vec<String>>>,
}
impl FakeTunnelProvider {
    pub fn new(id: &str, status: TunnelAvailability, events: Vec<TunnelEvent>) -> Self {
        Self {
            id: id.into(),
            status,
            events,
            opens: Mutex::default(),
            closes: Arc::default(),
        }
    }
    pub fn opens(&self) -> Vec<(String, TunnelTarget)> {
        self.opens.lock().unwrap().clone()
    }
    pub fn closes(&self) -> Vec<String> {
        self.closes.lock().unwrap().clone()
    }
}
struct FakeHandle {
    id: String,
    closes: Arc<Mutex<Vec<String>>>,
}
impl TunnelHandle for FakeHandle {
    fn close(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.closes.lock().unwrap().push(self.id.clone());
            Ok(())
        })
    }
}
impl TunnelProvider for FakeTunnelProvider {
    fn id(&self) -> &str {
        &self.id
    }
    fn plugin_id(&self) -> &str {
        &self.id
    }
    fn label(&self) -> &str {
        &self.id
    }
    fn status(&self) -> BoxFuture<'_, Result<TunnelAvailability, String>> {
        Box::pin(async { Ok(self.status.clone()) })
    }
    fn open<'a>(
        &'a self,
        id: &'a str,
        target: &'a TunnelTarget,
        sink: TunnelSink,
    ) -> BoxFuture<'a, Result<Box<dyn TunnelHandle>, String>> {
        Box::pin(async move {
            self.opens.lock().unwrap().push((id.into(), target.clone()));
            for event in &self.events {
                sink(event.clone());
            }
            Ok(Box::new(FakeHandle {
                id: id.into(),
                closes: self.closes.clone(),
            }) as Box<dyn TunnelHandle>)
        })
    }
}

impl DaemonIntegrations {
    pub fn tunnel_providers(&self) -> Vec<Arc<dyn TunnelProvider>> {
        self.tunnels.clone()
    }

    pub(crate) fn default_push_sender() -> Arc<dyn PushSender> {
        Arc::new(ExpoPushSender)
    }
}

/// Polling and delivery intervals for change request watches.
#[derive(Clone, Debug)]
pub struct ChangeRequestWatchTiming {
    pub initial_delay: Duration,
    pub poll_interval: Duration,
    pub digest_window: Duration,
    pub retry_delay: Duration,
}

impl Default for ChangeRequestWatchTiming {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(25),
            poll_interval: Duration::from_secs(15),
            digest_window: Duration::from_secs(30),
            retry_delay: Duration::from_secs(30),
        }
    }
}

/// The daemon's external integrations.
#[derive(Clone)]
pub struct DaemonIntegrations {
    pub network_interfaces: Arc<dyn NetworkInterfaces>,
    pub tunnels: Vec<Arc<dyn TunnelProvider>>,
    /// The GitHub CLI used for pull-request and CI status. A path that cannot be
    /// spawned reads as upstream's `cli_missing` auth state.
    pub gh_program: PathBuf,
    /// OpenSSH client used to resolve SSH aliases with `-G`.
    pub ssh_program: PathBuf,
    /// GitLab CLI used to probe authentication.
    pub glab_program: PathBuf,
    /// Gitea, Forgejo and Codeberg CLI for status and checkout.
    pub tea_program: PathBuf,
    /// How often observed workspaces re-check their git state (branch, dirty,
    /// ahead/behind, diff stat) while a client subscribes to workspaces or to
    /// `checkout_status_update`.
    pub git_poll_interval: Duration,
    /// Used only for omitted or blank checkout commit messages.
    pub commit_message_generator: Arc<dyn CommitMessageGenerator>,
    /// Where Claude usage reports come from.
    pub claude_usage: Arc<dyn ClaudeUsageBackend>,
}

impl Default for DaemonIntegrations {
    fn default() -> Self {
        Self {
            network_interfaces: Arc::new(SystemNetworkInterfaces),
            tunnels: crate::services::tunnels::cli::providers(),
            gh_program: PathBuf::from("gh"),
            ssh_program: PathBuf::from("ssh"),
            glab_program: PathBuf::from("glab"),
            tea_program: PathBuf::from("tea"),
            git_poll_interval: DEFAULT_GIT_POLL_INTERVAL,
            commit_message_generator: Arc::new(ClaudeCliCommitMessageGenerator),
            claude_usage: Arc::new(SystemClaudeUsageBackend),
        }
    }
}

impl fmt::Debug for DaemonIntegrations {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonIntegrations")
            .field("gh_program", &self.gh_program)
            .field("ssh_program", &self.ssh_program)
            .field("glab_program", &self.glab_program)
            .field("tea_program", &self.tea_program)
            .field("git_poll_interval", &self.git_poll_interval)
            .finish_non_exhaustive()
    }
}

/// One Claude Code OAuth login (upstream `ClaudeCredentialRecord`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeCredentials {
    pub access_token: String,
    /// `claudeAiOauth.expiresAt`, milliseconds since the epoch.
    pub expires_at_ms: Option<i64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub account_uuid: Option<String>,
    pub organization_uuid: Option<String>,
    /// The login's locator as upstream serializes its route
    /// (`JSON.stringify(input.route)`), e.g.
    /// `{"store":"claude","path":"/Users/me/.claude/.credentials.json"}`. It
    /// identifies the login when the credentials carry no account ids.
    pub route: String,
}

/// One HTTP response from the Claude OAuth API.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeHttpResponse {
    pub status: u16,
    /// The `retry-after` header, when present.
    pub retry_after: Option<String>,
    pub body: String,
}

/// Reads Claude Code's login and calls the OAuth API. Both calls block and run
/// on the blocking pool.
pub trait ClaudeUsageBackend: Send + Sync + 'static {
    /// The current Claude Code login, or `None` when there is none to report.
    fn read_credentials(&self) -> Option<ClaudeCredentials>;

    /// The login that Claude Code finds with only the variables in `locator` (`HOME`, `USERPROFILE`,
    /// `USER`, `CLAUDE_CONFIG_DIR`, `CLAUDE_SECURESTORAGE_CONFIG_DIR`), for a provider configured with
    /// its own environment. A backend without such logins keeps the default.
    fn read_credentials_at(&self, locator: &BTreeMap<String, String>) -> Option<ClaudeCredentials> {
        let _ = locator;
        None
    }

    /// Pi's Anthropic login, found with only the variables in `locator` (`HOME`, `USERPROFILE`,
    /// `PI_CODING_AGENT_DIR`). A backend without such a login keeps the default.
    fn read_pi_credentials(&self, locator: &BTreeMap<String, String>) -> Option<ClaudeCredentials> {
        let _ = locator;
        None
    }

    /// `GET https://api.anthropic.com/api/oauth/<path>` with the login's
    /// bearer token. `Err` is a transport failure (no HTTP status).
    fn fetch(&self, path: &str, access_token: &str) -> Result<ClaudeHttpResponse, String>;
}

/// The production backend: the macOS Keychain item `Claude Code-credentials`
/// (with upstream's `CLAUDE_CONFIG_DIR` suffix), then
/// `$CLAUDE_CONFIG_DIR/.credentials.json` or `~/.claude/.credentials.json`,
/// and `curl` for the OAuth API so the token never appears on a command line.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClaudeUsageBackend;

impl ClaudeUsageBackend for SystemClaudeUsageBackend {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        let env = |key: &str| std::env::var(key).ok();
        if suppresses_local_claude_auth(&env) {
            return None;
        }
        read_local_claude_login(&env)
    }

    fn read_credentials_at(&self, locator: &BTreeMap<String, String>) -> Option<ClaudeCredentials> {
        read_local_claude_login(&|key: &str| locator.get(key).cloned())
    }

    fn read_pi_credentials(&self, locator: &BTreeMap<String, String>) -> Option<ClaudeCredentials> {
        let path = pi_auth_path(&|key: &str| locator.get(key).cloned())?;
        let text = std::fs::read_to_string(&path).ok()?;
        let route = format!(
            "{{\"store\":\"pi\",\"path\":{}}}",
            serde_json::Value::String(path.to_string_lossy().into_owned())
        );
        parse_pi_credentials(&text, route)
    }

    fn fetch(&self, path: &str, access_token: &str) -> Result<ClaudeHttpResponse, String> {
        if access_token
            .chars()
            .any(|ch| ch == '"' || ch == '\\' || ch.is_control())
        {
            return Err("Claude access token has an unexpected shape".to_owned());
        }
        // The header travels on stdin (`--config -`), never in argv.
        let config = format!(
            "header = \"Authorization: Bearer {access_token}\"\nheader = \"Accept: application/json\"\nheader = \"anthropic-beta: {CLAUDE_OAUTH_BETA}\"\n"
        );
        let url = format!("https://api.anthropic.com/api/oauth/{path}");
        let max_time = CLAUDE_OAUTH_TIMEOUT.as_secs().to_string();
        let args = claude_usage_curl_args(&url, &max_time);
        let output = run_bounded(
            Path::new("curl"),
            &args,
            Path::new("/"),
            &[],
            Some(config.as_bytes()),
            CLAUDE_OAUTH_TIMEOUT + Duration::from_secs(5),
        )
        .map_err(|error| format!("Claude usage request failed: {error}"))?;
        if !output.success {
            return Err(format!(
                "Claude usage request failed: {}",
                output.stderr.trim()
            ));
        }
        parse_http_response(&output.stdout)
            .ok_or_else(|| "Claude usage request returned no HTTP response".to_owned())
    }
}

/// `curl` arguments for the Claude OAuth API request. `-q` must be argv[0] so curl
/// ignores the user's `~/.curlrc` (e.g. `--trace` would log the stdin token to a file).
fn claude_usage_curl_args<'a>(url: &'a str, max_time: &'a str) -> Vec<&'a str> {
    vec![
        "-q",
        "--silent",
        "--show-error",
        "--max-time",
        max_time,
        "--config",
        "-",
        // Through an HTTPS proxy, curl would otherwise print the
        // proxy's CONNECT response block first.
        "--suppress-connect-headers",
        "--dump-header",
        "-",
        url,
    ]
}

/// Splits `curl --dump-header -` output into the final response's status,
/// `retry-after` header and body.
fn parse_http_response(raw: &str) -> Option<ClaudeHttpResponse> {
    let mut rest = raw;
    loop {
        let (head, body) = rest
            .split_once("\r\n\r\n")
            .or_else(|| rest.split_once("\n\n"))?;
        let mut lines = head.lines();
        let status_line = lines.next()?;
        let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
        // Interim (1xx) responses and a proxy's CONNECT response precede the
        // real one: the last header block wins.
        if body.starts_with("HTTP/") {
            rest = body;
            continue;
        }
        let retry_after = lines.find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("retry-after")
                .then(|| value.trim().to_owned())
        });
        return Some(ClaudeHttpResponse {
            status,
            retry_after,
            body: body.to_owned(),
        });
    }
}

fn read_local_claude_login(env: &dyn Fn(&str) -> Option<String>) -> Option<ClaudeCredentials> {
    if cfg!(target_os = "macos") {
        let route = claude_keychain_route(env);
        if let Some(credentials) = read_keychain_credentials(&route) {
            return Some(credentials);
        }
    }
    let path = claude_credentials_path(env)?;
    let text = std::fs::read_to_string(&path).ok()?;
    let route = format!(
        "{{\"store\":\"claude\",\"path\":{}}}",
        serde_json::Value::String(path.to_string_lossy().into_owned())
    );
    parse_claude_credentials(&text, route)
}

/// Upstream `shouldSuppressLocalClaudeAuth`, apart from its launch check: explicit env tokens or a non-Anthropic endpoint mean the local login is not
/// the one Claude runs with.
pub(crate) fn suppresses_local_claude_auth(env: &dyn Fn(&str) -> Option<String>) -> bool {
    let non_empty = |key: &str| env(key).is_some_and(|value| !value.trim().is_empty());
    if non_empty("CLAUDE_CODE_OAUTH_TOKEN")
        || non_empty("ANTHROPIC_API_KEY")
        || non_empty("ANTHROPIC_AUTH_TOKEN")
    {
        return true;
    }
    let enabled = |key: &str| {
        env(key).is_some_and(|value| {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        })
    };
    let foreign = env("ANTHROPIC_BASE_URL")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .is_some_and(|value| {
            !value
                .trim_end_matches('/')
                .eq_ignore_ascii_case("https://api.anthropic.com")
        });
    enabled("CLAUDE_CODE_USE_BEDROCK")
        || enabled("CLAUDE_CODE_USE_VERTEX")
        || enabled("CLAUDE_CODE_USE_FOUNDRY")
        || foreign
}

struct KeychainRoute {
    service: String,
    account: String,
}

/// Upstream `claudeKeychainRoute`.
fn claude_keychain_route(env: &dyn Fn(&str) -> Option<String>) -> KeychainRoute {
    let config_dir = match env("CLAUDE_SECURESTORAGE_CONFIG_DIR") {
        Some(value) => Some(value),
        None => env("CLAUDE_CONFIG_DIR"),
    }
    .filter(|value| !value.is_empty());
    let suffix = config_dir
        .map(|dir| {
            let normalized = dir.nfc().collect::<String>();
            format!("-{}", &sha256_hex(normalized.as_bytes())[..8])
        })
        .unwrap_or_default();
    KeychainRoute {
        service: format!("{CLAUDE_KEYCHAIN_SERVICE}{suffix}"),
        account: claude_keychain_account(env("USER").as_deref()),
    }
}

/// Upstream `claudeKeychainAccount`.
fn claude_keychain_account(user: Option<&str>) -> String {
    match user {
        Some(user)
            if !user.is_empty()
                && user
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) =>
        {
            user.to_owned()
        }
        _ => CLAUDE_KEYCHAIN_FALLBACK_ACCOUNT.to_owned(),
    }
}

/// Upstream `readClaudeKeychainCredentials`: the account-specific item, then
/// the legacy lookup.
fn read_keychain_credentials(route: &KeychainRoute) -> Option<ClaudeCredentials> {
    let lookups: [Vec<&str>; 2] = [
        vec![
            "find-generic-password",
            "-a",
            &route.account,
            "-w",
            "-s",
            &route.service,
        ],
        vec!["find-generic-password", "-w", "-s", &route.service],
    ];
    let locator = format!(
        "{{\"store\":\"keychain\",\"service\":{},\"account\":{}}}",
        serde_json::Value::String(route.service.clone()),
        serde_json::Value::String(route.account.clone())
    );
    for args in lookups {
        let Ok(output) = run_bounded(
            Path::new("security"),
            &args,
            Path::new("/"),
            &[],
            None,
            CLAUDE_KEYCHAIN_TIMEOUT,
        ) else {
            continue;
        };
        if !output.success {
            continue;
        }
        if let Some(credentials) = parse_claude_credentials(output.stdout.trim(), locator.clone()) {
            return Some(credentials);
        }
    }
    None
}

fn claude_credentials_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(dir) = env("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join(".credentials.json"));
    }
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|key| env(key).filter(|value| !value.is_empty()))?;
    Some(
        PathBuf::from(home)
            .join(".claude")
            .join(".credentials.json"),
    )
}

/// Upstream `piAuthPath`.
fn pi_auth_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let home = || {
        ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(|key| env(key).filter(|value| !value.is_empty()))
            .map(PathBuf::from)
    };
    let configured = env("PI_CODING_AGENT_DIR").unwrap_or_default();
    let directory = match configured.trim() {
        "" => home()?.join(".pi").join("agent"),
        "~" => home()?,
        value => match value.strip_prefix("~/") {
            Some(rest) => home()?.join(rest),
            None => std::path::absolute(value).ok()?,
        },
    };
    Some(directory.join("auth.json"))
}

/// The Anthropic OAuth login in Pi's `auth.json` (`{"anthropic":{"type":"oauth",...}}`); `None`
/// for an API key.
fn parse_pi_credentials(text: &str, route: String) -> Option<ClaudeCredentials> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let login = value.get("anthropic")?;
    if login.get("type")?.as_str()? != "oauth" {
        return None;
    }
    let access_token = login.get("access")?.as_str()?;
    (!access_token.is_empty()).then(|| ClaudeCredentials {
        access_token: access_token.to_owned(),
        expires_at_ms: login
            .get("expires")
            .and_then(serde_json::Value::as_f64)
            .map(|value| value as i64),
        route,
        ..ClaudeCredentials::default()
    })
}

/// Parses Claude Code's credential JSON (`{"claudeAiOauth":{...}}`); `None`
/// without an access token.
pub fn parse_claude_credentials(text: &str, route: String) -> Option<ClaudeCredentials> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let oauth = value.get("claudeAiOauth")?.as_object()?;
    let string = |key: &str| {
        oauth
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let access_token = string("accessToken").filter(|token| !token.is_empty())?;
    Some(ClaudeCredentials {
        access_token,
        expires_at_ms: oauth
            .get("expiresAt")
            .and_then(serde_json::Value::as_f64)
            .map(|value| value as i64),
        subscription_type: string("subscriptionType"),
        rate_limit_tier: string("rateLimitTier"),
        account_uuid: string("accountUuid").filter(|value| !value.is_empty()),
        organization_uuid: string("organizationUuid").filter(|value| !value.is_empty()),
        route,
    })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_logins_are_read_from_the_agent_directory() {
        let home = tempfile::tempdir().unwrap();
        let locator = |dir: Option<&str>| -> BTreeMap<String, String> {
            [("HOME", home.path().to_str()), ("PI_CODING_AGENT_DIR", dir)]
                .into_iter()
                .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
                .collect()
        };
        let read = |dir| SystemClaudeUsageBackend.read_pi_credentials(&locator(dir));
        let store = |dir: &str, login: serde_json::Value| {
            let path = home.path().join(dir).join("auth.json");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, json!({"anthropic": login}).to_string()).unwrap();
            path
        };
        assert_eq!(read(None), None);
        let path = store(
            ".pi/agent",
            json!({"type":"oauth","access":"token","refresh":"r","expires":1_800_000_000_000_i64}),
        );
        let found = read(Some(" ")).unwrap();
        assert_eq!(found, read(None).unwrap());
        assert_eq!(found.access_token, "token");
        assert_eq!(found.expires_at_ms, Some(1_800_000_000_000));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&found.route).unwrap(),
            json!({"store":"pi","path":path})
        );

        store("other", json!({"type":"oauth","access":"other"}));
        assert_eq!(read(Some("~/other")).unwrap().access_token, "other");
        let absolute = home.path().join("other");
        assert_eq!(read(absolute.to_str()).unwrap().access_token, "other");
        store("other", json!({"type":"api_key","key":"secret"}));
        assert_eq!(read(Some("~/other")), None);
    }

    #[test]
    fn expo_push_body_preserves_notification_data_and_token_order() {
        let data = json!({"serverId":"server", "agentId":"agent", "workspaceId":"space", "reason":"finished"});
        let notification = AttentionNotification {
            title: "Agent finished".into(),
            body: "Done".into(),
            data: serde_json::from_value(data.clone()).unwrap(),
        };
        let tokens: Vec<_> = (0..101)
            .map(|i| format!("ExponentPushToken[device-{i}]"))
            .collect();
        let batches: Vec<_> = tokens
            .chunks(EXPO_BATCH_SIZE)
            .map(|batch| expo_body(batch, &notification))
            .collect();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].as_array().unwrap().len(), 100);
        assert_eq!(batches[0][99]["to"], tokens[99]);
        assert_eq!(
            batches[1],
            json!([{
                "to":"ExponentPushToken[device-100]", "title":"Agent finished", "body":"Done",
                "data":data, "sound":"default", "priority":"high"
            }])
        );
    }

    #[test]
    fn claude_usage_curl_disables_curlrc_as_first_argument() {
        let args = claude_usage_curl_args("https://api.anthropic.com/api/oauth/usage", "30");
        assert_eq!(args.first().copied(), Some("-q"));
        assert!(args.windows(2).any(|pair| pair == ["--config", "-"]));
    }

    #[test]
    fn keychain_account_follows_claude_code() {
        assert_eq!(claude_keychain_account(Some("me.dev_1")), "me.dev_1");
        assert_eq!(claude_keychain_account(Some("me dev")), "claude-code-user");
        assert_eq!(claude_keychain_account(None), "claude-code-user");
    }

    #[test]
    fn keychain_service_hashes_the_config_dir() {
        let env = |key: &str| (key == "CLAUDE_CONFIG_DIR").then(|| "/tmp/claude".to_owned());
        let route = claude_keychain_route(&env);
        assert!(route.service.starts_with("Claude Code-credentials-"));
        assert_eq!(route.service.len(), "Claude Code-credentials-".len() + 8);
        let plain = claude_keychain_route(&|_: &str| None);
        assert_eq!(plain.service, "Claude Code-credentials");
    }

    #[test]
    fn keychain_service_hashes_the_nfc_config_dir() {
        for dir in ["caf\u{e9}", "cafe\u{301}"] {
            let env = |key: &str| (key == "CLAUDE_CONFIG_DIR").then(|| dir.to_owned());
            assert_eq!(
                claude_keychain_route(&env).service,
                "Claude Code-credentials-850f7dc4"
            );
        }
    }

    #[test]
    fn explicit_tokens_suppress_the_local_login() {
        let env = |key: &str| (key == "ANTHROPIC_API_KEY").then(|| "sk".to_owned());
        assert!(suppresses_local_claude_auth(&env));
        let env = |key: &str| {
            (key == "ANTHROPIC_BASE_URL").then(|| "https://api.anthropic.com/".to_owned())
        };
        assert!(!suppresses_local_claude_auth(&env));
        let env =
            |key: &str| (key == "ANTHROPIC_BASE_URL").then(|| "https://proxy.example".to_owned());
        assert!(suppresses_local_claude_auth(&env));
    }

    #[test]
    fn parses_credentials_and_http_responses() {
        let credentials = parse_claude_credentials(
            r#"{"claudeAiOauth":{"accessToken":"tok","expiresAt":1700000000000,"subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}}"#,
            "{}".to_owned(),
        )
        .expect("credentials");
        assert_eq!(credentials.access_token, "tok");
        assert_eq!(credentials.expires_at_ms, Some(1_700_000_000_000));
        assert_eq!(credentials.subscription_type.as_deref(), Some("max"));
        assert!(parse_claude_credentials(r#"{"claudeAiOauth":{}}"#, String::new()).is_none());

        let response = parse_http_response(
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/2 429\r\nRetry-After: 30\r\ncontent-type: x\r\n\r\n{}",
        )
        .expect("response");
        assert_eq!(response.status, 429);
        assert_eq!(response.retry_after.as_deref(), Some("30"));
        assert_eq!(response.body, "{}");

        let proxied = parse_http_response(
            "HTTP/1.1 200 Connection established\r\n\r\nHTTP/2 200\r\ncontent-type: application/json\r\n\r\n{\"five_hour\":null}",
        )
        .expect("proxied response");
        assert_eq!(proxied.status, 200);
        assert_eq!(proxied.body, "{\"five_hour\":null}");
    }
}

#[derive(Clone, Default)]
pub struct NetworkInterface {
    pub name: String,
    pub addrs: Vec<std::net::IpAddr>,
}

pub trait NetworkInterfaces: Send + Sync {
    fn list(&self) -> Vec<NetworkInterface>;
    fn detected_ip_override(&self) -> Option<std::net::IpAddr> {
        None
    }
}

#[derive(Default)]
pub struct OfflineNetworkInterfaces {
    pub interfaces: Vec<NetworkInterface>,
    pub detected_ip: Option<std::net::IpAddr>,
}

impl NetworkInterfaces for OfflineNetworkInterfaces {
    fn list(&self) -> Vec<NetworkInterface> {
        self.interfaces.clone()
    }
    fn detected_ip_override(&self) -> Option<std::net::IpAddr> {
        self.detected_ip
    }
}

struct SystemNetworkInterfaces;

impl NetworkInterfaces for SystemNetworkInterfaces {
    fn list(&self) -> Vec<NetworkInterface> {
        // Both tools print interface headers followed by indented inet/inet6 rows.
        let commands: &[(&str, &[&str])] = if cfg!(target_os = "linux") {
            &[
                ("/usr/sbin/ip", &["addr"]),
                ("/sbin/ip", &["addr"]),
                ("/usr/bin/ip", &["addr"]),
            ]
        } else {
            &[("/sbin/ifconfig", &["-a"])]
        };
        let Some(output) = commands.iter().find_map(|(path, args)| {
            std::process::Command::new(path)
                .args(*args)
                .output()
                .ok()
                .filter(|o| o.status.success())
        }) else {
            return Vec::new();
        };
        let mut result = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut words = line.split_whitespace();
            let Some(first) = words.next() else { continue };
            if !line.starts_with(char::is_whitespace) {
                let name = if first.trim_end_matches(':').parse::<usize>().is_ok() {
                    words.next().unwrap_or_default()
                } else {
                    first
                };
                result.push(NetworkInterface {
                    name: name.trim_end_matches(':').to_owned(),
                    addrs: Vec::new(),
                });
            } else if matches!(first, "inet" | "inet6")
                && let Some(interface) = result.last_mut()
                && let Some(value) = words.next()
                && let Ok(ip) = value.split(['/', '%']).next().unwrap_or_default().parse()
            {
                interface.addrs.push(ip);
            }
        }
        result
    }
}
