//! Pure sidebar derivations ported from upstream Paseo v0.20.3's sidebar view model: the
//! effective workspace status (`workspace-status/index.ts` + `agent-state-bucket.ts`), pinned and
//! project grouping and ordering (`use-sidebar-pins.ts`, `workspace-structure.ts`, the default
//! `created` sort), group visibility (`sidebar-group-visibility.ts`), the project avatar
//! (`identity-colors.ts`), PR and check hints (`pr-hint.ts`, `check-summary.ts`), the diff count
//! format (`diff-stat.tsx`) and the footer's pinned usage values (`usage/pinned.ts`, `tone.ts`).
//!
//! Nothing here touches the daemon or Rune; the view and the bridge projection call it.

use std::cmp::Ordering;

use crate::i18n::{Lang, tr, trf};
use crate::preferences::{UsageDisplay, UsagePin, UsagePrefs};
use crate::state::{AgentSession, AgentStatus, Workspace};

/// Rows a project group shows before "さらに表示" (upstream `selectSidebarGroupVisibility`).
pub const WORKSPACE_GROUP_LIMIT: usize = 7;
/// Rows the pinned group shows before "さらに表示".
pub const PINNED_GROUP_LIMIT: usize = 20;

/// Upstream `WorkspaceStateBucket`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusBucket {
    NeedsInput,
    Failed,
    Running,
    /// No turn is running, but work the agents started still is.
    Waiting,
    Attention,
    #[default]
    Done,
}

impl StatusBucket {
    /// The spelling a workspace descriptor's `status` uses.
    pub fn wire(self) -> &'static str {
        match self {
            Self::NeedsInput => "needs_input",
            Self::Failed => "failed",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Attention => "attention",
            Self::Done => "done",
        }
    }

    /// Upstream `WORKSPACE_STATE_BUCKET_PRIORITY` (lower is more urgent).
    pub fn priority(self) -> u8 {
        match self {
            Self::NeedsInput => 0,
            Self::Failed => 1,
            Self::Running => 2,
            Self::Waiting => 3,
            Self::Attention => 4,
            Self::Done => 5,
        }
    }

    /// The bucket a workspace descriptor's `status` names; unknown spellings read as done.
    pub fn from_wire(status: &str) -> Self {
        match status {
            "needs_input" => Self::NeedsInput,
            "failed" => Self::Failed,
            "running" => Self::Running,
            "waiting" => Self::Waiting,
            "attention" => Self::Attention,
            _ => Self::Done,
        }
    }

    /// The accessible name of the row's status glyph.
    pub fn label(self, lang: Lang) -> &'static str {
        // These status labels differ from the onboarding action and plugin states.
        let label = match self {
            Self::NeedsInput => "入力待ち",
            Self::Failed => "失敗 (状態)",
            Self::Running => "実行中 (状態)",
            Self::Waiting => "待機中",
            Self::Attention => "レビュー待ち",
            Self::Done => "完了 (状態)",
        };
        let translated = tr(lang, label);
        translated.strip_suffix(" (状態)").unwrap_or(translated)
    }
}

/// `+N -M` of a workspace's uncommitted and branch changes (`diffStat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub additions: u64,
    pub deletions: u64,
}

/// The pull request state the sidebar shows (upstream `PrHint.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

impl PrState {
    /// What the meta row appends after the number: nothing for an open PR (upstream
    /// `formatPrBadgeText`).
    pub fn badge_suffix(self, lang: Lang) -> &'static str {
        match self {
            Self::Open => "",
            Self::Merged => tr(lang, " マージ済み"),
            Self::Closed => tr(lang, " クローズ済み"),
        }
    }

    /// Upstream `workspace.git.pr.states`.
    pub fn label(self, draft: bool, lang: Lang) -> &'static str {
        match self {
            Self::Open if draft => tr(lang, "ドラフト"),
            Self::Open => tr(lang, "オープン"),
            Self::Merged => tr(lang, "マージ済み"),
            Self::Closed => tr(lang, "クローズ済み"),
        }
    }
}

/// The CI summary of a pull request (upstream `CheckSummaryState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckSummary {
    Passed,
    Failed,
    Running,
}

impl CheckSummary {
    pub fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Passed => tr(lang, "成功"),
            Self::Failed => tr(lang, "失敗"),
            Self::Running => tr(lang, "実行中"),
        }
    }

    pub fn a11y_label(self, lang: Lang) -> &'static str {
        match self {
            Self::Passed => tr(lang, "チェック成功"),
            Self::Failed => tr(lang, "チェック失敗"),
            Self::Running => tr(lang, "チェック実行中"),
        }
    }
}

/// One check of a pull request, reduced to what the summary reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Success,
    Failure,
    Pending,
    Skipped,
    Cancelled,
}

/// The aggregate `checksStatus` of a pull request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksStatus {
    None,
    Pending,
    Success,
    Failure,
}

/// Upstream `summarizeChecks`: any failure fails, every settled check passes, otherwise running;
/// without individual checks the aggregate status decides, and `none` shows nothing.
pub fn check_summary(
    checks: &[CheckStatus],
    checks_status: Option<ChecksStatus>,
) -> Option<CheckSummary> {
    if !checks.is_empty() {
        if checks.contains(&CheckStatus::Failure) {
            return Some(CheckSummary::Failed);
        }
        if checks.iter().all(|check| *check != CheckStatus::Pending) {
            return Some(CheckSummary::Passed);
        }
        return Some(CheckSummary::Running);
    }
    match checks_status? {
        ChecksStatus::Success => Some(CheckSummary::Passed),
        ChecksStatus::Failure => Some(CheckSummary::Failed),
        ChecksStatus::Pending => Some(CheckSummary::Running),
        ChecksStatus::None => None,
    }
}

/// Upstream `toFilledQuarters`: the settled share of the checks, rounded down to a quarter so the
/// pie never claims a check finished that has not.
pub fn check_quarters(checks: &[CheckStatus]) -> u8 {
    let settled = checks
        .iter()
        .filter(|check| **check != CheckStatus::Pending)
        .count();
    (settled * 4)
        .checked_div(checks.len())
        .map_or(0, |quarters| quarters as u8)
}

/// What the pull request tab shows beyond the sidebar row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullRequestDetails {
    pub title: String,
    pub base: String,
    pub head: String,
    /// The owner and name of the repository it is in.
    pub repo: Option<(String, String)>,
    pub review: Option<PrReview>,
    pub checks: Vec<PrCheck>,
    /// The approvals given and required, when a GitLab project asks for any.
    pub approvals: Option<(u64, u64)>,
    /// GitLab's pipeline, shown in place of the checks.
    pub pipeline: Option<PrPipeline>,
}

/// Upstream `GitlabPipelineSummary`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrPipeline {
    pub id: u64,
    /// GitLab's own word for how it goes.
    pub status: String,
    pub url: Option<String>,
}

impl PrPipeline {
    /// Upstream `GITLAB_ACTIVE_PIPELINE_STATUSES`.
    pub fn active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "created"
                | "waiting_for_resource"
                | "preparing"
                | "pending"
                | "running"
                | "canceling"
                | "scheduled"
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrReview {
    Approved,
    ChangesRequested,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrCheck {
    pub name: String,
    pub workflow: Option<String>,
    pub duration: Option<String>,
    pub url: Option<String>,
    pub kind: CheckKind,
    pub failed: bool,
    pub check_run_id: Option<u64>,
    pub workflow_run_id: Option<u64>,
}

/// Upstream `CheckPresentation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckKind {
    ActionRequired,
    Warning,
    Failure,
    Pending,
    Manual,
    Success,
    Ignored,
}

impl CheckKind {
    /// Upstream `classifyGitlabPipelineJob`.
    pub fn of_job(status: &str, allow_failure: bool) -> Self {
        match status {
            "manual" if allow_failure => Self::Manual,
            "manual" => Self::ActionRequired,
            "failed" if allow_failure => Self::Warning,
            "failed" => Self::Failure,
            "success" | "passed" => Self::Success,
            "canceled" | "cancelled" | "skipped" => Self::Ignored,
            _ => Self::Pending,
        }
    }

    /// What the user can act on, then what they wait for, then what needs no attention.
    pub const ORDER: [Self; 7] = [
        Self::ActionRequired,
        Self::Warning,
        Self::Failure,
        Self::Pending,
        Self::Manual,
        Self::Success,
        Self::Ignored,
    ];

    /// Upstream `classifyCheck`.
    pub fn new(status: CheckStatus, traits: &[String]) -> Self {
        let has = |name: &str| traits.iter().any(|known| known == name);
        match status {
            _ if has("action_required") => Self::ActionRequired,
            _ if has("warning") => Self::Warning,
            _ if has("manual") => Self::Manual,
            CheckStatus::Success => Self::Success,
            CheckStatus::Failure => Self::Failure,
            CheckStatus::Skipped | CheckStatus::Cancelled => Self::Ignored,
            CheckStatus::Pending => Self::Pending,
        }
    }
}

/// A workspace's pull request as the sidebar row shows it (upstream `PrHint`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestHint {
    pub number: Option<u64>,
    pub url: String,
    pub state: PrState,
    pub draft: bool,
    pub checks: Option<CheckSummary>,
    /// How many quarters of a running check pie are filled.
    pub checks_quarters: u8,
    pub details: PullRequestDetails,
}

/// The PR number in a forge URL (`/pull/N`, `/pulls/N`, `/merge_requests/N`).
pub fn pr_number_from_url(url: &str) -> Option<u64> {
    let mut segments = url.split(['/', '?', '#']);
    while let Some(segment) = segments.next() {
        if matches!(segment, "pull" | "pulls" | "merge_requests") {
            let number = segments.next()?;
            if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
                return number.parse().ok();
            }
        }
    }
    None
}

/// Upstream `deriveAgentStateBucket` for one agent.
pub fn agent_bucket(agent: &AgentSession) -> StatusBucket {
    let reason = agent.attention_reason.as_deref();
    if !agent.pending_permissions.is_empty()
        || agent.status == AgentStatus::WaitingForPermission
        || reason == Some("permission")
    {
        return StatusBucket::NeedsInput;
    }
    if agent.requires_attention && reason == Some("error") {
        return StatusBucket::Failed;
    }
    // Upstream `workspaceAgentStatus`: running only while a turn is open.
    if agent.turn_open {
        return StatusBucket::Running;
    }
    if agent.waiting_on > 0 {
        return StatusBucket::Waiting;
    }
    if agent.requires_attention {
        return StatusBucket::Attention;
    }
    StatusBucket::Done
}

/// Upstream `deriveEffectiveWorkspaceStatus`: the daemon's status unless it is done, otherwise the
/// bucket of the workspace's leading foreground root agent.
pub fn effective_status(workspace: &Workspace) -> StatusBucket {
    if workspace.server_status != StatusBucket::Done {
        return workspace.server_status;
    }
    leading_root(workspace).map_or(StatusBucket::Done, agent_bucket)
}

/// How an agent ranks among its workspace's roots (upstream `outranks`): the most urgent bucket
/// first, then the latest to enter it.
pub(crate) fn root_rank(agent: &AgentSession) -> (std::cmp::Reverse<u8>, i64) {
    let urgency = std::cmp::Reverse(agent_bucket(agent).priority());
    (urgency, iso_millis(&agent.activity_at).unwrap_or(i64::MIN))
}

/// The root agent whose state the workspace shows (upstream `buildWorkspaceAgentActivityIndex`).
pub(crate) fn leading_root(workspace: &Workspace) -> Option<&AgentSession> {
    let roots = workspace.agents.iter();
    let roots = roots.filter(|agent| !agent.background && !agent.subagent);
    // `max_by_key` keeps the last of equals; upstream keeps the first.
    roots.rev().max_by_key(|agent| root_rank(agent))
}

/// A project known to the daemon, with or without workspaces (`emptyProjects`, `project.list`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub root_path: String,
    /// Upstream's project view key (`projectKey` when it is unique on the host, else
    /// `["<serverId>","<projectId>"]`), which seeds the avatar colour. Empty when unknown.
    pub view_key: String,
    /// The daemon listed the project as a plain directory, which has no worktrees.
    pub non_git: bool,
}

/// One project block of the sidebar.
#[derive(Debug, PartialEq)]
pub struct ProjectGroup<'a> {
    /// The host the project's rows belong to.
    pub server_id: String,
    /// The project's id, which keys the block and its rows.
    pub key: String,
    /// What the avatar colour hashes: the project's view key once `project.list` named it,
    /// else its id.
    pub avatar_key: String,
    pub name: String,
    pub root_path: String,
    pub workspaces: Vec<&'a Workspace>,
}

impl ProjectGroup<'_> {
    pub fn project(&self) -> ProjectInfo {
        ProjectInfo {
            id: self.key.clone(),
            name: self.name.clone(),
            root_path: self.root_path.clone(),
            view_key: self.avatar_key.clone(),
            non_git: false,
        }
    }
}

/// The avatar colour key of the project `key` (a workspace's [`project_key`]).
pub fn project_avatar_key(key: &str, projects: &[ProjectInfo]) -> String {
    projects
        .iter()
        .find(|project| project.id == key && !project.view_key.is_empty())
        .map_or_else(|| key.to_owned(), |project| project.view_key.clone())
}

/// Upstream `buildWorkspaceStructureProjects`' view keys for one host's projects: a project
/// whose `projectKey` no other project shares uses it, the rest their placement key
/// (`JSON.stringify([serverId, projectId])`).
pub fn project_view_keys<'a>(
    server_id: &str,
    projects: impl Iterator<Item = (&'a str, Option<&'a str>)> + Clone,
) -> Vec<String> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (_, key) in projects.clone() {
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            *counts.entry(key).or_default() += 1;
        }
    }
    projects
        .map(
            |(project_id, key)| match key.filter(|key| counts.get(key) == Some(&1)) {
                Some(key) => key.to_owned(),
                None => serde_json::to_string(&[server_id, project_id]).unwrap_or_default(),
            },
        )
        .collect()
}

/// The sidebar's rows: the pinned section and the project blocks below "Workspaces".
#[derive(Debug, PartialEq)]
pub struct SidebarGroups<'a> {
    pub pinned: Vec<&'a Workspace>,
    pub unowned: Vec<&'a Workspace>,
    pub projects: Vec<ProjectGroup<'a>>,
}

/// The project a workspace belongs to, by view key.
pub fn project_key(workspace: &Workspace) -> String {
    [
        &workspace.project_id,
        &workspace.project_root_path,
        &workspace.project_name,
    ]
    .into_iter()
    .find(|value| !value.is_empty())
    .cloned()
    .unwrap_or_else(|| workspace.id.clone())
}

/// The name a project block shows: its display name, else the last segment of its path.
pub fn project_display_name(name: &str, root_path: &str) -> String {
    if !name.trim().is_empty() {
        return name.to_owned();
    }
    last_path_segment(root_path).to_owned()
}

fn last_path_segment(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

/// The host a workspace row belongs to, falling back to its group's host when unset.
pub fn workspace_host<'a>(workspace: &'a Workspace, fallback: &'a str) -> &'a str {
    if workspace.server_id.is_empty() {
        fallback
    } else {
        workspace.server_id.as_str()
    }
}

/// Groups the visible workspaces the way upstream's default sidebar does: background
/// workspaces are hidden, pinned workspaces move to the pinned section (most recently pinned
/// first) while their project stays, projects sort by name, and each project's workspaces sort
/// by `createdAt`, newest first. Known projects without workspaces still get a block.
pub fn sidebar_groups<'a>(
    workspaces: &'a [Workspace],
    projects: &[ProjectInfo],
) -> SidebarGroups<'a> {
    groups_with_background(workspaces, projects, false)
}

pub(crate) fn groups_with_background<'a>(
    workspaces: &'a [Workspace],
    projects: &[ProjectInfo],
    show_background: bool,
) -> SidebarGroups<'a> {
    build_groups(workspaces, projects, show_background, true, "")
}

pub(crate) fn groups_with_background_for_host<'a>(
    workspaces: &'a [Workspace],
    projects: &[ProjectInfo],
    show_background: bool,
    server_id: &str,
) -> SidebarGroups<'a> {
    build_groups(workspaces, projects, show_background, true, server_id)
}

pub(crate) fn discovery_groups<'a>(
    workspaces: &'a [Workspace],
    projects: &[ProjectInfo],
) -> SidebarGroups<'a> {
    build_groups(workspaces, projects, true, false, "")
}

fn build_groups<'a>(
    workspaces: &'a [Workspace],
    projects: &[ProjectInfo],
    show_background: bool,
    extract_pins: bool,
    server_id: &str,
) -> SidebarGroups<'a> {
    let mut pinned = Vec::new();
    let mut unowned = Vec::new();
    let mut groups: Vec<ProjectGroup<'a>> = Vec::new();
    for workspace in workspaces
        .iter()
        .filter(|workspace| show_background || !workspace.background)
    {
        if workspace.project_id.is_empty() {
            if extract_pins && workspace.pinned_at.is_some() {
                pinned.push(workspace);
            } else {
                unowned.push(workspace);
            }
            continue;
        }
        let key = project_key(workspace);
        let index = match groups.iter().position(|group| group.key == key) {
            Some(index) => index,
            None => {
                groups.push(ProjectGroup {
                    server_id: if server_id.is_empty() {
                        workspace.server_id.clone()
                    } else {
                        server_id.to_owned()
                    },
                    avatar_key: project_avatar_key(&key, projects),
                    key,
                    name: project_display_name(
                        &workspace.project_name,
                        &workspace.project_root_path,
                    ),
                    root_path: workspace.project_root_path.clone(),
                    workspaces: Vec::new(),
                });
                groups.len() - 1
            }
        };
        if extract_pins && workspace.pinned_at.is_some() {
            pinned.push(workspace);
        } else {
            groups[index].workspaces.push(workspace);
        }
    }
    for project in projects {
        let key = if project.id.is_empty() {
            project.root_path.clone()
        } else {
            project.id.clone()
        };
        if key.is_empty() || groups.iter().any(|group| group.key == key) {
            continue;
        }
        groups.push(ProjectGroup {
            server_id: server_id.to_owned(),
            avatar_key: if project.view_key.is_empty() {
                key.clone()
            } else {
                project.view_key.clone()
            },
            key,
            name: project_display_name(&project.name, &project.root_path),
            root_path: project.root_path.clone(),
            workspaces: Vec::new(),
        });
    }
    pinned.sort_by(|left, right| {
        let left_at = left.pinned_at.as_deref().and_then(iso_millis);
        let right_at = right.pinned_at.as_deref().and_then(iso_millis);
        right_at.cmp(&left_at).then_with(|| left.id.cmp(&right.id))
    });
    for group in &mut groups {
        group
            .workspaces
            .sort_by(|left, right| compare_created_desc(left, right));
    }
    groups.sort_by(|left, right| {
        compare_names(&left.name, &right.name).then_with(|| left.key.cmp(&right.key))
    });
    unowned.sort_by(|a, b| compare_created_desc(a, b));
    SidebarGroups {
        pinned,
        unowned,
        projects: groups,
    }
}

pub(crate) fn compare_created_desc(left: &Workspace, right: &Workspace) -> Ordering {
    let left_at = left.created_at.as_deref().and_then(iso_millis);
    let right_at = right.created_at.as_deref().and_then(iso_millis);
    right_at.cmp(&left_at).then_with(|| left.id.cmp(&right.id))
}

/// Upstream `compareNames`: an `Intl.Collator` with `sensitivity: "base"` and `numeric: true`,
/// approximated as case-insensitive with digit runs compared by value.
pub fn compare_names(left: &str, right: &str) -> Ordering {
    let mut left = left.chars().peekable();
    let mut right = right.chars().peekable();
    loop {
        match (left.peek().copied(), right.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(l), Some(r)) if l.is_ascii_digit() && r.is_ascii_digit() => {
                let left_digits = take_digits(&mut left);
                let right_digits = take_digits(&mut right);
                let left_value = left_digits.trim_start_matches('0');
                let right_value = right_digits.trim_start_matches('0');
                let order = left_value
                    .len()
                    .cmp(&right_value.len())
                    .then_with(|| left_value.cmp(right_value));
                if order != Ordering::Equal {
                    return order;
                }
            }
            (Some(l), Some(r)) => {
                let order = l.to_lowercase().cmp(r.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                left.next();
                right.next();
            }
        }
    }
}

fn take_digits(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut digits = String::new();
    while let Some(ch) = chars.peek().copied().filter(char::is_ascii_digit) {
        digits.push(ch);
        chars.next();
    }
    digits
}

/// Which rows of a group are shown (upstream `selectSidebarGroupVisibility`).
#[derive(Debug, PartialEq)]
pub struct GroupVisibility<'a> {
    /// The selected workspace when the collapsed limit would hide it; shown first.
    pub leading: Option<&'a Workspace>,
    pub visible: Vec<&'a Workspace>,
    /// Whether "さらに表示" / "表示を減らす" is offered.
    pub can_toggle: bool,
}

/// Rows past `limit` are hidden unless the group is expanded; in a project group a row whose
/// status is not done always stays, and the selected row is hoisted when it would be hidden.
pub fn group_visibility<'a>(
    rows: &[&'a Workspace],
    pinned: bool,
    expanded: bool,
    selected: &str,
) -> GroupVisibility<'a> {
    let limit = if pinned {
        PINNED_GROUP_LIMIT
    } else {
        WORKSPACE_GROUP_LIMIT
    };
    let mut baseline = Vec::new();
    let mut leading = None;
    let mut can_toggle = false;
    for (index, row) in rows.iter().enumerate() {
        let in_baseline = index < limit || (!pinned && effective_status(row) != StatusBucket::Done);
        if in_baseline {
            baseline.push(*row);
        } else if leading.is_none() && !selected.is_empty() && row.id == selected {
            leading = Some(*row);
        } else {
            can_toggle = true;
        }
    }
    if expanded || !can_toggle {
        return GroupVisibility {
            leading: None,
            visible: rows.to_vec(),
            can_toggle,
        };
    }
    GroupVisibility {
        leading,
        visible: baseline,
        can_toggle,
    }
}

/// Upstream `IDENTITY_COLORS`, in its load-bearing order.
pub const IDENTITY_COLORS: [u32; 10] = [
    0x7a6aa8, 0x3d7ea6, 0x388068, 0xa4673a, 0xb05c80, 0x6a70b8, 0x368080, 0xb06260, 0x8f7838,
    0x5179b0,
];

/// Upstream `hashIdentityKey` modulo the ten identity colors.
pub fn identity_color_index(key: &str) -> usize {
    let mut hash: u32 = 0;
    let mut units = [0_u16; 2];
    for ch in key.chars() {
        let code = u32::from(ch.encode_utf16(&mut units)[0]);
        hash = hash.wrapping_mul(31).wrapping_add(code);
    }
    hash as usize % IDENTITY_COLORS.len()
}

/// The project avatar's letter: the first character, upper-cased, of the name's last segment.
pub fn project_initial(name: &str) -> String {
    last_path_segment(name)
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().collect())
        .unwrap_or_default()
}

/// Upstream's diff count: `Intl.NumberFormat("en-US", { notation: "compact",
/// maximumFractionDigits: 1 })`, lower-cased ("950", "1.2k", "3m").
pub fn compact_count(value: u64) -> String {
    const UNITS: [(f64, &str); 4] = [(1e12, "t"), (1e9, "b"), (1e6, "m"), (1e3, "k")];
    let value_f = value as f64;
    for (scale, suffix) in UNITS {
        if value_f >= scale {
            let scaled = (value_f / scale * 10.0).round() / 10.0;
            let text = if scaled.fract() == 0.0 {
                format!("{scaled:.0}")
            } else {
                format!("{scaled:.1}")
            };
            return format!("{text}{suffix}");
        }
    }
    value.to_string()
}

/// Upstream compact age. The absolute date uses English month names in every locale.
pub(crate) fn compact_age(at: &str, now_ms: i64) -> Option<String> {
    compact_age_local(at, now_ms, rune::LocalTime::at)
}

fn compact_age_local(
    at: &str,
    now_ms: i64,
    local: impl Fn(i64) -> rune::LocalTime,
) -> Option<String> {
    let ms = iso_millis(at)?;
    let minutes = now_ms.saturating_sub(ms) / 60_000;
    Some(match minutes {
        ..=0 => "now".to_owned(),
        1..=59 => format!("{minutes}m"),
        60..=1439 => format!("{}h", minutes / 60),
        1440..=10079 => format!("{}d", minutes / 1440),
        _ => {
            let date = local(ms);
            let months = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            format!("{} {}", months[date.month as usize - 1], date.day)
        }
    })
}

#[test]
fn compact_age_boundaries() {
    let at = "2026-01-05T00:00:00Z";
    let start = iso_millis(at).unwrap();
    for (delta, label) in [
        (-1, "now"),
        (59_999, "now"),
        (60_000, "1m"),
        (3_599_999, "59m"),
        (3_600_000, "1h"),
        (86_400_000, "1d"),
        (604_799_999, "6d"),
        (604_800_000, "Jan 5"),
    ] {
        let age = compact_age_local(at, start + delta, |ms| rune::LocalTime::at_offset(ms, 0));
        assert_eq!(age.as_deref(), Some(label));
    }
    assert_eq!(compact_age("bad", start), None);
}

#[test]
fn compact_age_local_day_rollover() {
    let at = "2025-12-31T15:00:00Z";
    let start = iso_millis(at).unwrap();
    let local = |ms| rune::LocalTime::at_offset(ms, 9 * 3600);
    assert_eq!(
        compact_age_local(at, start + 604_799_999, local).as_deref(),
        Some("6d")
    );
    assert_eq!(
        compact_age_local(at, start + 604_800_000, local).as_deref(),
        Some("Jan 1")
    );
}

/// Milliseconds since the Unix epoch of an ISO-8601 UTC/offset timestamp such as
/// `2026-12-12T05:07:57.123Z`; `None` when it does not parse.
pub fn iso_millis(value: &str) -> Option<i64> {
    let value = value.trim();
    let (date, time) = value.split_once(['T', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_minutes) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else if let Some(index) = time.rfind(['+', '-']) {
        let (clock, offset) = time.split_at(index);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let digits = offset[1..].replace(':', "");
        if digits.len() != 4 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let hours: i64 = digits[..2].parse().ok()?;
        let minutes: i64 = digits[2..].parse().ok()?;
        (clock, sign * (hours * 60 + minutes))
    } else {
        (time, 0)
    };
    let mut clock_parts = clock.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let (second, millis) = match clock_parts.next() {
        Some(seconds) => match seconds.split_once('.') {
            Some((whole, fraction)) => {
                let mut fraction = fraction.chars().take(3).collect::<String>();
                while fraction.len() < 3 {
                    fraction.push('0');
                }
                (whole.parse::<i64>().ok()?, fraction.parse::<i64>().ok()?)
            }
            None => (seconds.parse::<i64>().ok()?, 0),
        },
        None => (0, 0),
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1_000 + millis)
}

/// How a usage value is tinted (upstream `UsageTone`; `ok` reads as default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsageTone {
    #[default]
    Default,
    Warning,
    Danger,
}

/// Which glyph stands for a usage source in the footer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UsageGlyph {
    /// A bundled provider/source SVG, keyed by its source ID.
    Provider(String),
    /// Upstream's fallback `Gauge`.
    #[default]
    Generic,
}

/// One limit window of a usage report, as the UI keeps it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageWindowView {
    pub source_id: String,
    pub remaining_pct: Option<f64>,
    pub id: String,
    pub label: String,
    pub short_label: Option<String>,
    pub summary: bool,
    /// Upstream `usedPercent`: `usedPct`, else `100 - remainingPct`.
    pub used_pct: Option<f64>,
    /// The source's tone, when it sent one.
    pub tone: Option<UsageTone>,
    pub resets_at: Option<String>,
}

impl UsageWindowView {
    pub fn display_percent(&self, display: UsageDisplay) -> Option<f64> {
        let (direct, opposite) = match display {
            UsageDisplay::Used => (self.used_pct, self.remaining_pct),
            UsageDisplay::Remaining => (self.remaining_pct, self.used_pct),
        };
        direct
            .or_else(|| opposite.map(|p| 100. - p))
            .map(|p| p.clamp(0., 100.))
    }

    /// Upstream `windowTone`.
    pub fn effective_tone(&self) -> UsageTone {
        if let Some(tone) = self.tone {
            return tone;
        }
        match self.used_pct {
            Some(used) if used > 90.0 => UsageTone::Danger,
            Some(used) if used >= 70.0 => UsageTone::Warning,
            _ => UsageTone::Default,
        }
    }
}

impl UsageWindowView {
    /// Upstream `formatProviderUsageLabel`: localize standard English window labels; any other label stays as the source wrote it.
    pub fn display_label(&self, lang: Lang) -> String {
        usage_window_label(&self.id, &self.label, lang)
    }
}

fn usage_window_label(id: &str, label: &str, lang: Lang) -> String {
    const STANDARD: [(&str, &str, &str); 6] = [
        ("session", "Session", "セッション"),
        ("weekly", "Weekly", "週間"),
        ("monthly", "Monthly", "月間"),
        ("code_review", "Code review", "コードレビュー"),
        ("credits", "Credits", "クレジット"),
        ("monthly_credits", "Monthly credits", "月間クレジット"),
    ];
    const REVIEW_PREFIX: &str = "Code review · ";
    if let (Some(period_id), Some(period_label)) = (
        id.strip_prefix("code_review:"),
        label.strip_prefix(REVIEW_PREFIX),
    ) {
        return trf(
            lang,
            "コードレビュー · {0}",
            &[&usage_window_label(period_id, period_label, lang)],
        );
    }
    let id = if id == "five_hour" { "session" } else { id };
    STANDARD
        .iter()
        .find(|(standard_id, english, _)| *standard_id == id && *english == label)
        .map_or_else(|| label.to_owned(), |(_, _, ja)| tr(lang, ja).to_owned())
}

/// Upstream `formatResetLabel` ("2日3時間後にリセット"), at `now_ms`.
pub fn usage_reset_label(resets_at: &str, now_ms: i64, lang: Lang) -> Option<String> {
    let diff = iso_millis(resets_at)? - now_ms;
    if diff <= 0 {
        return Some(tr(lang, "まもなくリセット").to_owned());
    }
    Some(trf(lang, "{0}後にリセット", &[&usage_duration(diff, lang)]))
}

/// Upstream `formatRelativeDuration` ("2日3時間"): the major unit of `diff` milliseconds, plus
/// the minor one unless it is zero.
pub(crate) fn usage_duration(diff: i64, lang: Lang) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let (days, hours, minutes) = (diff / DAY, (diff % DAY) / HOUR, (diff % HOUR) / MINUTE);
    let hours_text = |n: i64| trf(lang, "{0}時間", &[&n.to_string()]);
    let minutes_text = || trf(lang, "{0}分", &[&minutes.to_string()]);
    let mut duration = if days == 1 && hours == 0 {
        hours_text(24)
    } else if days > 0 {
        trf(lang, "{0}日", &[&days.to_string()])
    } else if hours > 0 {
        hours_text(hours)
    } else {
        minutes_text()
    };
    let second = if days > 0 && hours > 0 {
        Some(hours_text(hours))
    } else if days == 0 && hours > 0 && minutes > 0 {
        Some(minutes_text())
    } else {
        None
    };
    if let Some(second) = second {
        if lang == Lang::En {
            duration.push(' ');
        }
        duration.push_str(&second);
    }
    duration
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageBalanceView {
    pub id: String,
    pub label: String,
    pub short_label: Option<String>,
    pub used: Option<f64>,
    pub remaining: Option<f64>,
    pub limit: Option<f64>,
    pub unit: paseo_protocol::usage::UsageBalanceUnit,
    pub resets_at: Option<String>,
    pub tone: Option<UsageTone>,
}

impl UsageBalanceView {
    pub fn display_label(&self, lang: Lang) -> String {
        usage_window_label(&self.id, &self.label, lang)
    }
    fn limited(&self) -> Option<(Option<f64>, f64)> {
        let limit = self.limit.filter(|l| *l > 0.)?;
        Some((
            self.used.or_else(|| self.remaining.map(|r| limit - r)),
            limit,
        ))
    }
    pub fn used_pct(&self) -> Option<f64> {
        let (used, limit) = self.limited()?;
        Some((used? / limit * 100.).clamp(0., 100.))
    }
    pub fn amount(&self, short: bool, lang: Lang) -> Option<String> {
        use paseo_protocol::usage::UsageBalanceUnit::*;
        let format = |n: f64| {
            if self.unit == Usd {
                if short && n.fract() == 0. {
                    return format!("${n:.0}");
                }
                if !short && n.abs() < 1. {
                    let mut value = format!("${n:.4}");
                    while value.ends_with('0') && value.len() - value.find('.').unwrap_or(0) > 3 {
                        value.pop();
                    }
                    return value;
                }
                return format!("${n:.2}");
            }
            let unit: &str = match &self.unit {
                Credits => tr(lang, "クレジット"),
                Requests => tr(lang, "リクエスト"),
                Tokens => tr(lang, "トークン"),
                Other(name) => name,
                Usd => unreachable!(),
            };
            let (scale, suffix) = if short || self.unit == Tokens {
                if lang == Lang::En {
                    if n.abs() >= 1e9 {
                        (1e9, "B")
                    } else if n.abs() >= 1e6 {
                        (1e6, "M")
                    } else if n.abs() >= 1e3 {
                        (1e3, "K")
                    } else {
                        (1., "")
                    }
                } else if n.abs() >= 1e8 {
                    (1e8, "億")
                } else if n.abs() >= 1e4 {
                    (1e4, "万")
                } else {
                    (1., "")
                }
            } else {
                (1., "")
            };
            let digits = if scale > 1. { 1 } else { 2 };
            let number = format!("{:.*}", digits, n / scale);
            let value = format!(
                "{}{suffix}",
                number.trim_end_matches('0').trim_end_matches('.')
            );
            if short {
                value
            } else {
                format!("{value} {unit}")
            }
        };
        if let Some((used, limit)) = self.limited() {
            let used = used.map(format);
            return if short {
                Some(format!("{}/{}", used?, format(limit)))
            } else {
                Some(format!(
                    "{} / {}",
                    used.unwrap_or_else(|| "—".into()),
                    format(limit)
                ))
            };
        }
        if let Some(left) = self.remaining {
            let value = format(left);
            return Some(if short {
                value
            } else {
                trf(lang, "残り {0}", &[&value])
            });
        }
        self.used.map(format)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageDetailView {
    pub id: String,
    pub label: String,
    pub value: String,
    pub tone: Option<UsageTone>,
}

/// One usage report (an account of a source), as the UI keeps it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageReportView {
    pub default_enabled: Option<bool>,
    pub id: String,
    pub source_id: String,
    pub source_label: String,
    pub account_label: Option<String>,
    pub plan_label: Option<String>,
    /// The source's own SVG icon, when it sent one.
    pub icon: Option<String>,
    pub glyph: UsageGlyph,
    /// The windows of the latest available report, or of the last successful one.
    pub windows: Vec<UsageWindowView>,
    pub balances: Vec<UsageBalanceView>,
    pub details: Vec<UsageDetailView>,
    /// Why the latest refresh failed or the source is unavailable.
    pub problem: Option<String>,
    /// The latest refresh failed (the windows, if any, are retained from before it).
    pub has_error: bool,
}

/// One pinned window in the footer: a meter and "12% wk".
#[derive(Clone, Debug, PartialEq)]
pub struct PinnedUsageValue {
    pub key: String,
    pub value_text: String,
    pub short_label: String,
    pub percent: Option<f64>,
    pub tone: UsageTone,
}

/// One account's pinned values under its source's glyph.
#[derive(Clone, Debug, PartialEq)]
pub struct PinnedUsageSource {
    pub key: String,
    pub glyph: UsageGlyph,
    pub icon: Option<String>,
    pub has_error: bool,
    pub values: Vec<PinnedUsageValue>,
}

/// Upstream `formatPct` with no fraction digits, clamped to 0–100.
pub fn format_pct(value: f64) -> String {
    format!("{}%", value.clamp(0.0, 100.0).round())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageLayout {
    Meters,
    Labels,
    Compact,
    Values,
    Wrapped,
}

pub fn usage_layout(
    available: f32,
    labels: f32,
    compact: f32,
    values: f32,
    meters: usize,
) -> UsageLayout {
    if meters > 0 && labels + 20.0 * meters as f32 <= available {
        UsageLayout::Meters
    } else if labels <= available {
        UsageLayout::Labels
    } else if values < compact && compact <= available {
        UsageLayout::Compact
    } else if values <= available {
        UsageLayout::Values
    } else {
        UsageLayout::Wrapped
    }
}

pub fn compact_period(label: &str) -> String {
    fn token(word: &str) -> Option<String> {
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "wk" | "weekly" => Some("wk".into()),
            "mo" | "monthly" => Some("mo".into()),
            _ if lower
                .strip_suffix(['s', 'm', 'h', 'd'])
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
            {
                Some(lower)
            }
            _ => None,
        }
    }
    let mut words = label.split_whitespace();
    words
        .next()
        .and_then(token)
        .or_else(|| words.next_back().and_then(token))
        .unwrap_or_default()
}

pub fn effective_pins(reports: &[UsageReportView], prefs: &UsagePrefs) -> Vec<UsagePin> {
    if let Some(pins) = &prefs.pins {
        return pins.clone();
    }
    let mut pins = Vec::new();
    // Snapshot defaults across all reports, including temporarily hidden ones.
    for report in reports {
        let available = report
            .windows
            .iter()
            .filter(|w| w.display_percent(UsageDisplay::Used).is_some());
        let summary = available.clone().any(|w| w.summary);
        for window in available.filter(|w| !summary || w.summary) {
            let pin = report.window_pin(&window.id);
            if !pins.contains(&pin) {
                pins.push(pin);
            }
            if !summary {
                break;
            }
        }
    }
    pins
}

impl UsageReportView {
    pub fn is_visible(&self, prefs: &UsagePrefs) -> bool {
        prefs
            .card_visibility
            .get(&self.id)
            .copied()
            .or(self.default_enabled)
            .unwrap_or(true)
    }

    pub fn window_pin(&self, id: &str) -> UsagePin {
        UsagePin {
            source_id: self.source_id.clone(),
            window_id: Some(id.into()),
            balance_id: None,
        }
    }
    pub fn balance_pin(&self, id: &str) -> UsagePin {
        UsagePin {
            source_id: self.source_id.clone(),
            window_id: None,
            balance_id: Some(id.into()),
        }
    }
}

pub fn pinned_usage(
    reports: &[UsageReportView],
    prefs: &UsagePrefs,
    lang: Lang,
) -> Vec<PinnedUsageSource> {
    let pins = effective_pins(reports, prefs);
    reports
        .iter()
        .filter(|report| report.is_visible(prefs))
        .filter_map(|report| {
            let values: Vec<_> = pins
                .iter()
                .filter(|pin| pin.source_id == report.source_id)
                .filter_map(|pin| {
                    if let Some(id) = &pin.window_id {
                        let w = report.windows.iter().find(|w| w.id == *id)?;
                        let percent = w.display_percent(prefs.display_as)?;
                        Some(PinnedUsageValue {
                            key: format!("{}/{}", report.id, id),
                            value_text: format_pct(percent),
                            short_label: w
                                .short_label
                                .clone()
                                .unwrap_or_else(|| w.display_label(lang)),
                            percent: Some(percent),
                            tone: w.effective_tone(),
                        })
                    } else {
                        let id = pin.balance_id.as_ref()?;
                        let b = report.balances.iter().find(|b| b.id == *id)?;
                        Some(PinnedUsageValue {
                            key: format!("{}/balance/{}", report.id, id),
                            value_text: b.amount(true, lang)?,
                            short_label: b
                                .short_label
                                .clone()
                                .unwrap_or_else(|| b.display_label(lang)),
                            percent: None,
                            tone: b.tone.unwrap_or_default(),
                        })
                    }
                })
                .collect();
            (!values.is_empty()).then(|| PinnedUsageSource {
                key: report.id.clone(),
                glyph: report.glyph.clone(),
                icon: report.icon.clone(),
                has_error: report.has_error,
                values,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PermissionRequest;

    fn workspace(id: &str, project: &str, created_at: &str) -> Workspace {
        Workspace {
            id: id.to_owned(),
            name: id.to_owned(),
            project_id: project.to_owned(),
            project_name: project.to_owned(),
            project_root_path: format!("/src/{project}"),
            path: format!("/src/{project}"),
            created_at: Some(created_at.to_owned()),
            ..Workspace::default()
        }
    }

    fn agent(id: &str, activity_at: &str) -> AgentSession {
        AgentSession {
            id: id.to_owned(),
            activity_at: activity_at.to_owned(),
            ..AgentSession::default()
        }
    }

    fn ids(rows: &[&Workspace]) -> Vec<String> {
        rows.iter().map(|workspace| workspace.id.clone()).collect()
    }

    #[test]
    fn agent_bucket_follows_upstream_priority() {
        let mut waiting = agent("a", "");
        waiting.status = AgentStatus::Streaming;
        waiting.pending_permissions.push(PermissionRequest {
            id: "p".to_owned(),
            workspace_id: String::new(),
            agent_id: "a".to_owned(),
            tool_name: "Bash".to_owned(),
            summary: String::new(),
            detail: String::new(),
        });
        assert_eq!(agent_bucket(&waiting), StatusBucket::NeedsInput);

        let mut errored = agent("b", "");
        errored.requires_attention = true;
        errored.attention_reason = Some("error".to_owned());
        errored.status = AgentStatus::Streaming;
        assert_eq!(agent_bucket(&errored), StatusBucket::Failed);

        let mut seen_error = agent("c", "");
        seen_error.status = AgentStatus::Error;
        assert_eq!(agent_bucket(&seen_error), StatusBucket::Done);

        let mut running = agent("d", "");
        running.status = AgentStatus::Streaming;
        running.turn_open = true;
        running.requires_attention = true;
        assert_eq!(agent_bucket(&running), StatusBucket::Running);

        // A lifecycle `running` whose turn closed is idle in the sidebar.
        let mut settled = agent("d2", "");
        settled.status = AgentStatus::Streaming;
        assert_eq!(agent_bucket(&settled), StatusBucket::Done);

        let mut background = agent("e", "");
        background.waiting_on = 1;
        background.requires_attention = true;
        assert_eq!(agent_bucket(&background), StatusBucket::Waiting);

        let mut finished = agent("f", "");
        finished.requires_attention = true;
        finished.attention_reason = Some("finished".to_owned());
        assert_eq!(agent_bucket(&finished), StatusBucket::Attention);
        assert_eq!(agent_bucket(&agent("g", "")), StatusBucket::Done);
    }

    #[test]
    fn effective_status_only_counts_workspace_roots() {
        let mut row = workspace("w", "p", "2026-01-01T00:00:00Z");
        row.server_status = StatusBucket::Done;
        let mut root = agent("root", "2026-01-01T00:00:00Z");
        root.requires_attention = true;
        root.attention_reason = Some("finished".to_owned());
        let mut child = agent("child", "2026-01-02T00:00:00Z");
        child.turn_open = true;
        child.subagent = true;
        row.agents = vec![root, child];
        assert_eq!(effective_status(&row), StatusBucket::Attention);

        // A child with a parent in another workspace is itself a workspace root.
        row.agents[1].subagent = false;
        assert_eq!(effective_status(&row), StatusBucket::Running);
    }

    #[test]
    fn effective_status_prefers_server_status_then_latest_foreground_agent() {
        let mut row = workspace("w", "p", "2026-01-01T00:00:00Z");
        let mut old = agent("old", "2026-01-01T00:00:00Z");
        old.status = AgentStatus::Streaming;
        let mut newer = agent("new", "2026-01-02T00:00:00Z");
        newer.requires_attention = true;
        let mut hidden = agent("bg", "2026-01-03T00:00:00Z");
        hidden.background = true;
        hidden.status = AgentStatus::WaitingForPermission;
        row.agents = vec![old, newer, hidden];
        assert_eq!(effective_status(&row), StatusBucket::Attention);

        row.server_status = StatusBucket::Failed;
        assert_eq!(effective_status(&row), StatusBucket::Failed);

        row.server_status = StatusBucket::Done;
        row.agents.clear();
        assert_eq!(effective_status(&row), StatusBucket::Done);
    }

    #[test]
    fn groups_sort_projects_by_name_and_workspaces_newest_first() {
        let rows = vec![
            workspace("b-old", "beta", "2026-01-01T00:00:00Z"),
            workspace("a-1", "Alpha", "2026-01-03T00:00:00.5Z"),
            workspace("b-new", "beta", "2026-01-02T00:00:00Z"),
            workspace("a-2", "Alpha", "2026-01-03T00:00:00Z"),
        ];
        let groups = sidebar_groups(&rows, &[]);
        assert!(groups.pinned.is_empty());
        let names: Vec<&str> = groups
            .projects
            .iter()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(names, ["Alpha", "beta"]);
        assert_eq!(ids(&groups.projects[0].workspaces), ["a-1", "a-2"]);
        assert_eq!(ids(&groups.projects[1].workspaces), ["b-new", "b-old"]);
    }

    #[test]
    fn pinned_workspaces_leave_their_project_newest_pin_first() {
        let mut first = workspace("first", "proj", "2026-01-01T00:00:00Z");
        first.pinned_at = Some("2026-02-01T00:00:00Z".to_owned());
        let mut second = workspace("second", "other", "2026-01-01T00:00:00Z");
        second.pinned_at = Some("2026-03-01T00:00:00Z".to_owned());
        let rest = workspace("rest", "other", "2026-01-01T00:00:00Z");
        let mut hidden = workspace("hidden", "proj", "2026-01-05T00:00:00Z");
        hidden.background = true;
        let rows = vec![first, second, rest, hidden];
        let extra = [ProjectInfo {
            id: "empty".to_owned(),
            name: String::new(),
            root_path: "/src/zzz-empty".to_owned(),
            view_key: String::new(),
            non_git: false,
        }];
        let groups = sidebar_groups(&rows, &extra);
        assert_eq!(ids(&groups.pinned), ["second", "first"]);
        let blocks: Vec<(&str, Vec<String>)> = groups
            .projects
            .iter()
            .map(|group| (group.name.as_str(), ids(&group.workspaces)))
            .collect();
        assert_eq!(
            blocks,
            [
                ("other", vec!["rest".to_owned()]),
                ("proj", Vec::new()),
                ("zzz-empty", Vec::new()),
            ]
        );
    }

    #[test]
    fn group_visibility_keeps_active_rows_and_hoists_the_selection() {
        let mut rows: Vec<Workspace> = (0..10)
            .map(|index| workspace(&format!("w{index}"), "p", "2026-01-01T00:00:00Z"))
            .collect();
        rows[8].server_status = StatusBucket::Running;
        let refs: Vec<&Workspace> = rows.iter().collect();

        let collapsed = group_visibility(&refs, false, false, "w9");
        assert_eq!(
            ids(&collapsed.visible),
            ["w0", "w1", "w2", "w3", "w4", "w5", "w6", "w8"]
        );
        assert_eq!(collapsed.leading.map(|row| row.id.as_str()), Some("w9"));
        assert!(collapsed.can_toggle);

        let expanded = group_visibility(&refs, false, true, "w9");
        assert_eq!(expanded.visible.len(), 10);
        assert!(expanded.leading.is_none());
        assert!(expanded.can_toggle);

        let selected_only = group_visibility(&refs[..8], false, false, "w7");
        assert_eq!(selected_only.visible.len(), 8);
        assert!(!selected_only.can_toggle);

        let pinned = group_visibility(&refs, true, false, "");
        assert_eq!(pinned.visible.len(), 10);
        assert!(!pinned.can_toggle);
    }

    #[test]
    fn avatar_color_and_initial_match_upstream_hash() {
        // hash("a") = 97 → 97 % 10 = 7; hash("ab") = 97 * 31 + 98 = 3105 → 5.
        assert_eq!(identity_color_index("a"), 7);
        assert_eq!(identity_color_index("ab"), 5);
        assert_eq!(identity_color_index(""), 0);
        // Wrapping like JavaScript's `>>> 0`.
        let long = "x".repeat(64);
        let mut expected: u64 = 0;
        for _ in 0..64 {
            expected = (expected * 31 + 120) % (1 << 32);
        }
        assert_eq!(identity_color_index(&long), (expected % 10) as usize);
        assert_eq!(project_initial("awayuki-desktop"), "A");
        assert_eq!(project_initial("/src/.dotfiles"), ".");
        assert_eq!(project_initial(""), "");
    }

    #[test]
    fn project_view_keys_follow_upstream_structure() {
        let projects = [
            ("p1", Some("remote:github.com/acme/app")),
            ("p2", Some("remote:github.com/acme/dup")),
            ("p3", Some("remote:github.com/acme/dup")),
            ("p4", None),
        ];
        assert_eq!(
            project_view_keys("srv_1", projects.iter().copied()),
            [
                "remote:github.com/acme/app",
                r#"["srv_1","p2"]"#,
                r#"["srv_1","p3"]"#,
                r#"["srv_1","p4"]"#,
            ]
        );
        let known = [ProjectInfo {
            id: "p1".to_owned(),
            view_key: "remote:github.com/acme/app".to_owned(),
            ..ProjectInfo::default()
        }];
        assert_eq!(
            project_avatar_key("p1", &known),
            "remote:github.com/acme/app"
        );
        assert_eq!(project_avatar_key("p9", &known), "p9");
    }

    #[test]
    fn pr_hints_and_check_summaries_follow_upstream() {
        assert_eq!(
            pr_number_from_url("https://github.com/o/r/pull/366"),
            Some(366)
        );
        assert_eq!(
            pr_number_from_url("https://gitlab.com/o/r/-/merge_requests/7?x=1"),
            Some(7)
        );
        assert_eq!(
            pr_number_from_url("https://forge.example/o/r/pulls/9"),
            Some(9)
        );
        assert_eq!(pr_number_from_url("https://github.com/o/r/issues/3"), None);
        assert_eq!(
            check_summary(&[CheckStatus::Success, CheckStatus::Skipped], None),
            Some(CheckSummary::Passed)
        );
        assert_eq!(
            check_summary(&[CheckStatus::Pending, CheckStatus::Failure], None),
            Some(CheckSummary::Failed)
        );
        assert_eq!(
            check_summary(&[CheckStatus::Pending, CheckStatus::Success], None),
            Some(CheckSummary::Running)
        );
        assert_eq!(
            check_summary(&[], Some(ChecksStatus::Success)),
            Some(CheckSummary::Passed)
        );
        assert_eq!(check_summary(&[], Some(ChecksStatus::None)), None);
        assert_eq!(check_summary(&[], None), None);
        let mut checks = [CheckStatus::Success; 10];
        checks[9] = CheckStatus::Pending;
        assert_eq!(check_quarters(&checks), 3);
        assert_eq!(check_quarters(&checks[..9]), 4);
        assert_eq!(check_quarters(&checks[9..]), 0);
        assert_eq!(check_quarters(&[]), 0);
        assert_eq!(PrState::Merged.badge_suffix(Lang::Ja), " マージ済み");
        assert_eq!(PrState::Open.badge_suffix(Lang::Ja), "");
        assert_eq!(PrState::Open.label(true, Lang::Ja), "ドラフト");
    }

    #[test]
    fn diff_counts_and_timestamps_format_like_upstream() {
        assert_eq!(compact_count(0), "0");
        assert_eq!(compact_count(950), "950");
        assert_eq!(compact_count(1_000), "1k");
        assert_eq!(compact_count(1_234), "1.2k");
        assert_eq!(compact_count(2_500_000), "2.5m");
        assert_eq!(iso_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_millis("1970-01-02T00:00:00.250Z"), Some(86_400_250));
        assert_eq!(
            iso_millis("2026-12-12T09:00:00+09:00"),
            iso_millis("2026-12-12T00:00:00Z")
        );
        assert!(iso_millis("2026-03-01T00:00:00Z") > iso_millis("2026-02-28T23:59:59.999Z"));
        assert_eq!(iso_millis("not a date"), None);
        // A multi-byte offset is rejected, not sliced mid-character.
        assert_eq!(iso_millis("2026-12-12T00:00:00+1\u{e9}1"), None);
    }

    #[test]
    fn usage_pins_apply_in_order_to_all_accounts_of_one_source() {
        let account = |id: &str, source: &str| UsageReportView {
            id: id.into(),
            source_id: source.into(),
            windows: ["first", "second"]
                .map(|name| UsageWindowView {
                    id: name.into(),
                    source_id: source.into(),
                    summary: name == "first",
                    used_pct: Some(33.),
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        };
        let reports = [
            account("a", "one"),
            account("b", "one"),
            account("c", "two"),
        ];
        let mut prefs = UsagePrefs::default();
        assert_eq!(effective_pins(&reports, &prefs).len(), 2);
        prefs.pins = Some(vec![
            reports[0].window_pin("second"),
            reports[0].window_pin("first"),
        ]);
        prefs.display_as = UsageDisplay::Remaining;
        let sources = pinned_usage(&reports, &prefs, Lang::Ja);
        assert_eq!(sources.len(), 2);
        for source in sources {
            assert_eq!(source.values[0].key, format!("{}/second", source.key));
            assert_eq!(source.values[0].percent, Some(67.));
            assert_eq!(source.values[1].key, format!("{}/first", source.key));
        }
        prefs.pins = Some(vec![]);
        assert!(pinned_usage(&reports, &prefs, Lang::Ja).is_empty());
    }

    #[test]
    fn usage_layout_thresholds() {
        use UsageLayout::*;
        for (a, expected) in [
            (140., Meters),
            (139., Labels),
            (100., Labels),
            (80., Compact),
            (79., Values),
            (60., Values),
            (59., Wrapped),
        ] {
            assert_eq!(usage_layout(a, 100., 80., 60., 2), expected);
        }
        assert_eq!(usage_layout(100., 100., 80., 60., 0), Labels);
        assert_eq!(usage_layout(80., 100., 60., 60., 1), Values);
        assert_eq!(compact_period("Model 7D"), "7d");
        assert_eq!(compact_period("Weekly model"), "wk");
    }

    #[test]
    fn pinned_usage_uses_summary_windows_else_the_first_with_a_percent() {
        let window = |id: &str, used: Option<f64>, summary: bool| UsageWindowView {
            id: id.to_owned(),
            label: format!("{id} label"),
            short_label: Some(id.to_owned()),
            summary,
            used_pct: used,
            ..UsageWindowView::default()
        };
        let reports = vec![
            UsageReportView {
                id: "claude:a".to_owned(),
                glyph: UsageGlyph::Provider("claude".into()),
                windows: vec![
                    window("5h", Some(40.0), false),
                    window("wk", Some(12.4), true),
                    window("wk-opus", Some(95.0), true),
                ],
                ..UsageReportView::default()
            },
            UsageReportView {
                id: "other".to_owned(),
                windows: vec![window("none", None, true), window("mo", Some(71.0), false)],
                has_error: true,
                ..UsageReportView::default()
            },
            UsageReportView {
                id: "empty".to_owned(),
                ..UsageReportView::default()
            },
        ];
        let pinned = pinned_usage(&reports, &UsagePrefs::default(), Lang::Ja);
        assert_eq!(pinned.len(), 2);
        let first: Vec<(&str, &str, UsageTone)> = pinned[0]
            .values
            .iter()
            .map(|value| {
                (
                    value.value_text.as_str(),
                    value.short_label.as_str(),
                    value.tone,
                )
            })
            .collect();
        assert_eq!(
            first,
            [
                ("12%", "wk", UsageTone::Default),
                ("95%", "wk-opus", UsageTone::Danger)
            ]
        );
        assert_eq!(pinned[1].values[0].value_text, "71%");
        assert_eq!(pinned[1].values[0].tone, UsageTone::Warning);
        assert!(pinned[1].has_error);
    }

    #[test]
    fn usage_window_labels_and_reset_times_follow_upstream_ja() {
        let window = |id: &str, label: &str| UsageWindowView {
            id: id.to_owned(),
            label: label.to_owned(),
            ..UsageWindowView::default()
        };
        assert_eq!(
            window("session", "Session").display_label(Lang::Ja),
            "セッション"
        );
        assert_eq!(
            window("five_hour", "Session").display_label(Lang::Ja),
            "セッション"
        );
        assert_eq!(window("weekly", "Weekly").display_label(Lang::Ja), "週間");
        assert_eq!(
            window("weekly", "Weekly (Opus)").display_label(Lang::Ja),
            "Weekly (Opus)"
        );
        assert_eq!(
            window("code_review:weekly", "Code review · Weekly").display_label(Lang::Ja),
            "コードレビュー · 週間"
        );
        let now = iso_millis("2026-12-12T00:00:00Z").unwrap();
        let reset = |iso: &str| usage_reset_label(iso, now, Lang::Ja);
        assert_eq!(
            reset("2026-12-14T03:00:00Z").as_deref(),
            Some("2日3時間後にリセット")
        );
        assert_eq!(
            reset("2026-12-13T00:00:00Z").as_deref(),
            Some("24時間後にリセット")
        );
        assert_eq!(
            reset("2026-12-12T04:30:00Z").as_deref(),
            Some("4時間30分後にリセット")
        );
        assert_eq!(
            reset("2026-12-12T00:37:00Z").as_deref(),
            Some("37分後にリセット")
        );
        assert_eq!(
            reset("2026-12-11T00:00:00Z").as_deref(),
            Some("まもなくリセット")
        );
        assert_eq!(reset("garbage"), None);
        assert_eq!(window("weekly", "Weekly").display_label(Lang::En), "Weekly");
        assert_eq!(
            usage_reset_label("2026-12-14T03:00:00Z", now, Lang::En).as_deref(),
            Some("resets in 2d 3h")
        );
    }

    #[test]
    fn localized_statuses_keep_sidebar_wording() {
        assert_eq!(StatusBucket::Done.label(Lang::Ja), "完了");
        assert_eq!(StatusBucket::Done.label(Lang::En), "Done");
        assert_eq!(StatusBucket::Running.label(Lang::En), "Working");
        assert_eq!(StatusBucket::Waiting.label(Lang::Ja), "待機中");
        assert_eq!(StatusBucket::Waiting.label(Lang::En), "Waiting");
        assert_eq!(CheckSummary::Running.label(Lang::En), "running");
        assert_eq!(PrState::Merged.badge_suffix(Lang::En), " Merged");
    }
}
