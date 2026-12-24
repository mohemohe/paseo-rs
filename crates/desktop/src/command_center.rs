//! ⌘K search and stable selection. Extend `actions` with a descriptor, add its icon in
//! `view::command_center`, and dispatch its `ActionKind` in `run_command`. Keep IDs
//! stable across label and checked-state changes. Keywords are lowercase aliases.
//! Query-only actions also appear on the empty Actions tab.

use crate::i18n::{Lang, tr, trf};
use crate::import_session::{self, ImportSessionSource};
use crate::plugin_themes;
use crate::preferences::ThemeSetting;
use crate::shortcuts::{PANE_BINDINGS, PaneAction, panes_available};
use crate::sidebar_model::iso_millis;
use crate::state::ThemePreference;
use crate::state::{HistoryEntry, Page, State, Workspace, select_agent};
use crate::theme_variants::VARIANTS;
use crate::{composer, plugin_shortcuts, sidebar_actions};
use rune::{TextEdit, Tx};
use std::cmp::Reverse;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

pub(crate) mod archived;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CommandTab {
    #[default]
    All,
    Workspaces,
    Archived,
    Actions,
}

/// The 検索 quick switcher (upstream command center) while it is open.
pub struct CommandCenter {
    pub(crate) tab: CommandTab,
    pub(crate) history: CommandHistory,
    pub(crate) archived: archived::ArchivedSearch,
    pub(crate) sublist: Option<Sublist>,
    files: Option<FileSearch>,
    pub query: TextEdit,
    /// The view can observe a changed result set through &State before the next key event.
    pub active_key: std::cell::RefCell<Option<String>>,
    // Only the view updates this snapshot. Keyboard navigation can recompute results before paint.
    rendered_workspaces: std::cell::RefCell<std::collections::HashMap<String, Option<String>>>,
    rendered_archives: std::cell::RefCell<std::collections::HashMap<String, Box<HistoryEntry>>>,
    pub following_first: bool,
}

impl Default for CommandCenter {
    fn default() -> Self {
        Self {
            tab: CommandTab::All,
            history: Default::default(),
            archived: Default::default(),
            sublist: None,
            files: None,
            query: TextEdit::new(""),
            active_key: Default::default(),
            rendered_workspaces: Default::default(),
            rendered_archives: Default::default(),
            following_first: true,
        }
    }
}

/// ⌘K and the 検索 row: opens the overlay, or closes it when it is open.
pub(crate) fn toggle_command_center(state: &mut State) {
    if state.command_center.is_some() {
        state.command_center = None;
        return;
    }
    state.row_menu = None;
    state.open_menu = None;
    state.command_center = Some(CommandCenter::default());
}

/// The footer's アーカイブ済み: opens the palette on its tab, or switches the open one to it.
pub(crate) fn open_archived(state: &mut State, tx: &mut Tx) {
    if state.command_center.is_none() {
        toggle_command_center(state);
    }
    if let Some(center) = &mut state.command_center {
        center.sublist = None;
    }
    select_tab(state, CommandTab::Archived, tx);
}

pub(crate) fn close_command_center(state: &mut State) {
    state.command_center = None;
}

/// The query changed: the first result is highlighted again.
pub(crate) fn command_query_changed(state: &mut State, tx: &mut Tx) {
    if let Some(center) = &mut state.command_center {
        center.following_first = true;
        *center.active_key.get_mut() = None;
        poll_command_history(state, tx);
    }
}

/// Resolve against this projection and remember any fallback so a returning item
/// cannot reclaim the highlight after it disappeared.
pub(crate) fn active_command_index(state: &State, results: &[CommandResult]) -> Option<usize> {
    let center = state.command_center.as_ref()?;
    let mut key = center.active_key.borrow_mut();
    if !center.following_first
        && let Some(active) = key.as_ref()
        && let Some(index) = results.iter().position(|result| result.key() == *active)
    {
        return Some(index);
    }
    *key = results.first().map(CommandResult::key);
    key.as_ref().map(|_| 0)
}

/// Moves the highlight by `delta`, wrapping at both ends.
pub(crate) fn move_command_selection(state: &mut State, delta: isize) {
    let results = command_results(state);
    if let Some(active) = active_command_index(state, &results)
        && let Some(center) = &mut state.command_center
    {
        let next = (active as isize + delta).rem_euclid(results.len() as isize);
        center.following_first = false;
        *center.active_key.get_mut() = Some(results[next as usize].key());
    }
}

/// Scrolls the highlighted result into the overlay's viewport.
fn reveal_active_command(state: &State, tx: &mut Tx) {
    let results = command_results(state);
    if let Some(active) = active_command_index(state, &results) {
        tx.scroll_into_view(results[active].key());
    }
}

impl CommandCenter {
    pub(crate) fn remember_targets(&self, results: &[CommandResult]) {
        let mut targets = self.rendered_workspaces.borrow_mut();
        targets.clear();
        let mut archives = self.rendered_archives.borrow_mut();
        archives.clear();
        for result in results {
            if let CommandResult::Archived {
                workspace_id,
                entry,
                ..
            } = result
            {
                archives.insert(workspace_id.clone(), entry.clone());
            } else if let CommandResult::Workspace {
                workspace_id,
                agent,
                ..
            } = result
            {
                targets.insert(workspace_id.clone(), agent.as_ref().map(|a| a.id.clone()));
            }
        }
    }
}

/// Runs the highlighted result (Return).
pub(crate) fn choose_active_command(state: &mut State, tx: &mut Tx) {
    // Results can change before repaint. Only confirm the last highlighted key.
    let Some(key) = state
        .command_center
        .as_ref()
        .and_then(|center| center.active_key.borrow().clone())
    else {
        return;
    };
    if let Some(mut result) = command_results(state)
        .into_iter()
        .find(|result| result.key() == key)
    {
        // A later page may have replaced this workspace's representative before paint.
        if let CommandResult::Archived {
            workspace_id,
            entry,
            ..
        } = &mut result
        {
            let Some(rendered) = state.command_center.as_ref().and_then(|center| {
                center
                    .rendered_archives
                    .borrow()
                    .get(workspace_id.as_str())
                    .cloned()
            }) else {
                return;
            };
            *entry = rendered;
        }
        run_command(state, &result, tx);
    }
}

/// Escape leaves a sublist first, then closes the palette.
pub(crate) fn command_center_key(state: &mut State, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if let Some(center) = &state.command_center
        && center.sublist.is_some()
    {
        match event.key {
            rune::Key::Tab => return true,
            rune::Key::Escape | rune::Key::Backspace
                if event.key == rune::Key::Escape || center.query.text.is_empty() =>
            {
                set_sublist(state, None, tx);
                return true;
            }
            _ => {}
        }
    }
    match event.key {
        rune::Key::Tab => {
            let Some(center) = &state.command_center else {
                return false;
            };
            use CommandTab::*;
            let tab = match (center.tab, event.mods.shift) {
                (All, false) | (Archived, true) => Workspaces,
                (Workspaces, false) | (Actions, true) => Archived,
                (Archived, false) | (All, true) => Actions,
                (Actions, false) | (Workspaces, true) => All,
            };
            select_tab(state, tab, tx);
            true
        }
        rune::Key::Down => {
            move_command_selection(state, 1);
            reveal_active_command(state, tx);
            true
        }
        rune::Key::Up => {
            move_command_selection(state, -1);
            reveal_active_command(state, tx);
            true
        }
        rune::Key::Enter => {
            choose_active_command(state, tx);
            true
        }
        rune::Key::Escape => {
            close_command_center(state);
            true
        }
        _ => false,
    }
}

pub(crate) fn select_tab(state: &mut State, tab: CommandTab, tx: &mut Tx) {
    if let Some(center) = &mut state.command_center
        && center.tab != tab
    {
        center.tab = tab;
        command_query_changed(state, tx);
        reveal_active_command(state, tx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sublist {
    Models,
    Themes,
    Files,
}

impl Sublist {
    pub(crate) fn title(self, lang: Lang) -> &'static str {
        match self {
            Self::Models => tr(lang, "モデルを変更"),
            Self::Themes => tr(lang, "テーマを変更"),
            Self::Files => tr(lang, "ファイルを検索"),
        }
    }
}

fn set_sublist(state: &mut State, sublist: Option<Sublist>, tx: &mut Tx) {
    let Some(center) = &mut state.command_center else {
        return;
    };
    center.sublist = sublist;
    center.query = TextEdit::new("");
    center.files = None;
    command_query_changed(state, tx);
    tx.focus("command-center-query", false);
    reveal_active_command(state, tx);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActionKind {
    Plugin {
        plugin_id: String,
        item_id: String,
        name: String,
        icon: Option<paseo_plugin_ui::PluginIcon>,
        /// The registered action the item runs, if it has no callback of its own.
        action: Option<String>,
        keywords: Vec<String>,
    },
    Settings,
    Sidebar,
    Sublist(Sublist),
    Theme(ThemePreference),
    /// A plugin's, by its id.
    PluginTheme(String),
    Model(String),
    File(String),
    Workspace(WorkspaceAction),
    NewWorkspace,
    AddProject,
    ImportSession,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandAction {
    id: String,
    pub(crate) label: String,
    keywords: &'static [&'static str],
    always_visible: bool,
    pub(crate) checked: Option<bool>,
    pub(crate) kind: ActionKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceAction {
    NewAgent,
    Pane(PaneAction),
    Pin(bool),
    Rename,
    CopyPath,
    CopyBranch,
    Label(String),
    Archive,
}

fn workspace_actions(state: &State, list: &mut Vec<CommandAction>) {
    let lang = state.settings.lang();
    use WorkspaceAction::*;
    let Some(workspace) = state.selected_workspace() else {
        return;
    };
    let mut push =
        |id: &str, label: &str, keyword: &'static [&'static str], always_visible, kind| {
            list.push(CommandAction {
                id: id.into(),
                label: label.into(),
                keywords: keyword,
                always_visible,
                checked: None,
                kind: ActionKind::Workspace(kind),
            });
        };
    push(
        "new-agent",
        tr(lang, "現在のワークスペースに新しいエージェントを作成"),
        &["new agent in current workspace"],
        true,
        NewAgent,
    );
    if state.row_actions.pinning {
        let pinned = workspace.pinned_at.is_some();
        push(
            "pin-workspace",
            if pinned {
                tr(lang, "ワークスペースの固定を解除")
            } else {
                tr(lang, "ワークスペースを上部に固定")
            },
            if pinned {
                &["unpin workspace"]
            } else {
                &["pin workspace"]
            },
            true,
            Pin(!pinned),
        );
    }
    if state.visible_sidebar_width() > 0.0 {
        push(
            "rename-workspace",
            tr(lang, "ワークスペースの名前を変更"),
            &["rename workspace"],
            false,
            Rename,
        );
    }
    push(
        "copy-workspace-path",
        tr(lang, "ワークスペースのパスをコピー"),
        &["copy workspace path"],
        false,
        CopyPath,
    );
    if crate::sidebar_rows::copyable_branch(workspace).is_some() {
        push(
            "copy-branch",
            tr(lang, "ブランチ名をコピー"),
            &["copy branch name"],
            false,
            CopyBranch,
        );
    }
    if !crate::sidebar_archive::selecting(state) {
        push(
            "archive-workspace",
            tr(lang, "ワークスペースをアーカイブ"),
            &["archive workspace"],
            false,
            Archive,
        );
    }
    if panes_available(state) {
        for binding in PANE_BINDINGS.iter() {
            push(
                binding.id,
                tr(lang, binding.label),
                std::slice::from_ref(&binding.id),
                false,
                Pane(binding.action),
            );
        }
    }
    for (key, label, checked) in crate::sidebar_labels::choices(state, workspace) {
        list.push(CommandAction {
            id: format!("workspace-label-{key}"),
            label: trf(lang, "ラベル › {0}", &[&label.name]),
            keywords: &["labels"],
            always_visible: false,
            checked: Some(checked),
            kind: ActionKind::Workspace(Label(key.to_owned())),
        });
    }
}

fn run_workspace_action(state: &mut State, kind: &WorkspaceAction, tx: &mut Tx) {
    let lang = state.settings.lang();
    use crate::{sidebar_archive, sidebar_labels, sidebar_rows};
    use WorkspaceAction::*;
    let Some(workspace) = state.selected_workspace() else {
        return;
    };
    let id = workspace.id.clone();
    match kind {
        NewAgent => {
            state.page = Page::Workspace;
            crate::state::open_draft_tab(state, None);
        }
        Pane(action) => action.run(state),
        Pin(pinned) => sidebar_actions::set_workspace_pinned(state, &id, *pinned),
        Rename => {
            if state.page == Page::Settings {
                crate::state::close_settings(state);
            }
            sidebar_rows::begin_rename(state, &id, true, tx);
            tx.scroll_into_view(format!("workspace-rename-{id}"));
        }
        CopyPath => {
            if workspace.path.trim().is_empty() {
                sidebar_archive::toast(state, tr(lang, "ワークスペースパスが利用できません"));
                return;
            }
            let path = workspace.path.trim_end_matches('/');
            tx.copy(if path.is_empty() { "/" } else { path }.to_owned());
            sidebar_archive::toast(state, tr(lang, "パスをコピーしました"));
        }
        CopyBranch => {
            if let Some(branch) = sidebar_rows::copyable_branch(workspace).map(str::to_owned) {
                sidebar_rows::copy_branch(state, tx, &branch);
            }
        }
        Label(key) => {
            let choice = sidebar_labels::choices(state, workspace)
                .find(|(name, _, _)| *name == key.as_str())
                .map(|(_, label, checked)| (label.clone(), !checked));
            if let Some((label, assigned)) = choice {
                sidebar_labels::assign_workspace(state, id, label, assigned, false);
            }
        }
        Archive => sidebar_archive::archive(state, &id),
    }
}

fn selectable_models(state: &State) -> Option<composer::ControlsView> {
    let mut view = composer::controls_view(state)?;
    if composer::provider_switch::locked(state, &view.target) {
        return None;
    }
    view.models.retain(|m| !m.id.trim().is_empty());
    (!view.models.is_empty()).then_some(view)
}

fn actions(state: &State) -> Vec<CommandAction> {
    let lang = state.settings.lang();
    let mut list = vec![
        CommandAction {
            id: "new-workspace".into(),
            label: tr(lang, "新しいワークスペース").into(),
            keywords: &["new workspace"],
            always_visible: true,
            checked: None,
            kind: ActionKind::NewWorkspace,
        },
        CommandAction {
            id: "add-project".into(),
            label: tr(lang, "プロジェクトを追加").into(),
            keywords: &["add project"],
            always_visible: false,
            checked: None,
            kind: ActionKind::AddProject,
        },
        CommandAction {
            id: "import-session".into(),
            label: tr(lang, import_session::TITLE).into(),
            keywords: &["import", "session", "terminal"],
            always_visible: true,
            checked: None,
            kind: ActionKind::ImportSession,
        },
        CommandAction {
            id: "open-settings".into(),
            label: tr(lang, "設定を開く").into(),
            keywords: &["open settings", "preferences"],
            always_visible: true,
            checked: None,
            kind: ActionKind::Settings,
        },
    ];
    if !state.focus_mode() {
        list.push(CommandAction {
            id: "toggle-sidebar".into(),
            label: tr(lang, "左サイドバーを切り替え").into(),
            keywords: &["toggle left sidebar"],
            always_visible: false,
            checked: None,
            kind: ActionKind::Sidebar,
        });
    }
    workspace_actions(state, &mut list);
    let mut add = |id: &str, sublist: Sublist, keywords: &'static [&'static str]| {
        list.push(CommandAction {
            id: id.into(),
            label: sublist.title(lang).into(),
            keywords,
            always_visible: true,
            checked: None,
            kind: ActionKind::Sublist(sublist),
        });
    };
    add(
        "change-theme",
        Sublist::Themes,
        &["change theme", "appearance"],
    );
    if selectable_models(state).is_some() {
        add(
            "switch-model",
            Sublist::Models,
            &["switch model", "change model"],
        );
    }
    if state.selected_workspace().is_some() {
        add(
            "search-files",
            Sublist::Files,
            &["search files", "find open quick path"],
        );
    }
    let location = plugin_shortcuts::location(state);
    for snapshot in &state.plugin_runtime_snapshots {
        let plugin_id = &snapshot.plugin_id;
        let name = plugin_name(state, plugin_id);
        for item in &snapshot.command_center_items {
            let runs = |action: &String| plugin_shortcuts::can_run(state, plugin_id, action);
            if !plugin_shortcuts::available(&item.context, &location)
                || !item.action.as_ref().is_none_or(runs)
            {
                continue;
            }
            list.push(CommandAction {
                id: format!("{plugin_id}:{}", item.id),
                label: item.title.clone(),
                keywords: &[],
                always_visible: true,
                checked: None,
                kind: ActionKind::Plugin {
                    plugin_id: plugin_id.clone(),
                    item_id: item.id.clone(),
                    name: name.to_owned(),
                    icon: item.icon.clone(),
                    action: item.action.clone(),
                    keywords: item.keywords.clone(),
                },
            });
        }
    }
    list
}

/// What a plugin is called next to something it contributes.
pub(crate) fn plugin_name<'a>(state: &'a State, plugin_id: &'a str) -> &'a str {
    let mut plugins = state.plugins.iter();
    plugins
        .find(|plugin| plugin.id == plugin_id)
        .map(|plugin| plugin.title.as_str())
        .filter(|title| !title.is_empty())
        .unwrap_or(plugin_id)
}

fn choices(state: &State, sublist: Sublist) -> Vec<CommandAction> {
    let lang = state.settings.lang();
    match sublist {
        Sublist::Themes => [
            (ThemePreference::Light, tr(lang, "ライト"), "light"),
            (ThemePreference::Dark, tr(lang, "ダーク"), "dark"),
            (ThemePreference::System, tr(lang, "システム"), "system"),
        ]
        .into_iter()
        .chain(VARIANTS.iter().map(|variant| {
            let theme = ThemePreference::Variant(variant.setting);
            (theme, tr(lang, variant.label), variant.setting.as_str())
        }))
        .map(|(theme, label, id)| CommandAction {
            id: format!("theme-{id}"),
            label: label.into(),
            keywords: match theme {
                ThemePreference::Light => &["light"],
                ThemePreference::Dark => &["dark"],
                ThemePreference::System => &["system", "auto"],
                ThemePreference::Variant(ThemeSetting::PureBlack) => &["pureBlack", "dark"],
                ThemePreference::Variant(_) => &["dark"],
                ThemePreference::Plugin { .. } => &[],
            },
            always_visible: true,
            checked: Some(state.theme_preference == theme),
            kind: ActionKind::Theme(theme),
        })
        .chain(
            plugin_themes::options(state)
                .into_iter()
                .map(|theme| CommandAction {
                    id: format!("theme-{}", theme.id),
                    label: theme.contribution.name,
                    keywords: &[],
                    always_visible: true,
                    checked: Some(plugin_themes::selected(state) == Some(theme.id.as_str())),
                    kind: ActionKind::PluginTheme(theme.id),
                }),
        )
        .collect(),
        Sublist::Models => {
            let Some(view) = selectable_models(state) else {
                return vec![];
            };
            view.models
                .into_iter()
                .map(|model| CommandAction {
                    id: format!("model-{}", model.id),
                    label: format!("{} › {}", view.provider_label, model.label),
                    keywords: &[],
                    always_visible: true,
                    checked: Some(view.model_id.as_ref() == Some(&model.id)),
                    kind: ActionKind::Model(model.id),
                })
                .collect()
        }
        Sublist::Files => unreachable!("file results are ranked by the host"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentMatch {
    id: String,
    pub(crate) title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandResult {
    Workspace {
        workspace_id: String,
        title: String,
        subtitle: String,
        agent: Option<AgentMatch>,
    },
    Archived {
        workspace_id: String,
        title: String,
        subtitle: String,
        entry: Box<HistoryEntry>,
    },
    /// Rows of the アーカイブ済み tab.
    ArchivedAgent(Box<HistoryEntry>),
    ShowArchivedAgents,
    ArchivedWorkspace(archived::ArchivedWorkspace),
    Action(CommandAction),
}

impl CommandResult {
    pub(crate) fn plugin_section(&self) -> Option<(&str, &str)> {
        match self {
            Self::Action(CommandAction {
                kind: ActionKind::Plugin {
                    plugin_id, name, ..
                },
                ..
            }) => Some((plugin_id, name)),
            _ => None,
        }
    }

    pub(crate) fn key(&self) -> String {
        match self {
            Self::Workspace { workspace_id, .. } => {
                format!("command-center-workspace-{workspace_id}")
            }
            Self::Archived { workspace_id, .. } => {
                format!("command-center-archived-{workspace_id}")
            }
            Self::ArchivedAgent(entry) => {
                format!("command-center-archived-agent-{}", entry.agent_id)
            }
            Self::ShowArchivedAgents => "command-center-show-all-archived-agents".into(),
            Self::ArchivedWorkspace(ws) => format!("command-center-archived-{}", ws.id),
            Self::Action(action) => format!("command-center-action-{}", action.id),
        }
    }
}

pub(crate) fn run_command(state: &mut State, result: &CommandResult, tx: &mut Tx) {
    if let CommandResult::Workspace {
        workspace_id,
        agent,
        ..
    } = result
    {
        let Some(center) = state.command_center.as_ref() else {
            return;
        };
        if center
            .rendered_workspaces
            .borrow()
            .get(workspace_id)
            .map(Option::as_deref)
            != Some(agent.as_ref().map(|a| a.id.as_str()))
        {
            return;
        }
    }
    if let CommandResult::Action(action) = result
        && let ActionKind::Sublist(sublist) = &action.kind
    {
        set_sublist(state, Some(*sublist), tx);
        return;
    }
    match result {
        CommandResult::ShowArchivedAgents => {
            archived::expand(state);
            reveal_active_command(state, tx);
            return;
        }
        // Without a session there is nothing to read, so restore it.
        CommandResult::ArchivedWorkspace(ws) if ws.agent.is_none() => {
            archived::unarchive(state, result);
            return;
        }
        _ => {}
    }
    close_command_center(state);
    match result {
        CommandResult::Workspace {
            workspace_id,
            agent: Some(agent),
            ..
        } => {
            state.page = Page::Workspace;
            select_agent(state, workspace_id, &agent.id);
        }
        CommandResult::Workspace { workspace_id, .. } => {
            sidebar_actions::open_workspace(state, workspace_id)
        }
        CommandResult::Archived { entry, .. } => {
            sidebar_actions::restore_history_entry(state, entry)
        }
        CommandResult::ArchivedAgent(entry)
        | CommandResult::ArchivedWorkspace(archived::ArchivedWorkspace {
            agent: Some(entry),
            ..
        }) => crate::internal_link::open_archived(state, entry),
        CommandResult::ShowArchivedAgents | CommandResult::ArchivedWorkspace(_) => unreachable!(),
        CommandResult::Action(action) => match &action.kind {
            ActionKind::Sublist(_) => unreachable!(),
            ActionKind::Plugin {
                plugin_id,
                item_id,
                action,
                ..
            } => {
                let sent = if let Some(action) = action {
                    plugin_shortcuts::run(state, plugin_id, action)
                } else {
                    let target = plugin_shortcuts::location(state);
                    let command = crate::bridge::BridgeCommand::SelectPluginCommand {
                        plugin_id: plugin_id.clone(),
                        item_id: item_id.clone(),
                        target,
                    };
                    let commands = state.bridge_commands.as_ref();
                    state.is_connected() && commands.is_some_and(|tx| tx.send(command).is_ok())
                };
                if !sent {
                    state.visible_error = Some(crate::state::VisibleError {
                        title: tr(
                            state.settings.lang(),
                            "プラグインの操作要求を送信できませんでした",
                        )
                        .into(),
                        message: tr(state.settings.lang(), "デーモンブリッジを利用できません")
                            .into(),
                    });
                }
            }
            ActionKind::Settings => crate::state::open_settings(state),
            ActionKind::Sidebar => crate::state::toggle_sidebar(state),
            ActionKind::Workspace(kind) => run_workspace_action(state, kind, tx),
            ActionKind::Theme(theme) => crate::state::set_theme_preference(state, *theme),
            ActionKind::PluginTheme(id) => plugin_themes::select(state, id),
            ActionKind::Model(id) => {
                composer::apply_change(state, composer::ConfigChange::Model(Some(id.clone())))
            }
            ActionKind::File(path) => sidebar_actions::open_timeline_file(state, path.clone()),
            ActionKind::NewWorkspace => sidebar_actions::new_workspace(state),
            ActionKind::AddProject => sidebar_actions::add_project(state),
            ActionKind::ImportSession => {
                state.open_import_session(ImportSessionSource::CommandCenter)
            }
        },
    }
}

// As in text-match.ts, punctuation and non-ASCII characters delimit words.
fn token_rank(token: &str, field: &str) -> Option<usize> {
    if field.starts_with(token) {
        return Some(0);
    }
    if field.contains(token) {
        let boundary = field.char_indices().any(|(i, c)| {
            !c.is_ascii_alphanumeric() && field[i + c.len_utf8()..].starts_with(token)
        });
        return Some(if boundary { 1 } else { 2 });
    }
    field
        .split_whitespace()
        .any(|word| {
            let mut chars = word.chars();
            token.chars().all(|c| chars.any(|ch| ch == c))
        })
        .then_some(3)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    // Prefix and word-start share a class. The sum ranks actions and breaks agent ties.
    class: usize,
    sum: usize,
}

fn score(tokens: &[&str], fields: &[&str], keywords: &[&str]) -> Option<Score> {
    tokens
        .iter()
        .try_fold(Score::default(), |mut score, token| {
            let visible = fields.iter().filter_map(|field| token_rank(token, field));
            let hidden = keywords
                .iter()
                .filter_map(|field| token_rank(token, field))
                .filter(|rank| *rank < 3);
            let rank = visible.chain(hidden).min()?;
            score.class = score.class.max(rank.saturating_sub(1));
            score.sum += rank;
            Some(score)
        })
}

fn workspace_match(
    workspace: &Workspace,
    tokens: &[&str],
    fields: &[&str; 2],
) -> Option<(usize, Option<AgentMatch>)> {
    let own = score(tokens, fields, &[]);
    if own.is_some_and(|s| s.class == 0) {
        return Some((0, None));
    }
    let best = workspace
        .agents
        .iter()
        .filter_map(|agent| {
            let title = agent.title.to_lowercase();
            let combined = score(tokens, &[fields[0], fields[1], &title], &[])?;
            if own.is_some_and(|s| s.class <= combined.class) {
                return None;
            }
            Some((combined, agent))
        })
        .min_by_key(|(s, a)| (*s, Reverse(iso_millis(&a.activity_at))));
    if let Some((s, a)) = best {
        return Some((
            s.class,
            Some(AgentMatch {
                id: a.id.clone(),
                title: a.title.clone(),
            }),
        ));
    }
    own.map(|s| (s.class, None))
}

pub(crate) fn command_results(state: &State) -> Vec<CommandResult> {
    let Some(center) = &state.command_center else {
        return vec![];
    };
    if center.sublist == Some(Sublist::Files) {
        let Some(files) = &center.files else {
            return vec![];
        };
        if !files.matches(state, center) {
            return vec![];
        }
        let FileStatus::Ready(paths) = &files.status else {
            return vec![];
        };
        return paths
            .iter()
            .map(|path| {
                CommandResult::Action(CommandAction {
                    id: format!("file-{}:{}-{path}", files.cwd.len(), files.cwd),
                    label: path.clone(),
                    keywords: &[],
                    always_visible: true,
                    checked: None,
                    kind: ActionKind::File(path.clone()),
                })
            })
            .collect();
    }
    if center.sublist.is_none() && center.tab == CommandTab::Archived {
        return archived::results(state);
    }
    let query = center.query.text.to_lowercase();
    let tokens: Vec<_> = query.split_whitespace().collect();
    let recent = tokens.is_empty() && center.tab == CommandTab::All;
    let mut results = Vec::new();
    if center.sublist.is_some() || center.tab != CommandTab::Workspaces {
        let mut matches = Vec::new();
        for action in center
            .sublist
            .map_or_else(|| actions(state), |sublist| choices(state, sublist))
        {
            if recent && !action.always_visible {
                continue;
            }
            let label = action.label.to_lowercase();
            let secondary = match &action.kind {
                ActionKind::Plugin { name, .. } => name.to_lowercase(),
                ActionKind::Model(id) => id.to_lowercase(),
                _ => String::new(),
            };
            let own_keywords: Vec<_> = match &action.kind {
                ActionKind::Plugin { keywords, .. } => {
                    keywords.iter().map(|word| word.to_lowercase()).collect()
                }
                _ => Vec::new(),
            };
            let mut keywords = action.keywords.to_vec();
            keywords.extend(own_keywords.iter().map(String::as_str));
            let fields = [label.as_str(), secondary.as_str()];
            let ranked = score(&tokens, &fields, &[])
                .map(|s| (false, s.sum))
                .or_else(|| score(&tokens, &fields, &keywords).map(|s| (true, s.sum)));
            if let Some(rank) = ranked {
                matches.push((rank, CommandResult::Action(action)));
            }
        }
        matches.sort_by_key(|(rank, _)| *rank);
        // Upstream ranks sections by their best match, then Actions (0) before
        // plugins (5), then plugin ID. Flatten once for both keys and rendering.
        let mut groups = std::collections::BTreeMap::new();
        for (rank, result) in matches {
            let group = result.plugin_section().map(|(id, _)| id.to_owned());
            groups
                .entry(group)
                .or_insert_with(|| (rank, Vec::new()))
                .1
                .push(result);
        }
        let mut sections: Vec<_> = groups.into_values().collect();
        sections.sort_by_key(|(rank, _)| *rank);
        for (_, section) in sections {
            results.extend(section);
        }
    }
    if center.sublist.is_some() || center.tab == CommandTab::Actions {
        return results;
    }
    let mut rows = Vec::new();
    for w in &state.workspaces {
        if tokens.is_empty() && w.background && !state.sidebar_layout.show_background {
            continue;
        }
        if recent && (w.id == state.selected_workspace || w.background) {
            continue;
        }
        let title = w.display_title();
        let subtitle = [
            w.project_name.as_str(),
            w.branch.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let Some((class, agent)) = workspace_match(
            w,
            &tokens,
            &[&title.to_lowercase(), &subtitle.to_lowercase()],
        ) else {
            continue;
        };
        let activity = w
            .activity_at
            .as_deref()
            .and_then(iso_millis)
            .or_else(|| {
                w.agents
                    .iter()
                    .filter(|a| state.sidebar_layout.show_background || !a.background)
                    .filter_map(|a| iso_millis(&a.activity_at))
                    .max()
            })
            .or_else(|| w.created_at.as_deref().and_then(iso_millis));
        rows.push((
            (class, agent.is_some(), Reverse(activity)),
            CommandResult::Workspace {
                workspace_id: w.id.clone(),
                title: title.to_owned(),
                subtitle,
                agent,
            },
        ));
    }
    rows.sort_by_key(|(rank, _)| *rank);
    let workspaces = rows.into_iter().map(|(_, row)| row);
    if recent {
        return workspaces.take(3).chain(results).collect();
    }
    results.extend(workspaces);
    if !tokens.is_empty() {
        results.extend(archived_results(state));
    }
    results
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveMetadata {
    pub at: String,
    pub name: Option<String>,
    pub project: String,
    pub branch: Option<String>,
}

struct FileSearch {
    cwd: String,
    query: String,
    connected: bool,
    status: FileStatus,
}

enum FileStatus {
    Debouncing(Instant),
    Waiting(Receiver<Result<Vec<String>, String>>),
    Ready(Vec<String>),
    Error(String),
}

impl FileSearch {
    fn matches(&self, state: &State, center: &CommandCenter) -> bool {
        self.connected == state.is_connected()
            && self.query == center.query.text
            && state
                .selected_workspace()
                .is_some_and(|w| w.path == self.cwd)
    }
}

impl CommandCenter {
    pub(crate) fn empty_message(&self, lang: Lang) -> String {
        if self.sublist != Some(Sublist::Files) {
            return tr(lang, "一致なし").into();
        }
        match self.files.as_ref().map(|search| &search.status) {
            Some(FileStatus::Error(message)) => {
                trf(lang, "ファイル検索に失敗しました（{0}）", &[message])
            }
            Some(FileStatus::Ready(_)) => tr(lang, "ファイルが見つかりません").into(),
            _ => tr(lang, "ファイルを検索中…").into(),
        }
    }
}

fn poll_files(state: &mut State, tx: &mut Tx) -> bool {
    let lang = state.settings.lang();
    let Some(workspace) = state.selected_workspace() else {
        set_sublist(state, None, tx);
        return true;
    };
    let connected = state.is_connected();
    let Some(center) = &state.command_center else {
        return false;
    };
    let changed = center
        .files
        .as_ref()
        .is_none_or(|files| !files.matches(state, center));
    if changed {
        // Drop the previous request's dedicated receiver before even starting the debounce.
        let query = center.query.text.clone();
        let delay = if query.trim().is_empty() {
            Duration::ZERO
        } else {
            Duration::from_millis(100)
        };
        let files = FileSearch {
            cwd: workspace.path.clone(),
            query,
            connected,
            status: if connected {
                FileStatus::Debouncing(Instant::now() + delay)
            } else {
                FileStatus::Error(tr(lang, "接続されていません").into())
            },
        };
        state.command_center.as_mut().unwrap().files = Some(files);
    }
    let Some(files) = state
        .command_center
        .as_mut()
        .and_then(|center| center.files.as_mut())
    else {
        return false;
    };
    files.status = match &files.status {
        FileStatus::Debouncing(due) => {
            let remaining = due.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                tx.wake_after(remaining);
                return changed;
            }
            let (reply, rx) = crate::bridge::ProjectReply::channel();
            let request = crate::bridge::BridgeCommand::SearchFiles {
                request_id: format!(
                    "{}{}",
                    crate::bridge::FILE_SEARCH_PREFIX,
                    paseo_client::new_request_id()
                ),
                cwd: files.cwd.clone(),
                query: files.query.clone(),
                reply,
            };
            if state
                .bridge_commands
                .as_ref()
                .is_some_and(|commands| commands.send(request).is_ok())
            {
                FileStatus::Waiting(rx)
            } else {
                FileStatus::Error(tr(lang, "リクエストを送信できません").into())
            }
        }
        FileStatus::Waiting(rx) => match rx.try_recv() {
            Ok(Ok(paths)) => FileStatus::Ready(paths),
            Ok(Err(message)) => FileStatus::Error(message),
            Err(TryRecvError::Disconnected) => {
                FileStatus::Error(tr(lang, "接続が切断されました").into())
            }
            Err(TryRecvError::Empty) => return false,
        },
        _ => return changed,
    };
    true
}

#[derive(Default)]
pub(crate) struct CommandHistory {
    /// `None` asks for nothing; an empty query lists the whole archive.
    query: Option<String>,
    pub(crate) due: Option<Instant>,
    request: Option<String>,
    archived_only: bool,
    pages: usize,
    archived_rows: usize,
    entries: Vec<HistoryEntry>,
    pub(crate) error: Option<String>,
}

fn archive_query(state: &State) -> Option<&str> {
    let center = state.command_center.as_ref()?;
    let query = center.query.text.trim();
    let asks = match center.tab {
        CommandTab::Actions => false,
        CommandTab::Archived => {
            archived::uses_history(state)
                && state.live_mode
                && (query.is_empty() || state.history_controls.search_supported)
        }
        _ => !query.is_empty() && state.history_controls.search_supported,
    };
    (asks && center.sublist.is_none() && state.is_connected()).then_some(query)
}

fn history_changed(state: &mut State) {
    let query = archive_query(state);
    let Some(center) = state.command_center.as_ref() else {
        return;
    };
    if center.history.query.as_deref() == query {
        return;
    }
    // Invalidate the request immediately, including while the next search is debouncing.
    let history = CommandHistory {
        query: query.map(str::to_owned),
        due: query.map(|query| {
            Instant::now() + Duration::from_millis(if query.is_empty() { 0 } else { 200 })
        }),
        ..Default::default()
    };
    if let Some(center) = &mut state.command_center {
        center.history = history;
    }
}

pub(crate) fn poll_command_history(state: &mut State, tx: &mut Tx) -> bool {
    archived::poll(state, tx) | poll_history_search(state, tx)
}

fn poll_history_search(state: &mut State, tx: &mut Tx) -> bool {
    // Re-evaluate support when a handshake or disconnect arrives with the overlay open.
    history_changed(state);
    if state
        .command_center
        .as_ref()
        .is_some_and(|c| c.sublist == Some(Sublist::Files))
    {
        return poll_files(state, tx);
    }
    let Some(center) = state.command_center.as_mut() else {
        return false;
    };
    let history = &mut center.history;
    let Some(due) = history.due else { return false };
    let remaining = due.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        tx.wake_after(remaining);
        return false;
    }
    history.due = None;
    history.archived_only = state.row_actions.archived_agents_filter;
    fetch_history_page(state, None);
    true
}

pub(crate) fn fetch_history_page(state: &mut State, cursor: Option<String>) {
    let Some(center) = state.command_center.as_mut() else {
        return;
    };
    let history = &mut center.history;
    let mut query = crate::bridge::HistoryQuery::new(
        history.query.as_deref().unwrap_or_default(),
        cursor,
        None,
    );
    query.archived_only = history.archived_only;
    let id = query.request_id.clone();
    if state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(crate::bridge::BridgeCommand::FetchHistoryPage(query))
            .is_ok()
    }) {
        history.request = Some(id);
        history.pages += 1;
    }
}

pub(crate) fn pending_history<'a>(
    state: &'a mut State,
    id: &str,
) -> Option<&'a mut CommandHistory> {
    let history = &state.command_center.as_ref()?.history;
    if history.request.as_deref() != Some(id) || history.query.as_deref() != archive_query(state) {
        return None;
    }
    Some(&mut state.command_center.as_mut()?.history)
}

impl CommandHistory {
    pub(crate) fn finish(&mut self, entries: Vec<HistoryEntry>) -> bool {
        const MAX_ROWS: usize = 200;
        const MAX_PAGES: usize = 5;

        self.request = None;
        // Count archived agents before filtering detached rows and grouping by workspace.
        let archived = entries.into_iter().filter(|entry| entry.archived);
        for mut entry in archived.take(MAX_ROWS - self.archived_rows) {
            self.archived_rows += 1;
            let Some(archive) = &entry.archive else {
                continue;
            };
            if entry
                .workspace_id
                .as_ref()
                .is_none_or(|id| id.trim().is_empty())
            {
                continue;
            }
            // The bridge marks null workspaceName as detached. For palette restores
            // the workspace ID suffices and archived_results uses the cwd basename.
            if archive.name.is_none() {
                entry.has_workspace_placement = true;
            }
            if entry.has_workspace_placement {
                self.entries.push(entry);
            }
        }
        self.entries.sort_by_cached_key(|entry| {
            Reverse(entry.archive.as_ref().and_then(|a| iso_millis(&a.at)))
        });
        let mut seen = std::collections::HashSet::new();
        self.entries
            .retain(|entry| seen.insert(entry.workspace_id.clone()));
        !self.archived_only && self.pages < MAX_PAGES && self.archived_rows < MAX_ROWS
    }
}

fn archived_results(state: &State) -> Vec<CommandResult> {
    archived_entries(state)
        .into_iter()
        .map(
            |(title, subtitle, workspace_id, entry)| CommandResult::Archived {
                workspace_id,
                title,
                subtitle,
                entry,
            },
        )
        .collect()
}

/// (Title, subtitle, workspace ID, session) for each archived workspace the history found.
fn archived_entries(state: &State) -> Vec<(String, String, String, Box<HistoryEntry>)> {
    let Some(center) = &state.command_center else {
        return Vec::new();
    };
    let query = archive_query(state);
    if query.is_none() || query != center.history.query.as_deref() {
        return Vec::new();
    }
    // The host already matched the query. Recheck active IDs on every projection.
    let active: std::collections::HashSet<_> = state.workspaces.iter().map(|w| &w.id).collect();
    center
        .history
        .entries
        .iter()
        .filter_map(|entry| {
            let workspace_id = entry.workspace_id.as_ref()?;
            if active.contains(workspace_id) {
                return None;
            }
            let archive = entry.archive.as_ref()?;
            let title = archive
                .name
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| entry.cwd.rsplit(['/', '\\']).find(|s| !s.is_empty()))
                .unwrap_or(workspace_id);
            let subtitle = match archive.branch.as_deref().filter(|s| !s.is_empty()) {
                Some(branch) => format!("{} · {branch}", archive.project),
                None => archive.project.clone(),
            };
            Some((
                title.to_owned(),
                subtitle,
                workspace_id.clone(),
                Box::new(entry.clone()),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_center_renders_english_tabs_and_actions() {
        let mut state = State::default();
        state.settings.set_language("en");
        toggle_command_center(&mut state);
        let mut rt =
            rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        let tree = rt.accessibility_tree();
        for (key, label) in [
            ("command-center-tab-all", "All"),
            ("command-center-tab-actions", "Actions"),
            ("command-center-action-new-workspace", "New workspace"),
        ] {
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, node)| node.author_id() == Some(key) && node.label() == Some(label)),
                "{key}"
            );
        }
    }

    #[test]
    fn plugin_commands_follow_live_snapshots_and_workspace_selection() {
        let mut state = State::default();
        state.plugins[0].title = "Acme Tools".into();
        let plugin_id = state.plugins[0].id.clone();
        state
            .plugin_runtime_snapshots
            .push(crate::state::PluginRuntimeSnapshot {
                plugin_id: plugin_id.clone(),
                command_center_items: vec![paseo_plugin_ui::CommandCenterItemContribution {
                    id: "inspect".into(),
                    title: "Inspect counter".into(),
                    icon: None,
                    context: "workspace".into(),
                    action: None,
                    keywords: Vec::new(),
                }],
                ..Default::default()
            });
        toggle_command_center(&mut state);
        let listed = |state: &State| {
            command_results(state)
                .iter()
                .any(|result| result.key() == format!("command-center-action-{plugin_id}:inspect"))
        };
        assert!(listed(&state));
        let mut other = state.plugin_runtime_snapshots[0].clone();
        state.plugin_runtime_snapshots[0].command_center_items[0].title = "Counter inspect".into();
        other.plugin_id = "zz-other".into();
        other.command_center_items[0].title = "Inspect".into();
        let mut extra = other.command_center_items[0].clone();
        extra.id = "more".into();
        extra.title = "Reinspect".into();
        other.command_center_items.push(extra);
        state.plugin_runtime_snapshots.insert(0, other);
        let results = command_results(&state);
        let first = results
            .iter()
            .position(|r| r.plugin_section().is_some())
            .unwrap();
        assert!(matches!(results[first - 1], CommandResult::Action(_)));
        assert_eq!(
            results[first].plugin_section(),
            Some((plugin_id.as_str(), "Acme Tools"))
        );
        state.command_center.as_mut().unwrap().query.text = "inspect".into();
        let results = command_results(&state);
        let ids: Vec<_> = results
            .iter()
            .filter_map(|r| r.plugin_section().map(|s| s.0))
            .collect();
        assert_eq!(ids, ["zz-other", "zz-other", plugin_id.as_str()]);
        state.command_center.as_mut().unwrap().query.text = "ACME counter".into();
        assert!(listed(&state));
        state.command_center.as_mut().unwrap().query.text = "unrelated".into();
        assert!(!listed(&state));
        state.command_center.as_mut().unwrap().query.text.clear();
        state.selected_workspace.clear();
        assert!(!listed(&state));
    }

    #[test]
    fn workspace_visibility_pin_branch_and_label_assignment() {
        use WorkspaceAction::*;
        let mut state = State::default();
        let id = state.selected_workspace.clone();
        let workspace = state.workspaces.iter_mut().find(|w| w.id == id).unwrap();
        workspace.pinned_at = None;
        workspace.branch = Some("main".into());
        crate::sidebar_labels::scene(&mut state, &id, false);
        toggle_command_center(&mut state);

        let visible = |state: &State, kind: WorkspaceAction| {
            command_results(state)
                .into_iter()
                .find_map(|result| match result {
                    CommandResult::Action(action)
                        if action.kind == ActionKind::Workspace(kind.clone()) =>
                    {
                        Some(action)
                    }
                    _ => None,
                })
        };
        let label = Label("test".into());
        assert!(visible(&state, NewAgent).is_some());
        let pin = visible(&state, Pin(true)).unwrap();
        let queries = [Rename, CopyPath, CopyBranch, Archive, label.clone()];
        for kind in &queries {
            assert!(visible(&state, kind.clone()).is_none());
        }
        let mut tx = Tx::default();
        run_workspace_action(&mut state, &Pin(true), &mut tx);
        let unpin = visible(&state, Pin(false)).unwrap();
        assert_eq!(pin.id, unpin.id);
        assert_ne!(pin.label, unpin.label);
        state.row_actions.pinning = false;
        state.command_center.as_mut().unwrap().tab = CommandTab::Actions;
        assert!(visible(&state, Pin(false)).is_none());
        for kind in queries {
            assert!(visible(&state, kind).is_some());
        }
        assert_eq!(visible(&state, label.clone()).unwrap().checked, Some(true));
        assert!(state.row_menu.is_none());
        run_workspace_action(&mut state, &label, &mut tx);
        assert_eq!(visible(&state, label.clone()).unwrap().checked, Some(false));
        run_workspace_action(&mut state, &label, &mut tx);
        assert_eq!(visible(&state, label).unwrap().checked, Some(true));

        for branch in [None, Some(" HEAD ".into()), Some(" ".into())] {
            state
                .workspaces
                .iter_mut()
                .find(|w| w.id == id)
                .unwrap()
                .branch = branch;
            assert!(visible(&state, CopyBranch).is_none());
        }
        state.selected_workspace.clear();
        assert!(
            !actions(&state)
                .iter()
                .any(|action| matches!(action.kind, ActionKind::Workspace(_)))
        );
    }

    fn choose(state: &mut State, id: &str) {
        let result = command_results(state)
            .into_iter()
            .find(|r| {
                matches!(r,
                    CommandResult::Action(action) if action.id == id
                )
            })
            .unwrap_or_else(|| panic!("missing action {id}"));
        run_command(state, &result, &mut Tx::default());
    }

    #[test]
    fn pane_commands_are_searchable_and_dispatch_in_the_workspace() {
        let mut state = State::default();
        toggle_command_center(&mut state);
        state.command_center.as_mut().unwrap().tab = CommandTab::Actions;
        let labels: Vec<_> = command_results(&state)
            .into_iter()
            .filter_map(|row| match row {
                CommandResult::Action(action)
                    if matches!(action.kind, ActionKind::Workspace(WorkspaceAction::Pane(_))) =>
                {
                    Some(action.label)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            labels,
            [
                "右にペインを分割",
                "下にペインを分割",
                "左のペインにフォーカス",
                "右のペインにフォーカス",
                "上のペインにフォーカス",
                "下のペインにフォーカス",
                "タブを左に移動",
                "タブを右に移動",
                "タブを上に移動",
                "タブを下に移動",
                "ペインを閉じる",
            ]
        );
        choose(&mut state, "split-pane-right");
        assert!(state.command_center.is_none());
        assert_eq!(
            state.selected_workspace_layout().unwrap().panes().count(),
            2
        );
        for (query, id) in [
            ("focus pane left", "focus-pane-left"),
            ("タブを右に移動", "move-tab-right"),
            ("ペインを閉じる", "close-pane"),
        ] {
            toggle_command_center(&mut state);
            state.command_center.as_mut().unwrap().query = TextEdit::new(query);
            choose(&mut state, id);
            assert!(state.command_center.is_none());
        }
        assert_eq!(
            state.selected_workspace_layout().unwrap().panes().count(),
            2
        );
        let mut rt = rune::Runtime::new(
            state,
            crate::spec().view,
            (1280., 800.),
            rune::Env::default(),
        );
        rt.frame(0.);
        rt.click("tab-archive");
        assert_eq!(
            rt.state
                .selected_workspace_layout()
                .unwrap()
                .panes()
                .count(),
            1
        );
        assert_eq!(rt.state.selected_workspace_tabs().len(), 1);
    }

    #[test]
    fn bulk_selection_hides_single_workspace_archive() {
        let mut state = State::default();
        let id = state.selected_workspace.clone();
        let offered = |state: &State| actions(state).iter().any(|a| a.id == "archive-workspace");
        assert!(offered(&state));
        assert!(crate::sidebar_archive::press(&mut state, &id, true));
        assert!(!offered(&state));
    }

    #[test]
    fn focus_mode_hides_sidebar_toggle() {
        let mut state = State::default();
        let offered = |state: &State| actions(state).iter().any(|a| a.id == "toggle-sidebar");
        assert!(offered(&state));
        state.toggle_focus_mode();
        assert!(!offered(&state));
    }

    #[test]
    fn global_visibility_and_workspace_requirements() {
        let mut state = State::default();
        state.selected_workspace.clear();
        toggle_command_center(&mut state);
        let ids = |state: &State| {
            command_results(state)
                .into_iter()
                .filter_map(|result| match result {
                    CommandResult::Action(a) => Some(a.id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&state),
            [
                "new-workspace",
                "import-session",
                "open-settings",
                "change-theme"
            ]
        );
        state.command_center.as_mut().unwrap().query = TextEdit::new("toggle left");
        assert_eq!(ids(&state), ["toggle-sidebar"]);
        let before = state.sidebar_open;
        choose(&mut state, "toggle-sidebar");
        assert_ne!(state.sidebar_open, before);
        toggle_command_center(&mut state);
        choose(&mut state, "open-settings");
        assert_eq!(state.page, Page::Settings);
    }

    #[test]
    fn marked_choices_apply_to_theme_and_draft() {
        let mut state = State::default();
        toggle_command_center(&mut state);
        choose(&mut state, "change-theme");
        assert!(command_results(&state).iter().any(|r| matches!(r,
            CommandResult::Action(action) if action.checked == Some(true)
                && action.kind == ActionKind::Theme(state.theme_preference)
        )));
        state.command_center.as_mut().unwrap().query = TextEdit::new("dark");
        assert_eq!(command_results(&state).len(), 1 + VARIANTS.len());
        choose(&mut state, "theme-dark");
        assert_eq!(state.theme_preference, ThemePreference::Dark);
        assert!(state.command_center.is_none());

        toggle_command_center(&mut state);
        choose(&mut state, "new-agent");
        toggle_command_center(&mut state);
        choose(&mut state, "switch-model");
        state.command_center.as_mut().unwrap().query = TextEdit::new("haiku");
        choose(&mut state, "model-claude-haiku-5-5");
        assert_eq!(
            composer::controls_view(&state).unwrap().model_id.as_deref(),
            Some("claude-haiku-5-5")
        );
        toggle_command_center(&mut state);
        choose(&mut state, "switch-model");
        assert!(command_results(&state).iter().any(|r| matches!(r,
            CommandResult::Action(action) if action.id == "model-claude-haiku-5-5" && action.checked == Some(true)
        )));
        state.compose.clear_test_catalogs();
        assert!(!actions(&state).iter().any(|a| a.id == "switch-model"));
    }

    #[test]
    fn file_search_invalidates_before_debounce_and_opens_in_host_order() {
        use crate::bridge::BridgeCommand;
        let mut state = State::default();
        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        state.history_controls.search_supported = true;
        toggle_command_center(&mut state);
        choose(&mut state, "search-files");
        let BridgeCommand::SearchFiles {
            request_id: first,
            query,
            cwd,
            reply: stale,
        } = received.try_recv().unwrap()
        else {
            panic!()
        };
        assert!(query.is_empty());
        assert_eq!(cwd, state.selected_workspace().unwrap().path);
        let mut tx = Tx::default();
        let start = Instant::now();
        state.command_center.as_mut().unwrap().query = TextEdit::new("rs");
        command_query_changed(&mut state, &mut tx);
        stale.send(Ok(vec!["stale.rs".into()]));
        assert!(command_results(&state).is_empty());
        assert!(received.try_recv().is_err());
        let center = state.command_center.as_mut().unwrap();
        assert!(center.history.due.is_none());
        let FileStatus::Debouncing(due) = &mut center.files.as_mut().unwrap().status else {
            panic!()
        };
        assert!(*due >= start + Duration::from_millis(100));
        *due = Instant::now();
        assert!(poll_command_history(&mut state, &mut tx));
        let BridgeCommand::SearchFiles {
            request_id,
            query,
            reply,
            ..
        } = received.try_recv().unwrap()
        else {
            panic!()
        };
        assert_ne!(first, request_id);
        assert_eq!(query, "rs");
        reply.send(Ok(vec!["z.rs".into(), "a.rs".into()]));
        assert!(poll_command_history(&mut state, &mut tx));
        let results = command_results(&state);
        assert_eq!(active_command_index(&state, &results), Some(0));
        choose_active_command(&mut state, &mut tx);
        let tab = crate::state::WorkspaceTab::File {
            path: "z.rs".into(),
        };
        assert_eq!(
            state.active_tab,
            crate::state::ActiveTab::Other(tab.clone())
        );
        assert!(state.file_tab("z.rs").is_some());
        assert!(
            state
                .selected_workspace_tabs()
                .contains(&crate::state::WorkspaceTabSlot::Other(tab))
        );
        assert!(state.outgoing_actions.is_empty());
    }

    #[test]
    fn ranks_and_combines_tokens() {
        for (field, rank) in [
            ("abc", Some(0)),
            ("xabc-abc", Some(1)),
            ("xabc", Some(2)),
            ("axbyc", Some(3)),
            ("ax byc", None),
        ] {
            assert_eq!(token_rank("abc", field), rank);
        }
        assert_eq!(
            score(&["lab", "dsgn", "as"], &["label as", "design"], &[]),
            Some(Score { class: 2, sum: 4 })
        );
        assert_eq!(score(&["lab", "dsgn"], &["label"], &["design"]), None);
        assert_eq!(
            score(&["lab", "des"], &["label"], &["design"]).unwrap().sum,
            0
        );
    }

    #[test]
    fn typed_search_matches_a_hidden_background_agent_title() {
        let mut state = State::default();
        state.workspaces.truncate(1);
        let agent = &mut state.workspaces[0].agents[0];
        agent.background = true;
        agent.title = "bgneedle".into();
        let id = agent.id.clone();
        toggle_command_center(&mut state);
        state.command_center.as_mut().unwrap().query = TextEdit::new("bgneedle");
        assert!(matches!(command_results(&state).as_slice(), [
            CommandResult::Workspace { agent: Some(found), .. }
        ] if found.id == id));
    }

    #[test]
    fn typed_search_includes_background_even_when_navigation_hides_it() {
        let mut state = State::default();
        state.workspaces.truncate(2);
        let row = &mut state.workspaces[1];
        row.background = true;
        row.title = Some("hiddenneedle".into());
        let id = row.id.clone();
        toggle_command_center(&mut state);
        let contains = |s: &State| {
            command_results(s).iter().any(|result| {
                matches!(
                    result,
                    CommandResult::Workspace { workspace_id, .. } if workspace_id == &id
                )
            })
        };
        state.command_center.as_mut().unwrap().tab = CommandTab::Workspaces;
        for show in [false, true] {
            state.sidebar_layout.show_background = show;
            assert_eq!(
                crate::workspace_switcher::candidates(&state).contains(&id),
                show
            );
            assert_eq!(
                crate::shortcuts::sidebar_workspace_order(&state).contains(&id),
                show
            );
            for text in ["", "hiddenneedle"] {
                state.command_center.as_mut().unwrap().query = TextEdit::new(text);
                assert_eq!(contains(&state), show || !text.is_empty());
            }
            state.command_center.as_mut().unwrap().query = TextEdit::new("");
        }
        state.command_center.as_mut().unwrap().tab = CommandTab::All;
        assert!(!contains(&state));
    }

    #[test]
    fn combined_match_uses_one_agent_and_requires_better_class() {
        let state = State::default();
        let w = &state.workspaces[0];
        let fields = ["awayuki", "project · main"];
        assert!(workspace_match(w, &["review", "author"], &fields).is_none());
        let agent = |tokens: &[&str], fields: &[&str; 2]| {
            workspace_match(w, tokens, fields).unwrap().1.map(|a| a.id)
        };
        assert_eq!(
            agent(&["main", "review"], &fields).as_deref(),
            Some("agent-review")
        );
        assert_eq!(agent(&["book"], &fields).as_deref(), Some("agent-claude"));
        assert_eq!(agent(&["book"], &["my book", ""]), None);
        assert_eq!(
            agent(&["book"], &["mybook", ""]).as_deref(),
            Some("agent-claude")
        );
    }

    #[test]
    fn agent_ties_use_sum_then_activity_and_enter_rechecks_the_target() {
        let mut state = State::default();
        state.workspaces.truncate(1);
        let agents = &mut state.workspaces[0].agents;
        agents[0].title = "my needle".into();
        agents[1].title = "needle".into();
        toggle_command_center(&mut state);
        state.command_center.as_mut().unwrap().query = TextEdit::new("needle");
        let results = command_results(&state);
        assert!(matches!(results.as_slice(), [
            CommandResult::Workspace { agent: Some(agent), .. }
        ] if agent.id == "agent-review"));
        assert_eq!(active_command_index(&state, &results), Some(0));

        state
            .command_center
            .as_ref()
            .unwrap()
            .remember_targets(&results);
        state.command_center.as_mut().unwrap().following_first = false;
        // Equal scores now favor the newer agent, but it hasn't been highlighted yet.
        state.workspaces[0].agents[0].title = "needle".into();
        assert!(matches!(command_results(&state).as_slice(), [
            CommandResult::Workspace { agent: Some(agent), .. }
        ] if agent.id == "agent-claude"));
        choose_active_command(&mut state, &mut Tx::default());
        assert!(state.command_center.is_some());
        let mut changed = command_results(&state);
        let mut other = changed[0].clone();
        if let CommandResult::Workspace { workspace_id, .. } = &mut other {
            *workspace_id = "other".into();
        }
        changed.insert(0, other);
        assert_eq!(active_command_index(&state, &changed), Some(1));
        state
            .command_center
            .as_ref()
            .unwrap()
            .remember_targets(&changed);
        choose_active_command(&mut state, &mut Tx::default());
        assert!(state.command_center.is_none());
    }

    #[test]
    fn action_keywords_match_across_tokens_but_must_be_contiguous() {
        let mut state = State::default();
        toggle_command_center(&mut state);
        let center = state.command_center.as_mut().unwrap();
        center.tab = CommandTab::Actions;
        center.query = TextEdit::new(" Project  ADD ");
        assert!(matches!(command_results(&state).as_slice(), [
            CommandResult::Action(action)
        ] if action.kind == ActionKind::AddProject));
        state.command_center.as_mut().unwrap().query = TextEdit::new("prjct");
        assert!(command_results(&state).is_empty());
    }

    #[test]
    fn class_then_source_then_activity() {
        let mut state = State::default();
        toggle_command_center(&mut state);
        state.command_center.as_mut().unwrap().query.text = "  BoOk  ".into();
        state.workspaces.truncate(5);
        for (i, title) in ["agent", "mybook", "my book", "book", "boxok"]
            .iter()
            .enumerate()
        {
            let w = &mut state.workspaces[i];
            w.title = Some(title.to_string());
            w.activity_at = Some(format!("2026-12-0{}T00:00:00Z", 5 - i));
        }
        let results = command_results(&state);
        let titles: Vec<_> = results
            .iter()
            .filter_map(|r| match r {
                CommandResult::Workspace { title, .. } => Some(title.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(titles, ["my book", "book", "agent", "mybook", "boxok"]);
    }
}
