//! Listing and reading sessions that a provider keeps outside Paseo (upstream
//! `listImportableSessions` and `importSession`), for every provider but Claude.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use paseo_protocol::{AgentStreamEvent, AgentTimelineItem};
use serde_json::Value;

use super::acp::AcpFlavor;
use super::manifest::{ProviderKind, ResolvedProviderConfig, provider_env};
use crate::{ChildHistoryEntry, ProviderImageStore, SessionHistoryEntry};

mod session_files;
pub(super) use session_files::{Replay, omp_blobs, omp_children};

const PREVIEW_LENGTH: usize = 160;
/// Upstream never scans more sessions than this for one listing.
const MAX_SCAN: usize = 500;

/// What to list. `scan_limit` bounds how many sessions a search may look at.
#[derive(Clone, Debug)]
pub struct ImportListOptions {
    pub limit: usize,
    pub scan_limit: Option<usize>,
    pub cwd: Option<String>,
}

/// A session the provider offers for import.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportableSession {
    /// What an import names the session by: its id, or its file for Pi and OMP.
    pub handle: String,
    pub cwd: String,
    pub title: Option<String>,
    pub first_prompt_preview: Option<String>,
    pub last_prompt_preview: Option<String>,
    /// ISO 8601, when the provider knows it.
    pub last_activity_at: Option<String>,
}

/// A session read for import, with the identity and settings to resume it with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportedSession {
    pub session_id: String,
    pub native_handle: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub thinking_option_id: Option<String>,
    pub provider_options: serde_json::Map<String, Value>,
    pub history: Vec<SessionHistoryEntry>,
    /// What its subagents did.
    pub children: Vec<ChildHistoryEntry>,
}

/// Whether sessions of this kind of provider can be listed and imported here.
pub fn supports_session_import(kind: ProviderKind) -> bool {
    kind != ProviderKind::Claude
}

/// Pi and OMP keep their sessions in files, which are readable without the CLI.
pub fn session_import_needs_cli(kind: ProviderKind) -> bool {
    !matches!(kind, ProviderKind::Pi | ProviderKind::Omp)
}

/// Where providers that are other names of one CLI keep the same sessions (upstream
/// `nativeSessionStoreKey`). `None` when the sessions are the provider's own.
pub fn shared_session_store(provider: &ResolvedProviderConfig) -> Option<PathBuf> {
    if provider.kind != ProviderKind::Codex {
        return None;
    }
    codex_home(&provider.env)
}

/// Where Codex keeps its sessions, prompts and settings.
pub(super) fn codex_home(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let env = |key| provider_env(env, key).filter(|value| !value.is_empty());
    let home = env("CODEX_HOME").map(PathBuf::from).or_else(|| {
        let home = env(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        Some(
            home.map_or_else(std::env::home_dir, |home| Some(home.into()))?
                .join(".codex"),
        )
    })?;
    std::path::absolute(home).ok()
}

pub async fn list_importable_sessions(
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    match provider.kind {
        ProviderKind::Codex => super::codex::import::list(provider, options).await,
        ProviderKind::Copilot | ProviderKind::Antigravity | ProviderKind::GenericAcp => {
            super::acp::import::list(provider, options).await
        }
        ProviderKind::OpenCode => super::opencode::import::list(provider, options).await,
        ProviderKind::Pi | ProviderKind::Omp => {
            let (provider, options) = (provider.clone(), options.clone());
            blocking(move || session_files::list(&provider, &options)).await
        }
        ProviderKind::Muse => super::muse::import::list(provider, options).await,
        ProviderKind::Claude | ProviderKind::Plugin => Ok(Vec::new()),
    }
}

/// `images` keeps the images that tools returned. Without it the history names them only.
pub async fn read_importable_session(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
    images: Option<&ProviderImageStore>,
) -> Result<ImportedSession, String> {
    match provider.kind {
        ProviderKind::Codex => super::codex::import::read(provider, handle, cwd, images).await,
        ProviderKind::Copilot | ProviderKind::Antigravity | ProviderKind::GenericAcp => {
            super::acp::import::read(provider, handle, cwd).await
        }
        ProviderKind::OpenCode => {
            super::opencode::import::read(provider, handle, cwd, images).await
        }
        ProviderKind::Pi | ProviderKind::Omp => {
            let (provider, handle) = (provider.clone(), handle.to_owned());
            let cwd = cwd.to_string_lossy().into_owned();
            let images = images.cloned();
            blocking(move || session_files::read(&provider, &handle, &cwd, images.as_ref())).await
        }
        ProviderKind::Muse => super::muse::import::read(provider, handle, cwd).await,
        ProviderKind::Claude | ProviderKind::Plugin => Err(format!(
            "Provider '{}' does not support importing sessions",
            provider.id
        )),
    }
}

/// Tells the provider that the session was archived or restored, when it keeps track of that.
pub async fn archive_native_session(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
    archived: bool,
) -> Result<(), String> {
    match provider.kind {
        ProviderKind::Codex => super::codex::import::archive(provider, handle, archived).await,
        ProviderKind::OpenCode => {
            super::opencode::import::archive(provider, handle, cwd, archived).await
        }
        _ => Ok(()),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
}

pub(super) fn acp_flavor(kind: ProviderKind) -> AcpFlavor {
    match kind {
        ProviderKind::Copilot => AcpFlavor::Copilot,
        ProviderKind::Antigravity => AcpFlavor::Antigravity,
        _ => AcpFlavor::Generic,
    }
}

pub(super) fn scan_window(options: &ImportListOptions, minimum_in_directory: usize) -> usize {
    let scan = options.scan_limit.unwrap_or(options.limit);
    let scan = if options.cwd.is_some() {
        scan.max(minimum_in_directory)
    } else {
        scan
    };
    scan.min(MAX_SCAN)
}

/// Whether a recorded directory is the requested one, or none was requested.
pub(super) fn in_directory(requested: Option<&str>, recorded: &str) -> bool {
    requested.is_none_or(|path| crate::persisted_sessions::same_cwd(Path::new(path), recorded))
}

pub(super) fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub(super) fn preview(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then(|| text.chars().take(PREVIEW_LENGTH).collect())
}

pub(super) fn user_message(text: String, message_id: Option<String>) -> AgentTimelineItem {
    AgentTimelineItem::UserMessage {
        text,
        message_id,
        client_message_id: None,
        images: None,
        author: None,
    }
}

pub(super) fn timeline_item(event: AgentStreamEvent) -> Option<AgentTimelineItem> {
    match event {
        AgentStreamEvent::Timeline { item, .. } => Some(*item),
        _ => None,
    }
}

/// Upstream `normalizeProviderReplayTimestamp`: ISO text, or seconds or milliseconds.
pub(super) fn timestamp(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let text = text.trim();
        let dated = text.len() >= 10
            && text.as_bytes()[..10].iter().enumerate().all(|(i, byte)| {
                if matches!(i, 4 | 7) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_digit()
                }
            });
        return dated.then(|| text.to_owned());
    }
    let value = value.as_f64().filter(|value| value.is_finite())?;
    let ms = if value > 1e12 { value } else { value * 1000.0 };
    // The range of an ECMAScript date.
    (ms.abs() <= 8.64e15).then(|| iso_from_ms(ms as i64))
}

/// Milliseconds since the epoch as ISO 8601 in UTC (Howard Hinnant's `civil_from_days`).
pub(super) fn iso_from_ms(ms: i64) -> String {
    let (days, time) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let (hour, minute) = (time / 3_600_000, time / 60_000 % 60);
    let (second, milli) = (time / 1000 % 60, time % 1000);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_timestamps_accept_iso_text_seconds_and_milliseconds() {
        let iso = "2024-02-29T12:34:56.000Z";
        assert_eq!(timestamp(&json!(iso)).as_deref(), Some(iso));
        assert_eq!(timestamp(&json!(1_709_210_096)).as_deref(), Some(iso));
        assert_eq!(
            timestamp(&json!(1_709_210_096_789_i64)).as_deref(),
            Some("2024-02-29T12:34:56.789Z")
        );
        assert_eq!(iso_from_ms(-1), "1969-12-31T23:59:59.999Z");
        for bad in [json!(null), json!("soon"), json!(""), json!(1e30)] {
            assert_eq!(timestamp(&bad), None, "{bad}");
        }
    }

    #[test]
    fn previews_collapse_whitespace_and_stop_at_the_limit() {
        assert_eq!(preview(" a\n\n b\t"), Some("a b".into()));
        assert_eq!(preview(" \n"), None);
        assert_eq!(preview(&"猫".repeat(200)).unwrap().chars().count(), 160);
    }
}
