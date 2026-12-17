//! Sidebar display preferences and the ordered, visible rows shared by the view and navigation.
use crate::{
    i18n::Lang,
    sidebar_actions::PINNED_GROUP,
    sidebar_model::{
        GroupVisibility, ProjectGroup, StatusBucket, compare_created_desc, effective_status,
        group_visibility, groups_with_background, iso_millis, latest_root, project_display_name,
    },
    state::{State, TimelineKind, Workspace},
    theme::metrics,
};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, collections::BTreeSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Grouping {
    #[default]
    Project,
    Status,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Sort {
    Manual,
    #[default]
    Created,
    LastPrompt,
    Status,
    StatusChange,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Collapsed {
    pub projects: BTreeSet<String>,
    pub groups: BTreeSet<String>,
    pub pinned: bool,
    pub workspaces: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum Section {
    Pinned,
    Workspaces,
    Project(String),
    Status(&'static str),
}

impl Collapsed {
    pub fn contains(&self, section: &Section) -> bool {
        match section {
            Section::Pinned => self.pinned,
            Section::Workspaces => self.workspaces,
            Section::Project(key) => self.projects.contains(key),
            Section::Status(key) => self.groups.contains(*key),
        }
    }

    fn toggle(&mut self, section: &Section) {
        let (set, key) = match section {
            Section::Pinned => return self.pinned = !self.pinned,
            Section::Workspaces => return self.workspaces = !self.workspaces,
            Section::Project(key) => (&mut self.projects, key.as_str()),
            Section::Status(key) => (&mut self.groups, *key),
        };
        if !set.remove(key) {
            set.insert(key.to_owned());
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SidebarLayout {
    pub width: f32,
    pub grouping: Grouping,
    pub sort: Sort,
    pub show_background: bool,
    pub collapsed: Collapsed,
}

impl Default for SidebarLayout {
    fn default() -> Self {
        Self {
            width: metrics::SIDEBAR_WIDTH,
            grouping: Grouping::Project,
            sort: Sort::Created,
            show_background: false,
            collapsed: Collapsed::default(),
        }
    }
}

impl SidebarLayout {
    pub fn effective_sort(&self) -> Sort {
        match (self.grouping, self.sort) {
            (Grouping::Status, _)
            | (Grouping::None, Sort::Manual)
            | (Grouping::Project, Sort::Status | Sort::StatusChange) => Sort::Created,
            (_, sort) => sort,
        }
    }
}

impl State {
    pub(crate) fn set_sidebar_width(&mut self, width: f32) {
        self.sidebar_layout.width = preferred_width(width);
        self.prefs.set_sidebar_width(&self.sidebar_layout);
    }
    pub(crate) fn set_sidebar_grouping(&mut self, grouping: Grouping) {
        self.sidebar_layout.grouping = grouping;
        self.prefs.set_sidebar_grouping(grouping);
        self.sync_sidebar_order();
    }
    pub(crate) fn set_sidebar_sort(&mut self, sort: Sort) {
        self.sidebar_layout.sort = sort;
        self.prefs.set_sidebar_sort(sort);
        self.sync_sidebar_order();
    }
    pub(crate) fn set_sidebar_background(&mut self, show: bool) {
        self.sidebar_layout.show_background = show;
        self.prefs.set_sidebar_background(show);
        crate::sidebar_archive::reconcile(self);
    }
    pub(crate) fn toggle_sidebar_section(&mut self, section: &Section) {
        self.sidebar_layout.collapsed.toggle(section);
        self.prefs.set_sidebar_collapsed(&self.sidebar_layout);
    }
}

// Display order differs from the priority used for a single aggregate status glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Bucket {
    NeedsInput,
    Failed,
    Attention,
    Running,
    Done,
}

impl Bucket {
    pub fn header(self, lang: Lang) -> (&'static str, &'static str) {
        match self {
            Self::NeedsInput => ("needs_input", StatusBucket::NeedsInput.label(lang)),
            Self::Failed => ("failed", StatusBucket::Failed.label(lang)),
            Self::Attention => ("attention", StatusBucket::Attention.label(lang)),
            Self::Running => ("running", StatusBucket::Running.label(lang)),
            Self::Done => ("done", StatusBucket::Done.label(lang)),
        }
    }
}

fn bucket(w: &Workspace) -> Bucket {
    match effective_status(w) {
        StatusBucket::NeedsInput => Bucket::NeedsInput,
        StatusBucket::Failed => Bucket::Failed,
        StatusBucket::Attention => Bucket::Attention,
        StatusBucket::Running => Bucket::Running,
        StatusBucket::Done => Bucket::Done,
    }
}

fn status_time(w: &Workspace) -> Option<i64> {
    w.status_entered_at.as_deref().and_then(iso_millis)
}

fn activity_time(w: &Workspace) -> Option<i64> {
    w.activity_at
        .as_deref()
        .and_then(iso_millis)
        .max(latest_root(w).and_then(|a| iso_millis(&a.activity_at)))
        .or_else(|| w.created_at.as_deref().and_then(iso_millis))
}

fn last_prompt(w: &Workspace) -> Option<i64> {
    if !w.last_user_message_at.is_missing() {
        return w
            .last_user_message_at
            .as_value()
            .and_then(|s| iso_millis(s));
    }
    w.agents
        .iter()
        .filter(|a| !a.subagent && !a.background)
        .filter_map(|a| {
            a.timeline
                .iter()
                .rev()
                .filter(|e| e.kind == TimelineKind::User)
                .find_map(|e| e.timestamp.as_deref().and_then(iso_millis))
        })
        .max()
        .or_else(|| activity_time(w))
}

// Canonical Latin-1 and Extended-A decompositions. Keep case for the final tie-break.
fn status_letters(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars()
        .flat_map(|c| {
            let (base, mark) = match c {
                'à' | 'À' => ('a', '\u{0300}'),
                'á' | 'Á' => ('a', '\u{0301}'),
                'â' | 'Â' => ('a', '\u{0302}'),
                'ã' | 'Ã' => ('a', '\u{0303}'),
                'ä' | 'Ä' => ('a', '\u{0308}'),
                'å' | 'Å' => ('a', '\u{030a}'),
                'ç' | 'Ç' => ('c', '\u{0327}'),
                'è' | 'È' => ('e', '\u{0300}'),
                'é' | 'É' => ('e', '\u{0301}'),
                'ê' | 'Ê' => ('e', '\u{0302}'),
                'ë' | 'Ë' => ('e', '\u{0308}'),
                'ì' | 'Ì' => ('i', '\u{0300}'),
                'í' | 'Í' => ('i', '\u{0301}'),
                'î' | 'Î' => ('i', '\u{0302}'),
                'ï' | 'Ï' => ('i', '\u{0308}'),
                'ñ' | 'Ñ' => ('n', '\u{0303}'),
                'ò' | 'Ò' => ('o', '\u{0300}'),
                'ó' | 'Ó' => ('o', '\u{0301}'),
                'ô' | 'Ô' => ('o', '\u{0302}'),
                'õ' | 'Õ' => ('o', '\u{0303}'),
                'ö' | 'Ö' => ('o', '\u{0308}'),
                'ù' | 'Ù' => ('u', '\u{0300}'),
                'ú' | 'Ú' => ('u', '\u{0301}'),
                'û' | 'Û' => ('u', '\u{0302}'),
                'ü' | 'Ü' => ('u', '\u{0308}'),
                'ý' | 'Ý' => ('y', '\u{0301}'),
                'ÿ' | 'Ÿ' => ('y', '\u{0308}'),
                'ā' | 'Ā' => ('a', '\u{0304}'),
                'ă' | 'Ă' => ('a', '\u{0306}'),
                'ą' | 'Ą' => ('a', '\u{0328}'),
                'ć' | 'Ć' => ('c', '\u{0301}'),
                'ĉ' | 'Ĉ' => ('c', '\u{0302}'),
                'ċ' | 'Ċ' => ('c', '\u{0307}'),
                'č' | 'Č' => ('c', '\u{030c}'),
                'ď' | 'Ď' => ('d', '\u{030c}'),
                'ē' | 'Ē' => ('e', '\u{0304}'),
                'ĕ' | 'Ĕ' => ('e', '\u{0306}'),
                'ė' | 'Ė' => ('e', '\u{0307}'),
                'ę' | 'Ę' => ('e', '\u{0328}'),
                'ě' | 'Ě' => ('e', '\u{030c}'),
                'ĝ' | 'Ĝ' => ('g', '\u{0302}'),
                'ğ' | 'Ğ' => ('g', '\u{0306}'),
                'ġ' | 'Ġ' => ('g', '\u{0307}'),
                'ģ' | 'Ģ' => ('g', '\u{0327}'),
                'ĥ' | 'Ĥ' => ('h', '\u{0302}'),
                'ĩ' | 'Ĩ' => ('i', '\u{0303}'),
                'ī' | 'Ī' => ('i', '\u{0304}'),
                'ĭ' | 'Ĭ' => ('i', '\u{0306}'),
                'į' | 'Į' => ('i', '\u{0328}'),
                'ĵ' | 'Ĵ' => ('j', '\u{0302}'),
                'ķ' | 'Ķ' => ('k', '\u{0327}'),
                'ĺ' | 'Ĺ' => ('l', '\u{0301}'),
                'ļ' | 'Ļ' => ('l', '\u{0327}'),
                'ľ' | 'Ľ' => ('l', '\u{030c}'),
                'ń' | 'Ń' => ('n', '\u{0301}'),
                'ņ' | 'Ņ' => ('n', '\u{0327}'),
                'ň' | 'Ň' => ('n', '\u{030c}'),
                'ō' | 'Ō' => ('o', '\u{0304}'),
                'ŏ' | 'Ŏ' => ('o', '\u{0306}'),
                'ő' | 'Ő' => ('o', '\u{030b}'),
                'ŕ' | 'Ŕ' => ('r', '\u{0301}'),
                'ŗ' | 'Ŗ' => ('r', '\u{0327}'),
                'ř' | 'Ř' => ('r', '\u{030c}'),
                'ś' | 'Ś' => ('s', '\u{0301}'),
                'ŝ' | 'Ŝ' => ('s', '\u{0302}'),
                'ş' | 'Ş' => ('s', '\u{0327}'),
                'š' | 'Š' => ('s', '\u{030c}'),
                'ţ' | 'Ţ' => ('t', '\u{0327}'),
                'ť' | 'Ť' => ('t', '\u{030c}'),
                'ũ' | 'Ũ' => ('u', '\u{0303}'),
                'ū' | 'Ū' => ('u', '\u{0304}'),
                'ŭ' | 'Ŭ' => ('u', '\u{0306}'),
                'ů' | 'Ů' => ('u', '\u{030a}'),
                'ű' | 'Ű' => ('u', '\u{030b}'),
                'ų' | 'Ų' => ('u', '\u{0328}'),
                'ŵ' | 'Ŵ' => ('w', '\u{0302}'),
                'ŷ' | 'Ŷ' => ('y', '\u{0302}'),
                'ź' | 'Ź' => ('z', '\u{0301}'),
                'ż' | 'Ż' => ('z', '\u{0307}'),
                'ž' | 'Ž' => ('z', '\u{030c}'),
                'İ' => ('i', '\u{0307}'),
                _ => return [Some(c), None],
            };
            let base = if c.is_uppercase() {
                base.to_ascii_uppercase()
            } else {
                base
            };
            [Some(base), Some(mark)]
        })
        .flatten()
}

// Approximate localeCompare for Latin names. Digits stay lexical, and accents
// only break ties after comparing the entire case-insensitive base string.
fn status_name_key(name: &str) -> (String, Vec<(Reverse<usize>, char)>) {
    let mut base = String::new();
    let mut accents = Vec::new();
    for c in status_letters(name).flat_map(char::to_lowercase) {
        let folded = match c {
            'æ' => "ae",
            'ð' | 'đ' => "d",
            'ħ' => "h",
            'ı' => "i",
            'ĳ' => "ij",
            'ĸ' => "k",
            'ŀ' | 'ł' => "l",
            'ŉ' | 'ŋ' => "n",
            'ø' => "o",
            'œ' => "oe",
            'ſ' => "s",
            'ß' => "ss",
            'ŧ' => "t",
            'þ' => "th",
            '\u{0300}'..='\u{036f}' => "",
            _ => {
                base.push(c);
                continue;
            }
        };
        base.push_str(folded);
        // At the first differing position, the unaccented letter sorts first.
        accents.push((Reverse(base.len()), c));
    }
    (base, accents)
}

pub(crate) fn compare_status_names(a: &str, b: &str) -> std::cmp::Ordering {
    status_name_key(a)
        .cmp(&status_name_key(b))
        .then_with(|| status_letters(b).cmp(status_letters(a)))
}

fn sort_rows(rows: &mut [&Workspace], sort: Sort) {
    if sort != Sort::Status {
        rows.sort_by(|a, b| compare_created_desc(a, b));
    }
    match sort {
        Sort::Manual | Sort::Created => (),
        Sort::LastPrompt => rows.sort_by_cached_key(|w| Reverse(last_prompt(w))),
        Sort::StatusChange => {
            rows.sort_by_cached_key(|w| Reverse(status_time(w).or_else(|| activity_time(w))))
        }
        Sort::Status => {
            let project = |w: &Workspace| {
                if w.project_id.is_empty() {
                    String::new()
                } else {
                    project_display_name(&w.project_name, &w.project_root_path)
                }
            };
            rows.sort_by(|a, b| {
                bucket(a)
                    .cmp(&bucket(b))
                    .then_with(|| status_time(b).cmp(&status_time(a)))
                    .then_with(|| compare_status_names(&project(a), &project(b)))
                    .then_with(|| compare_status_names(&a.name, &b.name))
                    .then_with(|| compare_status_names(&a.id, &b.id))
            });
        }
    }
}

// Stable sorting leaves newly discovered keys in their natural order.
fn rank_by<T>(rows: &mut [T], keys: &[String], prepend: bool, key: impl Fn(&T) -> String) {
    if keys.is_empty() {
        return;
    }
    let ranks: std::collections::HashMap<_, _> =
        keys.iter().enumerate().map(|(i, k)| (k, i + 1)).collect();
    let missing = if prepend { 0 } else { usize::MAX };
    rows.sort_by_cached_key(|row| ranks.get(&key(row)).copied().unwrap_or(missing));
}

// Upstream applyStoredOrdering replaces only occupied slots. Fresh pins
// retain their positions in the default pinnedAt ordering.
fn apply_pin_order(rows: &mut [&Workspace], server: &str, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let by_key: std::collections::HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(i, w)| (format!("{server}:{}", w.id), (i, *w)))
        .collect();
    let ordered: Vec<_> = keys.iter().filter_map(|k| by_key.get(k)).collect();
    let mut slots: Vec<_> = ordered.iter().map(|(i, _)| *i).collect();
    slots.sort_unstable();
    for (index, (_, row)) in slots.into_iter().zip(ordered) {
        rows[index] = row;
    }
}

impl State {
    pub(crate) fn sync_sidebar_order(&mut self) {
        let Some(server) = crate::state::host_id(self).map(str::to_owned) else {
            return;
        };
        let manual = self.sidebar_layout.effective_sort() == Sort::Manual;
        // Discovery precedes background filtering and pin extraction.
        let groups = crate::sidebar_model::discovery_groups(&self.workspaces, &self.projects);
        let order = &mut self.sidebar_order;
        let mut changed = false;
        for project in groups.projects {
            if !order.project_order.contains(&project.avatar_key) {
                order.project_order.push(project.avatar_key.clone());
                changed = true;
            }
            if manual && !project.workspaces.is_empty() {
                let keys = order
                    .workspace_order_by_project
                    .entry(project.avatar_key)
                    .or_default();
                let known: BTreeSet<_> = keys.iter().collect();
                let missing: Vec<_> = project
                    .workspaces
                    .iter()
                    .map(|w| format!("{server}:{}", w.id))
                    .filter(|k| !known.contains(k))
                    .collect();
                if !missing.is_empty() {
                    keys.splice(..0, missing);
                    changed = true;
                }
            }
        }
        if changed {
            self.prefs.set_sidebar_order(order);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SidebarDrag {
    Pin(String),
    Project(String),
    Child(String, String),
}

impl SidebarDrag {
    pub(crate) fn accepts(&self, source: &Self) -> bool {
        if self == source {
            return false;
        }
        match (self, source) {
            (Self::Pin(_), Self::Pin(_)) | (Self::Project(_), Self::Project(_)) => true,
            (Self::Child(a, _), Self::Child(b, _)) => a == b,
            _ => false,
        }
    }

    fn key(&self, server: &str) -> String {
        match self {
            Self::Project(key) => key.clone(),
            Self::Child(_, id) | Self::Pin(id) => format!("{server}:{id}"),
        }
    }
}

pub(crate) fn reorder(state: &mut State, source: &SidebarDrag, target: &SidebarDrag, after: bool) {
    use SidebarDrag::*;
    if !target.accepts(source) {
        return;
    }
    let server = crate::state::host_id(state).unwrap_or_default();
    let mut visible = Vec::new();
    for block in blocks(state) {
        match (target, block.header) {
            (Project(_), Header::Project(p)) => {
                visible.push(p.avatar_key);
                continue;
            }
            (Pin(_), Header::Pinned) => {}
            (Child(key, _), Header::Project(p))
                if *key == p.avatar_key
                    && state.sidebar_layout.effective_sort() == Sort::Manual => {}
            _ => continue,
        }
        visible.extend(
            block
                .rows
                .visible
                .into_iter()
                .map(|w| format!("{server}:{}", w.id)),
        );
    }
    let from = source.key(server);
    let to = target.key(server);
    let Some(i) = visible.iter().position(|k| *k == from) else {
        return;
    };
    visible.remove(i);
    let Some(j) = visible.iter().position(|k| *k == to) else {
        return;
    };
    let dest = j + usize::from(after);
    if i == dest {
        return;
    }
    visible.insert(dest, from);
    let order = &mut state.sidebar_order;
    let stored = match target {
        Pin(_) => &mut order.pinned_workspace_order,
        Project(_) => &mut order.project_order,
        Child(project, _) => order
            .workspace_order_by_project
            .entry(project.clone())
            .or_default(),
    };
    stored.retain(|key| !visible.contains(key));
    visible.append(stored);
    *stored = visible;
    state.prefs.set_sidebar_order(order);
}

// groups_with_background already supplies creation order.
fn sort_project(group: &mut ProjectGroup<'_>, state: &State) {
    let sort = state.sidebar_layout.effective_sort();
    if sort == Sort::Manual
        && let Some(keys) = state
            .sidebar_order
            .workspace_order_by_project
            .get(&group.avatar_key)
    {
        let server = crate::state::host_id(state).unwrap_or_default();
        rank_by(&mut group.workspaces, keys, true, |w| {
            format!("{server}:{}", w.id)
        });
    } else if sort == Sort::LastPrompt {
        group
            .workspaces
            .sort_by_cached_key(|w| Reverse(last_prompt(w)));
    }
}

/// Resolve the project's first row before collapse and display limits. Pinned
/// workspaces live in a separate section, even for a project with no other rows.
pub(crate) fn first_project_workspace(state: &State, project: &str) -> Option<String> {
    let layout = &state.sidebar_layout;
    let groups = groups_with_background(&state.workspaces, &state.projects, layout.show_background);
    let mut group = groups.projects.into_iter().find(|g| g.key == project)?;
    sort_project(&mut group, state);
    group
        .workspaces
        .first()
        .copied()
        .or_else(|| {
            groups
                .pinned
                .into_iter()
                .find(|w| crate::sidebar_model::project_key(w) == project)
        })
        .map(|w| w.id.clone())
}

pub(crate) enum Header<'a> {
    Pinned,
    Workspaces,
    Unowned,
    Project(ProjectGroup<'a>),
    Status(Bucket),
    Flat,
}

pub(crate) struct Block<'a> {
    pub header: Header<'a>,
    pub rows: GroupVisibility<'a>,
}

// Hoist only the hidden editor, leaving normal section state and keyboard
// navigation order intact even when the selected workspace is in the background.
pub(crate) fn display_blocks(state: &State) -> Vec<Block<'_>> {
    let mut result = blocks(state);
    if let Some(id) = crate::sidebar_rows::revealed_workspace(state)
        && !result.iter().any(|block| {
            block
                .rows
                .leading
                .iter()
                .chain(&block.rows.visible)
                .any(|w| w.id == id)
        })
        && let Some(row) = state.workspaces.iter().find(|w| w.id == id)
    {
        result.insert(
            0,
            Block {
                header: Header::Flat,
                rows: GroupVisibility {
                    leading: Some(row),
                    visible: Vec::new(),
                    can_toggle: false,
                },
            },
        );
    }
    result
}

pub(crate) fn blocks(state: &State) -> Vec<Block<'_>> {
    projected_blocks(state, true)
}

pub(crate) fn projected_blocks<'a>(state: &'a State, clip: bool) -> Vec<Block<'a>> {
    let layout = &state.sidebar_layout;
    let collapsed = &layout.collapsed;
    let mut groups =
        groups_with_background(&state.workspaces, &state.projects, layout.show_background);
    let order = &state.sidebar_order;
    let server = crate::state::host_id(state).unwrap_or_default();
    apply_pin_order(&mut groups.pinned, server, &order.pinned_workspace_order);
    let mut result = Vec::new();
    let all = |visible| GroupVisibility {
        visible,
        leading: None,
        can_toggle: false,
    };
    let limited = |rows: &[&'a Workspace], key: &str, pinned| {
        if !clip {
            return all(rows.to_vec());
        }
        group_visibility(
            rows,
            pinned,
            state.expanded_groups.contains(key),
            &state.selected_workspace,
        )
    };
    if !groups.pinned.is_empty() {
        result.push(Block {
            header: Header::Pinned,
            rows: if collapsed.pinned {
                all(vec![])
            } else {
                limited(&groups.pinned, PINNED_GROUP, true)
            },
        });
    }
    result.push(Block {
        header: Header::Workspaces,
        rows: all(vec![]),
    });
    if collapsed.workspaces {
        return result;
    }
    if layout.grouping == Grouping::Project {
        if !groups.unowned.is_empty() {
            result.push(Block {
                header: Header::Unowned,
                rows: if collapsed.groups.contains("no-project") {
                    all(vec![])
                } else {
                    limited(&groups.unowned, "no-project", false)
                },
            });
        }
        rank_by(&mut groups.projects, &order.project_order, false, |p| {
            p.avatar_key.clone()
        });
        for mut project in groups.projects {
            let rows = if collapsed.projects.contains(&project.avatar_key) {
                all(vec![])
            } else {
                sort_project(&mut project, state);
                limited(&project.workspaces, &project.key, false)
            };
            result.push(Block {
                header: Header::Project(project),
                rows,
            });
        }
    } else {
        let mut rows: Vec<_> = groups
            .projects
            .into_iter()
            .flat_map(|p| p.workspaces)
            .chain(groups.unowned)
            .collect();
        if layout.grouping == Grouping::None {
            sort_rows(&mut rows, layout.effective_sort());
            result.push(Block {
                header: Header::Flat,
                rows: all(rows),
            });
        } else {
            sort_rows(&mut rows, Sort::Status);
            for chunk in rows.chunk_by(|a, b| bucket(a) == bucket(b)) {
                let status = bucket(chunk[0]);
                let rows = if collapsed
                    .groups
                    .contains(status.header(state.settings.lang()).0)
                {
                    vec![]
                } else {
                    chunk.to_vec()
                };
                result.push(Block {
                    header: Header::Status(status),
                    rows: all(rows),
                });
            }
        }
    }
    result
}

const MIN_SIDEBAR: f32 = 200.0;

pub(crate) fn preferred_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(MIN_SIDEBAR, 600.0)
    } else {
        crate::theme::metrics::SIDEBAR_WIDTH
    }
}

/// Match the desktop shell solver. Below 600 pt the two minima cannot both fit.
pub(crate) fn visible_width(preferred: f32, window: f32) -> f32 {
    const MIN_CENTER: f32 = 400.0;
    if window < MIN_SIDEBAR + MIN_CENTER {
        return 0.0;
    }
    preferred_width(preferred).min(window - MIN_CENTER)
}

#[test]
fn sidebar_width_preserves_preference_across_window_resizes() {
    assert_eq!(preferred_width(f32::NAN), 320.0);
    assert_eq!(preferred_width(150.0), 200.0);
    assert_eq!(preferred_width(700.0), 600.0);
    assert_eq!(visible_width(510.0, 760.0), 360.0);
    assert_eq!(visible_width(510.0, 600.0), 200.0);
    assert_eq!(visible_width(510.0, 599.5), 0.0);
    assert_eq!(visible_width(510.0, 1100.0), 510.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AgentSession, TimelineEntry};

    fn order(state: &State) -> Vec<&str> {
        blocks(state)
            .into_iter()
            .flat_map(|b| b.rows.leading.into_iter().chain(b.rows.visible))
            .map(|w| w.id.as_str())
            .collect()
    }

    fn workspace(id: &str, status: StatusBucket, day: u8) -> Workspace {
        Workspace {
            id: id.into(),
            server_status: status,
            project_id: "p".into(),
            created_at: Some(format!("2026-01-{day:02}T00:00:00Z")),
            ..Default::default()
        }
    }

    #[test]
    fn status_headers_follow_display_order() {
        use StatusBucket::*;
        let mut previous = None;
        for (status, key, ja, en) in [
            (NeedsInput, "needs_input", "入力待ち", "Needs input"),
            (Failed, "failed", "失敗", "Failed"),
            (Attention, "attention", "レビュー待ち", "Ready to review"),
            (Running, "running", "実行中", "Working"),
            (Done, "done", "完了", "Done"),
        ] {
            let current = bucket(&workspace("w", status, 1));
            assert!(previous < Some(current));
            assert_eq!(current.header(Lang::Ja), (key, ja));
            assert_eq!(current.header(Lang::En), (key, en));
            previous = Some(current);
        }
    }

    #[test]
    fn status_ties_compare_accents_after_base_letters() {
        let entries = ["zebra", "éclair", "eclair", "école", "Ecole"].map(|name| {
            let mut row = workspace(name, StatusBucket::Running, 1);
            row.project_name = name.into();
            row
        });
        let mut rows = entries.each_ref();
        sort_rows(&mut rows, Sort::Status);
        assert_eq!(
            rows.map(|w| w.id.as_str()),
            ["eclair", "éclair", "Ecole", "école", "zebra"]
        );
    }

    #[test]
    fn status_ties_compare_mixed_case_project_then_workspace() {
        for at in [None, Some("2026-01-01T00:00:00Z")] {
            let entries = [
                ("a", "Zoo", "alpha"),
                ("b", "alpha", "Zoo"),
                ("c", "alpha", "alpha"),
            ]
            .map(|(id, project, name)| {
                let mut row = workspace(id, StatusBucket::Running, 1);
                row.project_name = project.into();
                row.name = name.into();
                row.status_entered_at = at.map(String::from);
                row
            });
            let mut rows = entries.each_ref();
            sort_rows(&mut rows, Sort::Status);
            assert_eq!(rows.map(|w| w.id.as_str()), ["c", "b", "a"]);
        }
    }

    #[test]
    fn status_ties_sort_digits_lexically() {
        let entries = [
            ("project-2", "repo-A"),
            ("project-2", "repo-a"),
            ("project-10", "workspace-2"),
            ("project-10", "workspace-10"),
        ]
        .map(|(project, name)| {
            let mut row = workspace(name, StatusBucket::Running, 1);
            row.project_name = project.into();
            row.name = name.into();
            row
        });
        let mut rows = entries.each_ref();
        sort_rows(&mut rows, Sort::Status);
        assert_eq!(
            rows.map(|w| w.name.as_str()),
            ["workspace-10", "workspace-2", "repo-a", "repo-A"]
        );
    }

    #[test]
    fn status_ties_use_project_workspace_and_key_with_missing_times_last() {
        let entries = [
            ("z", "a", "z", Some(1)),
            ("d", "b", "a", Some(1)),
            ("c", "a", "a", Some(1)),
            ("b", "a", "a", Some(1)),
            ("a", "a", "a", None),
            ("y", "z", "z", Some(2)),
        ]
        .map(|(id, project, name, day)| {
            let mut row = workspace(id, StatusBucket::Running, 9);
            row.project_name = project.into();
            row.name = name.into();
            row.status_entered_at = day.map(|d| format!("2026-01-{d:02}T00:00:00Z"));
            row
        });
        let mut rows: Vec<_> = entries.iter().collect();
        sort_rows(&mut rows, Sort::Status);
        assert_eq!(
            rows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            ["y", "b", "c", "z", "d", "a"]
        );
    }

    #[test]
    fn status_order_waiting_and_collapsed_selection() {
        use StatusBucket::*;
        let mut s = State::default();
        let mut waiting = workspace("wait", Running, 3);
        waiting.status_entered_at = waiting.created_at.clone();
        waiting.agents.push(AgentSession {
            background_work: true,
            ..Default::default()
        });
        assert_eq!(bucket(&waiting), Bucket::Running);
        waiting.server_status = Done;
        assert_eq!(bucket(&waiting), Bucket::Running);
        waiting.server_status = Running;
        let mut recent = workspace("recent", Running, 1);
        recent.activity_at = Some("2026-02-01T00:00:00Z".into());
        recent.status_entered_at = recent.activity_at.clone();
        s.workspaces = vec![
            workspace("done", Done, 7),
            waiting,
            workspace("run", Running, 5),
            workspace("review", Attention, 4),
            workspace("error", Failed, 2),
            workspace("ask", NeedsInput, 6),
            recent,
        ];
        s.set_sidebar_grouping(Grouping::Status);
        assert_eq!(
            order(&s),
            ["ask", "error", "review", "recent", "wait", "run", "done"]
        );
        s.selected_workspace = "run".into();
        s.toggle_sidebar_section(&Section::Status("running"));
        assert_eq!(order(&s), ["ask", "error", "review", "done"]);
        s.set_sidebar_grouping(Grouping::None);
        s.set_sidebar_sort(Sort::Status);
        assert_eq!(
            order(&s),
            ["ask", "error", "review", "recent", "wait", "run", "done"]
        );
        s.set_sidebar_sort(Sort::StatusChange);
        assert_eq!(order(&s)[0], "recent");
        s.set_sidebar_grouping(Grouping::Project);
        assert_eq!(s.sidebar_layout.effective_sort(), Sort::Created);
        assert_eq!(order(&s)[0], "done");
        s.set_sidebar_grouping(Grouping::None);
        assert_eq!(s.sidebar_layout.effective_sort(), Sort::StatusChange);
    }

    #[test]
    fn status_entry_beats_newer_activity_in_grouped_and_flat_views() {
        let mut s = State::default();
        let mut older = workspace("older", StatusBucket::Done, 1);
        older.status_entered_at = older.created_at.clone();
        older.activity_at = Some("2026-01-03T00:00:00Z".into());
        let mut newer = workspace("newer", StatusBucket::Done, 2);
        newer.activity_at = older.created_at.clone();
        newer.status_entered_at = newer.created_at.clone();
        s.workspaces = vec![older, newer];
        s.set_sidebar_grouping(Grouping::Status);
        assert_eq!(order(&s), ["newer", "older"]);
        s.set_sidebar_grouping(Grouping::None);
        s.set_sidebar_sort(Sort::StatusChange);
        assert_eq!(order(&s), ["newer", "older"]);
        s.set_sidebar_sort(Sort::LastPrompt);
        assert_eq!(order(&s), ["older", "newer"]);
    }

    #[test]
    fn last_prompt_estimates_from_loaded_rows_only_for_missing_fields() {
        use paseo_protocol::OptionalNullable;
        let mut w = workspace("w", StatusBucket::Done, 1);
        let loaded = "2026-01-03T00:00:00Z";
        w.agents.push(AgentSession {
            timeline: vec![TimelineEntry {
                kind: TimelineKind::User,
                timestamp: Some(loaded.into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(last_prompt(&w), iso_millis(loaded));
        let reported = "2026-01-02T00:00:00Z";
        w.last_user_message_at = OptionalNullable::Value(reported.into());
        assert_eq!(last_prompt(&w), iso_millis(reported));
        w.last_user_message_at = OptionalNullable::Null;
        assert_eq!(last_prompt(&w), None);
    }

    #[test]
    fn last_prompt_background_pins_and_independent_sections() {
        let mut s = State::default();
        let mut prompt = workspace("prompt", StatusBucket::Done, 1);
        prompt.agents.push(AgentSession {
            timeline: vec![TimelineEntry {
                kind: TimelineKind::User,
                timestamp: Some("2026-02-01T00:00:00Z".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut bg = workspace("bg", StatusBucket::Done, 3);
        bg.background = true;
        let mut pin = workspace("pin", StatusBucket::Done, 4);
        pin.pinned_at = pin.created_at.clone();
        s.workspaces = vec![prompt, workspace("new", StatusBucket::Done, 2), bg, pin];
        s.projects.clear();
        assert_eq!(order(&s), ["pin", "new", "prompt"]);
        s.set_sidebar_sort(Sort::LastPrompt);
        s.set_sidebar_background(true);
        assert_eq!(order(&s), ["pin", "prompt", "bg", "new"]);
        s.expanded_groups.insert("p".into());
        s.toggle_sidebar_section(&Section::Project("p".into()));
        assert_eq!(order(&s), ["pin"]);
        assert!(s.expanded_groups.contains("p"));
        s.set_sidebar_grouping(Grouping::None);
        s.toggle_sidebar_section(&Section::Pinned);
        assert_eq!(order(&s), ["prompt", "bg", "new"]);
        s.toggle_sidebar_section(&Section::Workspaces);
        assert!(order(&s).is_empty());
    }
}
