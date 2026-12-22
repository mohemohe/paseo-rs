//! `usage.list_reports` for the built-in Claude usage source.
//!
//! Ported from upstream v0.20.3 `plugins/claude-usage-source` (`discover`,
//! `fetchUsage`, window mapping, 429 waits) and the host's
//! `UsageSourceRegistry` (`fetchId`, `freshFor`, `scheduledBackoff`, the
//! transient-backoff grace and `lastSuccessful` history), for the daemon-wide
//! and session scopes sharing the local Claude Code login.
//!
//! The login and the HTTP calls go through [`ClaudeUsageBackend`], so tests
//! inject a fake and never read real credentials or reach the network.

pub(crate) mod plugin_sources;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use paseo_agent::ObservedUsageWindow;
use paseo_core::config::read_persisted_config;
use paseo_protocol::json::OptionalNullable;
use paseo_protocol::{
    AvailableUsageReport, IsoDateTimeString, OtherStatusPayload, SessionEventSubscription,
    TaggedAvailableUsageReport, UsageAccount, UsageBalance, UsageBalanceUnit, UsageDetail,
    UsageEntryReport, UsageErrorReport, UsageLastSuccessful, UsageLoginError,
    UsageLoginErrorReport, UsageProblem, UsageRefreshDeferred, UsageReportEntry, UsageTone,
    UsageWindow,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::agent::{AgentService, ProviderUsageEnvironment};
use super::events::EventSources;
use crate::integrations::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, sha256_hex,
    suppresses_local_claude_auth,
};
use crate::router::{iso8601_utc_from_unix_ms, unix_time_ms};
use crate::services::workspace::iso8601_to_unix_ms;

/// Upstream `CLAUDE_USAGE_CACHE_TTL_MS`.
const CLAUDE_USAGE_CACHE_TTL_MS: i64 = 15 * 60_000;
/// Upstream `ERROR_RETRY_MS`.
const ERROR_RETRY_MS: i64 = 30_000;
/// Upstream `TRANSIENT_BACKOFF_GRACE_MS`.
const TRANSIENT_BACKOFF_GRACE_MS: i64 = 30 * 60_000;
/// Upstream `WAIT_FLOOR_MS` (rate-limit.ts).
const RATE_LIMIT_WAIT_FLOOR_MS: [i64; 4] = [5 * 60_000, 15 * 60_000, 30 * 60_000, 60 * 60_000];
/// Upstream `MAX_WAIT_MS`.
const RATE_LIMIT_MAX_WAIT_MS: i64 = 60 * 60_000;
const SOURCE_ID: &str = "claude";
const SOURCE_LABEL: &str = "Claude";
/// Upstream `plugins/claude-usage-source/icon.svg` (v0.20.3, Apache-2.0; see
/// docs/third-party-notices.md), which upstream's server inlines as every Claude entry's `icon`.
const SOURCE_ICON: &str = include_str!("../../assets/claude-usage-icon.svg");
const HARNESS_LABEL: &str = "Claude";
const PI_PROVIDER: &str = "pi";
const PI_HARNESS_LABEL: &str = "Pi";
/// Upstream `UsageSession.handleListReports` when `daemon.usage.enabled` is false.
pub(crate) const USAGE_OFF_MESSAGE: &str = "Usage is off on this host.";

struct CachedEntry {
    entry: UsageReportEntry,
    stale_at_ms: i64,
}

struct Backoff {
    started_at_ms: i64,
    retry_at_ms: i64,
    report: UsageEntryReport,
}

struct LoginWait {
    until_ms: i64,
    strikes: usize,
}

#[derive(Default)]
struct UsageState {
    cache: HashMap<String, CachedEntry>,
    successful: HashMap<String, UsageLastSuccessful>,
    failures: HashMap<String, u32>,
    backoff: HashMap<String, Backoff>,
    profiles: VecDeque<CachedProfile>,
    known: HashMap<String, Profile>,
    /// Every login found for an account, in fallback order.
    reports: HashMap<String, Vec<Arc<Login>>>,
    active_report: Option<String>,
    waits: HashMap<String, LoginWait>,
}

impl UsageState {
    /// The first login of the account whose usage is current.
    fn healthy_login(&self, id: &str) -> Option<&Arc<Login>> {
        self.reports.get(id)?.iter().find(|login| {
            self.cache
                .get(&login.cache_key)
                .is_some_and(|cached| is_current(&cached.entry))
        })
    }

    /// Upstream `fetchWithFallback` over one entry per login: the first login in order with
    /// usage, else every failure. An earlier success outlives the failures only while every
    /// login waits for its vendor.
    fn account_entry(
        &self,
        logins: &[Arc<Login>],
        entries: Vec<UsageReportEntry>,
    ) -> Option<UsageReportEntry> {
        if let Some(current) = entries.iter().position(is_current) {
            return entries.into_iter().nth(current);
        }
        // A login that never succeeded waits without a deferred entry of its own.
        let now = unix_time_ms();
        let waits = entries.iter().map(|entry| match &entry.refresh_deferred {
            Some(deferred) => iso8601_to_unix_ms(deferred.retry_at.as_str()),
            None => scheduled_backoff(&entry.report, now).map(|(_, retry_at)| retry_at),
        });
        if let Some(retry_at) = waits.collect::<Option<Vec<_>>>()
            && let Some(retry_at) = retry_at.into_iter().min()
            && let Some(kept) = entries
                .iter()
                .position(|entry| entry.refresh_deferred.is_some())
        {
            let mut entry = entries.into_iter().nth(kept)?;
            entry.refresh_deferred.as_mut()?.retry_at = iso(retry_at);
            return Some(entry);
        }
        let mut errors = Vec::new();
        let mut last_successful: Option<UsageLastSuccessful> = None;
        let mut last = None;
        for (login, mut entry) in logins.iter().zip(entries) {
            if entry.refresh_deferred.is_some()
                && let Some(backoff) = self.backoff.get(&login.cache_key)
            {
                entry = failed_entry(
                    &entry.id,
                    &entry.account,
                    entry.fetched_at,
                    backoff.report.clone(),
                    self.successful.get(&login.cache_key).cloned(),
                );
            }
            for mut error in entry.login_errors.take().into_iter().flatten() {
                error.harness.clone_from(&login.harness);
                errors.push(error);
            }
            if let Some(success) = entry.last_successful.take()
                && last_successful
                    .as_ref()
                    .is_none_or(|known| known.fetched_at < success.fetched_at)
            {
                last_successful = Some(success);
            }
            last = Some(entry);
        }
        Some(UsageReportEntry {
            login_errors: Some(errors),
            last_successful,
            ..last?
        })
    }

    /// The account as its logins' cached entries describe it.
    fn cached_account_entry(&self, id: &str) -> Option<UsageReportEntry> {
        let logins: Vec<_> = self
            .reports
            .get(id)?
            .iter()
            .filter(|login| self.cache.contains_key(&login.cache_key))
            .cloned()
            .collect();
        let entries = logins
            .iter()
            .map(|login| self.cache[&login.cache_key].entry.clone())
            .collect();
        self.account_entry(&logins, entries)
    }

    /// Put the host's own login first without dropping the account's other logins.
    fn remember_own(&mut self, login: Arc<Login>) {
        let logins = self.reports.entry(login.id.clone()).or_default();
        logins.retain(|known| known.login_key != login.login_key);
        logins.insert(0, login);
    }

    /// Keep a session's login as a fallback of its account.
    fn remember(&mut self, login: Arc<Login>) {
        let logins = self.reports.entry(login.id.clone()).or_default();
        match logins
            .iter_mut()
            .find(|known| known.login_key == login.login_key)
        {
            Some(known) => *known = login,
            None => logins.push(login),
        }
    }

    // Observations can change the cached entry during grace. Only the backoff
    // deadlines identify the timer; use the latest successful windows.
    fn promote_due(
        &mut self,
        key: &str,
        now: i64,
        timer: Option<(i64, i64)>,
    ) -> Option<UsageReportEntry> {
        let backoff = self.backoff.get(key)?;
        let deadline = backoff.started_at_ms + TRANSIENT_BACKOFF_GRACE_MS;
        if now < deadline
            || now >= backoff.retry_at_ms
            || timer.is_some_and(|expected| expected != (deadline, backoff.retry_at_ms))
        {
            return None;
        }
        let cached = self.cache.get_mut(key)?;
        cached.entry.refresh_deferred.as_ref()?;
        cached.entry = failed_entry(
            &cached.entry.id,
            &cached.entry.account,
            iso8601_utc_from_unix_ms(now),
            backoff.report.clone(),
            self.successful.get(key).cloned(),
        );
        cached.stale_at_ms = backoff.retry_at_ms;
        Some(cached.entry.clone())
    }
}

struct UsageInner {
    paseo_home: PathBuf,
    backend: Arc<dyn ClaudeUsageBackend>,
    events: Arc<EventSources>,
    state: Mutex<UsageState>,
    fetch_lock: AsyncMutex<()>,
    observations: OnceLock<mpsc::UnboundedSender<Vec<ObservedUsageWindow>>>,
}

#[derive(Clone)]
pub(crate) struct UsageService {
    inner: Arc<UsageInner>,
}

const ACCOUNT_CHANGED: &str =
    "This Claude login now belongs to a different account. Refresh the usage list.";
const PROFILE_TTL_MS: i64 = 24 * 60 * 60_000;

/// Upstream `resolveDefaultEnabled`: a report starts hidden when no provider using its logins is
/// active.
fn default_enabled(active: Option<&BTreeSet<String>>, logins: &[Arc<Login>]) -> Option<bool> {
    let active = active?;
    (!logins
        .iter()
        .any(|login| active.contains(login.store.provider())))
    .then_some(false)
}

fn local_key(credentials: &ClaudeCredentials) -> Option<String> {
    Some(format!(
        "{}.{}",
        credentials.account_uuid.as_ref()?,
        credentials.organization_uuid.as_ref()?
    ))
}

/// Known reports retain only the locator hash and identity evidence.
struct Login {
    account: UsageAccount,
    plan: Option<String>,
    id: String,
    cache_key: String,
    login_key: String,
    identity: Option<String>,
    token_hash: String,
    store: LoginStore,
    harness: String,
}

/// Where a login is kept.
#[derive(Clone, Debug)]
enum LoginStore {
    /// The daemon's own Claude Code login.
    Daemon,
    /// The Claude Code login of a configured provider.
    Provider(Locator),
    /// Pi's Anthropic login.
    Pi(Locator),
}

impl LoginStore {
    /// The provider that uses the login and refreshes its token.
    fn provider(&self) -> &'static str {
        match self {
            Self::Daemon | Self::Provider(_) => SOURCE_ID,
            Self::Pi(_) => PI_PROVIDER,
        }
    }

    fn pi(env: impl Fn(&str) -> Option<String>) -> Self {
        Self::Pi(locate(&PI_LOCATOR_ENV_KEYS, env))
    }
}

/// The variables that locate a login, without the provider's other environment.
type Locator = BTreeMap<String, String>;

const LOCATOR_ENV_KEYS: [&str; 5] = [
    "HOME",
    "USERPROFILE",
    "USER",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
];

const PI_LOCATOR_ENV_KEYS: [&str; 3] = ["HOME", "USERPROFILE", "PI_CODING_AGENT_DIR"];

fn locate(keys: &[&str], env: impl Fn(&str) -> Option<String>) -> Locator {
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), env(key)?)))
        .collect()
}

/// Upstream `sessionRoutes` for a Claude provider: `None` when it signs in another way.
fn provider_locator(environment: &ProviderUsageEnvironment) -> Option<Locator> {
    let env = &environment.env;
    let launch = &environment.launch;
    (environment.provider == SOURCE_ID
        && paseo_agent::stock_claude_launch(&launch.command, &launch.args)
        && !suppresses_local_claude_auth(&|key: &str| env.get(key).cloned()))
    .then(|| locate(&LOCATOR_ENV_KEYS, |key| env.get(key).cloned()))
}

/// A login discovery found, with the credentials it read.
struct FoundLogin {
    login: Arc<Login>,
    credentials: ClaudeCredentials,
    mismatch: bool,
}

/// Usage that did not come from an earlier success kept through a vendor backoff.
fn is_current(entry: &UsageReportEntry) -> bool {
    matches!(entry.report, UsageEntryReport::Available(_)) && entry.refresh_deferred.is_none()
}

impl UsageService {
    pub(crate) fn new(
        paseo_home: PathBuf,
        backend: Arc<dyn ClaudeUsageBackend>,
        events: Arc<EventSources>,
    ) -> Self {
        Self {
            inner: Arc::new(UsageInner {
                paseo_home,
                backend,
                events,
                state: Mutex::new(UsageState::default()),
                fetch_lock: AsyncMutex::new(()),
                observations: OnceLock::new(),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, UsageState> {
        self.inner.state.lock().expect("usage state mutex poisoned")
    }

    /// Upstream `isEnabled`: `daemon.usage.enabled !== false`.
    fn is_enabled(&self) -> bool {
        read_persisted_config(&self.inner.paseo_home, true)
            .ok()
            .and_then(|config| config.daemon)
            .and_then(|daemon| daemon.usage)
            .and_then(|usage| usage.enabled)
            != Some(false)
    }

    /// Upstream `listUsageReports`: every report the request selects, each
    /// passed to `on_report` as it resolves. `Err` is the response's `error`.
    pub(crate) async fn list_reports(
        &self,
        agents: &AgentService,
        report_ids: Option<&[String]>,
        agent_id: Option<&str>,
        force_refresh: bool,
        mut on_report: impl FnMut(UsageReportEntry),
    ) -> Result<(), String> {
        if !self.is_enabled() {
            return Err(USAGE_OFF_MESSAGE.to_owned());
        }
        if agent_id.is_some() && report_ids.is_some() {
            return Err("agentId and reportIds cannot be combined".to_owned());
        }
        let session = if let Some(id) = agent_id {
            let Some(generation) = agents.usage_session(id).await? else {
                if let Some(entry) = self.pi_session_report(agents, id, force_refresh).await {
                    on_report(entry);
                }
                return Ok(());
            };
            Some((id, generation))
        } else {
            None
        };
        let _guard = self.inner.fetch_lock.lock().await;
        if let Some(ids) = report_ids {
            let active = agents.active_usage_providers().await;
            let mut seen = std::collections::HashSet::new();
            for id in ids.iter().filter(|id| seen.insert(*id)) {
                let logins = self.state().reports.get(id).cloned().unwrap_or_default();
                let entries = futures_util::future::join_all(
                    logins
                        .iter()
                        .map(|login| self.fetch_login(login, force_refresh, None)),
                )
                .await;
                let entry = self.state().account_entry(&logins, entries);
                if let Some(entry) = entry {
                    on_report(UsageReportEntry {
                        default_enabled: default_enabled(active.as_ref(), &logins),
                        ..entry
                    });
                }
            }
            return Ok(());
        }
        let own = self.find_login(LoginStore::Daemon, HARNESS_LABEL).await;
        if let Some((id, generation)) = session {
            if agents.usage_session(id).await.ok().flatten() != Some(generation) {
                return Ok(());
            }
            self.set_active_report(own.as_ref());
            if let Some(found) = own {
                self.state().remember_own(found.login.clone());
                on_report(self.fetch_found(found, force_refresh).await);
            }
            return Ok(());
        }
        self.set_active_report(own.as_ref());
        // The host's own login comes first in its account's fallback order.
        let mut accounts: Vec<Vec<FoundLogin>> = own.into_iter().map(|own| vec![own]).collect();
        let pi = LoginStore::pi(|key| std::env::var(key).ok());
        let mut stores = vec![(pi, PI_HARNESS_LABEL.to_owned())];
        for environment in agents.provider_usage_environments().await {
            if let Some(locator) = provider_locator(&environment) {
                stores.push((LoginStore::Provider(locator), environment.label));
            }
        }
        for (store, harness) in stores {
            let Some(found) = self.find_login(store, &harness).await else {
                continue;
            };
            let same_store = |known: &FoundLogin| known.login.login_key == found.login.login_key;
            if accounts.iter().flatten().any(same_store) {
                continue;
            }
            match accounts
                .iter_mut()
                .find(|logins| logins[0].login.id == found.login.id)
            {
                Some(logins) => logins.push(found),
                None => accounts.push(vec![found]),
            }
        }
        let active = agents.active_usage_providers().await;
        self.state().reports.clear();
        for found in accounts {
            let logins: Vec<_> = found.iter().map(|found| found.login.clone()).collect();
            self.state()
                .reports
                .insert(logins[0].id.clone(), logins.clone());
            let entries = futures_util::future::join_all(
                found
                    .into_iter()
                    .map(|found| self.fetch_found(found, force_refresh)),
            )
            .await;
            let entry = self.state().account_entry(&logins, entries);
            if let Some(entry) = entry {
                on_report(UsageReportEntry {
                    default_enabled: default_enabled(active.as_ref(), &logins),
                    ..entry
                });
            }
        }
        Ok(())
    }

    /// Upstream `sessionRoutes` for Pi: the report of an open session on an Anthropic model.
    async fn pi_session_report(
        &self,
        agents: &AgentService,
        id: &str,
        force_refresh: bool,
    ) -> Option<UsageReportEntry> {
        let session = agents.usage_scope(id).await.filter(|session| {
            session.provider == PI_PROVIDER
                && session
                    .model
                    .as_ref()
                    .is_none_or(|model| model.is_empty() || model.starts_with("anthropic/"))
        })?;
        let _guard = self.inner.fetch_lock.lock().await;
        let store = LoginStore::pi(|key| session.env.get(key).cloned());
        let found = self.find_login(store, PI_HARNESS_LABEL).await?;
        let current = agents.usage_scope(id).await?;
        if current.identity() != session.identity() {
            return None;
        }
        let login = found.login.clone();
        self.state().remember(login.clone());
        let entry = self.fetch_found(found, force_refresh).await;
        self.state().account_entry(&[login], vec![entry])
    }

    /// Observations of agents on the daemon's login belong to this account.
    fn set_active_report(&self, own: Option<&FoundLogin>) {
        let mut state = self.state();
        state.active_report = own
            .filter(|found| !found.mismatch)
            .map(|found| found.login.id.clone());
        if own.is_none() {
            state.reports.retain(|_, logins| {
                logins.retain(|login| !matches!(login.store, LoginStore::Daemon));
                !logins.is_empty()
            });
        }
    }

    async fn find_login(&self, store: LoginStore, harness: &str) -> Option<FoundLogin> {
        let credentials = self.read_credentials(&store).await?;
        let (login, mismatch) = self.discover_login(&credentials).await;
        Some(FoundLogin {
            login: Arc::new(Login {
                store,
                harness: harness.to_owned(),
                ..login
            }),
            credentials,
            mismatch,
        })
    }

    async fn fetch_found(&self, found: FoundLogin, force_refresh: bool) -> UsageReportEntry {
        let FoundLogin {
            login,
            credentials,
            mismatch,
        } = found;
        self.fetch_login(
            &login,
            force_refresh || mismatch,
            Some((credentials, mismatch)),
        )
        .await
    }

    async fn read_credentials(&self, store: &LoginStore) -> Option<ClaudeCredentials> {
        let backend = self.inner.backend.clone();
        let store = store.clone();
        tokio::task::spawn_blocking(move || match store {
            LoginStore::Daemon => backend.read_credentials(),
            LoginStore::Provider(locator) => backend.read_credentials_at(&locator),
            LoginStore::Pi(locator) => backend.read_pi_credentials(&locator),
        })
        .await
        .ok()
        .flatten()
    }

    // One FIFO consumer can wait for a refresh without blocking the agent monitor.
    pub(crate) fn enqueue_observation(&self, windows: &[ObservedUsageWindow]) {
        let sender = self.inner.observations.get_or_init(|| {
            let (sender, mut receiver) = mpsc::unbounded_channel::<Vec<ObservedUsageWindow>>();
            let service = Arc::downgrade(&self.inner);
            tokio::spawn(async move {
                while let Some(windows) = receiver.recv().await {
                    let Some(inner) = service.upgrade() else {
                        break;
                    };
                    UsageService { inner }.observe_usage(&windows).await;
                }
            });
            sender
        });
        let _ = sender.send(windows.to_vec());
    }

    /// Verify the daemon-scoped session offline, without consulting locator history.
    async fn observe_usage(&self, windows: &[ObservedUsageWindow]) {
        if windows.is_empty() || !self.is_enabled() {
            return;
        }
        let _guard = self.inner.fetch_lock.lock().await;
        if self.state().active_report.is_none() {
            return;
        }
        let Some(credentials) = self.read_credentials(&LoginStore::Daemon).await else {
            return;
        };
        let changed = {
            let mut state = self.state();
            let Some(id) = state.active_report.as_ref() else {
                return;
            };
            // Agents observed here run on the daemon's own login.
            let Some(login) = state
                .reports
                .get(id)
                .and_then(|logins| {
                    logins
                        .iter()
                        .find(|login| matches!(login.store, LoginStore::Daemon))
                })
                .cloned()
            else {
                return;
            };
            if !login.matches_observation(&credentials, &state, unix_time_ms()) {
                return;
            }
            let now = unix_time_ms();
            state.promote_due(&login.cache_key, now, None);
            // The account may be shown through another of its logins.
            let shown = state.healthy_login(&login.id).cloned().unwrap_or(login);
            let key = &shown.cache_key;
            let Some(cached) = state.cache.get_mut(key) else {
                return;
            };
            let Some(success) =
                merge_observation(&mut cached.entry, windows, iso8601_utc_from_unix_ms(now))
            else {
                return;
            };
            let entry = cached.entry.clone();
            state.successful.insert(key.clone(), success);
            state.cached_account_entry(&shown.id).unwrap_or(entry)
        };
        self.announce(&changed).await;
    }

    /// Upstream `fetchId` for one login.
    async fn fetch_login(
        &self,
        login: &Login,
        force_refresh: bool,
        discovered: Option<(ClaudeCredentials, bool)>,
    ) -> UsageReportEntry {
        let now = unix_time_ms();
        {
            let mut state = self.state();
            if !force_refresh
                && let Some(cached) = state.cache.get(&login.cache_key)
                && now < cached.stale_at_ms
            {
                let mut entry = cached.entry.clone();
                entry.account = login.account.clone();
                if let UsageEntryReport::Available(report) = &mut entry.report
                    && login.plan.is_some()
                {
                    report.plan_label.clone_from(&login.plan);
                }
                return entry;
            }
            if !force_refresh
                && let Some(backoff) = state.backoff.get(&login.cache_key)
                && now < backoff.retry_at_ms
                && now >= backoff.started_at_ms + TRANSIENT_BACKOFF_GRACE_MS
            {
                let retry_at_ms = backoff.retry_at_ms;
                let promoted = failed_entry(
                    &login.id,
                    &login.account,
                    iso8601_utc_from_unix_ms(now),
                    backoff.report.clone(),
                    state.successful.get(&login.cache_key).cloned(),
                );
                state.cache.insert(
                    login.cache_key.clone(),
                    CachedEntry {
                        entry: promoted.clone(),
                        stale_at_ms: retry_at_ms,
                    },
                );
                return promoted;
            }
        }

        let fetched_at = iso8601_utc_from_unix_ms(unix_time_ms());
        let report = match discovered {
            Some((_, true)) => Err(ACCOUNT_CHANGED),
            Some((credentials, false)) => Ok(self.fetch_usage(login, &credentials).await),
            None => self.refresh_login(login).await,
        };
        // Login validation belongs to this request, not the account's usage history.
        let report = match report {
            Ok(report) => report,
            Err(message) => {
                return failed_entry(
                    &login.id,
                    &login.account,
                    fetched_at,
                    error_report(message.into()),
                    self.state().successful.get(&login.cache_key).cloned(),
                );
            }
        };
        let completed_ms = unix_time_ms();
        let completed_at = iso8601_utc_from_unix_ms(completed_ms);

        let mut state = self.state();
        let scheduled = scheduled_backoff(&report, completed_ms);
        let prior_successful = state.successful.get(&login.cache_key).cloned();
        let backoff_started_at = scheduled.as_ref().map(|_| {
            state
                .backoff
                .get(&login.cache_key)
                .map_or(completed_ms, |backoff| backoff.started_at_ms)
        });
        // Upstream: a vendor backoff shortly after a success keeps showing that success.
        let deferred = match (&scheduled, &prior_successful, backoff_started_at) {
            (Some(scheduled), Some(prior), Some(started))
                if completed_ms - started < TRANSIENT_BACKOFF_GRACE_MS =>
            {
                Some((scheduled.clone(), prior.clone()))
            }
            _ => None,
        };
        let transient = deferred.is_some();
        let entry = match deferred {
            Some(((reason, retry_at_ms), prior)) => UsageReportEntry {
                successful_at: Some(prior.fetched_at.clone()),
                refresh_deferred: Some(UsageRefreshDeferred {
                    reason,
                    retry_at: iso(retry_at_ms),
                }),
                ..base_entry(
                    &login.id,
                    &login.account,
                    fetched_at,
                    UsageEntryReport::Available(prior.report.report),
                )
            },
            None if matches!(report, UsageEntryReport::Available(_)) => UsageReportEntry {
                successful_at: Some(completed_at.clone()),
                ..base_entry(&login.id, &login.account, fetched_at, report.clone())
            },
            None => failed_entry(
                &login.id,
                &login.account,
                fetched_at,
                report.clone(),
                prior_successful,
            ),
        };

        if !transient && let UsageEntryReport::Available(available) = &report {
            state.successful.insert(
                login.cache_key.clone(),
                UsageLastSuccessful {
                    fetched_at: completed_at,
                    report: TaggedAvailableUsageReport {
                        status: Default::default(),
                        report: available.clone(),
                    },
                },
            );
        }
        match (scheduled, backoff_started_at) {
            (Some((_, retry_at_ms)), Some(started_at_ms)) => {
                state.backoff.insert(
                    login.cache_key.clone(),
                    Backoff {
                        started_at_ms,
                        retry_at_ms,
                        report: report.clone(),
                    },
                );
            }
            _ => {
                state.backoff.remove(&login.cache_key);
            }
        }
        if matches!(report, UsageEntryReport::Error(_)) {
            *state.failures.entry(login.cache_key.clone()).or_default() += 1;
        } else {
            state.failures.remove(&login.cache_key);
        }
        let stale_at_ms = completed_ms + fresh_for(&state, &login.cache_key, &entry, completed_ms);
        state.cache.insert(
            login.cache_key.clone(),
            CachedEntry {
                entry: entry.clone(),
                stale_at_ms,
            },
        );
        let timer = state
            .backoff
            .get(&login.cache_key)
            .filter(|_| transient)
            .map(|backoff| {
                (
                    backoff.started_at_ms + TRANSIENT_BACKOFF_GRACE_MS,
                    backoff.retry_at_ms,
                )
            });
        drop(state);
        if let Some((deadline, retry)) = timer {
            self.schedule_grace_promotion(login.cache_key.clone(), deadline, retry);
        }
        entry
    }

    /// Upstream `syncBackoffTimer`: a deferred report that is still cached when
    /// the grace window ends turns into the error it stands for, announced to
    /// `status.usage_report_changed` subscribers.
    fn schedule_grace_promotion(&self, cache_key: String, at_ms: i64, retry_ms: i64) {
        let service = Arc::downgrade(&self.inner);
        let delay = Duration::from_millis(u64::try_from(at_ms - unix_time_ms()).unwrap_or(0));
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(inner) = service.upgrade() else {
                return;
            };
            let service = UsageService { inner };
            let promoted = {
                let mut state = service.state();
                state
                    .promote_due(&cache_key, unix_time_ms(), Some((at_ms, retry_ms)))
                    .map(|entry| state.cached_account_entry(&entry.id).unwrap_or(entry))
                    // Another login of the account still answers for it.
                    .filter(|entry| !is_current(entry))
            };
            let Some(promoted) = promoted else { return };
            service.announce(&promoted).await;
        });
    }

    /// Sends `status: usage_report_changed` to every subscribed session.
    async fn announce(&self, report: &UsageReportEntry) {
        let Ok(payload) = OtherStatusPayload::usage_report_changed(report) else {
            return;
        };
        self.inner
            .events
            .announce_status(SessionEventSubscription::StatusUsageReportChanged, payload)
            .await;
    }

    async fn refresh_login(&self, login: &Login) -> Result<UsageEntryReport, &'static str> {
        let Some(credentials) = self.read_credentials(&login.store).await else {
            return Err("Claude login store no longer exists");
        };
        if sha256_hex(canonical_json(&credentials.route).as_bytes()) != login.login_key {
            return Err(ACCOUNT_CHANGED);
        }
        let now = unix_time_ms();
        if credentials.expires_at_ms.is_none_or(|at| at > now)
            && let Some(expected) = &login.identity
        {
            let local = local_key(&credentials);
            if local.as_ref().is_some_and(|key| key != expected) {
                return Err(ACCOUNT_CHANGED);
            }
            let profile = self
                .read_profile(&login.login_key, &credentials.access_token, now)
                .await;
            if profile.as_ref().is_some_and(|p| &p.key != expected)
                || (local.is_none()
                    && profile.is_none()
                    && sha256_hex(credentials.access_token.as_bytes()) != login.token_hash)
            {
                return Err(ACCOUNT_CHANGED);
            }
        }
        Ok(self.fetch_usage(login, &credentials).await)
    }

    /// Upstream `fetchUsage` for a Claude login.
    async fn fetch_usage(
        &self,
        login: &Login,
        credentials: &ClaudeCredentials,
    ) -> UsageEntryReport {
        let now = unix_time_ms();
        if let Some(expires_at) = credentials.expires_at_ms
            && expires_at <= now
        {
            return UsageEntryReport::Unavailable {
                problem: UsageProblem::Expired {
                    expires_at: iso(expires_at),
                    refreshed_by: Some(login.store.provider().to_owned()),
                },
            };
        }
        let response = match self
            .fetch_oauth("usage", &login.login_key, &credentials.access_token)
            .await
        {
            Ok(response) => response,
            Err(report) => return report,
        };
        if response.status == 401 || response.status == 403 {
            return UsageEntryReport::Unavailable {
                problem: UsageProblem::Rejected {
                    status: i64::from(response.status),
                    refreshed_by: Some(login.store.provider().to_owned()),
                },
            };
        }
        if !(200..300).contains(&response.status) {
            return error_report(format!("Claude usage API returned {}", response.status));
        }
        self.decay_rate_limit(&login.login_key);
        let body: Value = match serde_json::from_str(&response.body) {
            Ok(body) => body,
            Err(error) => {
                return error_report(format!("Claude usage response is not JSON: {error}"));
            }
        };
        match parse_usage_response(&body) {
            Ok(usage) => UsageEntryReport::Available(AvailableUsageReport {
                plan_label: login.plan.clone().or_else(|| {
                    build_claude_plan(
                        credentials.subscription_type.as_deref(),
                        credentials.rate_limit_tier.as_deref(),
                    )
                }),
                observed_at: None,
                windows: usage_windows(&usage),
                balances: Some(extra_usage_balances(usage.extra_usage.as_ref())),
                details: Some(extra_usage_details(usage.extra_usage.as_ref())),
            }),
            Err(error) => error_report(error),
        }
    }

    async fn fetch_oauth(
        &self,
        path: &'static str,
        login: &str,
        token: &str,
    ) -> Result<ClaudeHttpResponse, UsageEntryReport> {
        let now = unix_time_ms();
        if let Some(wait) = self.state().waits.get(login)
            && wait.until_ms > now
        {
            return Err(rate_limited(wait.until_ms));
        }
        let backend = self.inner.backend.clone();
        let token = token.to_owned();
        let response = tokio::task::spawn_blocking(move || backend.fetch(path, &token))
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
        let response = match response {
            Ok(response) => response,
            Err(error) => return Err(error_report(error)),
        };
        if response.status == 429 {
            let until =
                self.record_rate_limit(login, response.retry_after.as_deref(), unix_time_ms());
            return Err(rate_limited(until));
        }
        Ok(response)
    }

    fn record_rate_limit(&self, login: &str, retry_after: Option<&str>, now: i64) -> i64 {
        let mut state = self.state();
        let strikes = state
            .waits
            .get(login)
            .map_or(0, |wait| wait.strikes)
            .saturating_add(1)
            .min(RATE_LIMIT_WAIT_FLOOR_MS.len());
        let sample = f64::from(uuid::Uuid::new_v4().as_fields().0) / f64::from(u32::MAX);
        let until_ms = now + rate_limit_delay(strikes, retry_after_ms(retry_after, now), sample);
        state
            .waits
            .insert(login.to_owned(), LoginWait { until_ms, strikes });
        until_ms
    }

    /// Upstream `decayRateLimit`.
    fn decay_rate_limit(&self, login: &str) {
        let mut state = self.state();
        let Some(wait) = state.waits.get_mut(login) else {
            return;
        };
        wait.strikes = wait.strikes.saturating_sub(1);
        wait.until_ms = 0;
        if wait.strikes == 0 {
            state.waits.remove(login);
        }
    }
}

fn rate_limit_delay(strikes: usize, retry_ms: i64, sample: f64) -> i64 {
    let floor = RATE_LIMIT_WAIT_FLOOR_MS[strikes.clamp(1, RATE_LIMIT_WAIT_FLOOR_MS.len()) - 1];
    let base = retry_ms.clamp(floor, RATE_LIMIT_MAX_WAIT_MS);
    let jitter = ((base as f64 * 0.2).min(120_000.0) * sample.clamp(0.0, 1.0)).round() as i64;
    (base + jitter).min(RATE_LIMIT_MAX_WAIT_MS)
}

fn iso(ms: i64) -> IsoDateTimeString {
    IsoDateTimeString::new(iso8601_utc_from_unix_ms(ms))
        .expect("the daemon's own timestamps are ISO datetimes")
}

fn rate_limited(until_ms: i64) -> UsageEntryReport {
    UsageEntryReport::Error(UsageErrorReport {
        error: "Rate limited by Claude.".to_owned(),
        retry_at: Some(iso(until_ms)),
    })
}

fn error_report(error: String) -> UsageEntryReport {
    UsageEntryReport::Error(UsageErrorReport {
        error,
        retry_at: None,
    })
}

/// Upstream `retryAfterMs`: seconds or an HTTP date; zero when absent.
fn retry_after_ms(header: Option<&str>, now: i64) -> i64 {
    let Some(header) = header.map(str::trim).filter(|value| !value.is_empty()) else {
        return 0;
    };
    if let Ok(seconds) = header.parse::<f64>() {
        return if seconds.is_finite() {
            (seconds * 1_000.0).max(0.0) as i64
        } else {
            0
        };
    }
    parse_http_date_ms(header).map_or(0, |at| (at - now).max(0))
}

/// IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`) to epoch milliseconds.
fn parse_http_date_ms(value: &str) -> Option<i64> {
    let mut parts = value.split_whitespace().skip(1);
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: u32 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    iso8601_to_unix_ms(&format!("{year:04}-{month:02}-{day:02}T{time}Z"))
}

#[derive(Clone)]
struct Profile {
    key: String,
    label: Option<String>,
    plan: Option<String>,
}

struct CachedProfile {
    token_hash: String,
    at: i64,
    profile: Profile,
}

fn parse_profile(body: &str) -> Option<Profile> {
    let body: Value = serde_json::from_str(body).ok()?;
    let account = &body["account"];
    let org = &body["organization"];
    let uuid = account["uuid"].as_str().filter(|s| !s.is_empty())?;
    let organization = org["uuid"].as_str().filter(|s| !s.is_empty())?;
    Some(Profile {
        key: format!("{uuid}.{organization}"),
        label: account["email"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        plan: build_claude_plan(
            org["organization_type"]
                .as_str()
                .and_then(|s| s.trim().strip_prefix("claude_")),
            org["rate_limit_tier"].as_str(),
        ),
    })
}

impl UsageService {
    async fn read_profile(&self, login: &str, token: &str, now: i64) -> Option<Profile> {
        const LIMIT: usize = 128;
        let token_hash = sha256_hex(token.as_bytes());
        {
            let mut state = self.state();
            state
                .profiles
                .retain(|entry| now - entry.at < PROFILE_TTL_MS);
            if let Some(entry) = state
                .profiles
                .iter()
                .find(|entry| entry.token_hash == token_hash)
            {
                return Some(entry.profile.clone());
            }
        }
        let response = self.fetch_oauth("profile", login, token).await.ok()?;
        if !(200..300).contains(&response.status) {
            return None;
        }
        let profile = parse_profile(&response.body)?;
        let mut state = self.state();
        if state.profiles.len() >= LIMIT {
            state.profiles.pop_front();
        }
        state.profiles.push_back(CachedProfile {
            token_hash,
            at: now,
            profile: profile.clone(),
        });
        Some(profile)
    }

    async fn discover_login(&self, credentials: &ClaudeCredentials) -> (Login, bool) {
        let login_key = sha256_hex(canonical_json(&credentials.route).as_bytes());
        let now = unix_time_ms();
        let expired = credentials.expires_at_ms.is_some_and(|at| at <= now);
        let (local, profile) = if expired {
            (None, None)
        } else {
            (
                local_key(credentials),
                self.read_profile(&login_key, &credentials.access_token, now)
                    .await,
            )
        };
        let matches_local = |p: &Profile| local.as_ref().is_none_or(|key| key == &p.key);
        let mut state = self.state();
        let mismatch = profile.as_ref().is_some_and(|p| !matches_local(p));
        let identity = if expired {
            None
        } else {
            profile
                .filter(matches_local)
                .or_else(|| {
                    state
                        .known
                        .get(&login_key)
                        .filter(|p| matches_local(p))
                        .cloned()
                })
                .or_else(|| {
                    local.map(|key| Profile {
                        key,
                        label: None,
                        plan: None,
                    })
                })
        };
        let locator = sha256_hex(credentials.route.as_bytes());
        let mut account = UsageAccount::default();
        let mut plan = None;
        let expected = identity.as_ref().map(|p| p.key.clone());
        let key = if let Some(identity) = identity {
            state.known.insert(login_key.clone(), identity.clone());
            account.label = identity.label;
            plan = identity.plan;
            identity.key
        } else {
            locator.clone()
        };
        let id = format!("{SOURCE_ID}:{key}");
        (
            Login {
                cache_key: format!("{id}:{locator}"),
                id,
                login_key,
                identity: expected,
                token_hash: sha256_hex(credentials.access_token.as_bytes()),
                account,
                plan,
                store: LoginStore::Daemon,
                harness: HARNESS_LABEL.to_owned(),
            },
            mismatch,
        )
    }
}

impl Login {
    fn matches_observation(
        &self,
        credentials: &ClaudeCredentials,
        state: &UsageState,
        now: i64,
    ) -> bool {
        if credentials.expires_at_ms.is_some_and(|at| at <= now) {
            return false;
        }
        let hash = sha256_hex(credentials.access_token.as_bytes());
        let local = local_key(credentials);
        let profile = state
            .profiles
            .iter()
            .find(|p| p.token_hash == hash && now - p.at < PROFILE_TTL_MS);
        match &self.identity {
            Some(expected) => {
                (local.is_some() || profile.is_some())
                    && local.as_ref().is_none_or(|key| key == expected)
                    && profile.is_none_or(|p| &p.profile.key == expected)
            }
            None => {
                hash == self.token_hash
                    && sha256_hex(canonical_json(&credentials.route).as_bytes()) == self.login_key
            }
        }
    }
}

fn merge_observation(
    entry: &mut UsageReportEntry,
    windows: &[ObservedUsageWindow],
    at: String,
) -> Option<UsageLastSuccessful> {
    let report = match &mut entry.report {
        UsageEntryReport::Available(report) => report,
        UsageEntryReport::Error(_) => &mut entry.last_successful.as_mut()?.report.report,
        _ => return None,
    };
    let mut matched = false;
    for window in &mut report.windows {
        let Some(update) = windows.iter().find(|update| update.id == window.id) else {
            continue;
        };
        matched = true;
        window.used_pct = OptionalNullable::Value(update.used_pct);
        window.remaining_pct = OptionalNullable::Value((100.0 - update.used_pct).max(0.0));
        window.tone = Some(tone_from_used_pct(Some(update.used_pct)));
        if let Some(ms) = update.resets_at_ms {
            window.resets_at = OptionalNullable::Value(iso8601_utc_from_unix_ms(ms));
        }
        window.runs_out_at = OptionalNullable::Missing;
        window.shortfall_pct = OptionalNullable::Missing;
    }
    if !matched {
        return None;
    }
    report.observed_at = None;
    let success = UsageLastSuccessful {
        fetched_at: at.clone(),
        report: TaggedAvailableUsageReport {
            status: Default::default(),
            report: report.clone(),
        },
    };
    entry.fetched_at.clone_from(&at);
    if matches!(entry.report, UsageEntryReport::Available(_)) {
        entry.successful_at = Some(at);
    } else {
        entry.last_successful = Some(success.clone());
    }
    Some(success)
}

fn canonical_json(route: &str) -> String {
    match serde_json::from_str::<BTreeMap<String, Value>>(route) {
        Ok(object) => serde_json::to_string(&object).unwrap_or_else(|_| route.to_owned()),
        Err(_) => route.to_owned(),
    }
}

fn base_entry(
    id: &str,
    account: &UsageAccount,
    fetched_at: String,
    report: UsageEntryReport,
) -> UsageReportEntry {
    UsageReportEntry {
        id: id.to_owned(),
        account: account.clone(),
        fetched_at,
        source_id: SOURCE_ID.to_owned(),
        source_label: SOURCE_LABEL.to_owned(),
        icon: Some(SOURCE_ICON.to_owned()),
        default_enabled: None,
        refresh: None,
        report,
        successful_at: None,
        refresh_deferred: None,
        last_successful: None,
        login_errors: None,
    }
}

/// A report whose only login failed: upstream `fetchWithFallback` keeps the
/// failure as `report` and in `loginErrors`, plus the last success.
fn failed_entry(
    id: &str,
    account: &UsageAccount,
    fetched_at: String,
    report: UsageEntryReport,
    last_successful: Option<UsageLastSuccessful>,
) -> UsageReportEntry {
    let login_error = match &report {
        UsageEntryReport::Unavailable { problem } => Some(UsageLoginErrorReport::Unavailable {
            problem: problem.clone(),
        }),
        UsageEntryReport::Error(error) => Some(UsageLoginErrorReport::Error(error.clone())),
        UsageEntryReport::Available(_) | UsageEntryReport::NotFetched => None,
    };
    UsageReportEntry {
        last_successful,
        login_errors: login_error.map(|report| {
            vec![UsageLoginError {
                harness: HARNESS_LABEL.to_owned(),
                report,
            }]
        }),
        ..base_entry(id, account, fetched_at, report)
    }
}

/// Upstream `scheduledBackoff`: `(reason, retryAt)` of an error with a future
/// `retryAt`.
fn scheduled_backoff(report: &UsageEntryReport, now: i64) -> Option<(String, i64)> {
    let UsageEntryReport::Error(error) = report else {
        return None;
    };
    let retry_at = iso8601_to_unix_ms(error.retry_at.as_ref()?.as_str())?;
    (retry_at > now).then(|| (error.error.clone(), retry_at))
}

/// Upstream `freshFor`: how long a cached entry answers.
fn fresh_for(state: &UsageState, cache_key: &str, entry: &UsageReportEntry, now: i64) -> i64 {
    let ttl = CLAUDE_USAGE_CACHE_TTL_MS;
    if let (UsageEntryReport::Available(_), Some(deferred)) =
        (&entry.report, &entry.refresh_deferred)
    {
        let retry_at = iso8601_to_unix_ms(deferred.retry_at.as_str()).unwrap_or(now + ttl);
        let grace_ends = state.backoff.get(cache_key).map_or(retry_at, |backoff| {
            backoff.started_at_ms + TRANSIENT_BACKOFF_GRACE_MS
        });
        return (retry_at.min(grace_ends) - now).max(0);
    }
    let UsageEntryReport::Error(error) = &entry.report else {
        return ttl;
    };
    let failures = state.failures.get(cache_key).copied().unwrap_or(1).max(1);
    let backoff = ttl.min(ERROR_RETRY_MS.saturating_mul(1_i64 << (failures - 1).min(20)));
    match error
        .retry_at
        .as_ref()
        .and_then(|retry_at| iso8601_to_unix_ms(retry_at.as_str()))
    {
        Some(retry_at) => backoff.max(retry_at - now),
        None => backoff,
    }
}

/// Upstream `buildClaudePlan`.
pub(crate) fn build_claude_plan(
    subscription_type: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> Option<String> {
    let subscription_type = subscription_type.filter(|value| !value.is_empty())?;
    let mut chars = subscription_type.chars();
    let first = chars.next()?;
    let label = format!("{}{}", first.to_uppercase(), chars.as_str());
    let tier = rate_limit_tier.and_then(|tier| tier.split('_').next_back());
    match tier {
        Some(tier)
            if tier.len() > 1
                && tier[..tier.len() - 1].chars().all(|ch| ch.is_ascii_digit())
                && tier.ends_with(['x', 'X']) =>
        {
            Some(format!("{label} {tier}"))
        }
        _ => Some(label),
    }
}

/// Upstream `ClaudeUsageWindowSchema`.
struct ClaudeWindow {
    utilization: f64,
    resets_at: Option<String>,
}

struct ExtraUsage {
    is_enabled: Option<bool>,
    monthly_limit: Option<f64>,
    used_credits: Option<f64>,
    currency: Option<String>,
}

struct ScopedLimit {
    dimension: &'static str,
    id: Option<String>,
    name: String,
    used_pct: Option<f64>,
    resets_at: Option<String>,
}

struct ClaudeUsage {
    five_hour: Option<ClaudeWindow>,
    seven_day: Option<ClaudeWindow>,
    legacy_scoped: Vec<ScopedLimit>,
    limits: Vec<ScopedLimit>,
    extra_usage: Option<ExtraUsage>,
}

/// zod `z.coerce.number().finite()`.
fn api_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) if text.trim().is_empty() => Some(0.0),
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        _ => None,
    }?;
    number.is_finite().then_some(number)
}

/// `.nullish()` number: absent or null is `None`, anything else must coerce.
fn nullish_number(object: &Value, key: &str) -> Result<Option<f64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => api_number(value)
            .map(Some)
            .ok_or_else(|| format!("Claude usage response has an invalid {key}")),
    }
}

fn nullish_string(object: &Value, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("Claude usage response has an invalid {key}")),
    }
}

fn parse_window(body: &Value, key: &str) -> Result<Option<ClaudeWindow>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(window @ Value::Object(_)) => Ok(Some(ClaudeWindow {
            utilization: window
                .get("utilization")
                .and_then(api_number)
                .ok_or_else(|| format!("Claude usage response has an invalid {key}"))?,
            resets_at: nullish_string(window, "resets_at")?,
        })),
        Some(_) => Err(format!("Claude usage response has an invalid {key}")),
    }
}

/// Upstream `ClaudeUsageResponseSchema.parse`.
fn parse_usage_response(body: &Value) -> Result<ClaudeUsage, String> {
    if !body.is_object() {
        return Err("Claude usage response is not an object".to_owned());
    }
    let mut legacy_scoped = Vec::new();
    for (field, name) in [
        ("seven_day_opus", "Opus"),
        ("seven_day_omelette", "Omelette"),
    ] {
        if let Some(window) = parse_window(body, field)? {
            legacy_scoped.push(ScopedLimit {
                dimension: "model",
                id: None,
                name: name.to_owned(),
                used_pct: Some(window.utilization),
                resets_at: window.resets_at,
            });
        }
    }
    let limits = match body.get("limits") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(entries)) => entries.iter().filter_map(scoped_limit_from_entry).collect(),
        Some(_) => return Err("Claude usage response has an invalid limits".to_owned()),
    };
    let extra_usage = match body.get("extra_usage") {
        None | Some(Value::Null) => None,
        Some(extra @ Value::Object(_)) => Some(ExtraUsage {
            is_enabled: match extra.get("is_enabled") {
                None => None,
                Some(Value::Bool(flag)) => Some(*flag),
                Some(_) => {
                    return Err("Claude usage response has an invalid is_enabled".to_owned());
                }
            },
            monthly_limit: nullish_number(extra, "monthly_limit")?,
            used_credits: nullish_number(extra, "used_credits")?,
            currency: nullish_string(extra, "currency")?,
        }),
        Some(_) => return Err("Claude usage response has an invalid extra_usage".to_owned()),
    };
    Ok(ClaudeUsage {
        five_hour: parse_window(body, "five_hour")?,
        seven_day: parse_window(body, "seven_day")?,
        legacy_scoped,
        limits,
        extra_usage,
    })
}

/// Upstream `scopedLimitsFromResponse` for one entry: malformed or other
/// kinds are skipped.
fn scoped_limit_from_entry(entry: &Value) -> Option<ScopedLimit> {
    if entry.get("kind").and_then(Value::as_str)? != "weekly_scoped" {
        return None;
    }
    let used_pct = nullish_number(entry, "percent").ok()?;
    let resets_at = nullish_string(entry, "resets_at").ok()?;
    let scope = entry.get("scope").filter(|scope| !scope.is_null());
    for dimension in ["model", "surface"] {
        let Some(label) = scope
            .and_then(|scope| scope.get(dimension))
            .filter(|label| !label.is_null())
        else {
            continue;
        };
        let text = |key: &str| {
            label
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let id = text("id");
        if let Some(name) = text("display_name").or_else(|| id.clone()) {
            return Some(ScopedLimit {
                dimension,
                id,
                name,
                used_pct,
                resets_at,
            });
        }
    }
    None
}

/// Upstream `normalizeName`.
fn normalize_name(name: &str) -> String {
    let mut normalized = String::new();
    let mut pending_separator = false;
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if pending_separator && !normalized.is_empty() {
                normalized.push('_');
            }
            pending_separator = false;
            normalized.push(ch);
        } else {
            pending_separator = true;
        }
    }
    normalized
}

/// Upstream `isSameLimit`.
fn is_same_limit(left: &ScopedLimit, right: &ScopedLimit) -> bool {
    if left.dimension != right.dimension {
        return false;
    }
    if let (Some(left_id), Some(right_id)) = (&left.id, &right.id) {
        return left_id == right_id;
    }
    normalize_name(&left.name) == normalize_name(&right.name)
}

/// Upstream `usageWindows`.
fn usage_windows(usage: &ClaudeUsage) -> Vec<UsageWindow> {
    let mut windows = Vec::new();
    for (window, id, label, short_label, duration) in [
        (&usage.five_hour, "five_hour", "Session", "5h", 5 * 3_600),
        (&usage.seven_day, "weekly", "Weekly", "wk", 7 * 86_400),
    ] {
        if let Some(window) = window {
            windows.push(window_from_used_pct(
                id.to_owned(),
                label.to_owned(),
                Some(short_label.to_owned()),
                true,
                Some(window.utilization),
                Some(f64::from(duration)),
                window.resets_at.clone(),
            ));
        }
    }
    // Upstream `reconcileScopedLimits`.
    let mut reconciled: Vec<ScopedLimit> = Vec::new();
    for limit in usage.legacy_scoped.iter() {
        reconciled.push(ScopedLimit {
            dimension: limit.dimension,
            id: limit.id.clone(),
            name: limit.name.clone(),
            used_pct: limit.used_pct,
            resets_at: limit.resets_at.clone(),
        });
    }
    for limit in &usage.limits {
        let merged = ScopedLimit {
            dimension: limit.dimension,
            id: limit.id.clone(),
            name: limit.name.clone(),
            used_pct: limit.used_pct,
            resets_at: limit.resets_at.clone(),
        };
        match reconciled
            .iter_mut()
            .find(|candidate| is_same_limit(candidate, limit))
        {
            Some(twin) => {
                *twin = ScopedLimit {
                    used_pct: merged.used_pct.or(twin.used_pct),
                    resets_at: merged.resets_at.clone().or(twin.resets_at.clone()),
                    ..merged
                };
            }
            None => reconciled.push(merged),
        }
    }
    let mut taken: Vec<String> = Vec::new();
    for limit in reconciled {
        let candidate = format!(
            "weekly_{}_{}",
            limit.dimension,
            limit
                .id
                .clone()
                .unwrap_or_else(|| normalize_name(&limit.name))
        );
        let mut id = candidate.clone();
        let mut suffix = 2;
        while taken.contains(&id) {
            id = format!("{candidate}_{suffix}");
            suffix += 1;
        }
        taken.push(id.clone());
        windows.push(window_from_used_pct(
            id,
            format!("Weekly \u{00b7} {}", limit.name),
            Some(format!("wk {}", limit.name)),
            false,
            limit.used_pct,
            Some(f64::from(7 * 86_400)),
            limit.resets_at,
        ));
    }
    if !windows.is_empty() {
        return windows;
    }
    // Upstream `extraUsageSummaryWindow`.
    if let Some(extra) = &usage.extra_usage
        && extra.is_enabled != Some(false)
        && let Some(used_pct) = used_pct_of(extra.used_credits, extra.monthly_limit)
    {
        windows.push(window_from_used_pct(
            "extra_usage_monthly".to_owned(),
            "Monthly spend".to_owned(),
            Some("mo".to_owned()),
            true,
            Some(used_pct),
            None,
            None,
        ));
    }
    windows
}

/// Upstream `usedPctOf`.
fn used_pct_of(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    match (used, limit) {
        (Some(used), Some(limit)) if limit > 0.0 => Some(used / limit * 100.0),
        _ => None,
    }
}

/// Upstream `toneFromUsedPct`.
pub(crate) fn tone_from_used_pct(used_pct: Option<f64>) -> UsageTone {
    match used_pct {
        None => UsageTone::Default,
        Some(used) if used > 90.0 => UsageTone::Danger,
        Some(used) if used >= 70.0 => UsageTone::Warning,
        Some(_) => UsageTone::Ok,
    }
}

/// Upstream `windowFromUsedPct` (with `toneFromUsedPct`).
fn window_from_used_pct(
    id: String,
    label: String,
    short_label: Option<String>,
    summary: bool,
    used_pct: Option<f64>,
    duration_seconds: Option<f64>,
    resets_at: Option<String>,
) -> UsageWindow {
    let nullable = |value: Option<f64>| match value {
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Null,
    };
    UsageWindow {
        id,
        label,
        short_label,
        summary: summary.then_some(true),
        used_pct: nullable(used_pct),
        remaining_pct: nullable(used_pct.map(|used| (100.0 - used).max(0.0))),
        resets_at: match resets_at {
            Some(resets_at) => OptionalNullable::Value(resets_at),
            None => OptionalNullable::Null,
        },
        duration_seconds,
        runs_out_at: OptionalNullable::Missing,
        shortfall_pct: OptionalNullable::Missing,
        tone: Some(tone_from_used_pct(used_pct)),
    }
}

/// Upstream `extraUsageBalances`.
fn extra_usage_balances(extra: Option<&ExtraUsage>) -> Vec<UsageBalance> {
    let Some(extra) = extra else {
        return Vec::new();
    };
    if !extra
        .currency
        .as_deref()
        .is_some_and(|currency| currency.eq_ignore_ascii_case("usd"))
    {
        return Vec::new();
    }
    let used = extra.used_credits.map(|credits| credits / 100.0);
    let limit = extra.monthly_limit.map(|limit| limit / 100.0);
    if used.is_none() && limit.is_none() {
        return Vec::new();
    }
    let optional = |value: Option<f64>| match value {
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Missing,
    };
    let remaining = match (used, limit) {
        (Some(used), Some(limit)) => Some((limit - used).max(0.0)),
        _ => None,
    };
    let used_pct = match (used, limit) {
        (Some(used), Some(limit)) if limit > 0.0 => Some(used / limit * 100.0),
        _ => None,
    };
    vec![UsageBalance {
        id: "extra_usage_monthly".to_owned(),
        label: "Extra usage".to_owned(),
        short_label: Some("extra".to_owned()),
        used: optional(used),
        remaining: optional(remaining),
        limit: optional(limit),
        unit: UsageBalanceUnit::Usd,
        resets_at: OptionalNullable::Missing,
        tone: Some(tone_from_used_pct(used_pct)),
    }]
}

/// Upstream `extraUsageDetails`.
fn extra_usage_details(extra: Option<&ExtraUsage>) -> Vec<UsageDetail> {
    let Some(enabled) = extra.and_then(|extra| extra.is_enabled) else {
        return Vec::new();
    };
    vec![UsageDetail {
        id: "extra_usage".to_owned(),
        label: "Extra usage".to_owned(),
        value: if enabled { "Enabled" } else { "Disabled" }.to_owned(),
        tone: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn observations_require_current_identity_evidence() {
        let mut state = UsageState::default();
        let mut credentials = ClaudeCredentials {
            route: "{}".into(),
            access_token: "a".into(),
            expires_at_ms: None,
            subscription_type: None,
            rate_limit_tier: None,
            account_uuid: Some("acct".into()),
            organization_uuid: Some("org".into()),
        };
        let mut login = Login {
            identity: Some("acct.org".into()),
            token_hash: sha256_hex(b"a"),
            login_key: sha256_hex(b"{}"),
            account: UsageAccount::default(),
            plan: None,
            id: "claude:acct.org".into(),
            cache_key: String::new(),
            store: LoginStore::Daemon,
            harness: HARNESS_LABEL.to_owned(),
        };
        assert!(login.matches_observation(&credentials, &state, 0));
        credentials.access_token = "b".into();
        credentials.account_uuid = Some("other".into());
        assert!(!login.matches_observation(&credentials, &state, 0));
        credentials.account_uuid = None;
        assert!(!login.matches_observation(&credentials, &state, 0));
        state.profiles.push_back(CachedProfile {
            token_hash: sha256_hex(b"b"),
            at: 0,
            profile: Profile {
                key: "acct.org".into(),
                label: None,
                plan: None,
            },
        });
        assert!(login.matches_observation(&credentials, &state, 0));
        assert!(!login.matches_observation(&credentials, &state, PROFILE_TTL_MS));
        login.identity = None;
        assert!(!login.matches_observation(&credentials, &state, 0));
        credentials.access_token = "a".into();
        assert!(login.matches_observation(&credentials, &state, 0));
        credentials.route = "[]".into();
        assert!(!login.matches_observation(&credentials, &state, 0));
    }

    #[test]
    fn observations_merge_only_matching_windows_and_preserve_failure() {
        let mut window = window_from_used_pct(
            "five_hour".into(),
            "Session".into(),
            None,
            true,
            Some(20.),
            None,
            None,
        );
        window.runs_out_at = OptionalNullable::Value("old".into());
        window.shortfall_pct = OptionalNullable::Value(10.);
        let mut weekly = window.clone();
        weekly.id = "weekly".into();
        let mut entry = base_entry(
            "id",
            &UsageAccount::default(),
            "old".into(),
            UsageEntryReport::Available(AvailableUsageReport {
                plan_label: None,
                observed_at: Some("old".into()),
                windows: vec![window, weekly.clone()],
                balances: Some(vec![]),
                details: None,
            }),
        );
        let mut update = ObservedUsageWindow {
            id: "missing",
            used_pct: 95.,
            resets_at_ms: Some(0),
        };
        let prior = entry.clone();
        assert!(
            merge_observation(&mut entry, std::slice::from_ref(&update), "now".into()).is_none()
        );
        assert_eq!(entry, prior);
        update.id = "five_hour";
        let success =
            merge_observation(&mut entry, std::slice::from_ref(&update), "now".into()).unwrap();
        assert_eq!(entry.successful_at.as_deref(), Some("now"));
        let report = &success.report.report;
        assert_eq!(report.observed_at, None);
        assert_eq!(report.balances, Some(vec![]));
        assert_eq!(report.windows[1], weekly);
        let first = &report.windows[0];
        assert_eq!(first.tone, Some(UsageTone::Danger));
        assert_eq!(first.remaining_pct, OptionalNullable::Value(5.));
        assert_eq!(first.runs_out_at, OptionalNullable::Missing);
        assert_eq!(first.shortfall_pct, OptionalNullable::Missing);
        let failure = error_report("temporary".into());
        let mut failed = failed_entry(
            "id",
            &UsageAccount::default(),
            "now".into(),
            failure.clone(),
            Some(success),
        );
        update.used_pct = 50.;
        update.resets_at_ms = None;
        let next = merge_observation(&mut failed, &[update], "later".into()).unwrap();
        assert_eq!(failed.report, failure);
        assert_eq!(failed.fetched_at, "later");
        assert_eq!(
            next.report.report.windows[0].resets_at,
            OptionalNullable::Value("1970-01-01T00:00:00.000Z".into())
        );
        assert_eq!(
            next.report.report.windows[0].used_pct,
            OptionalNullable::Value(50.)
        );
        assert_eq!(failed.last_successful, Some(next));
    }

    #[test]
    fn deferred_observation_survives_grace_promotion() {
        let mut state = UsageState::default();
        let deadline = TRANSIENT_BACKOFF_GRACE_MS;
        let retry = deadline + 1000;
        let mut entry = base_entry(
            "id",
            &UsageAccount::default(),
            "old".into(),
            UsageEntryReport::Available(AvailableUsageReport {
                plan_label: None,
                observed_at: None,
                windows: vec![window_from_used_pct(
                    "weekly".into(),
                    "Weekly".into(),
                    None,
                    true,
                    Some(20.),
                    None,
                    None,
                )],
                balances: None,
                details: None,
            }),
        );
        entry.refresh_deferred = Some(UsageRefreshDeferred {
            reason: "wait".into(),
            retry_at: iso(retry),
        });
        state.backoff.insert(
            "id".into(),
            Backoff {
                started_at_ms: 0,
                retry_at_ms: retry,
                report: error_report("wait".into()),
            },
        );
        let observed = merge_observation(
            &mut entry,
            &[ObservedUsageWindow {
                id: "weekly",
                used_pct: 45.,
                resets_at_ms: None,
            }],
            "later".into(),
        )
        .unwrap();
        state.successful.insert("id".into(), observed.clone());
        state.cache.insert(
            "id".into(),
            CachedEntry {
                entry,
                stale_at_ms: deadline,
            },
        );
        assert!(state.promote_due("id", deadline - 1, None).is_none());
        assert!(
            state
                .promote_due("id", deadline, Some((deadline, retry - 1)))
                .is_none()
        );
        let promoted = state
            .promote_due("id", deadline, Some((deadline, retry)))
            .unwrap();
        assert_eq!(promoted.last_successful, Some(observed));
        assert!(matches!(promoted.report, UsageEntryReport::Error(_)));
        assert!(state.promote_due("id", deadline, None).is_none());
    }

    #[test]
    fn an_account_keeps_an_earlier_success_only_while_every_login_waits() {
        let account = UsageAccount::default();
        let login = |key: &str, harness: &str| {
            Arc::new(Login {
                account: UsageAccount::default(),
                plan: None,
                id: "id".into(),
                cache_key: key.into(),
                login_key: key.into(),
                identity: None,
                token_hash: String::new(),
                store: LoginStore::Daemon,
                harness: harness.into(),
            })
        };
        let usage = AvailableUsageReport {
            plan_label: None,
            observed_at: None,
            windows: Vec::new(),
            balances: None,
            details: None,
        };
        let deferred = |retry_ms| UsageReportEntry {
            refresh_deferred: Some(UsageRefreshDeferred {
                reason: "wait".into(),
                retry_at: iso(retry_ms),
            }),
            ..base_entry(
                "id",
                &account,
                "now".into(),
                UsageEntryReport::Available(usage.clone()),
            )
        };
        let failed = |error: &str| {
            failed_entry(
                "id",
                &account,
                "now".into(),
                error_report(error.into()),
                None,
            )
        };
        let success = UsageLastSuccessful {
            fetched_at: "earlier".into(),
            report: TaggedAvailableUsageReport {
                status: Default::default(),
                report: usage.clone(),
            },
        };
        let logins = vec![login("a", "Claude"), login("b", "Work")];
        let mut state = UsageState::default();
        state.reports.insert("id".into(), logins.clone());
        state.successful.insert("a".into(), success.clone());
        state.backoff.insert(
            "a".into(),
            Backoff {
                started_at_ms: 0,
                retry_at_ms: 2_000,
                report: error_report("wait".into()),
            },
        );

        let both = state.account_entry(&logins, vec![deferred(2_000), deferred(1_000)]);
        assert_eq!(both, Some(deferred(1_000)));
        // The other login never succeeded, and waits too.
        let retry = unix_time_ms() + 60_000;
        let waiting = failed_entry("id", &account, "now".into(), rate_limited(retry), None);
        let kept = state.account_entry(&logins, vec![deferred(retry + 1_000), waiting]);
        assert_eq!(kept, Some(deferred(retry)));

        for (key, entry) in [("a", deferred(2_000)), ("b", failed("down"))] {
            state.cache.insert(
                key.into(),
                CachedEntry {
                    entry,
                    stale_at_ms: 0,
                },
            );
        }
        let mixed = state.cached_account_entry("id").unwrap();
        assert_eq!(mixed.report, error_report("down".into()));
        assert_eq!(mixed.last_successful, Some(success));
        assert_eq!(mixed.refresh_deferred, None);
        let errors: Vec<_> = mixed
            .login_errors
            .iter()
            .flatten()
            .map(|error| (error.harness.as_str(), error.report.clone()))
            .collect();
        let failure = |error: &str| {
            UsageLoginErrorReport::Error(UsageErrorReport {
                error: error.into(),
                retry_at: None,
            })
        };
        assert_eq!(
            errors,
            [("Claude", failure("wait")), ("Work", failure("down"))]
        );
    }

    #[test]
    fn rate_limit_delay_bounds() {
        for (strike, floor) in [(1, 300_000), (2, 900_000), (3, 1_800_000), (4, 3_600_000)] {
            assert_eq!(rate_limit_delay(strike, 0, 0.0), floor);
        }
        assert_eq!(rate_limit_delay(1, 0, 1.0), 360_000);
        assert_eq!(rate_limit_delay(1, 400_003, 1.0), 480_004);
        assert_eq!(rate_limit_delay(2, 0, 2.0), 1_020_000);
        assert_eq!(rate_limit_delay(1, 700_000, -1.0), 700_000);
        assert_eq!(rate_limit_delay(1, 3_550_000, 1.0), 3_600_000);
        assert_eq!(rate_limit_delay(5, i64::MAX, 0.0), 3_600_000);
    }

    #[test]
    fn plan_labels_follow_upstream() {
        assert_eq!(
            build_claude_plan(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max 20x")
        );
        assert_eq!(build_claude_plan(Some("pro"), None).as_deref(), Some("Pro"));
        assert_eq!(
            build_claude_plan(Some("team"), Some("tier_standard")).as_deref(),
            Some("Team")
        );
        assert_eq!(build_claude_plan(None, Some("x_5x")), None);
    }

    #[test]
    fn windows_map_like_upstream() {
        let body = json!({
            "five_hour": {"utilization": 42.0, "resets_at": "2026-12-12T10:00:00Z"},
            "seven_day": {"utilization": "75", "resets_at": null},
            "seven_day_opus": {"utilization": 95},
            "limits": [
                {"kind": "weekly_scoped", "percent": null, "scope": {"model": {"display_name": "Opus"}}},
                {"kind": "weekly_scoped", "percent": 3, "scope": {"surface": {"id": "claude-code", "display_name": "Claude Code"}}},
                {"kind": "other"},
                {"broken": true}
            ],
            "extra_usage": {"is_enabled": true, "monthly_limit": 5000, "used_credits": 1250, "currency": "USD"}
        });
        let usage = parse_usage_response(&body).expect("usage");
        let windows = usage_windows(&usage);
        let ids: Vec<&str> = windows.iter().map(|window| window.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "five_hour",
                "weekly",
                "weekly_model_opus",
                "weekly_surface_claude-code"
            ]
        );
        assert_eq!(windows[0].short_label.as_deref(), Some("5h"));
        assert_eq!(windows[0].used_pct, OptionalNullable::Value(42.0));
        assert_eq!(windows[0].remaining_pct, OptionalNullable::Value(58.0));
        assert_eq!(windows[0].tone, Some(UsageTone::Ok));
        assert_eq!(windows[1].tone, Some(UsageTone::Warning));
        assert_eq!(windows[1].resets_at, OptionalNullable::Null);
        // The limits[] twin keeps the legacy percentage it lacks.
        assert_eq!(windows[2].used_pct, OptionalNullable::Value(95.0));
        assert_eq!(windows[2].tone, Some(UsageTone::Danger));
        assert_eq!(windows[2].label, "Weekly \u{00b7} Opus");
        assert_eq!(windows[2].summary, None);
        assert_eq!(windows[3].short_label.as_deref(), Some("wk Claude Code"));

        let balances = extra_usage_balances(usage.extra_usage.as_ref());
        assert_eq!(balances[0].used, OptionalNullable::Value(12.5));
        assert_eq!(balances[0].remaining, OptionalNullable::Value(37.5));
        assert_eq!(balances[0].tone, Some(UsageTone::Ok));
        let details = extra_usage_details(usage.extra_usage.as_ref());
        assert_eq!(details[0].value, "Enabled");
    }

    #[test]
    fn extra_usage_is_the_summary_only_without_windows() {
        let body =
            json!({"extra_usage": {"monthly_limit": 1000, "used_credits": 950, "currency": "usd"}});
        let usage = parse_usage_response(&body).expect("usage");
        let windows = usage_windows(&usage);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "extra_usage_monthly");
        assert_eq!(windows[0].tone, Some(UsageTone::Danger));
        assert!(extra_usage_details(usage.extra_usage.as_ref()).is_empty());
    }

    #[test]
    fn names_normalize_like_upstream() {
        assert_eq!(normalize_name("  Claude Code!! "), "claude_code");
        assert_eq!(normalize_name("Opus 4.5"), "opus_4_5");
    }

    #[test]
    fn iso_timestamps_round_trip() {
        for ms in [0, 31 * 86_400_000, 1_700_000_000_123, 1_798_675_200_000] {
            assert_eq!(iso8601_to_unix_ms(&iso8601_utc_from_unix_ms(ms)), Some(ms));
        }
    }

    #[test]
    fn retry_after_reads_seconds_and_dates() {
        assert_eq!(retry_after_ms(Some("30"), 0), 30_000);
        assert_eq!(retry_after_ms(None, 0), 0);
        assert_eq!(
            retry_after_ms(Some("Thu, 01 Jan 1970 00:01:00 GMT"), 0),
            60_000
        );
    }
}
