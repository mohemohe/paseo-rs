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

// Number badges appear while the modifiers for the indexed shortcut are down.
pub(crate) fn show_workspace_numbers(state: &State, mods: rune::Mods, tx: &Tx) -> bool {
    let event = KeyEvent { key: Key::Command('1'), mods };
    BINDINGS.iter().any(|b| matches!(b.action, Workspace(0)) && b.matches(state, &event, tx))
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
    binding_id: &'static str,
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
            "workspace-pane-split-right-cmd-backslash",
            "右にペインを分割",
            "mod+backslash",
            Split(Right),
        ),
        (
            "split-pane-down",
            "workspace-pane-split-down-cmd-shift-backslash",
            "下にペインを分割",
            "mod+shift+backslash",
            Split(Down),
        ),
        (
            "focus-pane-left",
            "workspace-pane-focus-left-cmd-shift-left",
            "左のペインにフォーカス",
            "mod+shift+left",
            FocusPane(Left),
        ),
        (
            "focus-pane-right",
            "workspace-pane-focus-right-cmd-shift-right",
            "右のペインにフォーカス",
            "mod+shift+right",
            FocusPane(Right),
        ),
        (
            "focus-pane-up",
            "workspace-pane-focus-up-cmd-shift-up",
            "上のペインにフォーカス",
            "mod+shift+up",
            FocusPane(Up),
        ),
        (
            "focus-pane-down",
            "workspace-pane-focus-down-cmd-shift-down",
            "下のペインにフォーカス",
            "mod+shift+down",
            FocusPane(Down),
        ),
        (
            "move-tab-left",
            "workspace-pane-move-tab-left-cmd-shift-alt-left",
            "タブを左に移動",
            "mod+alt+shift+left",
            MoveTab(Left),
        ),
        (
            "move-tab-right",
            "workspace-pane-move-tab-right-cmd-shift-alt-right",
            "タブを右に移動",
            "mod+alt+shift+right",
            MoveTab(Right),
        ),
        (
            "move-tab-up",
            "workspace-pane-move-tab-up-cmd-shift-alt-up",
            "タブを上に移動",
            "mod+alt+shift+up",
            MoveTab(Up),
        ),
        (
            "move-tab-down",
            "workspace-pane-move-tab-down-cmd-shift-alt-down",
            "タブを下に移動",
            "mod+alt+shift+down",
            MoveTab(Down),
        ),
        (
            "close-pane",
            "workspace-pane-close-cmd-shift-w",
            "ペインを閉じる",
            "mod+shift+w",
            ClosePane,
        ),
    ]
    .into_iter()
    .map(|(id, binding_id, label, spec, action)| PaneBinding {
        binding_id,
        id,
        label,
        chord: Chord::parse(spec).unwrap(),
        action,
    })
    .collect()
});

enum Action {
    Fallback,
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

const MAC: bool = cfg!(target_os = "macos");
pub(crate) const COMMAND_CENTER: &str = if MAC {
    "command-center-toggle-cmd-k-mac"
} else {
    "command-center-toggle-ctrl-k-non-mac"
};
pub(crate) const NEW_WORKSPACE: &str = if MAC {
    "workspace-new-cmd-n-mac"
} else {
    "workspace-new-ctrl-n-non-mac"
};
pub(crate) const ARCHIVE: &str = if MAC {
    "worktree-archive-cmd-shift-backspace-mac"
} else {
    "worktree-archive-ctrl-shift-backspace-non-mac"
};
pub(crate) const UNDO: &str = if MAC {
    "workspace-archive-undo-cmd-z-mac"
} else {
    "workspace-archive-undo-ctrl-z-non-mac"
};
pub(crate) const SIDEBAR: &str = if MAC {
    "sidebar-toggle-left-mac-cmd-b"
} else {
    "sidebar-toggle-left-ctrl-period-non-mac"
};
pub(crate) const COMPOSER: &str = if MAC {
    "message-input-focus-cmd-l-mac"
} else {
    "message-input-focus-ctrl-l-non-mac"
};
pub(crate) const INTERRUPT: &str = "agent-interrupt";
const INDEX_KEYS: usize = 9;
use crate::preferences::PreferenceStore;
use Action::*;
const GENERAL: &str = "一般";
const WORKSPACES: &str = "プロジェクト＆ワークスペース";
const TABS: &str = "タブ＆ペイン";
const LAYOUT: &str = "レイアウト";
const INPUT: &str = "エージェント入力";

pub(crate) const SECTIONS: [&str; 5] = [GENERAL, WORKSPACES, TABS, LAYOUT, INPUT];

pub(crate) struct Binding {
    pub id: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    default: Chord,
    action: Action,
}

impl Binding {
    pub fn indexed(&self) -> bool {
        matches!(self.action, Workspace(_) | Tab(_))
    }

    fn effective(&self, prefs: &PreferenceStore) -> Option<Chord> {
        let Some(value) = prefs.shortcut_overrides().and_then(|map| map.get(self.id)) else {
            return Some(self.default);
        };
        if value.is_null() {
            return None;
        }
        let Some(spec) = value.as_str() else {
            return Some(self.default);
        };
        let parsed = if let Workspace(i) | Tab(i) = self.action {
            spec.strip_suffix("Digit")
                .and_then(|prefix| Chord::parse(&format!("{prefix}{}", i + 1)).ok())
        } else {
            Chord::parse(spec).ok()
        };
        parsed.or(Some(self.default))
    }

    pub fn keys(&self, prefs: &PreferenceStore) -> Option<String> {
        let mut keys = self.effective(prefs)?.label();
        if self.indexed() {
            keys.push_str(&format!("–{INDEX_KEYS}"));
        }
        Some(keys)
    }

    fn matches(&self, state: &State, event: &KeyEvent, tx: &Tx) -> bool {
        let mods = event.mods;
        if !(mods.cmd || mods.ctrl || mods.alt || mods.logo)
            && matches!(event.key, Key::Text(_) | Key::Command(_))
            && tx.text_focused()
        {
            return false;
        }
        self.effective(&state.prefs).is_some_and(|chord| {
            chord.has(rune::ChordMod::Shift) == event.mods.shift && chord.matches_tx(event, tx)
        })
    }

    pub fn conflict(&self, prefs: &PreferenceStore) -> Option<&'static str> {
        let overrides = prefs.shortcut_overrides()?;
        if overrides.is_empty() {
            return None;
        }
        let keys = self.effective(prefs)?.label();
        BINDINGS
            .iter()
            .find(|other| {
                other.id != self.id
                    && (overrides.contains_key(self.id) || overrides.contains_key(other.id))
                    && other.effective(prefs).is_some_and(|c| c.label() == keys)
            })
            .map(|other| other.label)
    }
}

pub(crate) fn binding(id: &str) -> &'static Binding {
    BINDINGS
        .iter()
        .find(|b| b.id == id)
        .expect("registered shortcut")
}
pub(crate) fn matches(id: &str, state: &State, event: &KeyEvent, tx: &Tx) -> bool {
    binding(id).matches(state, event, tx)
}
pub(crate) fn caps(id: &str, state: &State) -> Vec<String> {
    binding(id)
        .effective(&state.prefs)
        .map(|c| c.keycaps_on(rune::KeyPlatform::current()))
        .unwrap_or_default()
}

static BINDINGS: LazyLock<Vec<Binding>> = LazyLock::new(|| {
    let mut bindings = Vec::new();
    let mut add = |id, section, label, spec: &str, action| {
        bindings.push(Binding {
            id,
            section,
            label,
            default: Chord::parse(spec).unwrap(),
            action,
        });
    };
    add(
        COMMAND_CENTER,
        GENERAL,
        "コマンドセンターを切り替え",
        "mod+k",
        Fallback,
    );
    add(
        NEW_WORKSPACE,
        WORKSPACES,
        "新しいワークスペース",
        "mod+n",
        Fallback,
    );
    add(
        ARCHIVE,
        WORKSPACES,
        "ワークスペースをアーカイブ",
        "mod+shift+backspace",
        Fallback,
    );
    add(UNDO, WORKSPACES, "アーカイブを取り消す", "mod+z", Fallback);
    add(SIDEBAR, LAYOUT, "左サイドバーを切り替え", "mod+b", Fallback);
    add(
        COMPOSER,
        INPUT,
        "メッセージ入力にフォーカス",
        "mod+l",
        Fallback,
    );
    add(INTERRUPT, INPUT, "エージェントを中断", "escape", Fallback);
    add(
        "workspace-switcher-next-ctrl-tab-desktop",
        WORKSPACES,
        "最近のワークスペースを切り替え",
        "ctrl+tab",
        Switch(false),
    );
    add(
        "workspace-switcher-prev-ctrl-shift-tab-desktop",
        WORKSPACES,
        "最近のワークスペースを切り替え（逆順）",
        "ctrl+shift+tab",
        Switch(true),
    );
    add(
        if MAC {
            "workspace-navigate-relative-cmd-left-mac"
        } else {
            "workspace-navigate-relative-ctrl-left-non-mac"
        },
        WORKSPACES,
        "前のワークスペース",
        "mod+[",
        Adjacent(true),
    );
    add(
        if MAC {
            "workspace-navigate-relative-cmd-right-mac"
        } else {
            "workspace-navigate-relative-ctrl-right-non-mac"
        },
        WORKSPACES,
        "次のワークスペース",
        "mod+]",
        Adjacent(false),
    );
    add(
        if MAC {
            "workspace-pin-cmd-shift-p-mac"
        } else {
            "workspace-pin-ctrl-shift-p-non-mac"
        },
        WORKSPACES,
        "ピン留めを切り替え",
        "mod+shift+p",
        Pin,
    );
    add(
        if MAC {
            // Upstream retains the legacy agent-new id for paseo/project.open.
            "agent-new-cmd-shift-o-mac"
        } else {
            "agent-new-ctrl-shift-o-non-mac"
        },
        WORKSPACES,
        "プロジェクトを開く",
        "mod+o",
        Project,
    );
    add(
        if MAC {
            "settings-toggle-cmd-comma-mac"
        } else {
            "settings-toggle-ctrl-comma-non-mac"
        },
        GENERAL,
        "設定を切り替え",
        "mod+,",
        Settings,
    );
    add(
        if MAC {
            "theme-cycle-cmd-shift-t-mac"
        } else {
            "theme-cycle-ctrl-alt-t-non-mac"
        },
        GENERAL,
        "テーマを順に切り替え",
        "mod+alt+t",
        Theme,
    );
    add(
        if MAC {
            "workspace-tab-new-cmd-t-mac"
        } else {
            "workspace-tab-new-ctrl-t-non-mac"
        },
        TABS,
        "新しいタブ",
        "mod+t",
        NewTab,
    );
    add(
        if MAC {
            "workspace-tab-target-agent-cmd-shift-a-mac"
        } else {
            "workspace-tab-target-agent-ctrl-shift-a-non-mac"
        },
        TABS,
        "新しいエージェント",
        "mod+shift+a",
        Draft,
    );
    add(
        if MAC {
            "workspace-tab-navigate-relative-cmd-shift-left-mac"
        } else {
            "workspace-tab-navigate-relative-alt-shift-left"
        },
        TABS,
        "前のタブ",
        "mod+shift+[",
        AdjacentTab(-1),
    );
    add(
        if MAC {
            "workspace-tab-navigate-relative-cmd-shift-right-mac"
        } else {
            "workspace-tab-navigate-relative-alt-shift-right"
        },
        TABS,
        "次のタブ",
        "mod+shift+]",
        AdjacentTab(1),
    );
    add(
        if MAC {
            "workspace-tab-close-current-cmd-w-mac"
        } else {
            "workspace-tab-close-current-ctrl-w-non-mac"
        },
        TABS,
        "現在のタブを閉じる",
        "mod+w",
        Close,
    );
    add(
        if MAC {
            "file-save-cmd-s-mac"
        } else {
            "file-save-ctrl-s-non-mac"
        },
        TABS,
        "ファイルを保存",
        "mod+s",
        SaveFile,
    );
    add(
        if MAC {
            "view-toggle-focus-cmd-shift-f-mac"
        } else {
            "view-toggle-focus-ctrl-shift-f-non-mac"
        },
        LAYOUT,
        "フォーカスモードを切り替え",
        "mod+shift+f",
        Focus,
    );
    add(
        if MAC {
            "sidebar-toggle-right-cmd-e-mac"
        } else {
            "sidebar-toggle-right-ctrl-e-non-mac"
        },
        LAYOUT,
        "サイドパネルを切り替え",
        "mod+e",
        Explorer,
    );
    add(
        "message-input-model-toggle-mod-slash",
        INPUT,
        "モデルメニューを切り替え",
        "mod+/",
        ModelMenu,
    );
    add(
        "message-input-effort-cycle-mod-shift-slash",
        INPUT,
        "推論レベルを順に切り替え",
        "mod+shift+/",
        CycleThinking,
    );
    add(
        "message-input-mode-cycle-shift-tab",
        INPUT,
        "モードを順に切り替え",
        "shift+tab",
        CycleMode,
    );
    add(
        if MAC {
            "timeline-find-cmd-f-mac"
        } else {
            "timeline-find-ctrl-f-non-mac"
        },
        GENERAL,
        "タイムラインを検索",
        "mod+f",
        Find,
    );
    for i in 0..INDEX_KEYS {
        add(
            if MAC {
                "workspace-navigate-index-cmd-digit-mac"
            } else {
                "workspace-navigate-index-ctrl-digit-non-mac"
            },
            WORKSPACES,
            "ワークスペースにジャンプ",
            &format!("mod+{}", i + 1),
            Workspace(i),
        );
        add(
            if MAC {
                "workspace-tab-navigate-index-cmd-alt-digit-mac-desktop"
            } else {
                "workspace-tab-navigate-index-alt-digit-desktop"
            },
            TABS,
            "タブにジャンプ",
            &format!("mod+alt+{}", i + 1),
            Tab(i),
        );
    }
    if MAC {
        bindings.extend(PANE_BINDINGS.iter().map(|pane| Binding {
            id: pane.binding_id,
            section: TABS,
            label: pane.label,
            default: pane.chord,
            action: Pane(pane),
        }));
    }
    bindings
});

pub(crate) fn rows() -> impl Iterator<Item = &'static Binding> {
    SECTIONS.into_iter().flat_map(|section| {
        BINDINGS
            .iter()
            .filter(move |b| b.section == section && !matches!(b.action, Workspace(1..) | Tab(1..)))
    })
}

#[cfg(test)]
pub(crate) fn help_rows() -> Vec<(&'static str, &'static str, String)> {
    rows()
        .map(|b| {
            (
                b.section,
                b.label,
                b.keys(&PreferenceStore::in_memory()).unwrap(),
            )
        })
        .collect()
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

fn capture(binding: &Binding, event: &KeyEvent, tx: &Tx) -> Option<String> {
    let m = event.mods;
    let mut prefix = String::new();
    for (held, name) in [
        (m.ctrl || (!MAC && m.cmd), "Ctrl+"),
        (m.alt, "Alt+"),
        (m.shift, "Shift+"),
        (m.logo || (MAC && m.cmd), "Cmd+"),
    ] {
        if held {
            prefix.push_str(name);
        }
    }
    // Bare Backspace removes the last combo upstream. Our single slot is
    // still empty, so stay in capture. Modified Backspace and Delete bind.
    if prefix.is_empty() && event.key == Key::Backspace {
        return None;
    }
    let matches_key = |name: &str| {
        Chord::parse(&format!("{prefix}{name}")).is_ok_and(|c| c.matches_tx(event, tx))
    };
    if binding.indexed() {
        return (1..=INDEX_KEYS)
            .any(|i| matches_key(&i.to_string()))
            .then(|| format!("{prefix}Digit"));
    }
    // Resolve the same logical/physical key as dispatch, including Option
    // and shifted punctuation. Only write names in upstream's KEY_MAP.
    let named = [
        "Enter",
        "Backspace",
        "Delete",
        "ArrowLeft",
        "ArrowRight",
        "ArrowUp",
        "ArrowDown",
        "Home",
        "End",
        "PageUp",
        "PageDown",
        "Insert",
        "Tab",
        "Space",
    ];
    let key = named
        .into_iter()
        .map(str::to_owned)
        .chain((1..=12).map(|i| format!("F{i}")))
        .chain(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-=\\[];',.`/"
                .chars()
                .map(|c| c.to_string()),
        )
        .find(|name| matches_key(name))?;
    Some(format!("{prefix}{key}"))
}

pub(crate) fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if let Some(id) = state.shortcut_capture {
        if state.page != Page::Settings
            || state.settings_section != state::SettingsSection::Shortcuts
        {
            state.shortcut_capture = None;
        } else {
            if event.key == Key::Escape {
                state.shortcut_capture = None;
            } else if !tx.key_repeat()
                && let Some(combo) = capture(binding(id), event, tx)
            {
                state.prefs.set_shortcut(id, Some(combo));
                state.shortcut_capture = None;
            }
            return true;
        }
    }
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
            && BINDINGS
                .iter()
                .any(|b| matches!(b.action, Close) && b.matches(state, event, tx));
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
    let Some(binding) = BINDINGS
        .iter()
        .find(|b| !matches!(b.action, Fallback) && b.matches(state, event, tx))
    else {
        return false;
    };
    let action = &binding.action;
    if tx.key_repeat() {
        match action {
            Close => return state.page == Page::Workspace,
            Pin | Settings | Focus | Theme => return true,
            _ => {}
        }
    }
    match *action {
        Fallback => return false,
        Switch(reverse) => {
            workspace_switcher::step(state, reverse, tx);
            if !event.mods.ctrl {
                workspace_switcher::modifiers(state, event.mods, tx);
            }
        }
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
            if !matches!(
                state.active_tab,
                ActiveTab::Other(WorkspaceTab::File { .. })
            ) {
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
        for binding in BINDINGS.iter() {
            let chord = binding.default;
            let action = &binding.action;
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
