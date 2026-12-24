use super::{cron, store::Store};
use crate::services::AgentService;
use crate::services::plugin::caller;
use paseo_core::{
    PaseoHome,
    agent_work::DaemonWork,
    home::time::{OffsetDateTime, format_description::well_known::Rfc3339},
};
use paseo_protocol::{
    OptionalNullable, RequiredNullable as Nullable, ScheduleCadence as Cadence,
    ScheduleCreateRequestPayload, ScheduleCreateTarget, ScheduleNewAgentConfigPatch, ScheduleRun,
    ScheduleRunStatus as RunStatus, ScheduleStatus as Status, ScheduleSummary, ScheduleTarget,
    ScheduleUpdateRequestPayload, StoredSchedule,
};
use std::{
    collections::HashSet,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::watch,
    task::{JoinHandle, JoinSet},
};
use uuid::Uuid;

pub(super) fn should_archive_run_workspace(
    agent_id: Option<&str>,
    archive_on_finish: Option<bool>,
) -> bool {
    agent_id.is_none() || archive_on_finish != Some(false)
}

struct InterruptedWorkspace {
    workspace_id: String,
    agent_id: Option<String>,
    run_id: String,
}

pub trait ScheduleRunner: Send + Sync + 'static {
    fn archive_workspace(
        &self,
        id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;

    fn run(
        &self,
        schedule: StoredSchedule,
        run_id: String,
        progress: RunProgress,
    ) -> Pin<Box<dyn Future<Output = Result<ScheduleRunOutcome, ScheduleRunError>> + Send + '_>>;
}
pub struct ScheduleRunOutcome {
    pub output: Option<String>,
}
pub struct ScheduleRunError {
    pub message: String,
    pub target_gone: bool,
}

#[derive(Clone)]
pub struct ScheduleService {
    store: Arc<Store>,
    runner: Arc<dyn ScheduleRunner>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    running: Arc<Mutex<HashSet<String>>>,
}

struct Reservation<'a> {
    service: &'a ScheduleService,
    id: &'a str,
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.service.running.lock().unwrap().remove(self.id);
    }
}

pub struct RunProgress {
    service: ScheduleService,
    schedule_id: String,
    run_id: String,
}

impl RunProgress {
    pub async fn set_workspace_id(&self, id: String) {
        self.record(move |run| run.workspace_id = OptionalNullable::Value(id))
            .await;
    }
    pub async fn set_agent_id(&self, id: String) {
        self.record(move |run| run.agent_id = Nullable::value(id))
            .await;
    }
    async fn record(&self, change: impl FnOnce(&mut ScheduleRun) + Send + 'static) {
        let run_id = self.run_id.clone();
        if let Err(error) = self
            .service
            .mutate(self.schedule_id.clone(), move |s, now| {
                if let Some(run) = s
                    .runs
                    .iter_mut()
                    .find(|r| r.id == run_id && r.status == RunStatus::Running)
                {
                    change(run);
                    s.updated_at = iso(now)?;
                }
                Ok(())
            })
            .await
        {
            tracing::warn!(%error,"Could not persist schedule run progress");
        }
    }
}

pub(in crate::services) fn iso(ms: i64) -> Result<String, String> {
    let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        t.date(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    ))
}
pub(in crate::services) fn millis(value: &str) -> Result<i64, String> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map(|t| t.unix_timestamp_nanos().div_euclid(1_000_000) as i64)
        .map_err(|e| e.to_string())
}
fn next(c: &Cadence, now: i64) -> Result<String, String> {
    iso(cron::next_after(c, now)?)
}

// Preserve the interval's phase even when many slots elapsed. Cron occurrences
// are calendar based, so the first match strictly after now is sufficient.
fn advance(c: &Cadence, cursor: &str, now: i64) -> Result<String, String> {
    let start = millis(cursor)?;
    if start > now {
        return Ok(cursor.into());
    }
    match c {
        Cadence::Every { every_ms } if *every_ms > 0 => {
            let step = i128::from(*every_ms);
            let remaining = step - (i128::from(now) - i128::from(start)) % step;
            iso((i128::from(now) + remaining)
                .try_into()
                .map_err(|_| "Interval overflow")?)
        }
        _ => next(c, now),
    }
}
fn trimmed(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.into())
}
fn prompt(value: String) -> Result<String, String> {
    trimmed(value).ok_or_else(|| "Schedule prompt is required".into())
}
fn limit(n: Option<u64>) -> Result<Nullable<u64>, String> {
    if n == Some(0) {
        return Err("maxRuns must be a positive integer".into());
    }
    Ok(n.into())
}
fn normalize(value: &mut String, field: &str) -> Result<(), String> {
    *value = trimmed(std::mem::take(value)).ok_or_else(|| format!("{field} cannot be empty"))?;
    Ok(())
}

fn normalize_config(config: &mut paseo_protocol::ScheduleNewAgentConfig) -> Result<(), String> {
    normalize(&mut config.provider, "provider")?;
    normalize(&mut config.cwd, "cwd")?;
    for (value, field) in [
        (&mut config.model, "model"),
        (&mut config.mode_id, "modeId"),
        (&mut config.thinking_option_id, "thinkingOptionId"),
    ] {
        if let Some(value) = value {
            normalize(value, field)?;
        }
    }
    Ok(())
}

fn admit_cadence(c: &mut Cadence, now: i64) -> Result<String, String> {
    if let Cadence::Cron {
        expression,
        timezone,
    } = c
    {
        normalize(expression, "expression")?;
        if let Some(zone) = timezone {
            normalize(zone, "timezone")?;
        }
    }
    cron::validate(c)?;
    next(c, now)
}

fn patch_config(target: &mut ScheduleTarget, p: ScheduleNewAgentConfigPatch) -> Result<(), String> {
    let ScheduleTarget::NewAgent { config } = target else {
        return Err(
            "new-agent config updates are only valid for new-agent target schedules".into(),
        );
    };
    if let Some(v) = p.provider {
        config.provider = v;
    }
    if let Some(v) = p.cwd {
        config.cwd = v;
    }
    for (field, value) in [
        (&mut config.model, p.model),
        (&mut config.mode_id, p.mode_id),
        (&mut config.thinking_option_id, p.thinking_option_id),
    ] {
        if !value.is_missing() {
            *field = value.into_option();
        }
    }
    if p.archive_on_finish.is_some() {
        config.archive_on_finish = p.archive_on_finish;
    }
    if p.isolation.is_some() {
        config.isolation = p.isolation;
    }
    normalize_config(config)
}
fn check_open(s: &StoredSchedule) -> Result<(), String> {
    if s.status == Status::Completed {
        return Err(format!("Schedule {} is already completed", s.id));
    }
    Ok(())
}
fn reached_limit(s: &StoredSchedule, additional: u64) -> bool {
    s.max_runs.0.is_some_and(|max| {
        s.runs
            .iter()
            .filter(|r| r.status != RunStatus::Running)
            .count() as u64
            + additional
            >= max
    })
}
fn expired(s: &StoredSchedule, now: i64) -> bool {
    s.expires_at
        .0
        .as_deref()
        .and_then(|v| millis(v).ok())
        .is_some_and(|t| t <= now)
        || reached_limit(s, 0)
}
fn complete(s: &mut StoredSchedule, now: i64) -> Result<(), String> {
    s.status = Status::Completed;
    s.next_run_at = Nullable::null();
    s.paused_at = Nullable::null();
    s.updated_at = iso(now)?;
    Ok(())
}

impl ScheduleService {
    pub fn new(paseo_home: PathBuf, runner: Arc<dyn ScheduleRunner>) -> Self {
        Self {
            store: Arc::new(Store::new(PaseoHome::new(paseo_home).schedules_dir())),
            runner,
            clock: Arc::new(|| {
                (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
            }),
            running: Default::default(),
        }
    }
    /// Shows active schedules that prompt an agent as that agent's heartbeats (upstream
    /// `syncHeartbeat`).
    pub(in crate::services) fn track_heartbeats(&self, agents: &AgentService) {
        let (store, publish) = (self.store.clone(), agents.work_publisher());
        tokio::task::spawn_blocking(move || {
            store.observe(move |id, record| {
                let id = format!("{}{id}", DaemonWork::HEARTBEAT_PREFIX);
                let item = record.and_then(|record| match &record.target {
                    ScheduleTarget::Agent { agent_id } if record.status == Status::Active => {
                        Some((
                            agent_id.clone(),
                            DaemonWork {
                                id: id.clone(),
                                kind: "heartbeat",
                                description: record.name.0.clone(),
                                started_at: record.created_at.clone(),
                                stop_token: String::new(),
                            },
                        ))
                    }
                    _ => None,
                });
                publish.set(|other| other == id, item.into_iter().collect());
            });
        });
    }

    pub(in crate::services) fn expiry_after(&self, seconds: u64) -> Result<String, String> {
        let expiry = i128::from((self.clock)()) + i128::from(seconds) * 1000;
        iso(expiry.try_into().map_err(|_| "Expiry out of range")?)
    }

    async fn disk<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Store) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || op(&store))
            .await
            .map_err(|e| e.to_string())?
    }
    async fn mutate(
        &self,
        id: String,
        change: impl FnOnce(&mut StoredSchedule, i64) -> Result<(), String> + Send + 'static,
    ) -> Result<StoredSchedule, String> {
        let clock = self.clock.clone();
        self.disk(move |store| store.update(&id, |s| change(s, clock())))
            .await
    }
    pub(in crate::services) async fn list(&self) -> Result<Vec<ScheduleSummary>, String> {
        self.disk(|store| Ok(store.list()?.into_iter().map(Into::into).collect()))
            .await
    }
    pub(crate) async fn agent_archived(&self, agent_id: &str) -> Result<(), String> {
        let target = ScheduleTarget::Agent {
            agent_id: agent_id.to_owned(),
        };
        let now = (self.clock)();
        self.disk(move |store| {
            for record in store.list()? {
                if record.target == target && record.status != Status::Completed {
                    store.update(&record.id, |s| complete(s, now))?;
                }
            }
            Ok(())
        })
        .await
    }
    pub(in crate::services) async fn inspect(&self, id: String) -> Result<StoredSchedule, String> {
        self.disk(move |store| store.get(&id)).await
    }
    pub(in crate::services) async fn logs(&self, id: String) -> Result<Vec<ScheduleRun>, String> {
        let mut runs = self.inspect(id).await?.runs;
        runs.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        Ok(runs)
    }
    pub(in crate::services) async fn delete(&self, id: String) -> Result<String, String> {
        self.disk(move |store| {
            store.delete(&id)?;
            Ok(id)
        })
        .await
    }
    pub(in crate::services) async fn create(
        &self,
        p: ScheduleCreateRequestPayload,
    ) -> Result<ScheduleSummary, String> {
        self.create_inner(p, false).await
    }

    pub(in crate::services) async fn create_or_replace(
        &self,
        p: ScheduleCreateRequestPayload,
    ) -> Result<ScheduleSummary, String> {
        self.create_inner(p, true).await
    }

    async fn create_inner(
        &self,
        mut p: ScheduleCreateRequestPayload,
        replace_named: bool,
    ) -> Result<ScheduleSummary, String> {
        let now = (self.clock)();
        self.disk(move |store| {
            let prompt = prompt(p.prompt)?;
            let future = admit_cadence(&mut p.cadence, now)?;
            let immediate = p
                .run_on_create
                .unwrap_or(matches!(p.cadence, Cadence::Every { .. }));
            let stamp = iso(now)?;
            let cursor = if immediate { stamp.clone() } else { future };
            let target = match p.target {
                ScheduleCreateTarget::NewAgent { mut config } => {
                    normalize_config(&mut config)?;
                    ScheduleTarget::NewAgent { config }
                }
                ScheduleCreateTarget::Agent { agent_id }
                | ScheduleCreateTarget::SelfAgent { agent_id } => {
                    ScheduleTarget::Agent { agent_id }
                }
            };
            let record = StoredSchedule {
                id: String::new(),
                name: p.name.and_then(trimmed).into(),
                prompt,
                cadence: p.cadence,
                target,
                status: Status::Active,
                created_at: stamp.clone(),
                updated_at: stamp,
                next_run_at: Nullable::value(cursor),
                last_run_at: Nullable::null(),
                paused_at: Nullable::null(),
                expires_at: p.expires_at.into(),
                max_runs: limit(p.max_runs)?,
                runs: vec![],
                extra: Default::default(),
            };
            if !replace_named {
                return store.create(record).map(Into::into);
            }
            store
                .create_or_replace(record, |current, mut replacement| {
                    if let (Cadence::Cron { timezone: old, .. }, Cadence::Cron { timezone, .. }) =
                        (&current.cadence, &mut replacement.cadence)
                        && timezone.is_none()
                        && old.is_some()
                    {
                        timezone.clone_from(old);
                        if !immediate {
                            replacement.next_run_at =
                                Nullable::value(next(&replacement.cadence, now)?);
                        }
                    }
                    if let (
                        ScheduleTarget::NewAgent { config: old },
                        ScheduleTarget::NewAgent { config },
                    ) = (&current.target, &mut replacement.target)
                    {
                        config.archive_on_finish =
                            config.archive_on_finish.or(old.archive_on_finish);
                    }
                    current.name = replacement.name;
                    current.prompt = replacement.prompt;
                    current.cadence = replacement.cadence;
                    current.target = replacement.target;
                    current.status = replacement.status;
                    current.paused_at = replacement.paused_at;
                    current.next_run_at = replacement.next_run_at;
                    current.updated_at = replacement.updated_at;
                    current.expires_at = replacement.expires_at;
                    current.max_runs = replacement.max_runs;
                    Ok(())
                })
                .map(Into::into)
        })
        .await
    }
    pub(in crate::services) async fn pause(&self, id: String) -> Result<ScheduleSummary, String> {
        self.mutate(id, |s, now| {
            check_open(s)?;
            if s.status != Status::Paused {
                s.status = Status::Paused;
                s.next_run_at = Nullable::null();
                s.updated_at = iso(now)?;
                s.paused_at = Nullable::value(s.updated_at.clone());
            }
            Ok(())
        })
        .await
        .map(Into::into)
    }
    pub(in crate::services) async fn resume(&self, id: String) -> Result<ScheduleSummary, String> {
        self.mutate(id, |s, now| {
            check_open(s)?;
            let future = next(&s.cadence, now)?;
            if s.status != Status::Active {
                s.status = Status::Active;
                s.paused_at = Nullable::null();
                s.updated_at = iso(now)?;
                s.next_run_at = Nullable::value(future);
            }
            Ok(())
        })
        .await
        .map(Into::into)
    }
    pub(in crate::services) async fn update(
        &self,
        p: ScheduleUpdateRequestPayload,
    ) -> Result<StoredSchedule, String> {
        self.mutate(p.schedule_id, move |s, now| {
            if let Some(v) = p.prompt {
                s.prompt = prompt(v)?;
            }
            if !p.name.is_missing() {
                s.name = p.name.into_option().and_then(trimmed).into();
            }
            if let Some(mut c) = p.cadence {
                if let (Cadence::Cron { timezone: old, .. }, Cadence::Cron { timezone, .. }) =
                    (&s.cadence, &mut c)
                    && timezone.is_none()
                {
                    timezone.clone_from(old);
                }
                let future = admit_cadence(&mut c, now)?;
                s.next_run_at = (s.status == Status::Active).then_some(future).into();
                s.cadence = c;
            }
            if let Some(patch) = p.new_agent_config {
                patch_config(&mut s.target, patch)?;
            }
            if !p.max_runs.is_missing() {
                s.max_runs = limit(p.max_runs.into_option())?;
            }
            if !p.expires_at.is_missing() {
                s.expires_at = p.expires_at.into_option().into();
            }
            s.updated_at = iso(now)?;
            Ok(())
        })
        .await
    }
    pub(crate) async fn recover(&self) -> Result<(), String> {
        for record in self.disk(Store::list).await? {
            let id = record.id.clone();
            let clock = self.clock.clone();
            let recovered = self.disk(move |store| {
                let mut archive = None;
                store.update(&id, |s| {
                    let now = clock();
                    let interrupted = s.runs.iter_mut().find(|r| r.status == RunStatus::Running);
                    let dirty = interrupted.is_some();
                    if let Some(run) = interrupted {
                        if let ScheduleTarget::NewAgent { config, .. } = &s.target
                            && let OptionalNullable::Value(id) = &run.workspace_id
                            && !id.is_empty()
                            && should_archive_run_workspace(run.agent_id.0.as_deref(), config.archive_on_finish)
                        {
                            archive = Some(InterruptedWorkspace {
                                workspace_id: id.clone(),
                                agent_id: run.agent_id.0.clone(),
                                run_id: run.id.clone(),
                            });
                        }
                        run.status = RunStatus::Failed;
                        run.ended_at = Nullable::value(iso(now)?);
                        run.error = Nullable::value(
                            "Daemon restarted before the scheduled run completed".into(),
                        );
                        s.updated_at = iso(now)?;
                    }
                    if (dirty || s.status == Status::Active) && expired(s, now) {
                        return complete(s, now);
                    }
                    if s.status == Status::Active
                        && let Some(cursor) = &s.next_run_at.0
                    {
                        let recovered = millis(cursor).and_then(|at| {
                            if at > now {
                                next(&s.cadence, now).map(|_| cursor.clone())
                            } else {
                                advance(&s.cadence, cursor, now)
                            }
                        });
                        match recovered {
                            Ok(next) if next == *cursor => return Ok(()),
                            Ok(next) => s.next_run_at = Nullable::value(next),
                            Err(error) => {
                                tracing::warn!(%error, id=%s.id, "Could not advance schedule during recovery");
                                s.next_run_at = Nullable::null();
                            }
                        }
                        s.updated_at = iso(now)?;
                    }
                    Ok(())
                })?;
                Ok(archive)
            }).await;
            let workspace = match recovered {
                Ok(Some(workspace)) => workspace,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, id=%record.id, "Could not recover schedule");
                    continue;
                }
            };
            if let Err(error) = self
                .runner
                .archive_workspace(workspace.workspace_id.clone())
                .await
            {
                tracing::warn!(%error, schedule_id = %record.id, run_id = %workspace.run_id,
                    agent_id = ?workspace.agent_id, workspace_id = %workspace.workspace_id,
                    "Failed to archive interrupted scheduled workspace after daemon restart");
            }
        }
        Ok(())
    }

    pub(crate) fn start(&self, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
        let service = self.clone();
        tokio::spawn(async move {
            let mut ticks = JoinSet::new();
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                tokio::select! {
                    _=shutdown.wait_for(|stop|*stop)=>break,
                    _=interval.tick()=>{
                        let service=service.clone();
                        ticks.spawn(async move{service.tick().await});
                    }
                    Some(result)=ticks.join_next()=>{
                        match result {
                            Ok(Ok(()))=>{},
                            Ok(Err(error))=>tracing::warn!(%error,"Schedule tick failed"),
                            Err(error)=>tracing::warn!(%error,"Schedule task failed"),
                        }
                    }
                }
            }
            ticks.shutdown().await;
        })
    }
    async fn tick(&self) -> Result<(), String> {
        let now = (self.clock)();
        for s in self.disk(Store::list).await? {
            if s.status != Status::Active || s.next_run_at.is_null() {
                continue;
            }
            if !expired(&s, now)
                && s.next_run_at
                    .0
                    .as_deref()
                    .is_some_and(|v| millis(v).is_ok_and(|t| t > now))
            {
                continue;
            }
            if let Err(error) = self.dispatch(&s.id, false).await {
                tracing::warn!(%error,id=%s.id,"Schedule dispatch failed");
            }
        }
        Ok(())
    }
    pub(in crate::services) async fn run_once(&self, id: String) -> Result<StoredSchedule, String> {
        self.dispatch(&id, true).await?;
        self.inspect(id).await
    }

    async fn dispatch(&self, id: &str, manual: bool) -> Result<(), String> {
        // The blocking claim may commit even if the RPC is dropped while awaiting it.
        let service = self.clone();
        let id = id.to_owned();
        let caller = caller::Caller::schedule(&id);
        tokio::spawn(caller::scope(caller, async move {
            service.execute(&id, manual).await
        }))
        .await
        .map_err(|error| error.to_string())?
    }

    async fn execute(&self, id: &str, manual: bool) -> Result<(), String> {
        if !self.running.lock().unwrap().insert(id.into()) {
            return if manual {
                Err(format!("Schedule {id} is already running"))
            } else {
                Ok(())
            };
        }
        let _reservation = Reservation { service: self, id };
        let run_id = Uuid::new_v4().to_string();
        let claim_id = run_id.clone();
        let schedule = self
            .mutate(id.into(), move |s, now| claim(s, now, manual, claim_id))
            .await?;
        if !schedule.runs.last().is_some_and(|r| r.id == run_id) {
            return Ok(());
        }
        let progress = RunProgress {
            service: self.clone(),
            schedule_id: id.into(),
            run_id: run_id.clone(),
        };
        let result = self.runner.run(schedule, run_id.clone(), progress).await;
        self.mutate(id.into(), move |s, now| {
            let Some(run) = s.runs.iter_mut().find(|r| r.id == run_id) else {
                return Ok(());
            };
            let scheduled_for = run.scheduled_for.clone();
            let gone = match result {
                Ok(outcome) => {
                    run.status = RunStatus::Succeeded;
                    run.output = outcome.output.into();
                    false
                }
                Err(error) => {
                    run.status = RunStatus::Failed;
                    run.error = Nullable::value(error.message);
                    error.target_gone
                }
            };
            s.updated_at = iso(now)?;
            run.ended_at = Nullable::value(s.updated_at.clone());
            s.last_run_at = run.ended_at.clone();
            if gone || (!manual && expired(s, now)) {
                return complete(s, now);
            }
            if !manual && s.status == Status::Active {
                let cursor = s.next_run_at.0.as_deref().unwrap_or(&scheduled_for);
                s.next_run_at = Nullable::value(advance(&s.cadence, cursor, now)?);
            }
            Ok(())
        })
        .await?;
        Ok(())
    }
}

fn claim(s: &mut StoredSchedule, now: i64, manual: bool, run_id: String) -> Result<(), String> {
    let stamp = iso(now)?;
    let scheduled_for = if manual {
        check_open(s)?;
        stamp.clone()
    } else {
        let Some(cursor) = s.next_run_at.0.clone() else {
            return Ok(());
        };
        if s.status != Status::Active {
            return Ok(());
        }
        if expired(s, now) {
            return complete(s, now);
        }
        if millis(&cursor)? > now {
            return Ok(());
        }
        s.next_run_at = if reached_limit(s, 1) {
            Nullable::null()
        } else {
            Nullable::value(advance(&s.cadence, &cursor, now)?)
        };
        cursor
    };
    if s.runs.iter().any(|r| r.status == RunStatus::Running) {
        return Err(format!("Schedule {} is already running", s.id));
    }
    s.updated_at = stamp.clone();
    s.runs.push(ScheduleRun {
        id: run_id,
        scheduled_for,
        started_at: stamp,
        ended_at: Nullable::null(),
        status: RunStatus::Running,
        agent_id: Nullable::null(),
        workspace_id: OptionalNullable::Missing,
        output: Nullable::null(),
        error: Nullable::null(),
        extra: Default::default(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Fake {
        now: AtomicI64,
        archived: Mutex<Vec<String>>,
        started: Notify,
        finish: Notify,
    }
    impl ScheduleRunner for Fake {
        fn archive_workspace(
            &self,
            id: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            Box::pin(async move {
                let fail = id == "broken";
                self.archived.lock().unwrap().push(id);
                if fail {
                    Err("archive failed".into())
                } else {
                    Ok(())
                }
            })
        }

        fn run(
            &self,
            s: StoredSchedule,
            id: String,
            p: RunProgress,
        ) -> Pin<Box<dyn Future<Output = Result<ScheduleRunOutcome, ScheduleRunError>> + Send + '_>>
        {
            Box::pin(async move {
                assert_eq!(s.runs.last().unwrap().id, id);
                p.set_workspace_id("ws".into()).await;
                p.set_agent_id(Uuid::nil().to_string()).await;
                match s.prompt.as_str() {
                    "block" => {
                        self.started.notify_one();
                        self.finish.notified().await;
                    }
                    "gone" | "failed" => {
                        return Err(ScheduleRunError {
                            message: s.prompt.clone(),
                            target_gone: s.prompt == "gone",
                        });
                    }
                    _ => {}
                }
                Ok(ScheduleRunOutcome {
                    output: Some("ok".into()),
                })
            })
        }
    }

    fn setup() -> (tempfile::TempDir, ScheduleService, Arc<Fake>) {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(Fake::default());
        let mut service = ScheduleService::new(dir.path().into(), runner.clone());
        let clock = runner.clone();
        service.clock = Arc::new(move || clock.now.load(SeqCst));
        (dir, service, runner)
    }
    fn create(fields: Value) -> ScheduleCreateRequestPayload {
        let mut p = json!({"requestId":"r","prompt":" test ","name":" name ","cadence":{"type":"every","everyMs":1000},"target":{"type":"new-agent","config":{"provider":"claude","cwd":"/tmp","model":"m","modeId":"a","thinkingOptionId":"b","title":"title"}}});
        p.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(p).unwrap()
    }
    fn patch(id: &str, mut fields: Value) -> ScheduleUpdateRequestPayload {
        fields["requestId"] = json!("r");
        fields["scheduleId"] = json!(id);
        serde_json::from_value(fields).unwrap()
    }
    #[tokio::test]
    async fn dropped_manual_request_still_finishes() {
        let (_dir, svc, runner) = setup();
        let id = svc
            .create(create(json!({"prompt":"block"})))
            .await
            .unwrap()
            .id;
        tokio::select! {
            _ = runner.started.notified() => {}
            result = svc.run_once(id.clone()) => panic!("unexpected early completion: {result:?}"),
        }
        runner.finish.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let record = svc.inspect(id.clone()).await.unwrap();
                if record.runs[0].status != RunStatus::Running {
                    assert_eq!(record.runs[0].status, RunStatus::Succeeded);
                    assert!(!record.runs[0].ended_at.is_null());
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn impossible_cadence_is_rejected_and_recovery_is_isolated() {
        let (_dir, svc, clock) = setup();
        let bad = json!({"type":"cron","expression":"0 0 31 2 *","timezone":"UTC"});
        assert!(
            svc.create(create(json!({"cadence":bad,"runOnCreate":true})))
                .await
                .is_err()
        );
        assert!(svc.list().await.unwrap().is_empty());
        let id = svc.create(create(json!({}))).await.unwrap().id;
        svc.pause(id.clone()).await.unwrap();
        assert!(
            svc.update(patch(&id, json!({"cadence":bad})))
                .await
                .is_err()
        );
        svc.resume(id.clone()).await.unwrap();
        svc.mutate(id.clone(), move |s, now| {
            claim(s, now, true, "interrupted".into())?;
            s.cadence = serde_json::from_value(bad).unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let healthy = svc.create(create(json!({}))).await.unwrap();
        clock.now.store(1500, SeqCst);
        svc.recover().await.unwrap();
        let record = svc.inspect(id.clone()).await.unwrap();
        assert!(record.next_run_at.is_null());
        assert_eq!(record.runs[0].status, RunStatus::Failed);
        assert_eq!(
            svc.inspect(healthy.id).await.unwrap().next_run_at.0,
            Some(iso(2000).unwrap())
        );
        svc.pause(id.clone()).await.unwrap();
        assert!(svc.resume(id).await.is_err());
    }

    #[tokio::test]
    async fn normalize_schedule_strings() {
        let (_dir, svc, _) = setup();
        let config = json!({"provider":" claude ","cwd":" /tmp ","model":" m ","modeId":" a ","thinkingOptionId":" b "});
        let cadence = json!({"type":"cron","expression":" 0 9 * * * ","timezone":" Asia/Tokyo "});
        let created = svc
            .create(create(
                json!({"target":{"type":"new-agent","config":config},"cadence":cadence}),
            ))
            .await
            .unwrap();
        let id = created.id;
        let first = svc.inspect(id.clone()).await.unwrap();
        let second = svc
            .update(patch(
                &id,
                json!({"newAgentConfig":config,"cadence":cadence}),
            ))
            .await
            .unwrap();
        for record in [first, second] {
            assert_eq!(
                serde_json::to_value(record.target).unwrap()["config"],
                json!({"provider":"claude","cwd":"/tmp","model":"m","modeId":"a","thinkingOptionId":"b"})
            );
            assert_eq!(
                serde_json::to_value(record.cadence).unwrap(),
                json!({"type":"cron","expression":"0 9 * * *","timezone":"Asia/Tokyo"})
            );
        }
        for key in ["provider", "cwd", "model", "modeId", "thinkingOptionId"] {
            let mut invalid = config.clone();
            invalid[key] = json!(" ");
            assert!(
                svc.create(create(
                    json!({"target":{"type":"new-agent","config":invalid}})
                ))
                .await
                .is_err()
            );
            assert!(
                svc.update(patch(&id, json!({"newAgentConfig":invalid})))
                    .await
                    .is_err()
            );
        }
        for key in ["expression", "timezone"] {
            let mut invalid = cadence.clone();
            invalid[key] = json!(" ");
            assert!(
                svc.update(patch(&id, json!({"cadence":invalid})))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn defaults_and_patches() {
        let (_dir, svc, clock) = setup();
        assert_eq!(
            svc.create(create(json!({"prompt":" "}))).await.unwrap_err(),
            "Schedule prompt is required"
        );
        assert!(svc.create(create(json!({"maxRuns":0}))).await.is_err());
        let delayed = svc
            .create(create(json!({"runOnCreate":false})))
            .await
            .unwrap();
        assert_eq!(delayed.next_run_at.0, Some(iso(1000).unwrap()));
        let cron = json!({"type":"cron","expression":"0 9 * * *","timezone":"Asia/Tokyo"});
        let s = svc
            .create(create(
                json!({"cadence":cron,"maxRuns":2,"expiresAt":iso(10000).unwrap()}),
            ))
            .await
            .unwrap();
        assert_eq!(s.next_run_at.0, Some(iso(86_400_000).unwrap()));
        let immediate = svc
            .create(create(json!({"cadence":cron,"runOnCreate":true})))
            .await
            .unwrap();
        assert_eq!(immediate.next_run_at, Nullable::value(iso(0).unwrap()));
        clock.now.store(678, SeqCst);
        let edited=svc.update(patch(&s.id,json!({"prompt":" changed ","name":null,"maxRuns":null,"expiresAt":null,"newAgentConfig":{"provider":" x ","cwd":" /new ","model":null,"modeId":null,"thinkingOptionId":null,"archiveOnFinish":false,"isolation":"worktree"}}))).await.unwrap();
        assert_eq!(edited.updated_at, "1970-01-01T00:00:00.678Z");
        assert_eq!(edited.prompt, "changed");
        assert_eq!(edited.next_run_at, s.next_run_at);
        assert!(edited.name.is_null() && edited.max_runs.is_null() && edited.expires_at.is_null());
        assert_eq!(
            serde_json::to_value(edited.target).unwrap()["config"],
            json!({"provider":"x","cwd":"/new","title":"title","archiveOnFinish":false,"isolation":"worktree"})
        );
        let changed = svc
            .update(patch(
                &s.id,
                json!({"cadence":{"type":"cron","expression":"1 9 * * *"}}),
            ))
            .await
            .unwrap();
        assert_eq!(changed.next_run_at.0, Some(iso(60000).unwrap()));
        let interval = svc
            .update(patch(
                &s.id,
                json!({"cadence":{"type":"every","everyMs":100}}),
            ))
            .await
            .unwrap();
        assert_eq!(interval.next_run_at.0, Some(iso(778).unwrap()));
        assert!(
            svc.update(patch(
                &s.id,
                json!({"cadence":{"type":"cron","expression":"5/2 * * * *"}})
            ))
            .await
            .is_err()
        );
        assert_eq!(svc.inspect(s.id).await.unwrap(), interval);
    }
    #[tokio::test]
    async fn manual_and_limits() {
        let (_dir, svc, clock) = setup();
        let s = svc.create(create(json!({"maxRuns":1}))).await.unwrap();
        assert_eq!(s.next_run_at.0, Some(iso(0).unwrap()));
        let paused = svc.pause(s.id.clone()).await.unwrap();
        clock.now.store(1250, SeqCst);
        assert_eq!(svc.pause(s.id.clone()).await.unwrap(), paused);
        let manual = svc.run_once(s.id.clone()).await.unwrap();
        assert_eq!(manual.status, Status::Paused);
        assert!(manual.next_run_at.is_null());
        assert_eq!(manual.runs[0].output.0.as_deref(), Some("ok"));
        let resumed = svc.resume(s.id.clone()).await.unwrap();
        assert_eq!(resumed.next_run_at.0, Some(iso(2250).unwrap()));
        svc.tick().await.unwrap();
        let completed = svc.inspect(s.id.clone()).await.unwrap();
        assert_eq!(completed.status, Status::Completed);
        assert_eq!(completed.runs.len(), 1);
        assert!(svc.run_once(s.id.clone()).await.is_err());
        assert!(svc.pause(s.id.clone()).await.is_err());
        assert!(svc.resume(s.id).await.is_err());
        let exp = svc
            .create(create(
                json!({"expiresAt":iso(1250).unwrap(),"runOnCreate":false}),
            ))
            .await
            .unwrap();
        svc.tick().await.unwrap();
        let ended = svc.inspect(exp.id).await.unwrap();
        assert_eq!(ended.status, Status::Completed);
        assert!(ended.runs.is_empty());
    }
    #[tokio::test]
    async fn claims_and_long_runs() {
        let (_dir, svc, clock) = setup();
        let id = svc
            .create(create(json!({"prompt":"block","maxRuns":1})))
            .await
            .unwrap()
            .id;
        let other = svc.clone();
        let tick = tokio::spawn(async move { other.tick().await });
        clock.started.notified().await;
        let running = svc.inspect(id.clone()).await.unwrap();
        assert!(running.next_run_at.is_null());
        assert_eq!(running.runs[0].status, RunStatus::Running);
        assert_eq!(
            running.runs[0].workspace_id,
            OptionalNullable::Value("ws".into())
        );
        assert_eq!(running.runs[0].agent_id.0, Some(Uuid::nil().to_string()));
        assert_eq!(
            svc.run_once(id.clone()).await.unwrap_err(),
            format!("Schedule {id} is already running")
        );
        svc.update(patch(&id, json!({"prompt":"new","maxRuns":2})))
            .await
            .unwrap();
        clock.now.store(3500, SeqCst);
        svc.tick().await.unwrap();
        clock.finish.notify_one();
        tick.await.unwrap().unwrap();
        let s = svc.inspect(id.clone()).await.unwrap();
        assert_eq!(s.prompt, "new");
        assert_eq!(s.runs.len(), 1);
        assert_eq!(s.last_run_at.0, Some(iso(3500).unwrap()));
        assert_eq!(s.next_run_at.0, Some(iso(4000).unwrap()));
        clock.now.store(5100, SeqCst);
        svc.tick().await.unwrap();
        let s = svc.inspect(id).await.unwrap();
        assert_eq!(s.runs[1].scheduled_for, iso(4000).unwrap());
        assert_eq!(s.status, Status::Completed);
        assert!(s.next_run_at.is_null());
    }
    #[tokio::test]
    async fn concurrent_pause_or_delete() {
        for delete in [false, true] {
            let (_dir, svc, clock) = setup();
            let id = svc
                .create(create(json!({"prompt":"block"})))
                .await
                .unwrap()
                .id;
            let other = svc.clone();
            let tick = tokio::spawn(async move { other.tick().await });
            clock.started.notified().await;
            if delete {
                svc.delete(id.clone()).await.unwrap();
            } else {
                svc.pause(id.clone()).await.unwrap();
            }
            clock.finish.notify_one();
            tick.await.unwrap().unwrap();
            if delete {
                assert!(svc.list().await.unwrap().is_empty());
            } else {
                let s = svc.inspect(id).await.unwrap();
                assert_eq!(s.status, Status::Paused);
                assert!(s.next_run_at.is_null());
                assert_eq!(s.runs[0].status, RunStatus::Succeeded);
            }
        }
    }
    #[tokio::test]
    async fn recovery_archives_only_eligible_interrupted_workspaces_once() {
        let (_dir, svc, runner) = setup();
        let retain = json!({"target":{"type":"new-agent","config":{"provider":"claude","cwd":"/tmp","archiveOnFinish":false}}});
        let existing = json!({"target":{"type":"agent","agentId":Uuid::nil().to_string()}});
        let mut ids = Vec::new();
        for (fields, workspace, associated) in [
            (json!({}), Some("broken"), true),
            (json!({"maxRuns":1}), Some("final"), true),
            (retain.clone(), Some("retained"), true),
            (retain, Some("unassociated"), false),
            (existing, Some("existing"), true),
            (json!({}), None, true),
        ] {
            let id = svc.create(create(fields)).await.unwrap().id;
            svc.mutate(id.clone(), move |s, now| {
                claim(s, now, false, "interrupted".into())?;
                let run = &mut s.runs[0];
                if associated {
                    run.agent_id = Nullable::value(Uuid::nil().to_string());
                }
                if let Some(id) = workspace {
                    run.workspace_id = OptionalNullable::Value(id.into());
                }
                Ok(())
            })
            .await
            .unwrap();
            ids.push(id);
        }

        svc.recover().await.unwrap();
        for id in ids {
            let s = svc.inspect(id).await.unwrap();
            let run = &s.runs[0];
            assert_eq!(run.status, RunStatus::Failed);
            assert_eq!(
                run.error.0.as_deref(),
                Some("Daemon restarted before the scheduled run completed")
            );
            if run.workspace_id.as_value().is_some_and(|id| id == "final") {
                assert_eq!(s.status, Status::Completed);
            }
        }
        svc.recover().await.unwrap();
        let mut archived = runner.archived.lock().unwrap().clone();
        archived.sort();
        assert_eq!(archived, ["broken", "final", "unassociated"]);
    }

    #[tokio::test]
    async fn restart_and_failure_modes() {
        let (_dir, svc, clock) = setup();
        let id = svc.create(create(json!({"maxRuns":1}))).await.unwrap().id;
        svc.mutate(id.clone(), |s, now| {
            claim(s, now, false, "interrupted".into())
        })
        .await
        .unwrap();
        let stale = svc
            .create(create(json!({"prompt":"failed"})))
            .await
            .unwrap();
        clock.now.store(3100, SeqCst);
        svc.recover().await.unwrap();
        let s = svc.inspect(id).await.unwrap();
        assert_eq!(s.status, Status::Completed);
        assert_eq!(
            s.runs[0].error.0.as_deref(),
            Some("Daemon restarted before the scheduled run completed")
        );
        assert_eq!(s.runs[0].ended_at.0, Some(iso(3100).unwrap()));
        let active = svc.run_once(stale.id).await.unwrap();
        assert_eq!(active.runs.len(), 1);
        assert_eq!(active.next_run_at.0, Some(iso(4000).unwrap()));
        assert_eq!(active.status, Status::Active);
        assert_eq!(active.runs[0].status, RunStatus::Failed);
        let gone = svc.create(create(json!({"prompt":"gone"}))).await.unwrap();
        assert_eq!(
            svc.run_once(gone.id).await.unwrap().status,
            Status::Completed
        );
    }
}
