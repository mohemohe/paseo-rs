//! Workspace file trees. Paths are relative to the checkout, with "." for its root.

use crate::{
    State,
    bridge::{BridgeCommand, ExplorerReply},
    state::ConnectionStatus,
};
pub(crate) use paseo_protocol::{FileExplorerEntry as Entry, FileExplorerEntryKind as Kind};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const ROOT: &str = ".";
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExplorerTab {
    Files,
    Plugin { plugin_id: String, panel_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    Loading,
    Loaded(Vec<Entry>),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sort {
    Name,
    Modified,
    Size,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Draft {
    Create {
        parent: String,
        kind: Kind,
        text: String,
    },
    Rename {
        path: String,
        text: String,
    },
}

#[derive(Debug)]
pub(crate) struct Model {
    pub(crate) listings: BTreeMap<String, Listing>,
    pub(crate) expanded: BTreeSet<String>,
    pub(crate) selected: Option<String>,
    pub(crate) sort: Sort,
    pub(crate) show_hidden: bool,
    pub(crate) draft: Option<Draft>,
    pub(crate) pending_delete: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) menu: Option<(String, rune::PointerPress)>,
    pub(crate) input: rune::TextEdit,
    requests: BTreeMap<String, u64>,
    mutations: BTreeSet<u64>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            listings: BTreeMap::new(),
            expanded: BTreeSet::new(),
            selected: None,
            sort: Sort::Name,
            show_hidden: true,
            draft: None,
            pending_delete: None,
            error: None,
            menu: None,
            input: Default::default(),
            requests: BTreeMap::new(),
            mutations: BTreeSet::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) depth: usize,
    pub(crate) expanded: bool,
    pub(crate) loading: bool,
    pub(crate) editing: bool,
    pub(crate) error: bool,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or(ROOT, |(dir, _)| dir)
}

fn under(path: &str, base: &str) -> bool {
    path == base
        || path
            .strip_prefix(base)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

impl Model {
    pub(crate) fn entry(&self, path: &str) -> Option<&Entry> {
        let Listing::Loaded(entries) = self.listings.get(parent(path))? else {
            return None;
        };
        entries.iter().find(|e| e.path == path)
    }

    // A reconnect can replace every ancestor listing with Failed at once.
    // Keep using the expansion state until those listings are available again.
    fn expansion_visible(&self, mut path: &str) -> bool {
        while path != ROOT {
            let dir = parent(path);
            if !self.expanded.contains(path)
                || (!self.show_hidden
                    && path
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| name.starts_with('.')))
                || (matches!(self.listings.get(dir), Some(Listing::Loaded(_)))
                    && !self
                        .entry(path)
                        .is_some_and(|entry| entry.kind == Kind::Directory))
            {
                return false;
            }
            path = dir;
        }
        true
    }

    fn invalidate(&mut self, old: &str, new: Option<&str>) -> Vec<String> {
        let remap = |path: String| {
            if under(&path, old) {
                new.map(|to| format!("{to}{}", &path[old.len()..]))
            } else {
                Some(path)
            }
        };
        self.selected = self.selected.take().and_then(remap);
        self.expanded = std::mem::take(&mut self.expanded)
            .into_iter()
            .filter_map(remap)
            .collect();
        self.listings.retain(|path, _| !under(path, old));
        self.requests.retain(|path, _| !under(path, old));
        self.expanded
            .iter()
            .filter(|path| new.is_some_and(|base| under(path, base)))
            .cloned()
            .collect()
    }
}

/// Create uses an empty path as its draft key. Rename retains the original path.
pub(crate) fn visible_rows(model: &Model) -> Vec<Row> {
    fn walk(m: &Model, dir: &str, depth: usize, rows: &mut Vec<Row>) {
        if let Some(Draft::Create { parent, kind, text }) = &m.draft
            && parent == dir
        {
            rows.push(Row {
                path: String::new(),
                name: text.clone(),
                kind: kind.clone(),
                depth,
                expanded: false,
                loading: false,
                editing: true,
                error: false,
            });
        }
        if dir != ROOT
            && let Some(Listing::Failed(msg)) = m.listings.get(dir)
        {
            rows.push(Row {
                path: dir.into(),
                name: msg.clone(),
                kind: Kind::Directory,
                depth,
                expanded: false,
                loading: false,
                editing: false,
                error: true,
            });
            return;
        }
        let Some(Listing::Loaded(entries)) = m.listings.get(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries
            .iter()
            .filter(|e| m.show_hidden || !e.name.starts_with('.'))
            .collect();
        entries.sort_by_cached_key(|e| {
            (
                e.kind == Kind::File,
                std::cmp::Reverse(match m.sort {
                    Sort::Modified => e.modified_at.as_str(),
                    _ => "",
                }),
                std::cmp::Reverse(if m.sort == Sort::Size { e.size } else { 0 }),
                e.name.to_lowercase(),
                e.name.as_str(),
            )
        });
        for e in entries {
            let expanded = e.kind == Kind::Directory && m.expanded.contains(&e.path);
            let edit = match &m.draft {
                Some(Draft::Rename { path, text }) if path == &e.path => Some(text),
                _ => None,
            };
            rows.push(Row {
                path: e.path.clone(),
                name: edit.unwrap_or(&e.name).clone(),
                kind: e.kind.clone(),
                depth,
                expanded,
                loading: matches!(m.listings.get(&e.path), Some(Listing::Loading)),
                editing: edit.is_some(),
                error: false,
            });
            if expanded {
                walk(m, &e.path, depth + 1, rows)
            }
        }
    }
    let mut rows = vec![];
    walk(model, ROOT, 0, &mut rows);
    rows
}

impl State {
    pub(crate) fn explorer_tab(&self) -> ExplorerTab {
        self.explorer_panels
            .get(&self.selected_workspace)
            .filter(|(plugin, panel)| {
                self.explorer_plugin_panels()
                    .any(|p| p.plugin_id == *plugin && p.panel_id == *panel)
            })
            .map_or(ExplorerTab::Files, |(plugin_id, panel_id)| {
                ExplorerTab::Plugin {
                    plugin_id: plugin_id.clone(),
                    panel_id: panel_id.clone(),
                }
            })
    }

    pub(crate) fn explorer_model(&self) -> Option<&Model> {
        self.explorers.get(&self.selected_workspace)
    }

    pub(crate) fn explorer_model_mut(&mut self) -> &mut Model {
        self.explorers
            .entry(self.selected_workspace.clone())
            .or_default()
    }

    pub(crate) fn toggle_explorer(&mut self) {
        self.explorer_open = !self.explorer_open;
        self.ensure_explorer_root();
        self.notify_plugin_workspace();
    }

    pub(crate) fn select_explorer_tab(&mut self, tab: ExplorerTab) {
        match tab {
            ExplorerTab::Files => {
                self.explorer_panels.remove(&self.selected_workspace);
            }
            ExplorerTab::Plugin {
                plugin_id,
                panel_id,
            } => {
                self.explorer_panels
                    .insert(self.selected_workspace.clone(), (plugin_id, panel_id));
            }
        }
        self.ensure_explorer_root();
        self.notify_plugin_workspace();
    }

    pub(crate) fn ensure_explorer_root(&mut self) {
        if self.explorer_open
            && self.explorer_tab() == ExplorerTab::Files
            && self.selected_workspace().is_some()
        {
            self.ensure_directory(ROOT);
            self.load_visible_expansions(false);
        }
    }

    pub(crate) fn reconnect_explorer(&mut self) {
        if self.explorer_open
            && self.explorer_tab() == ExplorerTab::Files
            && self.selected_workspace().is_some()
        {
            self.ensure_directory(ROOT);
            self.load_visible_expansions(true);
        }
    }

    fn load_visible_expansions(&mut self, retry_failed: bool) {
        let Some(m) = self.explorer_model() else {
            return;
        };
        let paths: Vec<_> = m
            .expanded
            .iter()
            .filter(|path| match m.listings.get(*path) {
                None => true,
                Some(Listing::Failed(_)) => retry_failed,
                _ => false,
            })
            .filter(|path| m.expansion_visible(path))
            .cloned()
            .collect();
        for path in paths {
            self.ensure_directory(&path);
        }
    }

    pub(crate) fn ensure_directory(&mut self, path: &str) {
        if !matches!(
            self.explorer_model_mut().listings.get(path),
            Some(Listing::Loading | Listing::Loaded(_))
        ) {
            self.list_explorer(&self.selected_workspace.clone(), path);
        }
    }

    fn list_explorer(&mut self, id: &str, path: &str) {
        if !self.live_mode {
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.id == id) else {
            return;
        };
        self.explorer_generation += 1;
        let generation = self.explorer_generation;
        let command = BridgeCommand::ExplorerList {
            workspace: id.into(),
            cwd: ws.path.clone(),
            path: path.into(),
            generation,
        };
        let m = self.explorers.entry(id.into()).or_default();
        m.requests.insert(path.into(), generation);
        m.listings.insert(path.into(), Listing::Loading);
        if !self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok())
        {
            self.apply_explorer(id, path, generation, Err("Daemon unavailable".into()));
        }
    }

    pub(crate) fn explorer_press_row(&mut self, path: &str) {
        let m = self.explorer_model_mut();
        if m.entry(path).is_some_and(|e| e.kind == Kind::Directory) {
            if !m.expanded.remove(path) {
                m.expanded.insert(path.into());
                self.ensure_directory(path);
                self.load_visible_expansions(false);
            }
        } else {
            m.selected = Some(path.into());
        }
    }

    pub(crate) fn explorer_refresh(&mut self) {
        let id = self.selected_workspace.clone();
        let m = self.explorer_model_mut();
        let expanded: BTreeSet<_> = m
            .expanded
            .iter()
            .filter(|path| m.expansion_visible(path))
            .cloned()
            .collect();
        for path in m.expanded.difference(&expanded) {
            m.listings.remove(path);
            m.requests.remove(path);
        }
        self.list_explorer(&id, ROOT);
        for path in expanded {
            self.list_explorer(&id, &path);
        }
    }

    pub(crate) fn explorer_cycle_sort(&mut self) {
        let m = self.explorer_model_mut();
        m.sort = match m.sort {
            Sort::Name => Sort::Modified,
            Sort::Modified => Sort::Size,
            Sort::Size => Sort::Name,
        };
    }

    pub(crate) fn explorer_toggle_hidden(&mut self) {
        let m = self.explorer_model_mut();
        m.show_hidden = !m.show_hidden;
        if m.show_hidden {
            self.load_visible_expansions(false);
        }
    }

    pub(crate) fn explorer_can_edit(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
            && self.host_supports("fsEntryOps")
    }

    pub(crate) fn explorer_can_duplicate(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
            && self.host_supports("fsEntryDuplicate")
    }

    pub(crate) fn explorer_begin_create(&mut self, anchor: &str, kind: Kind) {
        if !self.explorer_can_edit() {
            return;
        }
        let m = self.explorer_model_mut();
        let dir = if anchor.is_empty() {
            ROOT
        } else if m.entry(anchor).is_some_and(|e| e.kind == Kind::File) {
            parent(anchor)
        } else {
            anchor
        };
        if dir != ROOT {
            m.expanded.insert(dir.into());
        }
        m.input = Default::default();
        m.draft = Some(Draft::Create {
            parent: dir.into(),
            kind,
            text: String::new(),
        });
        self.ensure_directory(dir);
    }

    pub(crate) fn explorer_begin_rename(&mut self, path: &str) {
        if !self.explorer_can_edit() {
            return;
        }
        let text = path.rsplit('/').next().unwrap_or(path).to_owned();
        let m = self.explorer_model_mut();
        m.input = rune::TextEdit::new(&text);
        m.input.set_selection(0, text.len());
        m.draft = Some(Draft::Rename {
            path: path.into(),
            text,
        });
    }

    pub(crate) fn explorer_draft_edit(&mut self, value: String) {
        if let Some(Draft::Create { text, .. } | Draft::Rename { text, .. }) =
            &mut self.explorer_model_mut().draft
        {
            *text = value;
        }
    }

    pub(crate) fn explorer_draft_cancel(&mut self) {
        self.explorer_model_mut().draft = None;
    }

    pub(crate) fn explorer_draft_submit(&mut self) {
        let Some(draft) = self.explorer_model_mut().draft.take() else {
            return;
        };
        if !self.explorer_can_edit() {
            return;
        }
        let name = match &draft {
            Draft::Create { text, .. } | Draft::Rename { text, .. } => text.trim().to_owned(),
        };
        if name.is_empty() {
            return;
        }
        self.mutate_explorer(|workspace, cwd, generation| match draft {
            Draft::Create {
                parent: path, kind, ..
            } => BridgeCommand::ExplorerCreate {
                workspace,
                cwd,
                generation,
                path,
                kind,
                name,
            },
            Draft::Rename { path, .. } => BridgeCommand::ExplorerRename {
                workspace,
                cwd,
                generation,
                path,
                name,
            },
        });
    }

    pub(crate) fn explorer_duplicate(&mut self, path: &str) {
        if self.explorer_can_duplicate() {
            self.mutate_explorer(
                |workspace, cwd, generation| BridgeCommand::ExplorerDuplicate {
                    workspace,
                    cwd,
                    generation,
                    path: path.into(),
                },
            );
        }
    }

    pub(crate) fn explorer_request_delete(&mut self, path: &str) {
        if self.explorer_can_edit() {
            self.explorer_model_mut().pending_delete = Some(path.into());
        }
    }

    pub(crate) fn explorer_cancel_delete(&mut self) {
        self.explorer_model_mut().pending_delete = None;
    }

    pub(crate) fn explorer_confirm_delete(&mut self) {
        if let Some(path) = self.explorer_model_mut().pending_delete.take()
            && self.explorer_can_edit()
        {
            self.mutate_explorer(|workspace, cwd, generation| BridgeCommand::ExplorerDelete {
                workspace,
                cwd,
                generation,
                path,
            });
        }
    }

    /// Pass the result to Rune’s tx.copy in the menu callback.
    pub(crate) fn explorer_copy_path(&self, path: &str, relative: bool) -> String {
        if relative {
            return path.into();
        }
        self.selected_workspace().map_or_else(String::new, |ws| {
            std::path::Path::new(&ws.path)
                .join(path)
                .to_string_lossy()
                .into_owned()
        })
    }

    fn mutate_explorer(&mut self, make: impl FnOnce(String, String, u64) -> BridgeCommand) {
        if !self.live_mode {
            return;
        }
        let Some(ws) = self.selected_workspace() else {
            return;
        };
        let generation = self.explorer_generation + 1;
        let command = make(ws.id.clone(), ws.path.clone(), generation);
        self.explorer_generation = generation;
        let sent = self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok());
        let m = self.explorer_model_mut();
        if sent {
            m.error = None;
            m.mutations.insert(generation);
        } else {
            m.error = Some("Daemon unavailable".into());
        }
    }

    pub(crate) fn fail_explorer(&mut self, message: &str) {
        for m in self.explorers.values_mut() {
            for path in std::mem::take(&mut m.requests).into_keys() {
                m.listings.insert(path, Listing::Failed(message.into()));
            }
            if !m.mutations.is_empty() {
                m.mutations.clear();
                m.error = Some(message.into());
            }
        }
    }

    pub(crate) fn apply_explorer(
        &mut self,
        id: &str,
        path: &str,
        generation: u64,
        result: Result<ExplorerReply, String>,
    ) {
        let Some(m) = self.explorers.get_mut(id) else {
            return;
        };
        if m.requests.get(path) == Some(&generation) {
            m.requests.remove(path);
            m.listings.insert(
                path.into(),
                match result {
                    Ok(ExplorerReply::Listed(entries)) => Listing::Loaded(entries),
                    Err(message) => Listing::Failed(message),
                    _ => return,
                },
            );
            return;
        }
        if !m.mutations.remove(&generation) {
            return;
        }
        let mut descendants = vec![];
        let dir = match result {
            Err(message) => {
                m.error = Some(message);
                return;
            }
            Ok(ExplorerReply::Created(new)) => {
                m.selected = Some(new);
                path
            }
            Ok(ExplorerReply::Renamed(new)) => {
                descendants = m.invalidate(path, Some(&new));
                parent(path)
            }
            Ok(ExplorerReply::Deleted) => {
                m.invalidate(path, None);
                parent(path)
            }
            Ok(ExplorerReply::Duplicated(_)) => parent(path),
            Ok(ExplorerReply::Listed(_)) => return,
        };
        self.list_explorer(id, dir);
        for path in descendants {
            self.list_explorer(id, &path);
        }
    }
}

#[cfg(test)]
#[path = "explorer_tests.rs"]
mod tests;
