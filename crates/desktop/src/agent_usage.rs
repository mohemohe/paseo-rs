//! The usage of the account an agent runs under (upstream `usage/queries.ts` `useAgentUsage`,
//! `usage/model.ts`, `usage/pace.ts` and the agent part of `usage/format.ts`), shown by the
//! context window details of the composer.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use paseo_protocol::usage::{
    UsageEntryReport, UsageLoginErrorReport, UsageProblem, UsageReportEntry, UsageWindow,
};

use crate::bridge::BridgeCommand;
use crate::i18n::{Lang, tr, trf};
use crate::sidebar_actions::send;
use crate::sidebar_model::{iso_millis, usage_duration};
use crate::state::State;

/// Upstream `REPORTS_STALE_TIME_MS`.
const STALE_TIME: Duration = Duration::from_secs(60);
/// A host whose usage collection is off; upstream reads the setting and shows nothing.
const USAGE_OFF: &str = "Usage is off on this host.";

/// One shown report and what this client knows about it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AgentReport {
    pub(crate) entry: UsageReportEntry,
    /// A refresh of these readings failed, so they no longer support a forecast.
    forecast_stale: bool,
    /// The user refreshed it, so a deferred refresh is worth a notice.
    acknowledged: bool,
}

impl AgentReport {
    fn new(entry: UsageReportEntry, acknowledged: bool) -> Self {
        Self {
            entry,
            forecast_stale: false,
            acknowledged,
        }
    }

    /// Upstream `laterFetched`: the later-fetched of two copies of one report stays.
    fn replace(&mut self, mut arriving: Self) {
        let shown_at = iso_millis(&self.entry.fetched_at);
        let arriving_at = iso_millis(&arriving.entry.fetched_at);
        if let (Some(shown_at), Some(arriving_at)) = (shown_at, arriving_at)
            && (shown_at > arriving_at || shown_at == arriving_at && self.forecast_stale)
        {
            return;
        }
        arriving.acknowledged |= self.acknowledged
            && matches!(arriving.entry.report, UsageEntryReport::Available(_))
            && arriving.entry.refresh_deferred.is_some();
        *self = arriving;
    }

    fn deferred_until(&self) -> Option<&str> {
        matches!(self.entry.report, UsageEntryReport::Available(_))
            .then_some(self.entry.refresh_deferred.as_ref()?)
            .map(|deferred| deferred.retry_at.as_str())
    }

    /// The windows shown are from before the latest, failed attempt.
    pub(crate) fn retained(&self) -> bool {
        !matches!(self.entry.report, UsageEntryReport::Available(_))
            && self.entry.last_successful.is_some()
    }

    fn successful_at(&self) -> Option<&str> {
        match &self.entry.report {
            UsageEntryReport::Available(_) => Some(
                self.entry
                    .successful_at
                    .as_deref()
                    .unwrap_or(&self.entry.fetched_at),
            ),
            _ => self
                .entry
                .last_successful
                .as_ref()
                .map(|last| last.fetched_at.as_str()),
        }
    }

    pub(crate) fn windows(&self) -> &[UsageWindow] {
        match &self.entry.report {
            UsageEntryReport::Available(report) => &report.windows,
            _ => self
                .entry
                .last_successful
                .as_ref()
                .map_or(&[], |last| &last.report.report.windows),
        }
    }

    /// When the readings were taken, for a forecast.
    pub(crate) fn forecast_at(&self) -> Option<&str> {
        match &self.entry.report {
            UsageEntryReport::Available(report) if !self.forecast_stale => {
                report.observed_at.as_deref().or(self.successful_at())
            }
            _ => None,
        }
    }

    /// Upstream `usageNotice`.
    pub(crate) fn notice(&self, now: i64, lang: Lang) -> Option<String> {
        if self.entry.report == UsageEntryReport::NotFetched {
            return Some(trf(
                lang,
                "まだ確認していません。{0} の使用状況は、更新したときだけ更新されます。",
                &[&self.entry.source_label],
            ));
        }
        let until = self.deferred_until().filter(|_| self.acknowledged)?;
        Some(trf(
            lang,
            "レート制限中 · {0}後に再試行",
            &[&remaining(until, now, lang)?],
        ))
    }

    /// Upstream `usageFailureMessages`: one line per login of a failed attempt.
    pub(crate) fn failures(&self, now: i64, lang: Lang) -> Vec<String> {
        let own = match &self.entry.report {
            UsageEntryReport::Error(error) => UsageLoginErrorReport::Error(error.clone()),
            UsageEntryReport::Unavailable { problem } => UsageLoginErrorReport::Unavailable {
                problem: problem.clone(),
            },
            _ => return Vec::new(),
        };
        match &self.entry.login_errors {
            Some(logins) => logins
                .iter()
                .map(|login| {
                    format!(
                        "{}: {}",
                        login.harness,
                        failure_text(&login.report, now, lang)
                    )
                })
                .collect(),
            None => vec![failure_text(&own, now, lang)],
        }
    }

    /// Upstream `UsageFreshness`: how old the readings are, and when a deferred refresh retries.
    pub(crate) fn freshness(&self, now: i64, lang: Lang) -> String {
        let updated = match self.successful_at().and_then(|at| ago(at, now, lang)) {
            Some(ago) if self.retained() => trf(lang, "最終更新: {0}", &[&ago]),
            Some(ago) => trf(lang, "更新: {0}", &[&ago]),
            None => tr(lang, "正常な更新はまだありません").to_owned(),
        };
        match self.deferred_until().and_then(|at| retry(at, now, lang)) {
            Some(retry) => format!("{updated} · {retry}"),
            None => updated,
        }
    }
}

fn remaining(iso: &str, now: i64, lang: Lang) -> Option<String> {
    let left = iso_millis(iso)? - now;
    (left > 0).then(|| usage_duration(left, lang))
}

fn retry(iso: &str, now: i64, lang: Lang) -> Option<String> {
    Some(trf(lang, "{0}後に再試行", &[&remaining(iso, now, lang)?]))
}

/// Upstream `formatAgo`.
pub(crate) fn ago(iso: &str, now: i64, lang: Lang) -> Option<String> {
    let minutes = (now - iso_millis(iso)?).div_euclid(60_000);
    Some(match minutes {
        ..1 => tr(lang, "たった今").to_owned(),
        1..60 => trf(lang, "{0}分前", &[&minutes.to_string()]),
        60..1440 => trf(lang, "{0}時間前", &[&(minutes / 60).to_string()]),
        _ => trf(lang, "{0}日前", &[&(minutes / 1440).to_string()]),
    })
}

/// Upstream `usageProblemText`.
fn failure_text(report: &UsageLoginErrorReport, now: i64, lang: Lang) -> String {
    let remedy = |command: &Option<String>| match command {
        Some(command) => trf(lang, "{0} を実行して更新してください。", &[command]),
        None => tr(lang, "再度サインインしてください。").to_owned(),
    };
    match report {
        UsageLoginErrorReport::Error(error) => match error
            .retry_at
            .as_ref()
            .and_then(|at| retry(at.as_str(), now, lang))
        {
            Some(retry) => format!("{} {retry}", error.error),
            None => error.error.clone(),
        },
        UsageLoginErrorReport::Unavailable { problem } => match problem {
            UsageProblem::NoQuota { detail } => detail.clone(),
            UsageProblem::Rejected {
                status,
                refreshed_by,
            } => trf(
                lang,
                "ログインが拒否されました (HTTP {0})。{1}",
                &[&status.to_string(), &remedy(refreshed_by)],
            ),
            UsageProblem::Expired {
                expires_at,
                refreshed_by,
            } => trf(
                lang,
                "ログインは{0}に期限切れになりました。{1}",
                &[
                    &ago(expires_at.as_str(), now, lang).unwrap_or_default(),
                    &remedy(refreshed_by),
                ],
            ),
        },
    }
}

/// Where a window is heading at its average pace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pace {
    Unknown,
    Reached,
    /// Runs out before the reset, at this Unix time in milliseconds.
    RunsOut(i64),
    Tight,
    OnTrack,
}

/// Upstream `usagePace`: an estimate as of the reading. The clock only expires it.
pub(crate) fn usage_pace(window: &UsageWindow, observed_at: Option<&str>, now: i64) -> Pace {
    let Some(observed_at) = observed_at else {
        return Pace::Unknown;
    };
    let reset = window.resets_at.as_value().and_then(|at| iso_millis(at));
    if reset.is_some_and(|reset| reset <= now) {
        return Pace::Unknown;
    }
    let used = window.used_pct.as_value().copied().or_else(|| {
        window
            .remaining_pct
            .as_value()
            .map(|remaining| 100.0 - remaining)
    });
    if used.is_some_and(|used| used >= 100.0) {
        return Pace::Reached;
    }
    if let Some(at) = window.runs_out_at.as_value().and_then(|at| iso_millis(at))
        && reset.is_none_or(|reset| at < reset)
    {
        return Pace::RunsOut(at);
    }
    let (Some(used), Some(reset), Some(sampled)) = (
        used.filter(|used| used.is_finite() && *used >= 0.0),
        reset,
        iso_millis(observed_at),
    ) else {
        return Pace::Unknown;
    };
    let duration = window.duration_seconds.unwrap_or(0.0) * 1_000.0;
    let elapsed = sampled as f64 - (reset as f64 - duration);
    let minimum = (duration * 0.01).clamp(60_000.0, 3_600_000.0);
    if !elapsed.is_finite() || sampled >= reset || elapsed < minimum {
        return Pace::Unknown;
    }
    let projected = used / elapsed * duration;
    if projected > 100.0 {
        return Pace::RunsOut((sampled as f64 + (100.0 - used) / used * elapsed) as i64);
    }
    if projected >= 90.0 {
        Pace::Tight
    } else {
        Pace::OnTrack
    }
}

/// An agent, on the displayed host or on another one (`server_id`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AgentRef {
    pub server_id: Option<String>,
    pub agent_id: String,
}

#[derive(Clone, Debug)]
struct Refresh {
    report_id: String,
    fetched_at: String,
    found: bool,
}

#[derive(Clone, Debug, Default)]
struct AgentUsage {
    /// The account scope the reports belong to; a resumed agent may use another login.
    scope: Option<String>,
    reports: Option<Vec<AgentReport>>,
    error: Option<String>,
    loaded_at: Option<Instant>,
    /// The list request in flight and the reports it has streamed.
    listing: Option<(u64, BTreeSet<String>)>,
    refreshing: HashMap<u64, Refresh>,
    refresh_failed: HashSet<String>,
}

/// What the details show of an agent's usage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AgentUsageView<'a> {
    Nothing,
    Loading,
    Error(&'a str),
    Ready(&'a [AgentReport]),
}

/// The usage reports read for each agent on this connection.
#[derive(Clone, Debug, Default)]
pub(crate) struct AgentUsageStore {
    agents: HashMap<AgentRef, AgentUsage>,
    next_request: u64,
}

impl AgentUsageStore {
    pub(crate) fn view(&self, agent: &AgentRef) -> AgentUsageView<'_> {
        let Some(usage) = self.agents.get(agent) else {
            return AgentUsageView::Nothing;
        };
        // Reports from before a failure would pass for the complete, current usage.
        if let Some(error) = &usage.error {
            return AgentUsageView::Error(error);
        }
        match &usage.reports {
            Some(reports) if !reports.is_empty() => AgentUsageView::Ready(reports),
            _ if usage.listing.is_some() => AgentUsageView::Loading,
            _ => AgentUsageView::Nothing,
        }
    }

    pub(crate) fn is_refreshing(&self, agent: &AgentRef, report_id: &str) -> bool {
        self.agents.get(agent).is_some_and(|usage| {
            usage
                .refreshing
                .values()
                .any(|refresh| refresh.report_id == report_id)
        })
    }

    pub(crate) fn refresh_failed(&self, agent: &AgentRef, report_id: &str) -> bool {
        self.agents
            .get(agent)
            .is_some_and(|usage| usage.refresh_failed.contains(report_id))
    }

    fn request_id(&mut self) -> u64 {
        self.next_request += 1;
        self.next_request
    }

    /// The request to send for details that just opened, unless the reports are fresh.
    fn begin_list(&mut self, agent: &AgentRef, scope: Option<&str>) -> Option<u64> {
        let request_id = self.next_request + 1;
        let usage = self.agents.entry(agent.clone()).or_default();
        // Hosts without scope keys cannot say whether the agent still uses the same login.
        if usage.scope.as_deref() != scope || scope.is_none() && usage.listing.is_none() {
            *usage = AgentUsage {
                scope: scope.map(str::to_owned),
                ..AgentUsage::default()
            };
        }
        if usage.listing.is_some()
            || usage
                .loaded_at
                .is_some_and(|loaded| loaded.elapsed() < STALE_TIME)
        {
            return None;
        }
        usage.listing = Some((request_id, BTreeSet::new()));
        Some(self.request_id())
    }

    fn begin_refresh(&mut self, agent: &AgentRef, report_id: &str) -> Option<u64> {
        if self.is_refreshing(agent, report_id) {
            return None;
        }
        let request_id = self.next_request + 1;
        let usage = self.agents.get_mut(agent)?;
        let shown = usage
            .reports
            .as_ref()?
            .iter()
            .find(|shown| shown.entry.id == report_id)?;
        let refresh = Refresh {
            report_id: report_id.to_owned(),
            fetched_at: shown.entry.fetched_at.clone(),
            found: false,
        };
        usage.refresh_failed.remove(report_id);
        usage.refreshing.insert(request_id, refresh);
        Some(self.request_id())
    }

    /// A report streamed for `request_id`. One of a request that is no longer awaited is dropped.
    pub(crate) fn report(&mut self, agent: &AgentRef, request_id: u64, entry: UsageReportEntry) {
        let Some(usage) = self.agents.get_mut(agent) else {
            return;
        };
        if let Some(refresh) = usage.refreshing.get_mut(&request_id) {
            if refresh.report_id != entry.id {
                return;
            }
            refresh.found = true;
            if let Some(shown) = usage
                .reports
                .iter_mut()
                .flatten()
                .find(|shown| shown.entry.id == entry.id)
            {
                shown.replace(AgentReport::new(entry, true));
            }
            return;
        }
        let Some((listing, listed)) = &mut usage.listing else {
            return;
        };
        if *listing != request_id {
            return;
        }
        listed.insert(entry.id.clone());
        usage.error = None;
        let reports = usage.reports.get_or_insert_default();
        let arriving = AgentReport::new(entry, false);
        match reports
            .iter_mut()
            .find(|shown| shown.entry.id == arriving.entry.id)
        {
            Some(shown) => shown.replace(arriving),
            None => reports.push(arriving),
        }
    }

    pub(crate) fn finish(&mut self, agent: &AgentRef, request_id: u64, error: Option<String>) {
        let Some(usage) = self.agents.get_mut(agent) else {
            return;
        };
        if let Some(refresh) = usage.refreshing.remove(&request_id) {
            if error.is_some() {
                for shown in usage.reports.iter_mut().flatten() {
                    shown.forecast_stale |= shown.entry.id == refresh.report_id
                        && shown.entry.fetched_at == refresh.fetched_at;
                }
                usage.refresh_failed.insert(refresh.report_id);
            } else if !refresh.found
                && let Some(reports) = &mut usage.reports
            {
                reports.retain(|shown| shown.entry.id != refresh.report_id);
            }
            return;
        }
        let Some((_, listed)) = usage.listing.take_if(|(listing, _)| *listing == request_id) else {
            return;
        };
        match error {
            Some(error) if error == USAGE_OFF => {
                usage.error = None;
                usage.reports = None;
            }
            Some(error) => {
                usage.error = Some(error);
                usage.loaded_at = None;
            }
            None => {
                usage.error = None;
                usage.loaded_at = Some(Instant::now());
                usage
                    .reports
                    .get_or_insert_default()
                    .retain(|shown| listed.contains(&shown.entry.id));
            }
        }
    }

    /// Upstream `applyPushedReport`, on every list of the displayed host that shows the account.
    pub(crate) fn pushed(&mut self, entry: &UsageReportEntry) {
        for (_, usage) in self
            .agents
            .iter_mut()
            .filter(|(agent, _)| agent.server_id.is_none())
        {
            for shown in usage
                .reports
                .iter_mut()
                .flatten()
                .filter(|shown| shown.entry.id == entry.id)
            {
                shown.replace(AgentReport::new(entry.clone(), false));
            }
        }
    }

    /// The connection dropped: nothing in flight will be answered.
    pub(crate) fn clear(&mut self) {
        self.agents.clear();
    }

    /// Fills an agent's reports as a finished list would.
    pub(crate) fn seed(&mut self, agent: AgentRef, entries: Vec<UsageReportEntry>) {
        let reports = entries
            .into_iter()
            .map(|entry| AgentReport::new(entry, false))
            .collect();
        self.agents.insert(
            agent,
            AgentUsage {
                reports: Some(reports),
                loaded_at: Some(Instant::now()),
                ..AgentUsage::default()
            },
        );
    }
}

/// The context window details opened: read the agent's usage unless it is fresh.
pub(crate) fn open(state: &mut State, agent: &AgentRef, scope: Option<&str>) {
    if !state.live_mode || !state.is_connected() {
        return;
    }
    if let Some(request_id) = state.agent_usage.begin_list(agent, scope) {
        request(state, agent, request_id, false);
    }
}

/// Re-reads one of the agent's reports now.
pub(crate) fn refresh(state: &mut State, agent: &AgentRef, report_id: &str) {
    if !state.live_mode || !state.is_connected() {
        return;
    }
    if let Some(request_id) = state.agent_usage.begin_refresh(agent, report_id) {
        request(state, agent, request_id, true);
    }
}

fn request(state: &mut State, agent: &AgentRef, request_id: u64, force: bool) {
    let command = BridgeCommand::RefreshAgentUsage {
        agent: agent.clone(),
        request_id,
        force,
    };
    if !send(state, command) {
        let error = tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned();
        state.agent_usage.finish(agent, request_id, Some(error));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: &str = "2026-12-22T00:00:00.000Z";

    fn now() -> i64 {
        iso_millis(NOW).unwrap()
    }

    fn entry(id: &str, fetched_at: &str, used: f64) -> UsageReportEntry {
        serde_json::from_value(json!({
            "id": id, "sourceId": "acme", "sourceLabel": "Acme", "account": {},
            "fetchedAt": fetched_at,
            "report": {"status": "available", "windows": [
                {"id": "weekly", "label": "Weekly", "usedPct": used}
            ]}
        }))
        .unwrap()
    }

    fn agent() -> AgentRef {
        AgentRef {
            server_id: None,
            agent_id: "agt_1".into(),
        }
    }

    fn used(store: &AgentUsageStore) -> Vec<(String, f64)> {
        let AgentUsageView::Ready(reports) = store.view(&agent()) else {
            return Vec::new();
        };
        reports
            .iter()
            .map(|r| {
                let used = *r.windows()[0].used_pct.as_value().unwrap();
                (r.entry.id.clone(), used)
            })
            .collect()
    }

    fn window(value: serde_json::Value) -> UsageWindow {
        let mut window = json!({"id": "w", "label": "W"});
        for (key, value) in value.as_object().unwrap() {
            window[key] = value.clone();
        }
        serde_json::from_value(window).unwrap()
    }

    #[test]
    fn pace_follows_upstream_estimates() {
        let pace = |value| usage_pace(&window(value), Some(NOW), now());
        // Halfway through a ten-hour window.
        let half = |used: f64| json!({"usedPct": used, "durationSeconds": 36_000, "resetsAt": "2026-12-22T05:00:00Z"});
        assert_eq!(pace(half(20.0)), Pace::OnTrack);
        assert_eq!(pace(half(46.0)), Pace::Tight);
        assert_eq!(pace(half(100.0)), Pace::Reached);
        // 80% after five hours leaves 1.25 hours.
        assert_eq!(pace(half(80.0)), Pace::RunsOut(now() + 4_500_000));
        assert_eq!(
            pace(json!({"usedPct": 1.0, "runsOutAt": "2026-12-22T01:00:00Z"})),
            Pace::RunsOut(now() + 3_600_000)
        );
        assert_eq!(
            pace(json!({"usedPct": 100.0, "resetsAt": "2026-12-21T00:00:00Z"})),
            Pace::Unknown
        );
        assert_eq!(usage_pace(&window(half(80.0)), None, now()), Pace::Unknown);
    }

    #[test]
    fn a_list_streams_then_drops_missing_reports_and_stays_fresh() {
        let mut store = AgentUsageStore::default();
        assert_eq!(store.view(&agent()), AgentUsageView::Nothing);
        let first = store.begin_list(&agent(), Some("scope")).unwrap();
        assert_eq!(store.view(&agent()), AgentUsageView::Loading);
        assert_eq!(store.begin_list(&agent(), Some("scope")), None);
        store.report(&agent(), first, entry("a", NOW, 1.0));
        store.report(&agent(), first, entry("b", NOW, 2.0));
        store.report(&agent(), first + 9, entry("late", NOW, 3.0));
        store.finish(&agent(), first, None);
        assert_eq!(used(&store), [("a".into(), 1.0), ("b".into(), 2.0)]);
        assert_eq!(store.begin_list(&agent(), Some("scope")), None, "fresh");

        // Another login starts over, and an agent without an account shows nothing.
        let second = store.begin_list(&agent(), Some("other")).unwrap();
        assert_eq!(store.view(&agent()), AgentUsageView::Loading);
        store.finish(&agent(), first, Some("stale".into()));
        store.finish(&agent(), second, None);
        assert_eq!(store.view(&agent()), AgentUsageView::Nothing);
    }

    #[test]
    fn failures_replace_the_reports_but_a_disabled_host_shows_nothing() {
        let mut store = AgentUsageStore::default();
        let id = store.begin_list(&agent(), None).unwrap();
        store.finish(&agent(), id, Some("boom".into()));
        assert_eq!(store.view(&agent()), AgentUsageView::Error("boom"));
        let id = store.begin_list(&agent(), None).unwrap();
        store.finish(&agent(), id, Some(USAGE_OFF.into()));
        assert_eq!(store.view(&agent()), AgentUsageView::Nothing);
    }

    #[test]
    fn a_refresh_replaces_only_its_report_and_keeps_readings_on_failure() {
        let mut store = AgentUsageStore::default();
        store.seed(agent(), vec![entry("a", NOW, 1.0), entry("b", NOW, 2.0)]);
        let later = "2026-12-22T00:01:00.000Z";
        let id = store.begin_refresh(&agent(), "a").unwrap();
        assert!(store.is_refreshing(&agent(), "a"));
        assert_eq!(store.begin_refresh(&agent(), "a"), None);
        store.report(&agent(), id, entry("b", later, 9.0));
        store.report(&agent(), id, entry("a", later, 5.0));
        store.finish(&agent(), id, None);
        assert_eq!(used(&store), [("a".into(), 5.0), ("b".into(), 2.0)]);

        let id = store.begin_refresh(&agent(), "a").unwrap();
        store.finish(&agent(), id, Some("offline".into()));
        assert!(store.refresh_failed(&agent(), "a"));
        let AgentUsageView::Ready(reports) = store.view(&agent()) else {
            panic!("the readings stay");
        };
        assert_eq!(reports[0].forecast_at(), None);
        assert!(reports[1].forecast_at().is_some());

        // A pushed copy is newer than the listed one; an older one changes nothing.
        store.pushed(&entry("b", later, 7.0));
        store.pushed(&entry("b", NOW, 8.0));
        store.pushed(&entry("unlisted", later, 1.0));
        assert_eq!(used(&store), [("a".into(), 5.0), ("b".into(), 7.0)]);

        let id = store.begin_refresh(&agent(), "a").unwrap();
        store.finish(&agent(), id, None);
        assert_eq!(
            used(&store),
            [("b".into(), 7.0)],
            "the host lost the account"
        );
    }

    #[test]
    fn failed_reports_name_each_login_and_keep_their_last_success() {
        let report = AgentReport::new(
            serde_json::from_value(json!({
                "id": "a", "sourceId": "acme", "sourceLabel": "Acme", "account": {},
                "fetchedAt": NOW,
                "report": {"status": "error", "error": "Rate limited."},
                "loginErrors": [
                    {"harness": "CLI", "report": {"status": "error", "error": "Rate limited.",
                        "retryAt": "2026-12-22T00:05:00.000Z"}},
                    {"harness": "IDE", "report": {"status": "unavailable", "problem": {
                        "kind": "expired", "expiresAt": "2026-12-21T22:00:00.000Z",
                        "refreshedBy": "acme login"}}}
                ],
                "lastSuccessful": {"fetchedAt": "2026-12-21T23:30:00.000Z",
                    "report": {"status": "available", "windows": []}}
            }))
            .unwrap(),
            false,
        );
        assert_eq!(
            report.failures(now(), Lang::Ja),
            [
                "CLI: Rate limited. 5分後に再試行",
                "IDE: ログインは2時間前に期限切れになりました。acme login を実行して更新してください。",
            ]
        );
        assert!(report.retained());
        assert_eq!(report.freshness(now(), Lang::Ja), "最終更新: 30分前");
        assert_eq!(report.forecast_at(), None);
    }

    #[test]
    fn a_deferred_refresh_is_announced_only_after_the_user_asked() {
        let mut value = entry("a", NOW, 1.0);
        value.refresh_deferred = serde_json::from_value(
            json!({"reason": "Rate limited", "retryAt": "2026-12-22T00:05:00.000Z"}),
        )
        .unwrap();
        let mut report = AgentReport::new(value.clone(), false);
        assert_eq!(report.notice(now(), Lang::Ja), None);
        assert_eq!(
            report.freshness(now(), Lang::Ja),
            "更新: たった今 · 5分後に再試行"
        );
        report.replace(AgentReport::new(value, true));
        assert_eq!(
            report.notice(now(), Lang::Ja).as_deref(),
            Some("レート制限中 · 5分後に再試行")
        );
    }
}
