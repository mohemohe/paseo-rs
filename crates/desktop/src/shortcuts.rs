//! Desktop shortcut dispatch, shared by root preview and the application fallback.
use crate::{
    State,
    composer::{self, ConfigChange},
    sidebar_actions,
    state::{self, ActiveTab, Page, PaneDirection, ShellMenu, WorkspaceTab},
    workspace_switcher,
};
use rune::{Chord, Key, KeyEvent, Tx};
use std::sync::LazyLock;

pub(crate) fn sidebar_workspace_order(state: &State) -> Vec<String> {
    crate::sidebar_layout::projected_blocks(state, false)
        .into_iter()
        .flat_map(|block| block.rows.leading.into_iter().chain(block.rows.visible))
        .map(|w| w.id.clone())
        .collect()
}

fn adjacent(state: &mut State, reverse: bool) {
    let rows: Vec<_> = crate::sidebar_layout::blocks(state)
        .into_iter()
        .flat_map(|block| block.rows.leading.into_iter().chain(block.rows.visible))
        .map(|w| w.id.clone())
        .collect();
    let n = rows.len();
    if n == 0 {
        return;
    }
    let current = rows.iter().position(|id| *id == state.selected_workspace);
    let index = if reverse {
        (current.unwrap_or(0) + n - 1) % n
    } else {
        current.map_or(0, |i| (i + 1) % n)
    };
    sidebar_actions::open_workspace(state, &rows[index]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneAction {
    Split(PaneDirection),
    FocusPane(PaneDirection),
    MoveTab(PaneDirection),
    ClosePane,
}

impl PaneAction {
    pub(crate) fn run(self, state: &mut State) {
        match self {
            Self::Split(dir) => state.split_pane(dir),
            Self::FocusPane(dir) => state.focus_adjacent_pane(dir),
            Self::MoveTab(dir) => state.move_active_tab_to_adjacent_pane(dir),
            Self::ClosePane => state.close_pane(),
        };
    }
}

pub(crate) fn panes_available(state: &State) -> bool {
    state.page == Page::Workspace
        && state.selected_workspace().is_some()
        && state.selected_workspace_layout().is_some_and(|layout| {
            matches!(layout.root, state::SplitNode::Group { .. })
                || !matches!(
                    state.active_tab,
                    ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
                )
        })
}

pub(crate) struct PaneBinding {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) chord: Chord,
    pub(crate) action: PaneAction,
}

// Keep command search, help, settings and the macOS keyboard map in sync.
pub(crate) static PANE_BINDINGS: LazyLock<Vec<PaneBinding>> = LazyLock::new(|| {
    use PaneAction::*;
    use PaneDirection::*;
    [
        (
            "split-pane-right",
            "右にペインを分割",
            "mod+backslash",
            Split(Right),
        ),
        (
            "split-pane-down",
            "下にペインを分割",
            "mod+shift+backslash",
            Split(Down),
        ),
        (
            "focus-pane-left",
            "左のペインにフォーカス",
            "mod+shift+left",
            FocusPane(Left),
        ),
        (
            "focus-pane-right",
            "右のペインにフォーカス",
            "mod+shift+right",
            FocusPane(Right),
        ),
        (
            "focus-pane-up",
            "上のペインにフォーカス",
            "mod+shift+up",
            FocusPane(Up),
        ),
        (
            "focus-pane-down",
            "下のペインにフォーカス",
            "mod+shift+down",
            FocusPane(Down),
        ),
        (
            "move-tab-left",
            "タブを左に移動",
            "mod+alt+shift+left",
            MoveTab(Left),
        ),
        (
            "move-tab-right",
            "タブを右に移動",
            "mod+alt+shift+right",
            MoveTab(Right),
        ),
        (
            "move-tab-up",
            "タブを上に移動",
            "mod+alt+shift+up",
            MoveTab(Up),
        ),
        (
            "move-tab-down",
            "タブを下に移動",
            "mod+alt+shift+down",
            MoveTab(Down),
        ),
        ("close-pane", "ペインを閉じる", "mod+shift+w", ClosePane),
    ]
    .into_iter()
    .map(|(id, label, spec, action)| PaneBinding {
        id,
        label,
        chord: Chord::parse(spec).unwrap(),
        action,
    })
    .collect()
});

enum Action {
    Pane(&'static PaneBinding),
    Workspace(usize),
    Adjacent(bool),
    Switch(bool),
    Pin,
    Project,
    Settings,
    Theme,
    NewTab,
    Draft,
    AdjacentTab(isize),
    Tab(usize),
    Close,
    SaveFile,
    Focus,
    Explorer,
    ModelMenu,
    CycleThinking,
    CycleMode,
    Find,
}

// These commands are dispatched by lib.rs only after focused controls decline them.
pub(crate) const COMMAND_CENTER: char = 'k';
pub(crate) const SIDEBAR: char = 'b';
pub(crate) const NEW_WORKSPACE: char = 'n';
pub(crate) const COMPOSER: char = 'l';
const INDEX_KEYS: usize = 9;

use Action::*;
static BINDINGS: LazyLock<Vec<(Chord, Action)>> = LazyLock::new(|| {
    let mut bindings = [
        ("ctrl+tab", Switch(false)),
        ("ctrl+shift+tab", Switch(true)),
        ("mod+[", Adjacent(true)),
        ("mod+]", Adjacent(false)),
        ("mod+shift+p", Pin),
        ("mod+o", Project),
        ("mod+,", Settings),
        ("mod+alt+t", Theme),
        ("mod+t", NewTab),
        ("mod+shift+a", Draft),
        ("mod+shift+[", AdjacentTab(-1)),
        ("mod+shift+]", AdjacentTab(1)),
        ("mod+w", Close),
        ("mod+s", SaveFile),
        ("mod+shift+f", Focus),
        ("mod+e", Explorer),
        ("mod+/", ModelMenu),
        ("mod+shift+/", CycleThinking),
        ("shift+tab", CycleMode),
        ("mod+f", Find),
    ]
    .into_iter()
    .map(|(spec, action)| (Chord::parse(spec).unwrap(), action))
    .collect::<Vec<_>>();
    if cfg!(target_os = "macos") {
        bindings.extend(
            PANE_BINDINGS
                .iter()
                .map(|binding| (binding.chord, Pane(binding))),
        );
    }
    for n in 1..=INDEX_KEYS {
        bindings.push((Chord::parse(&format!("mod+{n}")).unwrap(), Workspace(n - 1)));
        bindings.push((Chord::parse(&format!("mod+alt+{n}")).unwrap(), Tab(n - 1)));
    }
    bindings
});

/// Use the same platform-specific labels as Rune menus. Group by upstream
/// core-actions/internal/sections.ts and collapse the two indexed shortcuts.
pub(crate) fn help_rows() -> Vec<(&'static str, &'static str, String)> {
    const GENERAL: &str = "一般";
    const WORKSPACES: &str = "プロジェクト＆ワークスペース";
    const TABS: &str = "タブ＆ペイン";
    const LAYOUT: &str = "レイアウト";
    const INPUT: &str = "エージェント入力";
    let primary = |key| Chord::parse(&format!("mod+{key}")).unwrap().label();
    let mut rows = vec![
        (
            GENERAL,
            "コマンドセンターを切り替え",
            primary(COMMAND_CENTER),
        ),
        (WORKSPACES, "新しいワークスペース", primary(NEW_WORKSPACE)),
        (
            WORKSPACES,
            "ワークスペースをアーカイブ",
            Chord::parse("mod+shift+backspace").unwrap().label(),
        ),
        (WORKSPACES, "アーカイブを取り消す", primary('z')),
        (LAYOUT, "左サイドバーを切り替え", primary(SIDEBAR)),
        (INPUT, "メッセージ入力にフォーカス", primary(COMPOSER)),
        (
            INPUT,
            "エージェントを中断",
            Chord::parse("escape").unwrap().label(),
        ),
    ];
    for (chord, action) in BINDINGS.iter() {
        let (section, label) = match action {
            ModelMenu => (INPUT, "モデルメニューを切り替え"),
            CycleThinking => (INPUT, "推論レベルを順に切り替え"),
            CycleMode => (INPUT, "モードを順に切り替え"),
            Find => (GENERAL, "タイムラインを検索"),
            Settings => (GENERAL, "設定を切り替え"),
            Theme => (GENERAL, "テーマを順に切り替え"),
            Project => (WORKSPACES, "プロジェクトを開く"),
            Switch(false) => (WORKSPACES, "最近のワークスペースを切り替え"),
            Switch(true) => (WORKSPACES, "最近のワークスペースを切り替え（逆順）"),
            Workspace(0) => (WORKSPACES, "ワークスペースにジャンプ"),
            Adjacent(true) => (WORKSPACES, "前のワークスペース"),
            Adjacent(false) => (WORKSPACES, "次のワークスペース"),
            Pin => (WORKSPACES, "ピン留めを切り替え"),
            Pane(binding) => (TABS, binding.label),
            NewTab => (TABS, "新しいタブ"),
            Draft => (TABS, "新しいエージェント"),
            Close => (TABS, "現在のタブを閉じる"),
            SaveFile => (TABS, "ファイルを保存"),
            Tab(0) => (TABS, "タブにジャンプ"),
            Workspace(_) | Tab(_) => continue,
            AdjacentTab(delta) if *delta < 0 => (TABS, "前のタブ"),
            AdjacentTab(_) => (TABS, "次のタブ"),
            Explorer => (LAYOUT, "サイドパネルを切り替え"),
            Focus => (LAYOUT, "フォーカスモードを切り替え"),
        };
        let mut keys = chord.label();
        if matches!(action, Workspace(_) | Tab(_)) {
            keys.push_str(&format!("–{INDEX_KEYS}"));
        }
        rows.push((section, label, keys));
    }
    let sections = [GENERAL, WORKSPACES, TABS, LAYOUT, INPUT];
    rows.sort_by_key(|(section, _, _)| sections.iter().position(|s| s == section));
    rows
}

pub(crate) fn tab_confirming(tx: &Tx) -> bool {
    // Rune traps focus in the mounted tab archive dialog.
    tx.focus_within("tab-confirm-layer")
}

// Upstream resolveNextChoiceId treats a missing selection as the first choice.
fn next_choice<'a>(
    mut ids: impl ExactSizeIterator<Item = &'a str> + Clone,
    selected: Option<&str>,
) -> Option<String> {
    let count = ids.len();
    if count < 2 {
        return None;
    }
    let current = ids.clone().position(|id| Some(id) == selected).unwrap_or(0);
    ids.nth((current + 1) % count).map(str::to_owned)
}

pub(crate) fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape && state.compose.lightbox.take().is_some() {
        return true;
    }
    if state.support.dialog.is_some()
        || state.command_center.is_some()
        || state.commit_dialog.is_some()
        || (state.page == Page::Schedules
            && (state.schedules.form.is_some() || state.schedules.pending_delete.is_some()))
        || (state.page == Page::Workspace
            && state.explorer_open
            && state
                .explorer_model()
                .is_some_and(|m| m.pending_delete.is_some()))
        || tx.focus_within("explorer-delete-layer")
        || tab_confirming(tx)
        || tx.focus_within("tab-rename-dialog-layer")
        || crate::sidebar_archive::confirming(state)
    {
        state.switcher = None;
        // Declining ⌘W lets macOS close the window.
        return state.page == Page::Workspace
            && !event.mods.shift
            && BINDINGS
                .iter()
                .any(|(chord, action)| matches!(action, Close) && chord.matches_tx(event, tx));
    }
    // Ctrl and possibly Shift are still down while cancelling a reverse step.
    if event.key == Key::Escape && state.switcher.take().is_some() {
        return true;
    }
    if state.find.open_for(&state.selected_agent) && !state.find.input.is_composing() {
        if event.key == Key::Escape && state.open_menu.is_none() {
            state.close_find(tx);
            return true;
        }
        if event.key == Key::Enter && tx.focus_within("timeline-find-input") {
            state.step_find(event.mods.shift, tx);
            return true;
        }
    }
    // Rune also accepts implicit Shift for punctuation. Keep [ and ⇧[ distinct.
    let Some((_, action)) = BINDINGS.iter().find(|(chord, _)| {
        chord.has(rune::ChordMod::Shift) == event.mods.shift && chord.matches_tx(event, tx)
    }) else {
        return false;
    };
    if tx.key_repeat() {
        match action {
            Close => return state.page == Page::Workspace,
            Pin | Settings | Focus | Theme => return true,
            _ => {}
        }
    }
    match *action {
        Switch(reverse) => workspace_switcher::step(state, reverse, tx),
        Workspace(index) => {
            if let Some(id) = sidebar_workspace_order(state).get(index) {
                sidebar_actions::open_workspace(state, id);
            }
        }
        Adjacent(reverse) => adjacent(state, reverse),
        Pin => {
            if let Some(ws) = state.selected_workspace() {
                sidebar_actions::set_workspace_pinned(
                    state,
                    &ws.id.clone(),
                    ws.pinned_at.is_none(),
                );
            }
        }
        Project => sidebar_actions::add_project(state),
        Settings => state.toggle_settings(),
        Theme => state.cycle_theme_preference(),
        Focus => state.toggle_focus_mode(),
        _ if state.page != Page::Workspace => return false,
        // The menu itself owns focus once open. Allow a second press to dismiss it.
        ModelMenu if state.open_menu == Some(ShellMenu::ComposerModel) => {
            if !tx.key_repeat() {
                state::set_open_menu(state, None);
                tx.focus(crate::view::COMPOSER_INPUT_KEY, false);
            }
        }
        // Fullscreen has no toolbar to host the model picker.
        ModelMenu if state.compose.fullscreen => return false,
        ModelMenu | CycleThinking | CycleMode => {
            if !tx.focus_within(crate::view::COMPOSER_INPUT_KEY) || state.open_menu.is_some() {
                return false;
            }
            let Some(view) = composer::controls_view(state) else {
                return false;
            };
            if matches!(action, CycleMode) && view.modes.len() < 2 {
                return false;
            }
            if tx.key_repeat() {
                return true;
            }
            if matches!(&view.target, composer::ControlTarget::Draft(key) if state.compose.creating.contains_key(key))
            {
                return true;
            }
            match action {
                ModelMenu if crate::model_browser::has_models(state, &view) => {
                    state::set_open_menu(state, Some(ShellMenu::ComposerModel));
                    tx.focus("composer-picker-search", false);
                }
                CycleThinking if !view.model_loading && !view.models.is_empty() => {
                    if let Some(id) = next_choice(
                        view.thinking.iter().map(|item| item.id.as_str()),
                        view.thinking_id.as_deref(),
                    ) {
                        composer::apply_change(state, ConfigChange::Thinking(Some(id)));
                    }
                }
                CycleMode => {
                    if let Some(id) = next_choice(
                        view.modes.iter().map(|item| item.id.as_str()),
                        view.mode_id.as_deref(),
                    ) {
                        composer::apply_change(state, ConfigChange::Mode(id));
                    }
                }
                _ => {}
            }
        }
        Find => return state.open_find(tx),
        SaveFile => {
            if !matches!(state.active_tab, ActiveTab::Other(WorkspaceTab::File { .. })) {
                return false;
            }
            if !tx.key_repeat() {
                state.save_file(false);
            }
        }
        Pane(binding) => {
            if !panes_available(state)
                || (matches!(binding.action, PaneAction::FocusPane(_)) && tx.text_focused())
            {
                return false;
            }
            if !tx.key_repeat() || matches!(binding.action, PaneAction::FocusPane(_)) {
                binding.action.run(state);
            }
        }
        NewTab | Explorer
            if state.selected_workspace().is_none()
                || matches!(
                    state.active_tab,
                    ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
                ) =>
        {
            return false;
        }
        NewTab | Explorer if tx.key_repeat() => return true,
        Explorer => state.toggle_explorer(),
        NewTab => state::set_open_menu(
            state,
            (state.open_menu != Some(ShellMenu::NewTab)).then_some(ShellMenu::NewTab),
        ),
        Draft => state::open_new_agent_tab(state),
        AdjacentTab(delta) => {
            state.select_adjacent_workspace_tab(delta);
        }
        Tab(index) => {
            state.select_workspace_tab_at(index);
        }
        Close => {
            state.close_active_tab();
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_includes_sidebar_archive_and_undo() {
        let rows = help_rows();
        for (label, spec) in [
            ("ワークスペースをアーカイブ", "mod+shift+backspace"),
            ("アーカイブを取り消す", "mod+z"),
        ] {
            assert!(rows.contains(&(
                "プロジェクト＆ワークスペース",
                label,
                Chord::parse(spec).unwrap().label()
            )));
        }
    }

    #[test]
    fn help_includes_dispatch_chords_and_groups_numbered_bindings() {
        let rows = help_rows();
        for (chord, action) in BINDINGS.iter() {
            let keys = match action {
                Workspace(0) | Tab(0) => format!("{}–{INDEX_KEYS}", chord.label()),
                Workspace(_) | Tab(_) => continue,
                _ => chord.label(),
            };
            assert!(rows.iter().any(|row| row.2 == keys), "{keys}");
        }
        let mut sections = rows.iter().map(|row| row.0).collect::<Vec<_>>();
        sections.dedup();
        assert_eq!(
            sections,
            [
                "一般",
                "プロジェクト＆ワークスペース",
                "タブ＆ペイン",
                "レイアウト",
                "エージェント入力"
            ]
        );
    }
}
