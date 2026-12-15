//! External tools and services the daemon reads workspace and account state
//! from, injectable so tests never touch the network, the real GitHub CLI login
//! or the user's Claude credentials.
//!
//! Production uses [`DaemonIntegrations::default`]: `gh` from `PATH`, a 5 s git
//! re-check cadence and [`SystemClaudeUsageBackend`], which reads Claude Code's
//! OAuth login the way upstream's `claude-usage-source` plugin does and calls
//! the OAuth usage endpoint through `curl`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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

pub struct CommitMessageRequest {
    pub cwd: PathBuf,
    pub prompt: String,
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
    fn send(&self, tokens: &[String], notification: &paseo_protocol::agent::AttentionNotification);
}

// The Claude OAuth GET backend cannot send Expo POST requests.
pub(crate) struct NoopPushSender;

impl PushSender for NoopPushSender {
    fn send(&self, _: &[String], _: &paseo_protocol::agent::AttentionNotification) {}
}

/// The daemon's external integrations.
#[derive(Clone)]
pub struct DaemonIntegrations {
    /// The GitHub CLI used for pull-request and CI status. A path that cannot be
    /// spawned reads as upstream's `cli_missing` auth state.
    pub gh_program: PathBuf,
    /// OpenSSH client used to resolve SSH aliases with `-G`.
    pub ssh_program: PathBuf,
    /// GitLab CLI used to probe authentication.
    pub glab_program: PathBuf,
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
            gh_program: PathBuf::from("gh"),
            ssh_program: PathBuf::from("ssh"),
            glab_program: PathBuf::from("glab"),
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
        if cfg!(target_os = "macos") {
            let route = claude_keychain_route(&env);
            if let Some(credentials) = read_keychain_credentials(&route) {
                return Some(credentials);
            }
        }
        let path = claude_credentials_path(&env)?;
        let text = std::fs::read_to_string(&path).ok()?;
        let route = format!(
            "{{\"store\":\"claude\",\"path\":{}}}",
            serde_json::Value::String(path.to_string_lossy().into_owned())
        );
        parse_claude_credentials(&text, route)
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
        let output = run_bounded(
            Path::new("curl"),
            &[
                "--silent",
                "--show-error",
                "--max-time",
                &max_time,
                "--config",
                "-",
                // Through an HTTPS proxy, curl would otherwise print the
                // proxy's CONNECT response block first.
                "--suppress-connect-headers",
                "--dump-header",
                "-",
                url.as_str(),
            ],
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

/// Upstream `shouldSuppressLocalClaudeAuth` for a daemon-wide (global) scope:
/// explicit env tokens or a non-Anthropic endpoint mean the local login is not
/// the one Claude runs with.
fn suppresses_local_claude_auth(env: &dyn Fn(&str) -> Option<String>) -> bool {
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
    let home = env("HOME").filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".claude")
            .join(".credentials.json"),
    )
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
