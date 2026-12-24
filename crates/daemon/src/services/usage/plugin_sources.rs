//! `usage.list_reports` for the usage sources plugins register.
//!
//! Ported from upstream `plugins/usage-sources/index.ts` (`UsageSourceRegistry`): discovery
//! per scope, one report per account with its logins as fallbacks, and the fetch cache with
//! its error backoff, transient-backoff grace and manual refresh, and the account usage agents
//! observe while working. The built-in Claude source stays in [`UsageService`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared, join_all};
use futures_util::stream::{FuturesUnordered, StreamExt};
use paseo_agent::providers::ObservedAccountUsage;
use paseo_plugin_runtime::PluginUsageSourceMetadata;
use paseo_protocol::{
    AvailableUsageReport, OptionalNullable, TaggedAvailableUsageReport, UsageAccount,
    UsageEntryReport, UsageLastSuccessful, UsageLoginError, UsageLoginErrorReport, UsageRefresh,
    UsageRefreshDeferred, UsageReportEntry,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    ERROR_RETRY_MS, SOURCE_ID, TRANSIENT_BACKOFF_GRACE_MS, UsageService, error_report, iso,
    tone_from_used_pct,
};
use crate::integrations::sha256_hex;
use crate::router::{iso8601_utc_from_unix_ms, unix_time_ms};
use crate::services::agent::{
    AgentService, AgentUsageScope, ProviderUsageEnvironment, UsageLaunch,
};
use crate::services::plugin::PluginService;
use crate::services::workspace::iso8601_to_unix_ms;

/// Upstream's default `ttlMs`.
const DEFAULT_TTL_MS: i64 = 5 * 60_000;
/// Upstream `deadlineMs`: each login's fetch, all of which run together.
const FETCH_DEADLINE: Duration = Duration::from_secs(20);
/// Upstream `discoveryTtlMs` as the daemon configures it.
const DISCOVERY_TTL_MS: i64 = 60_000;

/// A usage source of one running plugin process.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PluginUsageSource {
    pub(crate) plugin_id: String,
    /// Changes when the plugin restarts, which drops what its former process reported.
    pub(crate) instance: u64,
    pub(crate) metadata: PluginUsageSourceMetadata,
}

impl PluginUsageSource {
    fn id(&self) -> &str {
        &self.metadata.id
    }

    fn manual(&self) -> bool {
        self.metadata.refresh.as_deref() == Some("manual")
    }

    fn ttl_ms(&self) -> i64 {
        self.metadata
            .cache_ttl_ms
            .and_then(|ttl| i64::try_from(ttl).ok())
            .filter(|ttl| *ttl > 0)
            .unwrap_or(DEFAULT_TTL_MS)
    }
}

/// Upstream `DiscoveredAccountSchema`.
#[derive(Clone, Deserialize)]
struct DiscoveredAccount {
    key: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    input: Value,
    #[serde(default)]
    report: Option<UsageEntryReport>,
}

fn parse_accounts(value: Value) -> Result<Vec<DiscoveredAccount>, String> {
    let accounts: Vec<DiscoveredAccount> =
        serde_json::from_value(value).map_err(|error| error.to_string())?;
    let valid_key = |key: &str| {
        (1..=128).contains(&key.len())
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    match accounts.iter().find(|account| {
        !valid_key(&account.key)
            || account.harness.as_deref() == Some("")
            || account.provider.as_deref() == Some("")
    }) {
        Some(account) => Err(format!("Invalid usage account: {:?}", account.key)),
        None => Ok(accounts),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Login {
    input: Value,
    harness: String,
    /// The provider the login belongs to, when the source names it.
    provider: Option<String>,
}

/// An account: every login that leads to it, in fallback order.
#[derive(Clone, Debug, PartialEq)]
struct KnownReport {
    source: Arc<PluginUsageSource>,
    label: Option<String>,
    logins: Vec<Login>,
}

impl KnownReport {
    fn add_login(&mut self, login: Login) {
        let input = canonical_json(&login.input);
        match self
            .logins
            .iter_mut()
            .find(|known| canonical_json(&known.input) == input)
        {
            None => self.logins.push(login),
            Some(known) if known.provider.is_none() => known.provider = login.provider,
            Some(_) => {}
        }
    }

    /// Upstream `resolveDefaultEnabled`: `Some(false)` when none of the account's providers is
    /// enabled and installed, so clients start with it hidden.
    fn default_enabled(&self, active: Option<&BTreeSet<String>>) -> Option<bool> {
        let active = active?;
        let mut hinted: Vec<_> = self
            .logins
            .iter()
            .filter_map(|login| login.provider.as_ref())
            .collect();
        if hinted.is_empty() {
            hinted.extend(self.source.metadata.providers.iter().flatten());
        }
        (!hinted.is_empty() && !hinted.into_iter().any(|id| active.contains(id))).then_some(false)
    }

    /// Upstream `resultKey`: a manual result belongs to the account, others to its logins.
    fn cache_key(&self, id: &str) -> String {
        if self.source.manual() {
            return id.to_owned();
        }
        let inputs = Value::Array(
            self.logins
                .iter()
                .map(|login| login.input.clone())
                .collect(),
        );
        format!("{id}:{}", sha256_hex(canonical_json(&inputs).as_bytes()))
    }

    fn entry(&self, id: &str, fetched_at: String, report: UsageEntryReport) -> UsageReportEntry {
        UsageReportEntry {
            id: id.to_owned(),
            account: UsageAccount {
                label: self.label.clone(),
            },
            fetched_at,
            source_id: self.source.id().to_owned(),
            source_label: self.source.metadata.label.clone(),
            icon: self.source.metadata.icon.clone(),
            default_enabled: None,
            refresh: self.source.manual().then_some(UsageRefresh::Manual),
            report,
            successful_at: None,
            refresh_deferred: None,
            last_successful: None,
            login_errors: None,
        }
    }

    /// Upstream `presentReport`: labels follow the current discovery, not the cached fetch.
    fn present(&self, mut entry: UsageReportEntry) -> UsageReportEntry {
        entry.account.label.clone_from(&self.label);
        for (error, login) in entry.login_errors.iter_mut().flatten().zip(&self.logins) {
            error.harness.clone_from(&login.harness);
        }
        entry
    }
}

/// Only the source that owns the provider receives its launch.
fn session_scope(source: &PluginUsageSource, session: &AgentUsageScope) -> Value {
    let mut scope = json!({
        "kind": "session",
        "provider": session.provider,
        "env": session.env,
    });
    if let Some(model) = &session.model {
        scope["model"] = json!(model);
    }
    if source.metadata.provider.as_ref() == Some(&session.provider) {
        scope["launch"] = launch_scope(&session.launch, &session.env);
    }
    scope
}

fn launch_scope(launch: &UsageLaunch, env: &BTreeMap<String, String>) -> Value {
    json!({"command": launch.command, "args": launch.args, "env": env})
}

/// Upstream `BASE_USAGE_DISCOVERY_LOCATOR_ENV_KEYS`.
const BASE_LOCATOR_ENV_KEYS: [&str; 7] = [
    "HOME",
    "USERPROFILE",
    "USER",
    "APPDATA",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// Upstream `selectProviderUsageEnv`: the variables that locate a login, so a source never sees
/// the provider's tokens. `None` when the provider configures none of them.
fn locator_env(
    source: &PluginUsageSource,
    environment: &ProviderUsageEnvironment,
) -> Option<BTreeMap<String, String>> {
    let allowed = |key: &str| {
        BASE_LOCATOR_ENV_KEYS.contains(&key)
            || source
                .metadata
                .locator_env_keys
                .iter()
                .flatten()
                .any(|declared| declared == key)
    };
    environment
        .configured_env_keys
        .iter()
        .any(|key| allowed(key))
        .then(|| {
            environment
                .env
                .iter()
                .filter(|(key, _)| allowed(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
}

/// One discovery call of a source.
struct Discovery {
    key: ScopeKey,
    scope: Value,
    /// Names the logins after the configured provider they were found through.
    harness: Option<String>,
}

/// Upstream `resolveHostScopes`: the host's own logins, then those of each configured provider
/// the source covers.
fn host_scopes(
    source: &PluginUsageSource,
    environments: &[ProviderUsageEnvironment],
) -> Vec<Discovery> {
    let mut scopes = vec![Discovery {
        key: ScopeKey::Host,
        scope: json!({"kind": "global"}),
        harness: None,
    }];
    for environment in environments {
        let owner = source.metadata.provider.as_ref() == Some(&environment.provider);
        let covers = source
            .metadata
            .providers
            .iter()
            .flatten()
            .any(|id| *id == environment.provider);
        let env = locator_env(source, environment);
        if !owner && (!covers || env.is_none()) {
            continue;
        }
        let mut scope = json!({
            "kind": "session",
            "provider": environment.provider,
            "env": env.unwrap_or_default(),
        });
        if owner && !environment.launch.command.is_empty() {
            scope["launch"] = launch_scope(&environment.launch, &environment.env);
        }
        // The launch carries the provider's environment: keep its digest only.
        let digest = sha256_hex(canonical_json(&scope).as_bytes());
        let key = ScopeKey::Provider(format!("{}:{digest}", source.id()));
        if scopes.iter().all(|known| known.key != key) {
            scopes.push(Discovery {
                key,
                scope,
                harness: Some(environment.label.clone()),
            });
        }
    }
    scopes
}

type Reports = BTreeMap<String, KnownReport>;

/// Reports discovery itself returned, by `source:input`. They answer one request only.
type DiscoveredReports = HashMap<String, UsageEntryReport>;

fn login_key(source: &PluginUsageSource, input: &Value) -> String {
    format!("{}:{}", source.id(), canonical_json(input))
}

/// Object keys sorted at every level: a plugin may list a locator's fields in any order.
fn canonical_json(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Array(items) => items.iter().map(sorted).collect(),
            Value::Object(fields) => fields
                .iter()
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .map(|(key, value)| (key.clone(), sorted(value)))
                .collect(),
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

#[derive(Clone)]
struct Outcome {
    report: UsageEntryReport,
    login_errors: Option<Vec<UsageLoginError>>,
}

impl Outcome {
    /// Upstream `scheduledBackoff`: the earliest retry, when every login gave a future one.
    fn scheduled(&self, now: i64) -> Option<(String, i64)> {
        self.login_errors
            .as_ref()?
            .iter()
            .map(|login| match &login.report {
                UsageLoginErrorReport::Error(error) => {
                    let at = iso8601_to_unix_ms(error.retry_at.as_ref()?.as_str())?;
                    (at > now).then(|| (error.error.clone(), at))
                }
                UsageLoginErrorReport::Unavailable { .. } => None,
            })
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .min_by_key(|(_, at)| *at)
    }
}

/// Upstream `mergeObservedReport`: `None` when the observation changes nothing. Windows it does
/// not name keep their fetched values.
fn merge_observed(
    report: &AvailableUsageReport,
    observed: &ObservedAccountUsage,
) -> Option<AvailableUsageReport> {
    let mut report = report.clone();
    let mut matched = false;
    for window in &mut report.windows {
        let Some(update) = observed.windows.iter().find(|w| w.id == window.id) else {
            continue;
        };
        matched = true;
        window.used_pct = OptionalNullable::Value(update.used_pct);
        window.remaining_pct = OptionalNullable::Value(update.remaining_pct);
        if let Some(ms) = update.resets_at_ms {
            window.resets_at = OptionalNullable::Value(iso8601_utc_from_unix_ms(ms));
        }
        window.tone = Some(tone_from_used_pct(Some(update.used_pct)));
        window.runs_out_at = OptionalNullable::Missing;
        window.shortfall_pct = OptionalNullable::Missing;
    }
    for update in &observed.balances {
        matched = true;
        let balances = report.balances.get_or_insert_default();
        match balances.iter_mut().find(|known| known.id == update.id) {
            Some(known) => known.clone_from(update),
            None => balances.push(update.clone()),
        }
    }
    if observed.plan_label.is_some() && observed.plan_label != report.plan_label {
        matched = true;
        report.plan_label.clone_from(&observed.plan_label);
    }
    // The observation is newer than the fetch the report came from.
    report.observed_at = None;
    matched.then_some(report)
}

struct CachedEntry {
    entry: UsageReportEntry,
    /// `None` answers until the next explicit refresh.
    stale_at_ms: Option<i64>,
}

struct Backoff {
    started_at_ms: i64,
    retry_at_ms: i64,
    outcome: Outcome,
}

impl Backoff {
    fn grace_ends(&self) -> i64 {
        self.started_at_ms + TRANSIENT_BACKOFF_GRACE_MS
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ScopeKey {
    Host,
    /// A configured provider's own environment, for one source.
    Provider(String),
    Agent(String),
}

struct ScopeReports {
    /// The agent session the reports belong to; empty for the host.
    identity: String,
    reports: Reports,
}

type PendingFetch = Shared<BoxFuture<'static, UsageReportEntry>>;

#[derive(Default)]
struct State {
    scopes: BTreeMap<ScopeKey, ScopeReports>,
    discoveries: HashMap<String, (i64, Vec<DiscoveredAccount>)>,
    cache: HashMap<String, CachedEntry>,
    successful: HashMap<String, UsageLastSuccessful>,
    failures: HashMap<String, u32>,
    backoff: HashMap<String, Backoff>,
    pending: HashMap<String, PendingFetch>,
    /// Accounts found offline for agents no client listed, by agent and source id.
    observed: HashMap<(String, String), ScopeReports>,
    /// Counts the changes of the accounts behind each source. What was read before does not count.
    epochs: HashMap<String, u64>,
}

impl State {
    /// Forgets the reports of sources that stopped or restarted, and cached results that no
    /// account refers to any more.
    fn retain_sources(&mut self, sources: &[Arc<PluginUsageSource>]) {
        for scope in self.scopes.values_mut() {
            scope
                .reports
                .retain(|_, report| sources.contains(&report.source));
        }
        let now = unix_time_ms();
        self.discoveries.retain(|_, (expires, _)| now < *expires);
        let active = self
            .scopes
            .values()
            .flat_map(|scope| &scope.reports)
            .map(|(id, known)| known.cache_key(id))
            // Accounts of several scopes merge into one report with its own login set.
            .chain(self.known().iter().map(|(id, known)| known.cache_key(id)))
            .collect::<std::collections::HashSet<_>>();
        self.cache.retain(|key, _| active.contains(key));
        self.successful.retain(|key, _| active.contains(key));
        self.failures.retain(|key, _| active.contains(key));
        self.backoff.retain(|key, _| active.contains(key));
    }

    fn epoch(&self, source_id: &str) -> u64 {
        self.epochs.get(source_id).copied().unwrap_or_default()
    }

    /// Forgets everything about the accounts of a source.
    fn forget(&mut self, source_id: &str) {
        *self.epochs.entry(source_id.to_owned()).or_default() += 1;
        let prefix = format!("{source_id}:");
        let other = |key: &str| !key.starts_with(&prefix);
        for scope in self.scopes.values_mut() {
            scope.reports.retain(|id, _| other(id));
        }
        self.discoveries.retain(|key, _| other(key));
        self.cache.retain(|key, _| other(key));
        self.successful.retain(|key, _| other(key));
        self.failures.retain(|key, _| other(key));
        self.backoff.retain(|key, _| other(key));
        self.pending.retain(|key, _| other(key));
        self.observed.retain(|(_, source), _| source != source_id);
    }

    /// Starts the scope over when it belongs to another session.
    fn open_scope(&mut self, key: &ScopeKey, identity: &str) {
        if self
            .scopes
            .get(key)
            .is_none_or(|stored| stored.identity != identity)
        {
            self.scopes.insert(
                key.clone(),
                ScopeReports {
                    identity: identity.to_owned(),
                    reports: Reports::new(),
                },
            );
        }
    }

    /// Replaces the source's accounts in the scope; `false` when the scope is gone.
    fn store(
        &mut self,
        key: &ScopeKey,
        source: &Arc<PluginUsageSource>,
        reports: &Reports,
    ) -> bool {
        let Some(stored) = self.scopes.get_mut(key) else {
            return false;
        };
        stored.reports.retain(|_, known| known.source != *source);
        stored.reports.extend(reports.clone());
        true
    }

    /// Every scope's accounts, the host's logins first.
    fn known(&self) -> Reports {
        let mut known = Reports::new();
        for (id, report) in self.scopes.values().flat_map(|scope| &scope.reports) {
            match known.get_mut(id) {
                None => {
                    known.insert(id.clone(), report.clone());
                }
                Some(merged) => {
                    if merged.label.is_none() {
                        merged.label.clone_from(&report.label);
                    }
                    for login in &report.logins {
                        merged.add_login(login.clone());
                    }
                }
            }
        }
        known
    }

    /// Whether an observation of the source has a successful report to update.
    fn has_mergeable(&self, source_id: &str) -> bool {
        self.cache.iter().any(|(key, cached)| {
            cached.entry.source_id == source_id
                && match cached.entry.report {
                    UsageEntryReport::Available(_) => true,
                    UsageEntryReport::Error(_) => self.successful.contains_key(key),
                    _ => false,
                }
        })
    }

    /// Upstream `mergeObservation`: updates every cached result of the account and returns the
    /// reports to announce. The cache keeps its age, so the next fetch still happens.
    fn merge_observation(
        &mut self,
        id: &str,
        observed: &ObservedAccountUsage,
        now: i64,
    ) -> Vec<UsageReportEntry> {
        let keys: Vec<_> = self
            .cache
            .iter()
            .filter(|(_, cached)| cached.entry.id == id)
            .map(|(key, _)| key.clone())
            .collect();
        let mut changed = Vec::new();
        for key in keys {
            self.promote_deferred(&key, now);
            let Some(cached) = self.cache.get_mut(&key) else {
                continue;
            };
            let entry = &mut cached.entry;
            let available = matches!(entry.report, UsageEntryReport::Available(_));
            let current = match &entry.report {
                UsageEntryReport::Available(report) => Some(report),
                UsageEntryReport::Error(_) => entry
                    .last_successful
                    .as_ref()
                    .or_else(|| self.successful.get(&key))
                    .map(|success| &success.report.report),
                _ => None,
            };
            let Some(report) = current.and_then(|report| merge_observed(report, observed)) else {
                continue;
            };
            let at = iso8601_utc_from_unix_ms(now);
            let success = UsageLastSuccessful {
                fetched_at: at.clone(),
                report: TaggedAvailableUsageReport {
                    status: Default::default(),
                    report: report.clone(),
                },
            };
            entry.fetched_at.clone_from(&at);
            if available {
                entry.successful_at = Some(at);
                entry.report = UsageEntryReport::Available(report);
            } else {
                entry.last_successful = Some(success.clone());
            }
            let entry = entry.clone();
            self.successful.insert(key.clone(), success);
            // A failed login must not replace what a healthy one of the account shows.
            let healthy_elsewhere = || {
                self.cache.iter().any(|(other, cached)| {
                    *other != key
                        && cached.entry.id == id
                        && cached.entry.refresh_deferred.is_none()
                        && matches!(cached.entry.report, UsageEntryReport::Available(_))
                })
            };
            if available || !healthy_elsewhere() {
                changed.push(entry);
            }
        }
        changed
    }

    /// Upstream `promoteCachedIfGraceElapsed`, for an entry outside any request.
    fn promote_deferred(&mut self, key: &str, now: i64) {
        if self.pending.contains_key(key) {
            return;
        }
        if let Some(cached) = self.cache.get_mut(key)
            && cached.entry.refresh_deferred.is_some()
            && let Some(backoff) = self.backoff.get(key)
            && now >= backoff.grace_ends()
        {
            let entry = &mut cached.entry;
            entry.refresh_deferred = None;
            entry.successful_at = None;
            entry.fetched_at = iso8601_utc_from_unix_ms(now);
            entry.report = backoff.outcome.report.clone();
            entry.login_errors.clone_from(&backoff.outcome.login_errors);
            entry.last_successful = self.successful.get(key).cloned();
            cached.stale_at_ms = Some(backoff.retry_at_ms);
        }
    }

    /// The error a deferred report stands for, once its grace has ended.
    fn promote_due(
        &mut self,
        id: &str,
        known: &KnownReport,
        key: &str,
        now: i64,
    ) -> Option<UsageReportEntry> {
        let backoff = self.backoff.get(key)?;
        if now < backoff.grace_ends() || now >= backoff.retry_at_ms {
            return None;
        }
        let entry = UsageReportEntry {
            login_errors: backoff.outcome.login_errors.clone(),
            last_successful: self.successful.get(key).cloned(),
            ..known.entry(
                id,
                iso8601_utc_from_unix_ms(now),
                backoff.outcome.report.clone(),
            )
        };
        let stale_at_ms = Some(backoff.retry_at_ms);
        self.cache.insert(
            key.to_owned(),
            CachedEntry {
                entry: entry.clone(),
                stale_at_ms,
            },
        );
        Some(entry)
    }

    /// Upstream `freshFor`.
    fn stale_at(&self, key: &str, entry: &UsageReportEntry, known: &KnownReport, now: i64) -> i64 {
        let ttl = known.source.ttl_ms();
        if entry.refresh_deferred.is_some()
            && let Some(backoff) = self.backoff.get(key)
        {
            return backoff.retry_at_ms.min(backoff.grace_ends());
        }
        if !matches!(entry.report, UsageEntryReport::Error(_)) {
            return now + ttl;
        }
        let failures = self.failures.get(key).copied().unwrap_or(1).max(1);
        let retry = ttl.min(ERROR_RETRY_MS.saturating_mul(1 << (failures - 1).min(20)));
        // With several failed logins, the first one that may succeed decides.
        entry
            .login_errors
            .iter()
            .flatten()
            .map(|login| match &login.report {
                UsageLoginErrorReport::Error(error) => error
                    .retry_at
                    .as_ref()
                    .and_then(|at| iso8601_to_unix_ms(at.as_str()))
                    .map_or(now + retry, |at| at.max(now + retry)),
                UsageLoginErrorReport::Unavailable { .. } => now + ttl,
            })
            .min()
            .unwrap_or(now + retry)
    }

    /// Caches what a fetch brought and returns the entry to show for it.
    fn finish(
        &mut self,
        id: &str,
        known: &KnownReport,
        key: &str,
        fetched_at: String,
        outcome: Outcome,
        now: i64,
    ) -> UsageReportEntry {
        let scheduled = (!known.source.manual())
            .then(|| outcome.scheduled(now))
            .flatten();
        let prior = self.successful.get(key).cloned();
        if let UsageEntryReport::Available(report) = &outcome.report {
            self.successful.insert(
                key.to_owned(),
                UsageLastSuccessful {
                    fetched_at: iso8601_utc_from_unix_ms(now),
                    report: TaggedAvailableUsageReport {
                        status: Default::default(),
                        report: report.clone(),
                    },
                },
            );
        }
        if matches!(outcome.report, UsageEntryReport::Error(_)) {
            *self.failures.entry(key.to_owned()).or_default() += 1;
        } else {
            self.failures.remove(key);
        }
        let started_at_ms = self
            .backoff
            .remove(key)
            .map_or(now, |backoff| backoff.started_at_ms);
        let entry = known.entry(id, fetched_at, outcome.report.clone());
        let entry = match (&scheduled, prior) {
            // A vendor's backoff shortly after a success keeps showing that success.
            (Some((reason, retry_at)), Some(prior))
                if now - started_at_ms < TRANSIENT_BACKOFF_GRACE_MS =>
            {
                UsageReportEntry {
                    successful_at: Some(prior.fetched_at),
                    refresh_deferred: Some(UsageRefreshDeferred {
                        reason: reason.clone(),
                        retry_at: iso(*retry_at),
                    }),
                    report: UsageEntryReport::Available(prior.report.report),
                    ..entry
                }
            }
            _ if matches!(outcome.report, UsageEntryReport::Available(_)) => UsageReportEntry {
                successful_at: Some(iso8601_utc_from_unix_ms(now)),
                ..entry
            },
            (_, prior) => UsageReportEntry {
                last_successful: prior,
                login_errors: outcome.login_errors.clone(),
                ..entry
            },
        };
        if let Some((_, retry_at_ms)) = scheduled {
            self.backoff.insert(
                key.to_owned(),
                Backoff {
                    started_at_ms,
                    retry_at_ms,
                    outcome,
                },
            );
        }
        let stale_at_ms = (!known.source.manual()).then(|| self.stale_at(key, &entry, known, now));
        self.cache.insert(
            key.to_owned(),
            CachedEntry {
                entry: entry.clone(),
                stale_at_ms,
            },
        );
        entry
    }
}

struct Inner {
    plugins: Arc<PluginService>,
    usage: UsageService,
    agents: AgentService,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(crate) struct PluginUsageService {
    inner: Arc<Inner>,
}

impl PluginUsageService {
    pub(crate) fn new(
        plugins: Arc<PluginService>,
        usage: UsageService,
        agents: AgentService,
    ) -> Self {
        let (sender, mut observations) = mpsc::unbounded_channel::<(String, _)>();
        agents.set_account_usage_sender(sender);
        let inner = Arc::new(Inner {
            plugins,
            usage,
            agents,
            state: Mutex::default(),
        });
        // One consumer keeps the observations in order without blocking the agents.
        let service = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some((agent_id, observed)) = observations.recv().await {
                let Some(inner) = service.upgrade() else {
                    break;
                };
                Self { inner }.observe_usage(&agent_id, &observed).await;
            }
        });
        Self { inner }
    }

    /// Upstream `observeUsage`: merges what an agent's provider reported into the cached reports
    /// of the account it runs under. It never fetches, so work spends no vendor rate limit.
    async fn observe_usage(&self, agent_id: &str, observed: &ObservedAccountUsage) {
        if !self.inner.usage.is_enabled() || !self.state().has_mergeable(observed.source_id) {
            return;
        }
        let Some(source) = self
            .sources()
            .into_iter()
            .find(|source| source.id() == observed.source_id)
        else {
            return;
        };
        for id in self.observed_reports(agent_id, &source).await {
            let changed = self
                .state()
                .merge_observation(&id, observed, unix_time_ms());
            for entry in changed {
                self.inner.usage.announce(&entry).await;
            }
        }
    }

    /// The source's accounts of the agent's session: those a client listed, else an offline
    /// discovery kept for the session.
    async fn observed_reports(
        &self,
        agent_id: &str,
        source: &Arc<PluginUsageSource>,
    ) -> Vec<String> {
        let observed_key = (agent_id.to_owned(), source.id().to_owned());
        let scope_key = ScopeKey::Agent(agent_id.to_owned());
        let Some(session) = self.inner.agents.usage_scope(agent_id).await else {
            self.state().observed.remove(&observed_key);
            return Vec::new();
        };
        let identity = session.identity();
        let ids = |scope: &ScopeReports| -> Vec<String> {
            scope
                .reports
                .iter()
                .filter(|(_, known)| known.source == *source)
                .map(|(id, _)| id.clone())
                .collect()
        };
        {
            let state = self.state();
            for scope in [
                state.scopes.get(&scope_key),
                state.observed.get(&observed_key),
            ] {
                if let Some(scope) = scope.filter(|scope| scope.identity == identity) {
                    let found = ids(scope);
                    if !found.is_empty() {
                        return found;
                    }
                }
            }
        }
        let mut scope = session_scope(source, &session);
        scope["offline"] = json!(true);
        let discovery = Discovery {
            key: scope_key,
            scope,
            harness: None,
        };
        let (reports, _) = self.discover(source, &discovery, false).await;
        let scope = ScopeReports { identity, reports };
        let found = ids(&scope);
        // An empty result is asked again, because the login may be rotating.
        if !found.is_empty() {
            self.state().observed.insert(observed_key, scope);
        }
        found
    }

    /// The accounts of these providers changed (upstream `invalidateProviders`).
    pub(crate) fn invalidate_providers(&self, providers: &[String]) {
        for source in self.sources() {
            let metadata = &source.metadata;
            let mut own = metadata
                .provider
                .iter()
                .chain(metadata.providers.iter().flatten());
            if own.any(|provider| providers.contains(provider)) {
                self.state().forget(source.id());
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .expect("plugin usage state mutex poisoned")
    }

    fn sources(&self) -> Vec<Arc<PluginUsageSource>> {
        let mut sources: Vec<Arc<PluginUsageSource>> = Vec::new();
        for source in self.inner.plugins.usage_sources() {
            // Report ids start with the source id, so the first plugin to claim one keeps it.
            if source.id() != SOURCE_ID && sources.iter().all(|known| known.id() != source.id()) {
                sources.push(Arc::new(source));
            }
        }
        sources
    }

    /// Passes every report the request selects to `on_report` as it resolves. A request
    /// [`UsageService::list_reports`] rejects yields nothing here; the caller sends its error.
    pub(crate) async fn list_reports(
        &self,
        report_ids: Option<&[String]>,
        agent_id: Option<&str>,
        force_refresh: bool,
        on_report: impl Fn(UsageReportEntry),
    ) {
        if !self.inner.usage.is_enabled() || agent_id.is_some() && report_ids.is_some() {
            return;
        }
        let sources = self.sources();
        self.state().retain_sources(&sources);
        if sources.is_empty() {
            return;
        }
        let agents = &self.inner.agents;
        if let Some(ids) = report_ids {
            let mut reports = self.state().known();
            reports.retain(|id, _| ids.contains(id));
            let active = agents.active_usage_providers().await;
            let on_report = |known: &KnownReport, mut entry: UsageReportEntry| {
                entry.default_enabled = known.default_enabled(active.as_ref());
                on_report(entry);
            };
            self.fetch_all(
                reports,
                &DiscoveredReports::new(),
                force_refresh,
                &on_report,
            )
            .await;
            return;
        }
        if let Some(id) = agent_id {
            self.list_agent_reports(&sources, id, force_refresh, &on_report)
                .await;
        } else {
            self.list_host_reports(&sources, force_refresh, &on_report)
                .await;
        }
    }

    async fn list_agent_reports(
        &self,
        sources: &[Arc<PluginUsageSource>],
        id: &str,
        force_refresh: bool,
        on_report: &impl Fn(UsageReportEntry),
    ) {
        let agents = &self.inner.agents;
        let key = ScopeKey::Agent(id.to_owned());
        let Some(session) = agents.usage_scope(id).await else {
            self.state().scopes.remove(&key);
            return;
        };
        let identity = session.identity();
        // A resumed agent may use another login, so only its own session's accounts count.
        self.state().open_scope(&key, &identity);
        // Each source streams on its own, so a slow one never delays the others.
        join_all(sources.iter().map(|source| async {
            let discovery = Discovery {
                key: key.clone(),
                scope: session_scope(source, &session),
                harness: None,
            };
            let (reports, discovered) = self.discover(source, &discovery, force_refresh).await;
            let current = agents.usage_scope(id).await;
            if current.is_none_or(|session| session.identity() != identity)
                || !self.state().store(&key, source, &reports)
            {
                return;
            }
            self.fetch_all(reports, &discovered, force_refresh, &|_, entry| {
                on_report(entry);
            })
            .await;
        }))
        .await;
    }

    async fn list_host_reports(
        &self,
        sources: &[Arc<PluginUsageSource>],
        force_refresh: bool,
        on_report: &impl Fn(UsageReportEntry),
    ) {
        let agents = &self.inner.agents;
        let (environments, active) = tokio::join!(
            agents.provider_usage_environments(),
            agents.active_usage_providers()
        );
        let discoveries: Vec<_> = sources
            .iter()
            .map(|source| host_scopes(source, &environments))
            .collect();
        {
            let keys: Vec<_> = discoveries.iter().flatten().map(|d| &d.key).collect();
            let mut state = self.state();
            state
                .scopes
                .retain(|key, _| !matches!(key, ScopeKey::Provider(_)) || keys.contains(&key));
            for key in keys {
                state.open_scope(key, "");
            }
        }
        let on_report = |known: &KnownReport, mut entry: UsageReportEntry| {
            entry.default_enabled = known.default_enabled(active.as_ref());
            on_report(entry);
        };
        join_all(
            sources
                .iter()
                .zip(&discoveries)
                .map(|(source, discoveries)| async {
                    let found = join_all(
                        discoveries
                            .iter()
                            .map(|discovery| self.discover(source, discovery, force_refresh)),
                    )
                    .await;
                    let mut discovered = DiscoveredReports::new();
                    let known = {
                        let mut state = self.state();
                        for (discovery, (reports, own)) in discoveries.iter().zip(found) {
                            state.store(&discovery.key, source, &reports);
                            discovered.extend(own);
                        }
                        let mut known = state.known();
                        known.retain(|_, known| known.source == *source);
                        known
                    };
                    self.fetch_all(known, &discovered, force_refresh, &on_report)
                        .await;
                }),
        )
        .await;
    }

    async fn discover(
        &self,
        source: &Arc<PluginUsageSource>,
        Discovery {
            key: scope_key,
            scope,
            harness,
        }: &Discovery,
        force_refresh: bool,
    ) -> (Reports, DiscoveredReports) {
        // The scope carries the agent's environment: keep its digest only.
        let cache_key = format!(
            "{}:{}:{}",
            source.id(),
            source.instance,
            sha256_hex(canonical_json(scope).as_bytes())
        );
        let epoch = self.state().epoch(source.id());
        let cached = (!force_refresh)
            .then(|| self.state().discoveries.get(&cache_key).cloned())
            .flatten()
            .filter(|(expires, _)| unix_time_ms() < *expires);
        let accounts = match cached {
            Some((_, accounts)) => Ok(accounts),
            None => self
                .inner
                .plugins
                .usage_discover(&source.plugin_id, source.id(), scope.clone())
                .await
                .and_then(parse_accounts)
                .inspect(|accounts| {
                    let expires = unix_time_ms() + DISCOVERY_TTL_MS;
                    let mut state = self.state();
                    if state.epoch(source.id()) == epoch {
                        state
                            .discoveries
                            .insert(cache_key, (expires, accounts.clone()));
                    }
                }),
        };
        let mut reports = Reports::new();
        let mut discovered = DiscoveredReports::new();
        let accounts = match accounts {
            Ok(accounts) => accounts,
            Err(error) => {
                eprintln!("usage source {} discovery failed: {error}", source.id());
                // A failed read does not confirm that the accounts are gone.
                if let Some(stored) = self.state().scopes.get(scope_key) {
                    reports = stored.reports.clone();
                    reports.retain(|_, known| known.source == *source);
                }
                return (reports, discovered);
            }
        };
        for account in accounts {
            if let Some(report) = account.report {
                discovered.insert(login_key(source, &account.input), report);
            }
            let login = Login {
                input: account.input,
                harness: harness
                    .clone()
                    .or(account.harness)
                    .unwrap_or_else(|| source.metadata.label.clone()),
                provider: account.provider,
            };
            reports
                .entry(format!("{}:{}", source.id(), account.key))
                .or_insert_with(|| KnownReport {
                    source: Arc::clone(source),
                    label: account.label,
                    logins: Vec::new(),
                })
                .add_login(login);
        }
        (reports, discovered)
    }

    async fn fetch_all(
        &self,
        reports: Reports,
        discovered: &DiscoveredReports,
        force_refresh: bool,
        on_report: &impl Fn(&KnownReport, UsageReportEntry),
    ) {
        let mut fetches = reports
            .iter()
            .map(|(id, known)| async move {
                let entry = self.fetch_entry(id, known, discovered, force_refresh).await;
                (known, known.present(entry))
            })
            .collect::<FuturesUnordered<_>>();
        while let Some((known, entry)) = fetches.next().await {
            on_report(known, entry);
        }
    }

    /// Upstream `fetchId`: the cached entry while it is fresh, else one shared fetch.
    async fn fetch_entry(
        &self,
        id: &str,
        known: &KnownReport,
        discovered: &DiscoveredReports,
        force_refresh: bool,
    ) -> UsageReportEntry {
        let key = known.cache_key(id);
        let request = {
            let mut state = self.state();
            let now = unix_time_ms();
            if !force_refresh
                && let Some(cached) = state.cache.get(&key)
                && cached.stale_at_ms.is_none_or(|stale| now < stale)
            {
                return cached.entry.clone();
            }
            if let Some(pending) = state.pending.get(&key) {
                pending.clone()
            } else {
                if !force_refresh {
                    if known.source.manual() {
                        let now = iso8601_utc_from_unix_ms(now);
                        return known.entry(id, now, UsageEntryReport::NotFetched);
                    }
                    if let Some(promoted) = state.promote_due(id, known, &key, now) {
                        return promoted;
                    }
                }
                let discovered = known
                    .logins
                    .iter()
                    .map(|login| {
                        discovered
                            .get(&login_key(&known.source, &login.input))
                            .cloned()
                    })
                    .collect();
                // The fetch outlives a client that disconnects, for whoever joined it.
                let epoch = state.epoch(known.source.id());
                let task = tokio::spawn(self.clone().fetch(
                    id.to_owned(),
                    known.clone(),
                    key.clone(),
                    discovered,
                    epoch,
                ));
                let service = self.clone();
                let (id, known, pending_key) = (id.to_owned(), known.clone(), key.clone());
                let request = async move {
                    let entry = task.await;
                    let mut state = service.state();
                    if state.epoch(known.source.id()) == epoch {
                        state.pending.remove(&pending_key);
                    }
                    drop(state);
                    entry.unwrap_or_else(|error| {
                        known.entry(
                            &id,
                            iso8601_utc_from_unix_ms(unix_time_ms()),
                            error_report(format!("Usage fetch failed: {error}")),
                        )
                    })
                }
                .boxed()
                .shared();
                // Drives the removal above even when every requester is gone.
                tokio::spawn(request.clone());
                state.pending.insert(key, request.clone());
                request
            }
        };
        request.await
    }

    async fn fetch(
        self,
        id: String,
        known: KnownReport,
        key: String,
        discovered: Vec<Option<UsageEntryReport>>,
        epoch: u64,
    ) -> UsageReportEntry {
        let fetched_at = iso8601_utc_from_unix_ms(unix_time_ms());
        let outcome = self.fetch_logins(&known, discovered).await;
        let now = unix_time_ms();
        let mut state = self.state();
        if state.epoch(known.source.id()) != epoch {
            // This is the former account.
            return known.entry(&id, fetched_at, outcome.report);
        }
        let entry = state.finish(&id, &known, &key, fetched_at, outcome, now);
        let promotion = entry
            .refresh_deferred
            .is_some()
            .then(|| state.backoff.get(&key).map(Backoff::grace_ends))
            .flatten();
        drop(state);
        if let Some(at) = promotion {
            self.schedule_promotion(id, known, key, at);
        }
        entry
    }

    /// Upstream `fetchWithFallback`: the first login in order with usage, else every failure.
    async fn fetch_logins(
        &self,
        known: &KnownReport,
        discovered: Vec<Option<UsageEntryReport>>,
    ) -> Outcome {
        // Together, because deadlines in sequence can exceed the client's request timeout.
        let attempts = join_all(known.logins.iter().zip(discovered).map(
            |(login, discovered)| async move {
                match discovered {
                    Some(report) => report,
                    None => self.fetch_login(&known.source, login).await,
                }
            },
        ))
        .await;
        let mut errors = Vec::new();
        for (login, report) in known.logins.iter().zip(attempts) {
            let report = match report {
                UsageEntryReport::Available(_) => {
                    return Outcome {
                        report,
                        login_errors: None,
                    };
                }
                UsageEntryReport::Unavailable { problem } => {
                    UsageLoginErrorReport::Unavailable { problem }
                }
                UsageEntryReport::Error(error) => UsageLoginErrorReport::Error(error),
                UsageEntryReport::NotFetched => match error_report("Invalid usage report".into()) {
                    UsageEntryReport::Error(error) => UsageLoginErrorReport::Error(error),
                    _ => continue,
                },
            };
            errors.push(UsageLoginError {
                harness: login.harness.clone(),
                report,
            });
        }
        let report = match errors.last().map(|login| login.report.clone()) {
            Some(UsageLoginErrorReport::Unavailable { problem }) => {
                UsageEntryReport::Unavailable { problem }
            }
            Some(UsageLoginErrorReport::Error(error)) => UsageEntryReport::Error(error),
            None => error_report("Usage account has no login".into()),
        };
        Outcome {
            report,
            login_errors: Some(errors),
        }
    }

    async fn fetch_login(&self, source: &PluginUsageSource, login: &Login) -> UsageEntryReport {
        let fetch =
            self.inner
                .plugins
                .usage_fetch(&source.plugin_id, source.id(), login.input.clone());
        match tokio::time::timeout(FETCH_DEADLINE, fetch).await {
            Err(_) => error_report("Usage fetch timed out".into()),
            Ok(result) => result
                .and_then(|report| {
                    serde_json::from_value(report)
                        .map_err(|error| format!("Invalid usage report: {error}"))
                })
                .unwrap_or_else(error_report),
        }
    }

    /// Upstream `syncBackoffTimer`: tells subscribers when a deferred report turns into the
    /// error it stands for.
    fn schedule_promotion(&self, id: String, known: KnownReport, key: String, at_ms: i64) {
        let inner = Arc::downgrade(&self.inner);
        let delay = Duration::from_millis(u64::try_from(at_ms - unix_time_ms()).unwrap_or(0));
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let service = Self { inner };
            let promoted = {
                let mut state = service.state();
                let deferred = state.backoff.get(&key).map(Backoff::grace_ends) == Some(at_ms)
                    && state
                        .cache
                        .get(&key)
                        .is_some_and(|cached| cached.entry.refresh_deferred.is_some());
                deferred
                    .then(|| state.promote_due(&id, &known, &key, unix_time_ms()))
                    .flatten()
            };
            if let Some(entry) = promoted {
                service.inner.usage.announce(&known.present(entry)).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(refresh: Option<&str>, inputs: &[Value]) -> KnownReport {
        let mut known = KnownReport {
            source: Arc::new(PluginUsageSource {
                plugin_id: "acme".into(),
                instance: 1,
                metadata: PluginUsageSourceMetadata {
                    id: "acme".into(),
                    label: "Acme".into(),
                    refresh: refresh.map(str::to_owned),
                    ..Default::default()
                },
            }),
            label: Some("Work".into()),
            logins: Vec::new(),
        };
        for input in inputs {
            known.add_login(Login {
                input: input.clone(),
                harness: "Acme CLI".into(),
                provider: None,
            });
        }
        known
    }

    fn available() -> Outcome {
        Outcome {
            report: UsageEntryReport::Available(Default::default()),
            login_errors: None,
        }
    }

    fn failed(retry_at: &[Option<i64>]) -> Outcome {
        let login_errors = retry_at
            .iter()
            .map(|at| UsageLoginError {
                harness: "Acme CLI".into(),
                report: UsageLoginErrorReport::Error(paseo_protocol::UsageErrorReport {
                    error: "busy".into(),
                    retry_at: at.map(iso),
                }),
            })
            .collect();
        Outcome {
            report: error_report("busy".into()),
            login_errors: Some(login_errors),
        }
    }

    #[test]
    fn accounts_need_a_plain_key_and_an_input() {
        assert!(parse_accounts(json!([{"key": "a.b-c_1", "input": null}])).is_ok());
        for invalid in [
            json!([{"key": "a b", "input": 1}]),
            json!([{"key": "", "input": 1}]),
            json!([{"key": "a", "input": 1, "harness": ""}]),
            json!([{"key": "a"}]),
            json!({}),
        ] {
            assert!(parse_accounts(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn the_same_locator_is_one_login_whatever_its_field_order() {
        let a = json!({"home": "/a", "nested": {"x": 1, "y": 2}});
        let b = json!({"nested": {"y": 2, "x": 1}, "home": "/a"});
        let one = known(None, &[a.clone(), b.clone()]);
        assert_eq!(one.logins.len(), 1);
        assert_eq!(one.cache_key("id"), known(None, &[b]).cache_key("id"));
        let two = known(None, &[a, json!(2)]);
        assert_ne!(one.cache_key("id"), two.cache_key("id"));
        assert_eq!(known(Some("manual"), &[json!(2)]).cache_key("id"), "id");
    }

    #[test]
    fn errors_back_off_up_to_the_ttl_and_keep_the_last_success() {
        let mut state = State::default();
        let known = known(None, &[json!(1)]);
        let mut finish = |outcome, now| {
            let entry = state.finish("id", &known, "key", "t".into(), outcome, now);
            (entry, state.cache["key"].stale_at_ms.unwrap() - now)
        };
        let (entry, fresh) = finish(available(), 1_000);
        assert_eq!(fresh, DEFAULT_TTL_MS);
        assert!(entry.successful_at.is_some());
        for expected in [30_000, 60_000, 120_000, 240_000, DEFAULT_TTL_MS] {
            let (entry, fresh) = finish(failed(&[None]), 2_000);
            assert_eq!(fresh, expected);
            assert!(entry.last_successful.is_some());
            assert_eq!(entry.login_errors.unwrap().len(), 1);
        }
    }

    #[test]
    fn a_vendor_backoff_defers_the_error_until_its_grace_ends() {
        let mut state = State::default();
        let known = known(None, &[json!(1), json!(2)]);
        let finish = |state: &mut State, outcome, now| {
            state.finish("id", &known, "key", "t".into(), outcome, now)
        };
        finish(&mut state, available(), 0);
        let retry = 2 * TRANSIENT_BACKOFF_GRACE_MS;
        let entry = finish(
            &mut state,
            failed(&[Some(retry), Some(retry + 1_000)]),
            1_000,
        );
        assert!(matches!(entry.report, UsageEntryReport::Available(_)));
        assert_eq!(entry.refresh_deferred.unwrap().retry_at, iso(retry));
        let grace = 1_000 + TRANSIENT_BACKOFF_GRACE_MS;
        assert_eq!(state.cache["key"].stale_at_ms, Some(grace));
        assert!(state.promote_due("id", &known, "key", grace - 1).is_none());
        let promoted = state.promote_due("id", &known, "key", grace).unwrap();
        assert!(matches!(promoted.report, UsageEntryReport::Error(_)));
        assert!(promoted.last_successful.is_some());

        // One login without a schedule makes it an ordinary failure.
        let entry = finish(&mut state, failed(&[Some(retry), None]), 2_000);
        assert!(matches!(entry.report, UsageEntryReport::Error(_)));
        assert!(state.backoff.is_empty());
    }

    #[test]
    fn an_observation_updates_the_account_without_renewing_its_cache() {
        let observed = ObservedAccountUsage {
            source_id: "acme",
            windows: vec![paseo_agent::providers::ObservedAccountWindow {
                id: "weekly".into(),
                used_pct: 92.0,
                remaining_pct: 8.0,
                resets_at_ms: None,
            }],
            balances: Vec::new(),
            plan_label: None,
        };
        let report: UsageEntryReport = serde_json::from_value(json!({
            "status": "available", "planLabel": "Pro", "observedAt": "2026-01-01T00:00:00.000Z",
            "windows": [
                {"id": "five_hour", "label": "5-hour", "usedPct": 1},
                {"id": "weekly", "label": "Weekly", "usedPct": 2, "shortfallPct": 3,
                 "resetsAt": "2026-01-02T00:00:00.000Z"}
            ]
        }))
        .unwrap();
        let success = Outcome {
            report,
            login_errors: None,
        };
        let known = known(None, &[json!(1)]);
        let mut state = State::default();
        assert!(!state.has_mergeable("acme"));
        state.finish("id", &known, "a", "t".into(), success.clone(), 0);
        assert!(state.has_mergeable("acme"));
        assert!(state.merge_observation("other", &observed, 5).is_empty());

        let stale = state.cache["a"].stale_at_ms;
        let changed = state.merge_observation("id", &observed, 5);
        assert_eq!(changed.len(), 1);
        assert_eq!(
            serde_json::to_value(&changed[0].report).unwrap(),
            json!({
                "status": "available", "planLabel": "Pro",
                "windows": [
                    {"id": "five_hour", "label": "5-hour", "usedPct": 1.0},
                    {"id": "weekly", "label": "Weekly", "usedPct": 92.0, "remainingPct": 8.0,
                     "resetsAt": "2026-01-02T00:00:00.000Z", "tone": "danger"}
                ]
            })
        );
        assert_eq!(state.cache["a"].stale_at_ms, stale);

        // A failed login of the same account takes it too, but stays quiet beside a healthy one.
        state.finish("id", &known, "b", "t".into(), success, 0);
        state.finish("id", &known, "b", "t".into(), failed(&[None]), 1);
        let changed = state.merge_observation("id", &observed, 6);
        assert_eq!(changed.len(), 1);
        assert!(matches!(changed[0].report, UsageEntryReport::Available(_)));
        state.cache.remove("a");
        let changed = state.merge_observation("id", &observed, 7);
        let last = changed[0].last_successful.as_ref().unwrap();
        assert_eq!(
            last.report.report.windows[1].used_pct,
            OptionalNullable::Value(92.0)
        );
    }

    #[test]
    fn a_manual_result_answers_until_the_next_refresh() {
        let mut state = State::default();
        let known = known(Some("manual"), &[json!(1)]);
        let entry = state.finish("id", &known, "id", "t".into(), failed(&[Some(9_000)]), 0);
        assert_eq!(entry.refresh, Some(UsageRefresh::Manual));
        assert_eq!(state.cache["id"].stale_at_ms, None);
        assert!(state.backoff.is_empty());
    }
}
