//! Desktop schedules page state, row derivations and daemon actions.
use crate::{
    State,
    bridge::BridgeCommand,
    composer,
    i18n::{Lang, tr, trf},
    sidebar_model::iso_millis,
    state::{
        Page, custom_host_label, displayed_host_id, host_display_label, host_id, send_host_command,
    },
};
use paseo_protocol::{
    OptionalNullable, ScheduleCadence, ScheduleCreateRequestPayload, ScheduleCreateTarget,
    ScheduleIsolation, ScheduleNewAgentConfig, ScheduleNewAgentConfigPatch, ScheduleRunStatus,
    ScheduleStatus, ScheduleSummary, ScheduleTarget, ScheduleUpdateRequestPayload, StoredSchedule,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    List(u64),
    Metadata(u64),
    Inspect(String, u64),
    /// Pushed by the bridge's existing agent subscription.
    AgentDirectory,
    Create(Box<ScheduleCreateRequestPayload>),
    Update(Box<ScheduleUpdateRequestPayload>),
    Pause(String),
    Resume(String),
    Delete(String),
    RunNow(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    List(Vec<ScheduleSummary>),
    Inspect(Option<Box<StoredSchedule>>),
    AgentDirectory(AgentDirectory),
    Metadata(Box<ScheduleMetadata>),
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailsTab {
    Inspect,
    Logs,
}

pub struct Details {
    pub key: ScheduleKey,
    pub tab: DetailsTab,
    pub expanded_run: Option<String>,
    pub record: Option<Result<Box<StoredSchedule>, String>>,
}

impl Details {
    pub(crate) fn toggle_run(&mut self, id: &str) {
        self.expanded_run = (self.expanded_run.as_deref() != Some(id)).then(|| id.to_owned());
    }
}

impl Request {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Update(input) => Some(&input.schedule_id),
            Self::Pause(id) | Self::Resume(id) | Self::Delete(id) | Self::RunNow(id) => Some(id),
            _ => None,
        }
    }
}

#[derive(Default, Debug)]
pub enum ScheduleList {
    #[default]
    NotLoaded,
    Connecting,
    Offline,
    Loading,
    Loaded(Vec<ScheduleSummary>),
    Failed(String),
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
    #[default]
    Active,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    TargetGone,
    Active,
    Paused,
    Finished,
    Expired,
}

pub fn status_badge(row: &ScheduleSummary, now: i64, agents: Option<&AgentDirectory>) -> Badge {
    if row
        .expires_at
        .0
        .as_deref()
        .and_then(iso_millis)
        .is_some_and(|at| at <= now)
    {
        return Badge::Expired;
    }
    if let ScheduleTarget::Agent { agent_id } = &row.target
        && agents.is_some_and(|ids| !ids.contains_key(agent_id))
    {
        return Badge::TargetGone;
    }
    match row.status {
        ScheduleStatus::Active => Badge::Active,
        ScheduleStatus::Paused => Badge::Paused,
        ScheduleStatus::Completed => Badge::Finished,
    }
}

pub fn product_name(row: &ScheduleSummary) -> &'static str {
    if matches!(row.target, ScheduleTarget::Agent { .. }) {
        "Heartbeat"
    } else {
        "Schedule"
    }
}

pub fn product(row: &ScheduleSummary) -> &'static str {
    if matches!(row.target, ScheduleTarget::Agent { .. }) {
        "heartbeat"
    } else {
        "schedule"
    }
}

pub fn row_title(row: &ScheduleSummary) -> &str {
    row_title_in(Lang::En, row)
}

pub(crate) fn row_title_in(lang: Lang, row: &ScheduleSummary) -> &str {
    let title = match &row.target {
        ScheduleTarget::NewAgent { config } => match &config.title {
            OptionalNullable::Value(value) => Some(value.as_str()),
            _ => None,
        },
        _ => None,
    };
    row.name
        .0
        .as_deref()
        .into_iter()
        .chain(title)
        .chain(row.prompt.lines())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(if matches!(row.target, ScheduleTarget::Agent { .. }) {
            tr(lang, "無題のハートビート")
        } else {
            tr(lang, "無題のスケジュール")
        })
}

pub fn resolve_target(
    state: &State,
    server_id: &str,
    row: &ScheduleSummary,
) -> (String, Option<String>) {
    let host = state.schedules.hosts.get(server_id);
    match &row.target {
        ScheduleTarget::Agent { agent_id } => {
            let Some((title, provider)) = host
                .and_then(|h| h.agents.as_ref())
                .and_then(|a| a.get(agent_id))
            else {
                return (
                    tr(state.settings.lang(), "エージェントが利用できません").into(),
                    None,
                );
            };
            let title = title.trim();
            (
                (if title.is_empty() {
                    tr(state.settings.lang(), "無題のエージェント")
                } else {
                    title
                })
                .into(),
                Some(provider.clone()),
            )
        }
        ScheduleTarget::NewAgent { config } => {
            let cwd = &config.cwd;
            let name = if state.uses_displayed_directory(server_id) {
                state
                    .projects
                    .iter()
                    .find(|p| p.root_path == *cwd)
                    .map(|p| &p.name)
                    .or_else(|| {
                        state
                            .workspaces
                            .iter()
                            .find(|w| w.project_root_path == *cwd)
                            .map(|w| &w.project_name)
                    })
            } else {
                host.and_then(|h| h.projects.get(cwd))
            };
            let label = name
                .filter(|name| !name.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    if let Some(home) = cwd
                        .strip_prefix("/Users/")
                        .or_else(|| cwd.strip_prefix("/home/"))
                    {
                        home.split_once('/')
                            .map_or_else(|| "~".to_owned(), |(_, path)| format!("~/{path}"))
                    } else {
                        cwd.clone()
                    }
                });
            (label, Some(config.provider.clone()))
        }
    }
}

pub fn cadence_label(cadence: &ScheduleCadence) -> String {
    match cadence {
        ScheduleCadence::Cron { expression, .. } => {
            match CadencePreset::from_expression(expression) {
                CadencePreset::Custom => expression.clone(),
                preset => preset.label().to_owned(),
            }
        }
        ScheduleCadence::Every { every_ms } => {
            let (n, unit) = interval_parts(*every_ms);
            let suffix = if n == 1 { "" } else { "s" };
            format!("Every {n} {unit}{suffix}")
        }
    }
}

/// When an active schedule runs next.
pub(crate) fn next_run(row: &ScheduleSummary) -> Option<i64> {
    if row.status != ScheduleStatus::Active {
        return None;
    }
    row.next_run_at.as_option().and_then(|at| iso_millis(at))
}

pub fn relative_time(lang: Lang, timestamp: &str, now: i64) -> String {
    let Some(at) = iso_millis(timestamp) else {
        return timestamp.to_owned();
    };
    let ms = at.abs_diff(now);
    let duration = match ms {
        0..1000 => return tr(lang, "今").to_owned(),
        86_400_000.. => trf(lang, "{0}日", &[&(ms / 86_400_000).to_string()]),
        _ => crate::timeline::format_duration(ms as i64),
    };
    if at > now {
        trf(lang, "{0}後", &[&duration])
    } else {
        trf(lang, "{0}前", &[&duration])
    }
}

pub(crate) type Fields = Vec<(&'static str, String)>;

fn short_agent(id: &str) -> String {
    id.chars().take(7).collect()
}

pub(crate) fn inspect_fields(lang: Lang, record: &StoredSchedule, now: i64) -> Fields {
    let date = |at: &Option<String>| {
        at.as_deref()
            .map_or_else(|| "—".into(), |v| relative_time(lang, v, now))
    };
    let cadence = match &record.cadence {
        ScheduleCadence::Cron {
            expression,
            timezone,
        } => match timezone {
            Some(zone) => format!("cron:{expression} ({zone})"),
            None => format!("cron:{expression}"),
        },
        ScheduleCadence::Every { every_ms } => format!("every:{every_ms}ms"),
    };
    let mut fields = vec![
        ("Id", record.id.clone()),
        ("Name", record.name.0.clone().unwrap_or_else(|| "—".into())),
        ("Prompt", record.prompt.clone()),
        ("Cadence", cadence),
    ];
    match &record.target {
        ScheduleTarget::Agent { agent_id } => {
            fields.push(("Target", format!("agent:{}", short_agent(agent_id))));
        }
        ScheduleTarget::NewAgent { config } => {
            let model = config
                .model
                .as_ref()
                .map(|m| format!("/{m}"))
                .unwrap_or_default();
            fields.push(("Target", format!("new-agent:{}{model}", config.provider)));
            fields.push((
                "ArchiveOnFinish",
                config.archive_on_finish.unwrap_or(true).to_string(),
            ));
        }
    }
    let status = match record.status {
        ScheduleStatus::Active => tr(lang, "有効化済み"),
        ScheduleStatus::Paused => tr(lang, "一時停止中"),
        ScheduleStatus::Completed => tr(lang, "完了済み"),
    };
    fields.extend([
        ("Status", status.into()),
        ("CreatedAt", relative_time(lang, &record.created_at, now)),
        ("UpdatedAt", relative_time(lang, &record.updated_at, now)),
        ("NextRunAt", date(&record.next_run_at.0)),
        ("LastRunAt", date(&record.last_run_at.0)),
        ("PausedAt", date(&record.paused_at.0)),
        ("ExpiresAt", date(&record.expires_at.0)),
        (
            "MaxRuns",
            record
                .max_runs
                .0
                .map_or_else(|| "—".into(), |n| n.to_string()),
        ),
        ("RunCount", record.runs.len().to_string()),
    ]);
    fields
}

pub(crate) fn log_fields(lang: Lang, run: &paseo_protocol::ScheduleRun, now: i64) -> Fields {
    let status = match run.status {
        ScheduleRunStatus::Running => tr(lang, "実行中"),
        ScheduleRunStatus::Succeeded => tr(lang, "実行成功"),
        ScheduleRunStatus::Failed => tr(lang, "失敗"),
    };
    vec![
        ("Run ID", run.id.clone()),
        ("Status", status.into()),
        ("Started", relative_time(lang, &run.started_at, now)),
        (
            "Agent",
            run.agent_id
                .0
                .as_deref()
                .map_or_else(|| "—".into(), short_agent),
        ),
        ("Output", run.output.0.clone().unwrap_or_else(|| "—".into())),
        ("Error", run.error.0.clone().unwrap_or_else(|| "—".into())),
    ]
}

pub type AgentDirectory = BTreeMap<String, (String, String)>;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScheduleMetadata {
    pub agents: Option<AgentDirectory>,
    pub paths: Vec<String>,
    pub projects: BTreeMap<String, String>,
    pub catalogs: Vec<composer::ProviderCatalog>,
    pub icons: Option<std::collections::HashMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScheduleKey {
    pub server_id: String,
    pub id: String,
}

impl ScheduleKey {
    fn new(server_id: &str, id: &str) -> Self {
        Self {
            server_id: server_id.into(),
            id: id.into(),
        }
    }
}

pub struct HostedSchedule<'a> {
    pub key: ScheduleKey,
    pub server_name: &'a str,
    pub summary: &'a ScheduleSummary,
    pub badge: Badge,
}

#[derive(Default)]
pub struct ScheduleHostState {
    pub name: String,
    pub list: ScheduleList,
    pub agents: Option<AgentDirectory>,
    pub(crate) generation: u64,
    pub(crate) paths: Vec<String>,
    pub(crate) projects: BTreeMap<String, String>,
    pub(crate) catalogs: Vec<composer::ProviderCatalog>,
}

impl ScheduleHostState {
    fn online(&self) -> bool {
        !matches!(self.list, ScheduleList::Connecting | ScheduleList::Offline)
    }
}

/// Each agent's idle background work, and whether a turn of it runs.
type HeartbeatAgents = BTreeMap<String, (u64, bool)>;

#[derive(Default)]
pub struct Schedules {
    pub hosts: BTreeMap<String, ScheduleHostState>,
    pub filter: Option<String>,
    pub host_filter_open: bool,
    pub details: Option<Details>,
    inspect_generation: u64,
    pub segment: Segment,
    pub open_row_menu: Option<ScheduleKey>,
    pub pending_delete: Option<ScheduleKey>,
    pub busy: BTreeSet<ScheduleKey>,
    pub running_now: BTreeSet<ScheduleKey>,
    pub error: Option<String>,
    pub form: Option<ScheduleForm>,
    pub scene_now_ms: Option<i64>,
    pub name_edit: rune::TextEdit,
    pub prompt_edit: rune::TextEdit,
    pub cron_edit: rune::TextEdit,
    pub max_edit: rune::TextEdit,
    generation: u64,
    /// The displayed host's agents when its heartbeats were last listed.
    heartbeats: Option<(String, HeartbeatAgents)>,
    // Keep each row independent so concurrent mutations can settle in any order.
    optimistic: BTreeMap<ScheduleKey, (ScheduleSummary, Option<ScheduleStatus>)>,
}

impl Schedules {
    pub(crate) fn get(&self, key: &ScheduleKey) -> Option<&ScheduleSummary> {
        let ScheduleList::Loaded(rows) = &self.hosts.get(&key.server_id)?.list else {
            return None;
        };
        rows.iter().find(|r| r.id == key.id)
    }

    pub fn rows(&self, now: i64) -> Vec<HostedSchedule<'_>> {
        let mut visible = Vec::new();
        for (server_id, host) in &self.hosts {
            if self.filter.as_ref().is_some_and(|id| id != server_id) {
                continue;
            }
            let ScheduleList::Loaded(rows) = &host.list else {
                continue;
            };
            for summary in rows {
                let badge = status_badge(summary, now, host.agents.as_ref());
                if matches!(badge, Badge::Active | Badge::Paused)
                    == (self.segment == Segment::Active)
                {
                    visible.push(HostedSchedule {
                        key: ScheduleKey::new(server_id, &summary.id),
                        server_name: &host.name,
                        summary,
                        badge,
                    });
                }
            }
        }
        visible.sort_by_cached_key(|r| std::cmp::Reverse(iso_millis(&r.summary.created_at)));
        visible
    }

    fn apply_optimistic(&mut self, server_id: &str) {
        if let Some(ScheduleList::Loaded(rows)) = self.hosts.get_mut(server_id).map(|h| &mut h.list)
        {
            rows.retain_mut(|row| {
                match self.optimistic.get(&ScheduleKey::new(server_id, &row.id)) {
                    Some((_, Some(status))) => {
                        row.status = status.clone();
                        true
                    }
                    Some((_, None)) => false,
                    None => true,
                }
            });
        }
    }

    fn settle(&mut self, id: &ScheduleKey, failed: bool) {
        self.busy.remove(id);
        if let Some((original, _)) = self.optimistic.remove(id)
            && failed
            && let Some(ScheduleList::Loaded(rows)) =
                self.hosts.get_mut(&id.server_id).map(|h| &mut h.list)
        {
            if let Some(row) = rows.iter_mut().find(|r| r.id == id.id) {
                *row = original
            } else {
                rows.push(original)
            }
        }
    }
}

impl State {
    pub(crate) fn schedules_details(&mut self, id: &ScheduleKey, tab: DetailsTab) {
        self.schedules.inspect_generation += 1;
        self.schedules.details = Some(Details {
            key: id.clone(),
            tab,
            expanded_run: None,
            record: None,
        });
        let request = Request::Inspect(id.id.clone(), self.schedules.inspect_generation);
        self.send_schedule(&id.server_id, request);
    }

    fn send_schedule(&mut self, server_id: &str, request: Request) {
        if self
            .schedules
            .hosts
            .get(server_id)
            .is_some_and(|h| !h.online())
        {
            let error = tr(self.settings.lang(), "ホストがオフラインです");
            self.schedules_received(server_id, request, Err(error.into()));
        } else if !send_host_command(
            self,
            BridgeCommand::Schedule(server_id.into(), request.clone()),
        ) {
            self.schedules_received(server_id, request, Err("Daemon disconnected".into()));
        }
    }

    pub(crate) fn open_schedules(&mut self) {
        self.schedules.details = None;
        self.row_menu = None;
        self.open_menu = None;
        self.page = Page::Schedules;
        // The workspace view is hidden, so its remote subscription must stop too (#584).
        self.close_remote_agent();
        self.sync_explorer_page();
        self.schedules.open_row_menu = None;
        self.schedules.pending_delete = None;
        self.schedules_form_cancel();
        self.schedules_refresh();
    }

    pub(crate) fn schedules_refresh(&mut self) {
        self.reconcile_schedules(true);
    }

    pub(crate) fn reconcile_schedules(&mut self, refresh: bool) {
        if self.page != Page::Schedules {
            return;
        }
        let Some(primary) = host_id(self).map(str::to_owned) else {
            return;
        };
        use paseo_protocol::HostStatus;
        let mut names = BTreeMap::from([(primary, (host_display_label(self), HostStatus::Online))]);
        for h in &self.connected_hosts {
            if h.enabled
                && let Some(id) = h.server_id.as_option().filter(|id| !id.is_empty())
            {
                let label = custom_host_label(self, id)
                    .or(h.label.as_option().map(String::as_str))
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or(&h.target_description);
                names
                    .entry(id.to_owned())
                    .or_insert_with(|| (label.to_owned(), h.status));
            }
        }
        let s = &mut self.schedules;
        s.hosts.retain(|id, _| names.contains_key(id));
        if s.filter.as_ref().is_some_and(|id| !names.contains_key(id)) {
            s.filter = None;
        }
        s.busy.retain(|k| names.contains_key(&k.server_id));
        s.running_now.retain(|k| names.contains_key(&k.server_id));
        s.optimistic.retain(|k, _| names.contains_key(&k.server_id));
        for key in [&mut s.open_row_menu, &mut s.pending_delete] {
            if key
                .as_ref()
                .is_some_and(|k| !names.contains_key(&k.server_id))
            {
                *key = None;
            }
        }
        if s.details
            .as_ref()
            .is_some_and(|d| !names.contains_key(&d.key.server_id))
        {
            s.details = None;
        }
        if s.form
            .as_ref()
            .is_some_and(|f| !f.server_id.is_empty() && !names.contains_key(&f.server_id))
        {
            s.form = None;
        }
        for (id, (name, status)) in names {
            let host = self.schedules.hosts.entry(id.clone()).or_default();
            host.name = name;
            if status != HostStatus::Online {
                // Invalidate outstanding list and metadata replies until we reconnect.
                host.generation = 0;
                host.list = if status == HostStatus::Connecting {
                    ScheduleList::Connecting
                } else {
                    ScheduleList::Offline
                };
            } else if refresh || !host.online() || matches!(host.list, ScheduleList::NotLoaded) {
                if !host.online() {
                    host.list = ScheduleList::NotLoaded;
                }
                self.refresh_schedule_host(&id);
            }
        }
        self.bind_single_schedule_host();
    }

    /// Keeps the displayed host's schedule list current for its agents' heartbeats (upstream
    /// `mountHeartbeatSync`). The host does not push schedule changes, but creating, pausing or
    /// deleting a heartbeat changes its agent's idle background work, and a run, or an agent
    /// editing its own heartbeats, happens inside one of its turns.
    pub(crate) fn sync_heartbeats(&mut self) {
        if !self.live_mode || !self.is_connected() {
            return;
        }
        let id = displayed_host_id(self);
        let agents: HeartbeatAgents = self
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.agents)
            .map(|agent| (agent.id.clone(), (agent.idle_work, agent.turn_running())))
            .collect();
        let changed = match &self.schedules.heartbeats {
            Some((host, before)) if *host == id => agents.iter().any(|(agent, (idle, running))| {
                let old = before.get(agent);
                *idle != old.map_or(0, |(idle, _)| *idle)
                    || (old.is_some_and(|(_, old)| old != running)
                        && !self.heartbeats_of(agent).is_empty())
            }),
            _ => true,
        };
        self.schedules.heartbeats = Some((id.clone(), agents));
        // The schedules page lists every host itself.
        if !changed || self.page == Page::Schedules {
            return;
        }
        let name = host_display_label(self);
        let s = &mut self.schedules;
        s.generation += 1;
        let generation = s.generation;
        let host = s
            .hosts
            .entry(id.clone())
            .or_insert_with(|| ScheduleHostState {
                name,
                ..ScheduleHostState::default()
            });
        host.generation = generation;
        if !matches!(host.list, ScheduleList::Loaded(_)) {
            host.list = ScheduleList::Loading;
        }
        self.send_schedule(&id, Request::List(generation));
    }

    fn heartbeats_of(&self, agent_id: &str) -> Vec<&ScheduleSummary> {
        let Some(ScheduleList::Loaded(rows)) = self
            .schedules
            .hosts
            .get(&displayed_host_id(self))
            .map(|host| &host.list)
        else {
            return Vec::new();
        };
        let mut rows: Vec<_> = rows
            .iter()
            .filter(|row| {
                row.status != ScheduleStatus::Completed
                    && matches!(&row.target, ScheduleTarget::Agent { agent_id: id } if id == agent_id)
            })
            .collect();
        rows.sort_by_key(|row| (next_run(row).unwrap_or(i64::MAX), row.created_at.clone()));
        rows
    }

    /// The schedules that prompt the selected agent, the soonest run first (upstream
    /// `selectAgentHeartbeats`).
    pub(crate) fn agent_heartbeats(&self) -> Vec<&ScheduleSummary> {
        self.selected_agent()
            .map(|agent| self.heartbeats_of(&agent.id))
            .unwrap_or_default()
    }

    pub(crate) fn heartbeat_key(&self, id: &str) -> ScheduleKey {
        ScheduleKey::new(&displayed_host_id(self), id)
    }

    fn refresh_schedule_host(&mut self, id: &str) {
        let s = &mut self.schedules;
        let Some(host) = s.hosts.get_mut(id) else {
            return;
        };
        if !host.online() {
            return;
        }
        s.generation += 1;
        let generation = s.generation;
        host.generation = generation;
        // Keep visible rows during background refreshes.
        if !matches!(host.list, ScheduleList::Loaded(_)) {
            host.list = ScheduleList::Loading;
        }
        self.send_schedule(id, Request::List(generation));
        if !self.uses_displayed_directory(id) {
            self.send_schedule(id, Request::Metadata(generation));
        }
    }

    /// Whether the host's directory, catalogues and agent push are the ones currently in state.
    /// Only the primary (manager) host reads them from the displayed directory, and only while it
    /// is displayed: a routed host shown instead keeps its own metadata reply, and the manager
    /// reads its metadata from its own host while another host is displayed.
    fn uses_displayed_directory(&self, id: &str) -> bool {
        self.is_schedule_primary(id) && displayed_host_id(self) == id
    }

    fn is_schedule_primary(&self, id: &str) -> bool {
        host_id(self).unwrap_or_default() == id
    }

    pub(crate) fn schedules_set_segment(&mut self, segment: Segment) {
        self.schedules.segment = segment;
        self.schedules.open_row_menu = None;
    }

    pub(crate) fn schedules_cwd_options(&self) -> Vec<&str> {
        let id = self
            .schedules
            .form
            .as_ref()
            .map(|f| f.server_id.as_str())
            .unwrap_or_default();
        if !self.uses_displayed_directory(id) {
            return self
                .schedules
                .hosts
                .get(id)
                .map(|h| h.paths.iter().map(String::as_str).collect())
                .unwrap_or_default();
        }
        self.projects
            .iter()
            .map(|p| p.root_path.as_str())
            .chain(
                self.workspaces
                    .iter()
                    .flat_map(|w| [w.project_root_path.as_str(), w.path.as_str()]),
            )
            .filter(|s| !s.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn schedules_catalog(&self) -> Option<&composer::ProviderCatalog> {
        let form = self.schedules.form.as_ref()?;
        self.schedule_catalogs(&form.server_id)
            .iter()
            .find(|c| c.provider == form.provider)
    }

    fn schedule_catalogs(&self, id: &str) -> &[composer::ProviderCatalog] {
        if self.uses_displayed_directory(id) {
            self.compose.provider_catalogues()
        } else {
            self.schedules
                .hosts
                .get(id)
                .map(|h| h.catalogs.as_slice())
                .unwrap_or_default()
        }
    }

    pub(crate) fn schedules_provider_options(&self) -> Vec<String> {
        let Some(form) = &self.schedules.form else {
            return vec![];
        };
        self.schedule_catalogs(&form.server_id)
            .iter()
            .filter(|c| c.error.is_none())
            .map(|c| c.provider.clone())
            .collect()
    }

    pub(crate) fn schedules_set_provider(&mut self, provider: String) {
        self.schedules_change(|f| {
            f.provider = provider;
            f.model = None;
            f.mode_id = None;
        });
    }

    pub(crate) fn schedules_set_host(&mut self, id: String) {
        if !self.schedules.hosts.contains_key(&id)
            || !self
                .schedules
                .form
                .as_ref()
                .is_some_and(|f| matches!(f.mode, FormMode::Create))
        {
            return;
        }
        let primary = self.uses_displayed_directory(&id);
        let cwd = if primary {
            self.selected_workspace()
                .map(|w| w.path.clone())
                .or_else(|| self.projects.first().map(|p| p.root_path.clone()))
        } else {
            self.schedules.hosts[&id].paths.first().cloned()
        };
        let provider = self
            .schedule_catalogs(&id)
            .iter()
            .find(|c| c.error.is_none())
            .map_or_else(|| composer::PROVIDER_CLAUDE.into(), |c| c.provider.clone());
        self.schedules_change(|f| {
            let switching = !f.server_id.is_empty();
            f.server_id = id;
            if switching || f.cwd.is_empty() {
                f.cwd = cwd.unwrap_or_default();
            }
            if switching
                || (f.provider == composer::PROVIDER_CLAUDE
                    && f.model.is_none()
                    && f.mode_id.is_none())
            {
                f.provider = provider;
                f.model = None;
                f.mode_id = None;
            }
        });
        if primary {
            composer::ensure_catalog(self);
        }
    }

    fn schedules_show_form(&mut self, form: ScheduleForm) {
        if self.schedules.form.as_ref().is_some_and(|f| f.submitting) {
            return;
        }
        self.schedules.open_row_menu = None;
        self.schedules.name_edit = rune::TextEdit::new(form.name.clone());
        self.schedules.prompt_edit = rune::TextEdit::new(form.prompt.clone());
        self.schedules.cron_edit = rune::TextEdit::new(form.cron_expression.clone());
        self.schedules.max_edit = rune::TextEdit::new(form.max_runs.clone());
        let primary = self.uses_displayed_directory(&form.server_id);
        self.schedules.form = Some(form);
        if primary {
            composer::ensure_catalog(self);
        }
    }

    pub(crate) fn schedules_open_create(&mut self) {
        self.schedules_show_form(ScheduleForm::default());
        self.bind_single_schedule_host();
    }

    fn bind_single_schedule_host(&mut self) {
        if self.schedules.hosts.len() == 1
            && self
                .schedules
                .form
                .as_ref()
                .is_some_and(|f| matches!(f.mode, FormMode::Create) && f.server_id.is_empty())
            && let Some(id) = self.schedules.hosts.keys().next().cloned()
        {
            self.schedules_set_host(id);
        }
    }

    pub(crate) fn schedules_open_edit(&mut self, key: &ScheduleKey) {
        if let Some(row) = self.schedules.get(key) {
            let mut form = ScheduleForm::edit(row);
            form.server_id.clone_from(&key.server_id);
            self.schedules_show_form(form);
        }
    }

    fn schedules_change(&mut self, change: impl FnOnce(&mut ScheduleForm)) {
        if let Some(form) = &mut self.schedules.form
            && !form.submitting
        {
            form.error = None;
            form.open_menu = None;
            change(form);
        }
    }
    pub(crate) fn schedules_set_name(&mut self, v: String) {
        if self.schedules.name_edit.text != v {
            self.schedules.name_edit = rune::TextEdit::new(v.clone());
        }
        self.schedules_change(|f| f.name = v)
    }
    pub(crate) fn schedules_set_prompt(&mut self, v: String) {
        if self.schedules.prompt_edit.text != v {
            self.schedules.prompt_edit = rune::TextEdit::new(v.clone());
        }
        self.schedules_change(|f| f.prompt = v)
    }
    pub(crate) fn schedules_set_cwd(&mut self, v: String) {
        self.schedules_change(|f| f.cwd = v)
    }
    pub(crate) fn schedules_set_model(&mut self, v: Option<String>) {
        self.schedules_change(|f| f.model = v)
    }
    pub(crate) fn schedules_set_mode_id(&mut self, v: Option<String>) {
        self.schedules_change(|f| f.mode_id = v)
    }
    pub(crate) fn schedules_set_isolation(&mut self, v: ScheduleIsolation) {
        self.schedules_change(|f| f.isolation = v)
    }
    pub(crate) fn schedules_set_archive_on_finish(&mut self, v: bool) {
        self.schedules_change(|f| f.archive_on_finish = v)
    }
    pub(crate) fn schedules_set_cadence_preset(&mut self, v: CadencePreset) {
        self.schedules_change(|f| f.set_preset(v));
        if let Some(f) = &self.schedules.form {
            self.schedules.cron_edit = rune::TextEdit::new(f.cron_expression.clone());
        }
    }
    pub(crate) fn schedules_set_cron_expression(&mut self, v: String) {
        if self.schedules.cron_edit.text != v {
            self.schedules.cron_edit = rune::TextEdit::new(v.clone());
        }
        self.schedules_change(|f| f.set_expression(v))
    }
    pub(crate) fn schedules_set_max_runs(&mut self, v: String) {
        if self.schedules.max_edit.text != v {
            self.schedules.max_edit = rune::TextEdit::new(v.clone());
        }
        self.schedules_change(|f| f.max_runs = v)
    }

    pub(crate) fn schedules_form_cancel(&mut self) {
        if !self.schedules.form.as_ref().is_some_and(|f| f.submitting) {
            self.schedules.form = None
        }
    }

    pub(crate) fn schedules_form_submit(&mut self) {
        let Some(form) = &mut self.schedules.form else {
            return;
        };
        if form.submitting {
            return;
        }
        let server_id = form.server_id.clone();
        if !self.schedules.hosts.contains_key(&server_id) {
            form.error = Some(tr(self.settings.lang(), "ホストを選択してください").into());
            return;
        }
        match form.request(self.settings.lang()) {
            Ok(request) => {
                if request.id().is_some_and(|id| {
                    self.schedules
                        .busy
                        .contains(&ScheduleKey::new(&server_id, id))
                }) {
                    return;
                }
                form.submitting = true;
                form.error = None;
                form.open_menu = None;
                self.schedules_mutate(&server_id, request);
            }
            Err(message) => form.error = Some(message),
        }
    }

    pub(crate) fn schedules_pause(&mut self, id: &ScheduleKey) {
        self.schedules_mutate(&id.server_id, Request::Pause(id.id.clone()))
    }
    pub(crate) fn schedules_resume(&mut self, id: &ScheduleKey) {
        self.schedules_mutate(&id.server_id, Request::Resume(id.id.clone()))
    }
    pub(crate) fn schedules_run_now(&mut self, id: &ScheduleKey) {
        self.schedules_mutate(&id.server_id, Request::RunNow(id.id.clone()))
    }
    pub(crate) fn schedules_request_delete(&mut self, id: &ScheduleKey) {
        self.schedules.open_row_menu = None;
        self.schedules.pending_delete = Some(id.clone());
    }
    pub(crate) fn schedules_cancel_delete(&mut self) {
        self.schedules.pending_delete = None
    }
    pub(crate) fn schedules_confirm_delete(&mut self) {
        if let Some(id) = self.schedules.pending_delete.take() {
            self.schedules_mutate(&id.server_id, Request::Delete(id.id))
        }
    }

    fn schedules_mutate(&mut self, server_id: &str, request: Request) {
        let schedules = &mut self.schedules;
        if !schedules.hosts.contains_key(server_id) {
            return;
        }
        if let Some(id) = request.id() {
            let id = ScheduleKey::new(server_id, id);
            let pending = if matches!(request, Request::RunNow(_)) {
                &mut schedules.running_now
            } else {
                &mut schedules.busy
            };
            if !pending.insert(id.to_owned()) {
                return;
            }
            let status = match request {
                Request::Pause(_) => Some(Some(ScheduleStatus::Paused)),
                Request::Resume(_) => Some(Some(ScheduleStatus::Active)),
                Request::Delete(_) => Some(None),
                _ => None,
            };
            if let Some(status) = status
                && let Some(row) = schedules.get(&id).cloned()
            {
                schedules.optimistic.insert(id.to_owned(), (row, status));
                schedules.apply_optimistic(server_id);
            }
        }
        schedules.open_row_menu = None;
        schedules.error = None;
        self.send_schedule(server_id, request);
    }

    pub(crate) fn schedules_received(
        &mut self,
        server_id: &str,
        request: Request,
        result: Result<Reply, String>,
    ) {
        if let Request::AgentDirectory = request {
            if self.uses_displayed_directory(server_id)
                && let Ok(Reply::AgentDirectory(agents)) = result
            {
                self.schedules
                    .hosts
                    .entry(server_id.into())
                    .or_default()
                    .agents = Some(agents);
            }
            return;
        }
        let schedules = &mut self.schedules;
        let Some(host) = schedules.hosts.get_mut(server_id) else {
            return;
        };
        if let Request::Metadata(generation) = request {
            if generation == host.generation
                && let Ok(Reply::Metadata(data)) = result
            {
                let ScheduleMetadata {
                    agents,
                    paths,
                    projects,
                    catalogs,
                    icons,
                } = *data;
                if let Some(icons) = icons {
                    self.plugin_icons.replace_snapshot(server_id, icons);
                }
                host.agents = agents;
                host.paths = paths;
                host.projects = projects;
                host.catalogs = catalogs;
                if let Some(f) = &mut schedules.form
                    && f.server_id == server_id
                    && matches!(f.mode, FormMode::Create)
                    && !f.submitting
                {
                    if f.cwd.is_empty()
                        && let Some(path) = host.paths.first()
                    {
                        f.cwd.clone_from(path);
                    }
                    if !host
                        .catalogs
                        .iter()
                        .any(|c| c.provider == f.provider && c.error.is_none())
                        && let Some(c) = host.catalogs.iter().find(|c| c.error.is_none())
                    {
                        f.provider.clone_from(&c.provider);
                        f.model = None;
                        f.mode_id = None;
                    }
                }
            }
            return;
        }
        if let Request::Inspect(id, generation) = request {
            if generation == schedules.inspect_generation
                && let Some(details) = &mut schedules.details
                && details.key.server_id == server_id
                && details.key.id == id
            {
                details.record = Some(result.and_then(|reply| match reply {
                    Reply::Inspect(Some(mut record)) => {
                        record.runs.sort_by_cached_key(|run| {
                            std::cmp::Reverse(iso_millis(&run.started_at))
                        });
                        Ok(record)
                    }
                    _ => Err(trf(
                        self.settings.lang(),
                        "スケジュールが見つかりません: {0}",
                        &[&id],
                    )),
                }));
            }
            return;
        }
        if let Request::List(generation) = request {
            if generation == host.generation {
                host.list = match result {
                    Ok(Reply::List(rows)) => ScheduleList::Loaded(rows),
                    Ok(_) => ScheduleList::Failed("Unexpected schedule response".into()),
                    Err(message) => ScheduleList::Failed(message),
                };
                schedules.apply_optimistic(server_id);
            }
            return;
        }
        if let Request::RunNow(id) = &request {
            schedules
                .running_now
                .remove(&ScheduleKey::new(server_id, id));
        } else if let Some(id) = request.id() {
            schedules.settle(&ScheduleKey::new(server_id, id), result.is_err())
        }
        if matches!(request, Request::Create(_) | Request::Update(_))
            && schedules
                .form
                .as_ref()
                .is_some_and(|f| f.server_id == server_id && f.submitting)
        {
            if let Err(message) = result {
                if let Some(form) = &mut schedules.form {
                    form.submitting = false;
                    form.error = Some(message)
                }
            } else {
                schedules.form = None
            }
        } else if let Err(message) = result {
            schedules.error = Some(message)
        }
        self.refresh_schedule_host(server_id);
    }

    pub(crate) fn schedules_disconnected(&mut self, reason: &str) {
        let schedules = &mut self.schedules;
        schedules.generation += 1;
        schedules.heartbeats = None;
        schedules.running_now.clear();

        schedules.inspect_generation += 1;
        if let Some(details) = &mut schedules.details
            && details.record.is_none()
        {
            details.record = Some(Err(reason.into()));
        }
        while let Some(id) = schedules.busy.pop_first() {
            schedules.settle(&id, true)
        }
        if let Some(form) = &mut schedules.form
            && form.submitting
        {
            form.submitting = false;
            form.error = Some(reason.to_owned());
        }
        for host in schedules.hosts.values_mut() {
            host.generation = schedules.generation;
            host.agents = None;
            host.list = ScheduleList::Failed(reason.into());
        }
    }
}

// Exercise the same crate-private actions as the UI from the external bridge test.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod test_actions {
    use super::State;

    pub fn open(state: &mut State) {
        state.open_schedules();
    }

    pub fn inspect(state: &mut State, id: &super::ScheduleKey) {
        state.schedules_details(id, super::DetailsTab::Inspect);
    }

    pub fn create(state: &mut State, prompt: String, cwd: String, expression: String) {
        state.schedules_open_create();
        submit(state, prompt, cwd, expression);
    }
    pub fn create_on(
        state: &mut State,
        server_id: &str,
        prompt: String,
        cwd: String,
        expression: String,
    ) {
        state.schedules_open_create();
        state.schedules_set_host(server_id.into());
        submit(state, prompt, cwd, expression);
    }
    fn submit(state: &mut State, prompt: String, cwd: String, expression: String) {
        state.schedules_set_prompt(prompt);
        state.schedules_set_cwd(cwd);
        state.schedules_set_cron_expression(expression);
        state.schedules_form_submit();
    }

    pub fn pause(state: &mut State, id: &super::ScheduleKey) {
        state.schedules_pause(id);
    }

    pub fn resume(state: &mut State, id: &super::ScheduleKey) {
        state.schedules_resume(id);
    }

    pub fn delete(state: &mut State, id: &super::ScheduleKey) {
        state.schedules_request_delete(id);
        state.schedules_confirm_delete();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormMode {
    Create,
    Edit(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormMenu {
    Host,
    Provider,
    Project,
    Model,
    Mode,
    Isolation,
    Cadence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CadencePreset {
    EveryMinute,
    EveryHour,
    Daily9,
    Weekdays9,
    Mondays9,
    Custom,
}

impl CadencePreset {
    pub const ALL: [Self; 6] = [
        Self::EveryMinute,
        Self::EveryHour,
        Self::Daily9,
        Self::Weekdays9,
        Self::Mondays9,
        Self::Custom,
    ];

    pub fn expression(self) -> Option<&'static str> {
        match self {
            Self::EveryMinute => Some("* * * * *"),
            Self::EveryHour => Some("0 * * * *"),
            Self::Daily9 => Some("0 9 * * *"),
            Self::Weekdays9 => Some("0 9 * * 1-5"),
            Self::Mondays9 => Some("0 9 * * 1"),
            Self::Custom => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::EveryMinute => "Every minute",
            Self::EveryHour => "Every hour",
            Self::Daily9 => "Daily at 9:00",
            Self::Weekdays9 => "Weekdays at 9:00",
            Self::Mondays9 => "Mondays at 9:00",
            Self::Custom => "Custom cron",
        }
    }

    pub fn from_expression(expression: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|preset| preset.expression() == Some(expression.trim()))
            .unwrap_or(Self::Custom)
    }
}

fn interval_parts(ms: u64) -> (u64, &'static str) {
    if ms == 0 {
        (1, "hour")
    } else if ms.is_multiple_of(86_400_000) {
        (ms / 86_400_000, "day")
    } else if ms.is_multiple_of(3_600_000) {
        (ms / 3_600_000, "hour")
    } else {
        ((ms.saturating_add(30_000) / 60_000).max(1), "minute")
    }
}

// Legacy intervals are only approximated in the editor. Keep the original
// cadence on the server until the user selects a preset or edits the expression.
fn interval_expression(ms: u64) -> String {
    match interval_parts(ms) {
        (1, "minute") => "* * * * *".into(),
        (n, "minute") => format!("*/{} * * * *", n.min(59)),
        (1, "hour") => "0 * * * *".into(),
        (n, "hour") => format!("0 */{} * * *", n.min(23)),
        (1, _) => "0 9 * * *".into(),
        (n, _) => format!("0 9 */{} * *", n.min(31)),
    }
}

#[cfg(target_os = "macos")]
fn device_timezone() -> Option<String> {
    let zone = objc2_foundation::NSTimeZone::systemTimeZone()
        .name()
        .to_string();
    (!zone.is_empty()).then_some(zone)
}

#[cfg(not(target_os = "macos"))]
fn device_timezone() -> Option<String> {
    let path = std::fs::read_link("/etc/localtime").ok()?;
    let (_, zone) = path.to_str()?.split_once("zoneinfo/")?;
    (!zone.is_empty()).then(|| zone.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleForm {
    pub server_id: String,
    pub provider: String,
    pub mode: FormMode,
    pub existing_agent: bool,
    pub name: String,
    pub prompt: String,
    pub cwd: String,
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub isolation: ScheduleIsolation,
    pub archive_on_finish: bool,
    pub cadence_preset: CadencePreset,
    pub cron_expression: String,
    pub max_runs: String,
    pub submitting: bool,
    pub error: Option<String>,
    pub open_menu: Option<FormMenu>,
    cadence_touched: bool,
    original_provider: String,
    original_model: Option<String>,
    timezone: Option<String>,
}

impl Default for ScheduleForm {
    fn default() -> Self {
        let preset = CadencePreset::EveryHour;
        Self {
            server_id: String::new(),
            provider: composer::PROVIDER_CLAUDE.into(),
            mode: FormMode::Create,
            existing_agent: false,
            name: String::new(),
            prompt: String::new(),
            cwd: String::new(),
            model: None,
            mode_id: None,
            isolation: ScheduleIsolation::Local,
            archive_on_finish: true,
            cadence_preset: preset,
            cron_expression: preset.expression().unwrap().into(),
            max_runs: String::new(),
            submitting: false,
            error: None,
            open_menu: None,
            cadence_touched: false,
            original_provider: String::new(),
            original_model: None,
            timezone: None,
        }
    }
}

impl ScheduleForm {
    pub fn edit(schedule: &ScheduleSummary) -> Self {
        let (expression, timezone) = match &schedule.cadence {
            ScheduleCadence::Cron {
                expression,
                timezone,
            } => (expression.trim().to_owned(), timezone.clone()),
            ScheduleCadence::Every { every_ms } => (interval_expression(*every_ms), None),
        };
        let mut form = Self {
            mode: FormMode::Edit(schedule.id.clone()),
            name: schedule.name.0.clone().unwrap_or_default(),
            prompt: schedule.prompt.clone(),
            max_runs: schedule
                .max_runs
                .0
                .map(|n| n.to_string())
                .unwrap_or_default(),
            cadence_preset: CadencePreset::from_expression(&expression),
            cron_expression: expression,
            timezone,
            ..Self::default()
        };
        match &schedule.target {
            ScheduleTarget::Agent { .. } => form.existing_agent = true,
            ScheduleTarget::NewAgent { config } => {
                form.provider.clone_from(&config.provider);
                form.original_provider.clone_from(&config.provider);
                form.cwd.clone_from(&config.cwd);
                form.original_model.clone_from(&config.model);
                form.model.clone_from(&config.model);
                form.mode_id.clone_from(&config.mode_id);
                form.isolation = config.isolation.clone().unwrap_or(ScheduleIsolation::Local);
                form.archive_on_finish = config.archive_on_finish.unwrap_or(true);
            }
        }
        form
    }

    pub fn set_preset(&mut self, preset: CadencePreset) {
        self.cadence_touched = true;
        self.cadence_preset = preset;
        if let Some(expression) = preset.expression() {
            self.cron_expression = expression.into();
        }
    }

    pub fn set_expression(&mut self, expression: String) {
        self.cadence_touched = true;
        self.cadence_preset = CadencePreset::from_expression(&expression);
        self.cron_expression = expression;
    }

    pub(crate) fn request(&self, lang: Lang) -> Result<Request, String> {
        let expression = self.cron_expression.trim();
        let changed = matches!(self.mode, FormMode::Create) || self.cadence_touched;
        if changed {
            validate_cron(lang, expression)?;
        }
        let cadence = || ScheduleCadence::Cron {
            expression: expression.into(),
            timezone: self.timezone.clone().or_else(device_timezone),
        };
        if let FormMode::Edit(id) = &self.mode
            && self.existing_agent
        {
            if !changed {
                return Err(tr(lang, "新しい実行間隔を選択してください").into());
            }
            return Ok(Request::Update(Box::new(ScheduleUpdateRequestPayload {
                request_id: String::new(),
                schedule_id: id.clone(),
                cadence: Some(cadence()),
                name: OptionalNullable::Missing,
                prompt: None,
                new_agent_config: None,
                max_runs: OptionalNullable::Missing,
                expires_at: OptionalNullable::Missing,
            })));
        }

        let prompt = self.prompt.trim();
        let cwd = self.cwd.trim();
        if prompt.is_empty() {
            return Err(tr(lang, "プロンプトを入力してください").into());
        }
        if cwd.is_empty() {
            return Err(tr(lang, "プロジェクトを選択してください").into());
        }
        let max_runs = match self.max_runs.trim() {
            "" => None,
            s => Some(
                s.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0 && s.bytes().all(|c| c.is_ascii_digit()))
                    .ok_or(tr(lang, "最大実行回数には正の整数を入力してください"))?,
            ),
        };
        let clean = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_owned());
        let name = clean(&self.name);
        let model = self.model.as_deref().and_then(clean);
        let mode_id = self.mode_id.as_deref().and_then(clean);
        let isolation = Some(self.isolation.clone());
        let archive_on_finish = Some(self.archive_on_finish);
        match &self.mode {
            FormMode::Create => {
                let config = ScheduleNewAgentConfig {
                    provider: self.provider.clone(),
                    cwd: cwd.into(),
                    title: name
                        .clone()
                        .map_or(OptionalNullable::Missing, OptionalNullable::Value),
                    model,
                    mode_id,
                    isolation,
                    archive_on_finish,
                    thinking_option_id: None,
                    provider_options: None,
                    feature_values: None,
                    system_prompt: None,
                    mcp_servers: None,
                    extra: Default::default(),
                };
                Ok(Request::Create(Box::new(ScheduleCreateRequestPayload {
                    request_id: String::new(),
                    name,
                    prompt: prompt.into(),
                    target: ScheduleCreateTarget::NewAgent {
                        config: Box::new(config),
                    },
                    cadence: cadence(),
                    max_runs,
                    expires_at: None,
                    run_on_create: None,
                })))
            }
            FormMode::Edit(id) => Ok(Request::Update(Box::new(ScheduleUpdateRequestPayload {
                request_id: String::new(),
                schedule_id: id.clone(),
                name: name.map_or(OptionalNullable::Null, OptionalNullable::Value),
                prompt: Some(prompt.into()),
                cadence: changed.then(cadence),
                max_runs: max_runs.map_or(OptionalNullable::Null, OptionalNullable::Value),
                expires_at: OptionalNullable::Missing,
                new_agent_config: Some(ScheduleNewAgentConfigPatch {
                    provider: (self.provider != self.original_provider)
                        .then(|| self.provider.clone()),
                    cwd: Some(cwd.into()),
                    thinking_option_id: if model == self.original_model
                        && self.provider == self.original_provider
                    {
                        OptionalNullable::Missing
                    } else {
                        OptionalNullable::Null
                    },
                    model: model.map_or(OptionalNullable::Null, OptionalNullable::Value),
                    mode_id: mode_id.map_or(OptionalNullable::Null, OptionalNullable::Value),
                    isolation,
                    archive_on_finish,
                }),
            }))),
        }
    }
}

pub fn validate_cron(lang: Lang, expression: &str) -> Result<(), String> {
    let bounds = [
        ("分", 0, 59),
        ("時", 0, 23),
        ("日", 1, 31),
        ("月", 1, 12),
        ("曜日", 0, 6),
    ];
    let fields: Vec<_> = expression.split_whitespace().collect();
    if fields.len() != bounds.len() {
        return Err(tr(lang, "cron 式には5つのフィールドが必要です").into());
    }
    for (field, (name, min, max)) in fields.into_iter().zip(bounds) {
        let name = tr(lang, name);
        let number = |s: &str| {
            s.parse::<u8>()
                .ok()
                .filter(|v| s.bytes().all(|c| c.is_ascii_digit()) && (min..=max).contains(v))
        };
        for part in field.split(',') {
            if part.is_empty() {
                return Err(trf(lang, "cron 式の「{0}」フィールドが無効です", &[name]));
            }
            let base = if let Some((base, step)) = part.split_once('/') {
                if !step
                    .parse::<usize>()
                    .is_ok_and(|n| n > 0 && n.to_string() == step)
                {
                    return Err(trf(lang, "cron 式の「{0}」のステップが無効です", &[name]));
                }
                base
            } else {
                part
            };
            if base == "*" {
                continue;
            }
            if let Some((a, b)) = base.split_once('-') {
                if !matches!((number(a), number(b)), (Some(start), Some(end)) if start <= end) {
                    return Err(trf(lang, "cron 式の「{0}」の範囲が無効です", &[name]));
                }
            } else if number(base).is_none() {
                return Err(trf(lang, "cron 式の「{0}」の値が無効です", &[name]));
            } else if part.contains('/') {
                return Err(trf(
                    lang,
                    "cron 式の「{0}」のステップが無効です: / の前に * または範囲を指定してください",
                    &[name],
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key() -> ScheduleKey {
        ScheduleKey::new("primary", "s1")
    }
    fn primary_state() -> State {
        let mut state = State::default();
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "primary".into(),
            ..Default::default()
        });
        state.schedules.hosts.entry("primary".into()).or_default();
        state
    }

    #[test]
    fn heartbeats_refresh_with_their_agent_and_list_the_soonest_run_first() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = primary_state();
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        assert!(state.is_connected());
        let host = displayed_host_id(&state);
        let agent = state.selected_agent.clone();
        let lists = || {
            rx.try_iter()
                .filter_map(|command| match command {
                    BridgeCommand::Schedule(_, request @ Request::List(_)) => Some(request),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        state.sync_heartbeats();
        let mut requests = lists();
        assert_eq!(requests.len(), 1, "a connection lists its heartbeats once");
        state.sync_heartbeats();
        assert!(
            lists().is_empty(),
            "an unchanged directory asks for nothing"
        );
        let row = |id: &str, agent: &str, status, next: Option<&str>| {
            let mut row = summary(serde_json::json!({"type": "agent", "agentId": agent}));
            row.id = id.into();
            row.status = status;
            row.next_run_at = next.map(str::to_owned).into();
            row
        };
        let rows = vec![
            row("paused", &agent, ScheduleStatus::Paused, None),
            row(
                "late",
                &agent,
                ScheduleStatus::Active,
                Some("2026-12-23T00:00:00Z"),
            ),
            row(
                "soon",
                &agent,
                ScheduleStatus::Active,
                Some("2026-12-22T00:00:00Z"),
            ),
            row("done", &agent, ScheduleStatus::Completed, None),
            row("other", "someone", ScheduleStatus::Active, None),
        ];
        state.schedules_received(&host, requests.remove(0), Ok(Reply::List(rows)));
        let ids: Vec<_> = state
            .agent_heartbeats()
            .iter()
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(ids, ["soon", "late", "paused"]);
        state.agent_by_id_mut(&agent).unwrap().idle_work += 1;
        state.sync_heartbeats();
        assert_eq!(lists().len(), 1, "a changed heartbeat lists them again");
    }

    #[test]
    fn configured_hosts_stay_filterable_until_disabled() {
        use paseo_protocol::HostStatus;
        let mut state = primary_state();
        state.page = Page::Schedules;
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.schedules.hosts.get_mut("primary").unwrap().list =
            ScheduleList::Loaded(vec![summary(
                json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo"}}),
            )]);
        state.connected_hosts.push(
            serde_json::from_value(json!({
                "registrationId":"r", "serverId":"remote", "label":"Build",
                "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
                "status":"offline", "targetDescription":"remote", "lastOnlineAt":null,
                "nextRetryAt":null, "error":null
            }))
            .unwrap(),
        );
        state.schedules.filter = Some("remote".into());
        state.reconcile_schedules(false);
        assert_eq!(state.schedules.hosts.len(), 2);
        assert_eq!(state.schedules.filter.as_deref(), Some("remote"));
        assert!(matches!(
            state.schedules.hosts["remote"].list,
            ScheduleList::Offline
        ));
        state.schedules.filter = None;
        state.connected_hosts[0].status = HostStatus::Connecting;
        state.reconcile_schedules(false);
        assert_eq!(state.schedules.rows(0).len(), 1);
        let remote = &state.schedules.hosts["remote"];
        assert_eq!(remote.name, "Build");
        assert!(matches!(remote.list, ScheduleList::Connecting));
        assert!(rx.try_recv().is_err());
        state.connected_hosts[0].status = HostStatus::Online;
        state.reconcile_schedules(false);
        assert!(
            matches!(rx.try_recv(), Ok(BridgeCommand::Schedule(id, Request::List(_))) if id == "remote")
        );
        state.connected_hosts[0].enabled = false;
        state.reconcile_schedules(false);
        assert_eq!(state.schedules.hosts.len(), 1);
    }

    #[test]
    fn pending_create_binds_first_host_without_losing_draft() {
        let mut state = State::default();
        state.open_schedules();
        state.schedules_open_create();
        state.schedules_set_name("Nightly".into());
        state.schedules_set_prompt("Run checks".into());
        state.server_info = primary_state().server_info;
        state.reconcile_schedules(false);
        let form = state.schedules.form.as_ref().unwrap();
        assert_eq!(form.server_id, "primary");
        assert_eq!(form.name, "Nightly");
        assert_eq!(form.prompt, "Run checks");
    }

    #[test]
    fn host_collisions_filter_failure_and_rollback() {
        let mut state = primary_state();
        let (tx, _rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        let mut row =
            summary(json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo"}}));
        for (server, date) in [("primary", "2026-01-01"), ("remote", "2026-02-01")] {
            row.created_at = format!("{date}T00:00:00Z");
            state.schedules.hosts.entry(server.into()).or_default().list =
                ScheduleList::Loaded(vec![row.clone()]);
        }
        let remote = ScheduleKey::new("remote", "s1");
        assert_eq!(
            state
                .schedules
                .rows(0)
                .into_iter()
                .map(|r| r.key)
                .collect::<Vec<_>>(),
            [remote.clone(), key()]
        );
        state.schedules.filter = Some("primary".into());
        assert_eq!(state.schedules.rows(0).len(), 1);
        assert_eq!(state.schedules.rows(0)[0].key, key());
        state.schedules.filter = None;
        state.schedules_pause(&remote);
        assert_eq!(
            state.schedules.get(&remote).unwrap().status,
            ScheduleStatus::Paused
        );
        assert_eq!(
            state.schedules.get(&key()).unwrap().status,
            ScheduleStatus::Active
        );
        state.schedules_received("remote", Request::Pause("s1".into()), Err("denied".into()));
        assert_eq!(
            state.schedules.get(&remote).unwrap().status,
            ScheduleStatus::Active
        );
        let generation = state.schedules.hosts["remote"].generation;
        state.schedules_received(
            "remote",
            Request::List(generation),
            Err("unavailable".into()),
        );
        assert_eq!(state.schedules.rows(0).len(), 1);
        assert_eq!(state.schedules.rows(0)[0].key, key());
        state.schedules.filter = Some("remote".into());
        state.page = Page::Schedules;
        state.reconcile_schedules(false);
        assert_eq!(state.schedules.filter, None);
    }

    #[test]
    fn form_uses_selected_host_and_pins_edits() {
        let mut state = primary_state();
        let mut catalog = state.compose.provider_catalogues()[0].clone();
        catalog.provider = "codex".into();
        let host = state.schedules.hosts.entry("remote".into()).or_default();
        host.catalogs = vec![catalog];
        host.paths = vec!["/remote".into()];
        host.list = ScheduleList::Loaded(vec![summary(
            json!({"type":"new-agent","config":{"provider":"codex","cwd":"/remote"}}),
        )]);
        state.schedules_open_create();
        assert!(state.schedules.form.as_ref().unwrap().server_id.is_empty());
        assert!(state.schedules_cwd_options().is_empty());
        state.schedules_set_host("remote".into());
        assert_eq!(state.schedules_provider_options(), ["codex"]);
        assert_eq!(state.schedules_cwd_options(), ["/remote"]);
        let f = state.schedules.form.as_ref().unwrap();
        assert_eq!(f.provider, "codex");
        assert_eq!(f.cwd, "/remote");
        state.schedules_open_edit(&ScheduleKey::new("remote", "s1"));
        state.schedules_set_host("primary".into());
        assert_eq!(state.schedules.form.as_ref().unwrap().server_id, "remote");
    }

    #[test]
    fn routed_display_reads_the_primary_hosts_metadata_from_its_own_host() {
        let mut state = primary_state();
        state.active_host = Some("remote".into());
        state.page = Page::Schedules;
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.connected_hosts.push(
            serde_json::from_value(json!({
                "registrationId":"r", "serverId":"remote", "label":"Remote",
                "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
                "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
                "nextRetryAt":null, "error":null
            }))
            .unwrap(),
        );
        state.reconcile_schedules(false);
        let commands = rx.try_iter().collect::<Vec<_>>();
        let generation = commands
            .iter()
            .find_map(|command| match command {
                BridgeCommand::Schedule(server, Request::Metadata(generation))
                    if server == "primary" =>
                {
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("expected metadata for the manager while routed, got {commands:?}")
            });
        assert!(commands.iter().any(|command| matches!(
            command,
            BridgeCommand::Schedule(server, Request::Metadata(_)) if server == "remote"
        )));

        state.schedules_received(
            "primary",
            Request::Metadata(generation),
            Ok(Reply::Metadata(Box::new(ScheduleMetadata {
                paths: vec!["/manager-project".into()],
                projects: BTreeMap::from([("/manager-project".into(), "Manager project".into())]),
                ..Default::default()
            }))),
        );
        let row = summary(json!({
            "type":"new-agent","config":{"provider":"claude","cwd":"/manager-project"}
        }));
        assert_eq!(resolve_target(&state, "primary", &row).0, "Manager project");
        state.schedules.form = Some(ScheduleForm {
            server_id: "primary".into(),
            ..Default::default()
        });
        assert_eq!(state.schedules_cwd_options(), ["/manager-project"]);
    }

    #[test]
    fn heartbeat_resolves_only_on_its_host() {
        let mut state = primary_state();
        let row = summary(json!({"type":"agent","agentId":"a"}));
        state.settings.set_language("en");
        assert_eq!(product_name(&row), "Heartbeat");
        for (id, title, provider, expected) in [
            ("primary", "  ", "claude", "Untitled agent"),
            ("remote", "  Build  ", "codex", "Build"),
        ] {
            state.schedules.hosts.entry(id.into()).or_default().agents = Some(BTreeMap::from([(
                "a".into(),
                (title.into(), provider.into()),
            )]));
            assert_eq!(
                resolve_target(&state, id, &row),
                (expected.into(), Some(provider.into()))
            );
        }
        assert_eq!(
            resolve_target(&state, "unknown", &row),
            ("Agent unavailable".into(), None)
        );
    }

    fn valid_form() -> ScheduleForm {
        ScheduleForm {
            prompt: "  Check logs  ".into(),
            cwd: "/work".into(),
            ..ScheduleForm::default()
        }
    }

    fn summary(target: serde_json::Value) -> ScheduleSummary {
        serde_json::from_value(json!({
            "id":"s1", "name":"Daily", "prompt":"Check logs",
            "cadence":{"type":"cron","expression":"0 9 * * *","timezone":"Asia/Tokyo"},
            "target":target, "status":"active","createdAt":"","updatedAt":"",
            "lastRunAt":null,"nextRunAt":null,"pausedAt":null,"expiresAt":null,"maxRuns":3
        }))
        .unwrap()
    }

    #[test]
    fn validates_lists_ranges_steps_and_presets() {
        let mut form = valid_form();
        for preset in CadencePreset::ALL {
            form.set_preset(preset);
            assert!(form.request(Lang::Ja).is_ok());
            if let Some(expression) = preset.expression() {
                assert_eq!(CadencePreset::from_expression(expression), preset);
            }
        }
        form.set_expression("*/5,59 00-23/2 1,31 1-12 0,6".into());
        assert_eq!(form.cadence_preset, CadencePreset::Custom);
        assert!(form.request(Lang::Ja).is_ok());
        assert_eq!(
            validate_cron(Lang::En, "* * * * 7").unwrap_err(),
            "Invalid cron day-of-week value"
        );
        assert_eq!(
            validate_cron(Lang::Ja, "* * * * 7").unwrap_err(),
            "cron 式の「曜日」の値が無効です"
        );
        for expr in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 7",
            "*/0 * * * *",
            "*/01 * * * *",
            "*/2/3 * * * *",
            "5/2 * * * *",
            "3-1 * * * *",
            "1,,2 * * * *",
            "* * * * mon",
        ] {
            form.set_expression(expr.into());
            assert!(form.request(Lang::Ja).is_err(), "{expr}");
        }
    }

    #[test]
    fn validates_required_fields_and_limits() {
        let mut form = valid_form();
        for limit in ["0", "-2", "1.5", "2x", "18446744073709551616"] {
            form.max_runs = limit.into();
            assert!(form.request(Lang::Ja).is_err(), "{limit}");
        }
        form.max_runs.clear();
        form.prompt = "  ".into();
        assert!(form.request(Lang::Ja).is_err());
        form.prompt = "Run".into();
        form.cwd.clear();
        assert!(form.request(Lang::Ja).is_err());
    }

    #[test]
    fn create_sets_claude_defaults_and_optional_title() {
        let mut form = valid_form();
        let Request::Create(defaults) = form.request(Lang::Ja).unwrap() else {
            panic!()
        };
        assert_eq!(
            defaults.cadence,
            ScheduleCadence::Cron {
                expression: "0 * * * *".into(),
                timezone: device_timezone()
            }
        );
        assert_eq!(defaults.name, None);
        assert_eq!(defaults.max_runs, None);
        assert_eq!(
            json!(defaults.target),
            json!({"type":"new-agent","config":{
                "provider":"claude","cwd":"/work","isolation":"local","archiveOnFinish":true
            }})
        );
        form.name = " Report ".into();
        form.model = Some("sonnet".into());
        form.mode_id = Some("plan".into());
        form.max_runs = "2".into();
        let Request::Create(create) = form.request(Lang::Ja).unwrap() else {
            panic!()
        };
        assert_eq!(create.prompt, "Check logs");
        assert_eq!(create.name.as_deref(), Some("Report"));
        assert_eq!(create.max_runs, Some(2));
        assert_eq!(
            json!(create.target),
            json!({"type":"new-agent","config":{
                "provider":"claude","cwd":"/work","isolation":"local","archiveOnFinish":true,
                "title":"Report","model":"sonnet","modeId":"plan"
            }})
        );
    }

    #[test]
    fn explicit_hourly_preset_converts_interval() {
        let mut row = summary(
            json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo","model":"sonnet"}}),
        );
        row.cadence = ScheduleCadence::Every {
            every_ms: 3_600_000,
        };
        let mut form = ScheduleForm::edit(&row);
        let before = form.cron_expression.clone();
        form.set_preset(CadencePreset::EveryHour);
        assert_eq!(before, form.cron_expression);
        let Request::Update(update) = form.request(Lang::Ja).unwrap() else {
            panic!()
        };
        assert_eq!(json!(update)["cadence"]["expression"], "0 * * * *");
        assert!(
            json!(update)["newAgentConfig"]
                .get("thinkingOptionId")
                .is_none()
        );
    }

    #[test]
    fn manual_run_does_not_block_or_settle_pause() {
        let mut s = primary_state();
        let (tx, rx) = std::sync::mpsc::channel();
        s.bridge_commands = Some(tx);
        s.schedules_run_now(&key());
        s.schedules_run_now(&key());
        assert!(s.schedules.busy.is_empty());
        assert!(s.schedules.running_now.contains(&key()));
        s.schedules_pause(&key());
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::Schedule(_, Request::RunNow(_)))
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::Schedule(_, Request::Pause(_)))
        ));
        s.schedules_received("primary", Request::RunNow("s1".into()), Ok(Reply::Changed));
        assert!(s.schedules.running_now.is_empty());
        assert!(s.schedules.busy.contains(&key()));
    }

    #[test]
    fn edit_preserves_intervals_and_explicitly_clears_fields() {
        let mut row = summary(json!({"type":"new-agent","config":{
            "provider":"claude","cwd":"/work","model":"sonnet","modeId":"plan",
            "archiveOnFinish":false,"isolation":"worktree"
        }}));
        row.cadence = ScheduleCadence::Every {
            every_ms: 90 * 60_000,
        };
        let mut form = ScheduleForm::edit(&row);
        assert_eq!(form.cron_expression, "*/59 * * * *");
        form.name.clear();
        form.max_runs.clear();
        form.model = None;
        form.mode_id = None;
        let Request::Update(update) = form.request(Lang::Ja).unwrap() else {
            panic!()
        };
        assert_eq!(
            json!(update),
            json!({
                "requestId":"","scheduleId":"s1","prompt":"Check logs","name":null,"maxRuns":null,
                "newAgentConfig":{"cwd":"/work","model":null,"thinkingOptionId":null,"modeId":null,
                    "isolation":"worktree","archiveOnFinish":false}
            })
        );
    }

    #[test]
    fn heartbeat_edits_only_cadence_in_original_zone() {
        let row = summary(json!({"type":"agent","agentId":"a1"}));
        let mut form = ScheduleForm::edit(&row);
        form.set_preset(CadencePreset::Mondays9);
        let Request::Update(update) = form.request(Lang::Ja).unwrap() else {
            panic!()
        };
        assert_eq!(
            json!(update),
            json!({
                "requestId":"","scheduleId":"s1",
                "cadence":{"type":"cron","expression":"0 9 * * 1","timezone":"Asia/Tokyo"}
            })
        );
    }
    #[test]
    fn titles_targets_and_cadences() {
        let mut state = primary_state();
        state.settings.set_language("ja");
        let mut row = summary(
            json!({"type":"new-agent","config":{"provider":"claude","cwd":"/home/alice/repo","title":" Project "}}),
        );
        assert_eq!(row_title(&row), "Daily");
        row.name.0 = None;
        assert_eq!(row_title(&row), "Project");
        assert_eq!(resolve_target(&state, "primary", &row).0, "~/repo");
        row.target = ScheduleTarget::Agent {
            agent_id: "unknown".into(),
        };
        assert_eq!(
            resolve_target(&state, "primary", &row).0,
            "エージェントが利用できません"
        );
        row.prompt = " \n Run tests \n More".into();
        assert_eq!(row_title(&row), "Run tests");
        row.prompt.clear();
        assert_eq!(row_title(&row), "Untitled heartbeat");
        assert_eq!(row_title_in(Lang::Ja, &row), "無題のハートビート");
        assert_eq!(cadence_label(&row.cadence), "Daily at 9:00");
        assert_eq!(
            cadence_label(&ScheduleCadence::Every { every_ms: 120_000 }),
            "Every 2 minutes"
        );
        assert_eq!(
            cadence_label(&ScheduleCadence::Every {
                every_ms: 3_600_000
            }),
            "Every 1 hour"
        );
        assert_eq!(relative_time(Lang::En, "1970-01-01T00:01:00Z", 0), "in 1m");
    }

    #[test]
    fn row_actions_open_the_selected_details_tab() {
        let mut state = primary_state();
        crate::scenes::schedules_list(&mut state);
        let spec = crate::spec();
        let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.0));
        rt.frame(0.);
        for (action, tab) in [("logs", DetailsTab::Logs), ("inspect", DetailsTab::Inspect)] {
            rt.click("schedule-kebab-review");
            rt.click(&format!("schedule-menu-{action}-review"));
            assert_eq!(rt.state.schedules.details.as_ref().unwrap().tab, tab);
            assert!(rt.find(&format!("schedule-{action}")).is_some());
            rt.click("schedule-details-close");
            assert!(rt.state.schedules.details.is_none());
        }
    }

    #[test]
    fn target_gone_requires_a_loaded_directory_and_ends_the_schedule() {
        let mut row = summary(json!({"type":"agent","agentId":"abc"}));
        let mut state = primary_state();
        state.schedules.hosts.get_mut("primary").unwrap().list =
            ScheduleList::Loaded(vec![row.clone()]);
        assert_eq!(status_badge(&row, 0, None), Badge::Active);
        assert_eq!(
            status_badge(
                &row,
                0,
                Some(&BTreeMap::from([("abc".into(), Default::default())]))
            ),
            Badge::Active
        );
        state.schedules_received(
            "primary",
            Request::AgentDirectory,
            Ok(Reply::AgentDirectory(BTreeMap::new())),
        );
        assert!(state.schedules.rows(0).is_empty());
        state.schedules.segment = Segment::Ended;
        assert_eq!(state.schedules.rows(0)[0].summary, &row);
        for status in [
            ScheduleStatus::Active,
            ScheduleStatus::Paused,
            ScheduleStatus::Completed,
        ] {
            row.status = status;
            assert_eq!(
                status_badge(&row, 0, state.schedules.hosts["primary"].agents.as_ref()),
                Badge::TargetGone
            );
        }
        row.expires_at.0 = Some("1970-01-01T00:00:00Z".into());
        assert_eq!(
            status_badge(&row, 0, state.schedules.hosts["primary"].agents.as_ref()),
            Badge::Expired
        );
        state.schedules_disconnected("offline");
        assert!(state.schedules.hosts["primary"].agents.is_none());
    }

    #[test]
    fn details_show_cli_fields_and_newest_run_first() {
        let mut data = json!(summary(
            json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo"}})
        ));
        data["runs"] = json!(["01","02"].map(|minute| json!({
            "id":minute,"scheduledFor":"","startedAt":format!("1970-01-01T00:{minute}:00Z"),
            "endedAt":null,"status":"failed","agentId":"abcdefghi","output":"partial","error":"failed"
        })));
        let mut record: StoredSchedule = serde_json::from_value(data).unwrap();
        let fields = inspect_fields(Lang::Ja, &record, 0);
        assert!(fields.contains(&("ArchiveOnFinish", "true".into())));
        assert!(fields.contains(&("RunCount", "2".into())));
        record.target = ScheduleTarget::Agent {
            agent_id: "abc".into(),
        };
        assert!(
            !inspect_fields(Lang::Ja, &record, 0)
                .iter()
                .any(|(key, _)| *key == "ArchiveOnFinish")
        );
        let mut state = primary_state();
        state.schedules.details = Some(Details {
            key: key(),
            tab: DetailsTab::Logs,
            expanded_run: None,
            record: None,
        });
        state.schedules_received(
            "primary",
            Request::Inspect("s1".into(), 0),
            Ok(Reply::Inspect(Some(Box::new(record)))),
        );
        state.schedules_received(
            "primary",
            Request::Inspect("older".into(), 1),
            Err("stale".into()),
        );
        let details = state.schedules.details.unwrap();
        assert_eq!(details.tab, DetailsTab::Logs);
        let record = details.record.unwrap().unwrap();
        assert_eq!(record.runs[0].id, "02");
        let japanese = log_fields(Lang::Ja, &record.runs[0], 180_000);
        assert!(japanese.contains(&("Status", "失敗".into())));
        assert!(japanese.contains(&("Error", "failed".into())));
        assert_eq!(
            log_fields(Lang::En, &record.runs[0], 180_000),
            [
                ("Run ID", "02".into()),
                ("Status", "failed".into()),
                ("Started", "1m ago".into()),
                ("Agent", "abcdefg".into()),
                ("Output", "partial".into()),
                ("Error", "failed".into()),
            ]
        );
    }

    #[test]
    fn logs_toggle_one_run_at_a_time() {
        let mut details = Details {
            key: key(),
            tab: DetailsTab::Logs,
            expanded_run: None,
            record: None,
        };
        details.toggle_run("a");
        assert_eq!(details.expanded_run.as_deref(), Some("a"));
        details.toggle_run("b");
        assert_eq!(details.expanded_run.as_deref(), Some("b"));
        details.toggle_run("b");
        assert_eq!(details.expanded_run, None);
    }

    #[test]
    fn segments_order_and_badge_precedence() {
        let mut first =
            summary(json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo"}}));
        first.created_at = "1970-01-01T00:00:00Z".into();
        let mut second = first.clone();
        second.created_at = "1970-01-02T00:00:00Z".into();
        second.status = ScheduleStatus::Paused;
        let mut last = first.clone();
        last.status = ScheduleStatus::Completed;
        last.expires_at.0 = Some(second.created_at.clone());
        assert_eq!(status_badge(&last, 0, None), Badge::Finished);
        assert_eq!(status_badge(&last, 86_400_000, None), Badge::Expired);
        let mut schedules = Schedules::default();
        schedules.hosts.entry("primary".into()).or_default().list =
            ScheduleList::Loaded(vec![first, second, last]);
        assert_eq!(
            schedules
                .rows(0)
                .iter()
                .map(|r| r.badge)
                .collect::<Vec<_>>(),
            [Badge::Paused, Badge::Active]
        );
        schedules.segment = Segment::Ended;
        assert_eq!(schedules.rows(0).len(), 1);
        assert_eq!(schedules.rows(0)[0].badge, Badge::Finished);
    }

    #[test]
    fn open_refreshes_and_failed_pause_rolls_back_before_refetch() {
        let mut state = primary_state();
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.open_schedules();
        assert_eq!(state.page, Page::Schedules);
        assert!(matches!(
            state.schedules.hosts["primary"].list,
            ScheduleList::Loading
        ));
        let BridgeCommand::Schedule(_, list @ Request::List(_)) = rx.try_recv().unwrap() else {
            panic!()
        };
        let row = summary(json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo"}}));
        state.schedules_received("primary", list, Ok(Reply::List(vec![row])));
        state.schedules_pause(&key());
        assert_eq!(
            state.schedules.get(&key()).unwrap().status,
            ScheduleStatus::Paused
        );
        assert!(state.schedules.busy.contains(&key()));
        let BridgeCommand::Schedule(_, pause @ Request::Pause(_)) = rx.try_recv().unwrap() else {
            panic!()
        };
        state.schedules_received("primary", pause, Err("denied".into()));
        assert_eq!(
            state.schedules.get(&key()).unwrap().status,
            ScheduleStatus::Active
        );
        assert_eq!(state.schedules.error.as_deref(), Some("denied"));
        assert!(state.schedules.busy.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::Schedule(_, Request::List(_)))
        ));
    }
}
