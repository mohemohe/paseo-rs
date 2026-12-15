//! Desktop schedules page state, row derivations and daemon actions.
use crate::{
    State,
    bridge::BridgeCommand,
    composer,
    sidebar_model::iso_millis,
    state::{Page, send_host_command},
};
use paseo_protocol::{
    OptionalNullable, ScheduleCadence, ScheduleCreateRequestPayload, ScheduleCreateTarget,
    ScheduleIsolation, ScheduleNewAgentConfig, ScheduleNewAgentConfigPatch, ScheduleStatus,
    ScheduleSummary, ScheduleTarget, ScheduleUpdateRequestPayload,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    List(u64),
    Create(Box<ScheduleCreateRequestPayload>),
    Update(Box<ScheduleUpdateRequestPayload>),
    Pause(String),
    Resume(String),
    Delete(String),
    RunNow(String),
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
    Active,
    Paused,
    Finished,
    Expired,
}

pub fn status_badge(row: &ScheduleSummary, now: i64) -> Badge {
    if row
        .expires_at
        .0
        .as_deref()
        .and_then(iso_millis)
        .is_some_and(|at| at <= now)
    {
        return Badge::Expired;
    }
    match row.status {
        ScheduleStatus::Active => Badge::Active,
        ScheduleStatus::Paused => Badge::Paused,
        ScheduleStatus::Completed => Badge::Finished,
    }
}

pub fn row_title(row: &ScheduleSummary) -> &str {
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
        .unwrap_or("Untitled schedule")
}

pub fn row_target(state: &State, row: &ScheduleSummary) -> String {
    match &row.target {
        ScheduleTarget::Agent { agent_id } => state
            .workspaces
            .iter()
            .flat_map(|w| &w.agents)
            .find(|a| a.id == *agent_id && !a.title_is_placeholder)
            .map(|a| a.title.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(agent_id)
            .to_owned(),
        ScheduleTarget::NewAgent { config } => {
            let cwd = &config.cwd;
            if let Some(name) = state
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
                .filter(|name| !name.trim().is_empty())
            {
                return name.clone();
            }
            if let Some(home) = cwd
                .strip_prefix("/Users/")
                .or_else(|| cwd.strip_prefix("/home/"))
            {
                return home
                    .split_once('/')
                    .map_or_else(|| "~".to_owned(), |(_, path)| format!("~/{path}"));
            }
            cwd.clone()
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

pub fn relative_time(timestamp: &str, now: i64) -> String {
    let Some(at) = iso_millis(timestamp) else {
        return timestamp.to_owned();
    };
    let ms = at.abs_diff(now);
    let duration = match ms {
        0..1000 => return "now".to_owned(),
        86_400_000.. => format!("{}d", ms / 86_400_000),
        _ => crate::timeline::format_duration(ms as i64),
    };
    if at > now {
        format!("in {duration}")
    } else {
        format!("{duration} ago")
    }
}

#[derive(Default)]
pub struct Schedules {
    pub list: ScheduleList,
    pub segment: Segment,
    pub open_row_menu: Option<String>,
    pub pending_delete: Option<String>,
    pub busy: BTreeSet<String>,
    pub running_now: BTreeSet<String>,
    pub error: Option<String>,
    pub form: Option<ScheduleForm>,
    pub scene_now_ms: Option<i64>,
    pub name_edit: rune::TextEdit,
    pub prompt_edit: rune::TextEdit,
    pub cron_edit: rune::TextEdit,
    pub max_edit: rune::TextEdit,
    generation: u64,
    // Keep each row independent so concurrent mutations can settle in any order.
    optimistic: BTreeMap<String, (ScheduleSummary, Option<ScheduleStatus>)>,
}

impl Schedules {
    pub(crate) fn get(&self, id: &str) -> Option<&ScheduleSummary> {
        let ScheduleList::Loaded(rows) = &self.list else {
            return None;
        };
        rows.iter().find(|r| r.id == id)
    }

    pub fn rows(&self, now: i64) -> Vec<&ScheduleSummary> {
        let ScheduleList::Loaded(rows) = &self.list else {
            return vec![];
        };
        let mut visible: Vec<_> = rows
            .iter()
            .filter(|r| {
                let active = matches!(status_badge(r, now), Badge::Active | Badge::Paused);
                active == (self.segment == Segment::Active)
            })
            .collect();
        visible.sort_by_cached_key(|r| std::cmp::Reverse(iso_millis(&r.created_at)));
        visible
    }

    fn apply_optimistic(&mut self) {
        if let ScheduleList::Loaded(rows) = &mut self.list {
            rows.retain_mut(|row| match self.optimistic.get(&row.id) {
                Some((_, Some(status))) => {
                    row.status = status.clone();
                    true
                }
                Some((_, None)) => false,
                None => true,
            });
        }
    }

    fn settle(&mut self, id: &str, failed: bool) {
        self.busy.remove(id);
        if let Some((original, _)) = self.optimistic.remove(id)
            && failed
            && let ScheduleList::Loaded(rows) = &mut self.list
        {
            if let Some(row) = rows.iter_mut().find(|r| r.id == id) {
                *row = original
            } else {
                rows.push(original)
            }
        }
    }
}

impl State {
    pub(crate) fn open_schedules(&mut self) {
        self.row_menu = None;
        self.open_menu = None;
        self.page = Page::Schedules;
        self.sync_explorer_page();
        self.schedules.open_row_menu = None;
        self.schedules.pending_delete = None;
        self.schedules_form_cancel();
        self.schedules_refresh();
    }

    pub(crate) fn schedules_refresh(&mut self) {
        let schedules = &mut self.schedules;
        schedules.generation += 1;
        let generation = schedules.generation;
        // Keep visible rows (including rollback) during background refetches.
        if !matches!(schedules.list, ScheduleList::Loaded(_)) {
            schedules.list = ScheduleList::Loading;
        }
        if !send_host_command(self, BridgeCommand::Schedule(Request::List(generation))) {
            self.schedules.list = ScheduleList::Failed("Daemon disconnected".into());
        }
    }

    pub(crate) fn schedules_set_segment(&mut self, segment: Segment) {
        self.schedules.segment = segment;
        self.schedules.open_row_menu = None;
    }

    pub(crate) fn schedules_cwd_options(&self) -> Vec<&str> {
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
        self.compose
            .catalog
            .as_ref()
            .filter(|c| c.provider == composer::PROVIDER_CLAUDE)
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
        self.schedules.form = Some(form);
        composer::ensure_catalog(self);
    }

    pub(crate) fn schedules_open_create(&mut self) {
        let cwd = self
            .selected_workspace()
            .map(|w| w.path.as_str())
            .or_else(|| self.schedules_cwd_options().first().copied())
            .unwrap_or_default()
            .to_owned();
        self.schedules_show_form(ScheduleForm {
            cwd,
            ..Default::default()
        });
    }
    pub(crate) fn schedules_open_edit(&mut self, id: &str) {
        if let Some(row) = self.schedules.get(id) {
            self.schedules_show_form(ScheduleForm::edit(row));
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
        match form.request() {
            Ok(request) => {
                if request
                    .id()
                    .is_some_and(|id| self.schedules.busy.contains(id))
                {
                    return;
                }
                form.submitting = true;
                form.error = None;
                form.open_menu = None;
                self.schedules_mutate(request);
            }
            Err(message) => form.error = Some(message),
        }
    }

    pub(crate) fn schedules_pause(&mut self, id: &str) {
        self.schedules_mutate(Request::Pause(id.into()))
    }
    pub(crate) fn schedules_resume(&mut self, id: &str) {
        self.schedules_mutate(Request::Resume(id.into()))
    }
    pub(crate) fn schedules_run_now(&mut self, id: &str) {
        self.schedules_mutate(Request::RunNow(id.into()))
    }
    pub(crate) fn schedules_request_delete(&mut self, id: &str) {
        self.schedules.open_row_menu = None;
        self.schedules.pending_delete = Some(id.into());
    }
    pub(crate) fn schedules_cancel_delete(&mut self) {
        self.schedules.pending_delete = None
    }
    pub(crate) fn schedules_confirm_delete(&mut self) {
        if let Some(id) = self.schedules.pending_delete.take() {
            self.schedules_mutate(Request::Delete(id))
        }
    }

    fn schedules_mutate(&mut self, request: Request) {
        let schedules = &mut self.schedules;
        if let Some(id) = request.id() {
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
                && let Some(row) = schedules.get(id).cloned()
            {
                schedules.optimistic.insert(id.to_owned(), (row, status));
                schedules.apply_optimistic();
            }
        }
        schedules.open_row_menu = None;
        schedules.error = None;
        if !send_host_command(self, BridgeCommand::Schedule(request.clone())) {
            self.schedules_received(request, Err("Daemon disconnected".into()));
        }
    }

    pub(crate) fn schedules_received(
        &mut self,
        request: Request,
        result: Result<Vec<ScheduleSummary>, String>,
    ) {
        let schedules = &mut self.schedules;
        if let Request::List(generation) = request {
            if generation == schedules.generation {
                schedules.list = match result {
                    Ok(rows) => ScheduleList::Loaded(rows),
                    Err(message) => ScheduleList::Failed(message),
                };
                schedules.apply_optimistic();
            }
            return;
        }
        if let Request::RunNow(id) = &request {
            schedules.running_now.remove(id);
        } else if let Some(id) = request.id() {
            schedules.settle(id, result.is_err())
        }
        if matches!(request, Request::Create(_) | Request::Update(_)) {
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
        self.schedules_refresh();
    }

    pub(crate) fn schedules_disconnected(&mut self, reason: &str) {
        let schedules = &mut self.schedules;
        schedules.generation += 1;
        schedules.running_now.clear();
        while let Some(id) = schedules.busy.pop_first() {
            schedules.settle(&id, true)
        }
        if let Some(form) = &mut schedules.form
            && form.submitting
        {
            form.submitting = false;
            form.error = Some(reason.to_owned());
        }
        if self.page == Page::Schedules || matches!(schedules.list, ScheduleList::Loading) {
            schedules.list = ScheduleList::Failed(reason.to_owned());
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

    pub fn create(state: &mut State, prompt: String, cwd: String, expression: String) {
        state.schedules_open_create();
        state.schedules_set_prompt(prompt);
        state.schedules_set_cwd(cwd);
        state.schedules_set_cron_expression(expression);
        state.schedules_form_submit();
    }

    pub fn pause(state: &mut State, id: &str) {
        state.schedules_pause(id);
    }

    pub fn resume(state: &mut State, id: &str) {
        state.schedules_resume(id);
    }

    pub fn delete(state: &mut State, id: &str) {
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
    original_model: Option<String>,
    timezone: Option<String>,
}

impl Default for ScheduleForm {
    fn default() -> Self {
        let preset = CadencePreset::EveryHour;
        Self {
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

    pub(crate) fn request(&self) -> Result<Request, String> {
        let expression = self.cron_expression.trim();
        let changed = matches!(self.mode, FormMode::Create) || self.cadence_touched;
        if changed {
            validate_cron(expression)?;
        }
        let cadence = || ScheduleCadence::Cron {
            expression: expression.into(),
            timezone: self.timezone.clone().or_else(device_timezone),
        };
        if let FormMode::Edit(id) = &self.mode
            && self.existing_agent
        {
            if !changed {
                return Err("Choose a new cadence".into());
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
            return Err("Enter a prompt".into());
        }
        if cwd.is_empty() {
            return Err("Choose a project".into());
        }
        let max_runs = match self.max_runs.trim() {
            "" => None,
            s => Some(
                s.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0 && s.bytes().all(|c| c.is_ascii_digit()))
                    .ok_or("Max runs must be a positive integer")?,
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
                    provider: composer::PROVIDER_CLAUDE.into(),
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
                    provider: None,
                    cwd: Some(cwd.into()),
                    thinking_option_id: if model == self.original_model {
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

pub fn validate_cron(expression: &str) -> Result<(), String> {
    let bounds = [
        ("minute", 0, 59),
        ("hour", 0, 23),
        ("day-of-month", 1, 31),
        ("month", 1, 12),
        ("day-of-week", 0, 6),
    ];
    let fields: Vec<_> = expression.split_whitespace().collect();
    if fields.len() != bounds.len() {
        return Err("Cron expressions must have 5 fields".into());
    }
    for (field, (name, min, max)) in fields.into_iter().zip(bounds) {
        let number = |s: &str| {
            s.parse::<u8>()
                .ok()
                .filter(|v| s.bytes().all(|c| c.is_ascii_digit()) && (min..=max).contains(v))
        };
        for part in field.split(',') {
            if part.is_empty() {
                return Err(format!("Invalid cron {name} field"));
            }
            let base = if let Some((base, step)) = part.split_once('/') {
                if !step
                    .parse::<usize>()
                    .is_ok_and(|n| n > 0 && n.to_string() == step)
                {
                    return Err(format!("Invalid cron {name} step"));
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
                    return Err(format!("Invalid cron {name} range"));
                }
            } else if number(base).is_none() {
                return Err(format!("Invalid cron {name} value"));
            } else if part.contains('/') {
                return Err(format!(
                    "Invalid cron {name} step: use * or a range before /"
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
            assert!(form.request().is_ok());
            if let Some(expression) = preset.expression() {
                assert_eq!(CadencePreset::from_expression(expression), preset);
            }
        }
        form.set_expression("*/5,59 00-23/2 1,31 1-12 0,6".into());
        assert_eq!(form.cadence_preset, CadencePreset::Custom);
        assert!(form.request().is_ok());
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
            assert!(form.request().is_err(), "{expr}");
        }
    }

    #[test]
    fn validates_required_fields_and_limits() {
        let mut form = valid_form();
        for limit in ["0", "-2", "1.5", "2x", "18446744073709551616"] {
            form.max_runs = limit.into();
            assert!(form.request().is_err(), "{limit}");
        }
        form.max_runs.clear();
        form.prompt = "  ".into();
        assert!(form.request().is_err());
        form.prompt = "Run".into();
        form.cwd.clear();
        assert!(form.request().is_err());
    }

    #[test]
    fn create_sets_claude_defaults_and_optional_title() {
        let mut form = valid_form();
        let Request::Create(defaults) = form.request().unwrap() else {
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
        let Request::Create(create) = form.request().unwrap() else {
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
        let Request::Update(update) = form.request().unwrap() else {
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
        let mut s = State::default();
        let (tx, rx) = std::sync::mpsc::channel();
        s.bridge_commands = Some(tx);
        s.schedules_run_now("s1");
        s.schedules_run_now("s1");
        assert!(s.schedules.busy.is_empty());
        assert!(s.schedules.running_now.contains("s1"));
        s.schedules_pause("s1");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::Schedule(Request::RunNow(_)))
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::Schedule(Request::Pause(_)))
        ));
        s.schedules_received(Request::RunNow("s1".into()), Ok(vec![]));
        assert!(s.schedules.running_now.is_empty());
        assert!(s.schedules.busy.contains("s1"));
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
        let Request::Update(update) = form.request().unwrap() else {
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
        let Request::Update(update) = form.request().unwrap() else {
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
        let state = State::default();
        let mut row = summary(
            json!({"type":"new-agent","config":{"provider":"claude","cwd":"/home/alice/repo","title":" Project "}}),
        );
        assert_eq!(row_title(&row), "Daily");
        row.name.0 = None;
        assert_eq!(row_title(&row), "Project");
        assert_eq!(row_target(&state, &row), "~/repo");
        row.target = ScheduleTarget::Agent {
            agent_id: "unknown".into(),
        };
        assert_eq!(row_target(&state, &row), "unknown");
        row.prompt = " \n Run tests \n More".into();
        assert_eq!(row_title(&row), "Run tests");
        row.prompt.clear();
        assert_eq!(row_title(&row), "Untitled schedule");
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
        assert_eq!(relative_time("1970-01-01T00:01:00Z", 0), "in 1m");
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
        assert_eq!(status_badge(&last, 0), Badge::Finished);
        assert_eq!(status_badge(&last, 86_400_000), Badge::Expired);
        let mut schedules = Schedules {
            list: ScheduleList::Loaded(vec![first, second, last]),
            ..Default::default()
        };
        assert_eq!(
            schedules
                .rows(0)
                .iter()
                .map(|r| status_badge(r, 0))
                .collect::<Vec<_>>(),
            [Badge::Paused, Badge::Active]
        );
        schedules.segment = Segment::Ended;
        assert_eq!(schedules.rows(0).len(), 1);
        assert_eq!(status_badge(schedules.rows(0)[0], 0), Badge::Finished);
    }

    #[test]
    fn open_refreshes_and_failed_pause_rolls_back_before_refetch() {
        let mut state = State::default();
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.open_schedules();
        assert_eq!(state.page, Page::Schedules);
        assert!(matches!(state.schedules.list, ScheduleList::Loading));
        let BridgeCommand::Schedule(list @ Request::List(_)) = rx.try_recv().unwrap() else {
            panic!()
        };
        let row = summary(json!({"type":"new-agent","config":{"provider":"claude","cwd":"/repo"}}));
        state.schedules_received(list, Ok(vec![row]));
        state.schedules_pause("s1");
        assert_eq!(
            state.schedules.get("s1").unwrap().status,
            ScheduleStatus::Paused
        );
        assert!(state.schedules.busy.contains("s1"));
        let BridgeCommand::Schedule(pause @ Request::Pause(_)) = rx.try_recv().unwrap() else {
            panic!()
        };
        state.schedules_received(pause, Err("denied".into()));
        assert_eq!(
            state.schedules.get("s1").unwrap().status,
            ScheduleStatus::Active
        );
        assert_eq!(state.schedules.error.as_deref(), Some("denied"));
        assert!(state.schedules.busy.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::Schedule(Request::List(_)))
        ));
    }
}
