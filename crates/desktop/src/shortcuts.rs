//! Desktop shortcut dispatch, shared by root preview and the application fallback.
use crate::{
    State,
    composer::{self, ConfigChange},
    plugin_shortcuts, sidebar_actions,
    state::{self, ActiveTab, Page, PaneDirection, ShellMenu, WorkspaceTab},
    workspace_switcher,
};
use rune::{Chord, Key, KeyEvent, Tx};
use std::{borrow::Cow, cell::LazyCell, sync::LazyLock};

pub(crate) fn sidebar_workspace_order(state: &State) -> Vec<String> {
    let displayed = state::displayed_host_id(state);
    crate::sidebar_layout::projected_blocks(state, false)
        .into_iter()
        .flat_map(|block| block.rows.leading.into_iter().chain(block.rows.visible))
        .filter(|w| crate::sidebar_model::workspace_host(w, &displayed) == displayed)
        .map(|w| w.id.clone())
        .collect()
}

#[derive(Default)]
pub(crate) struct BadgeHold {
    previous: rune::Mods,
    pending: Option<(rune::ChordMod, f64)>,
}

fn badge_modifier(state: &State) -> Option<rune::ChordMod> {
    use rune::ChordMod::*;
    let Some(value) = state
        .prefs
        .shortcut_overrides()
        .and_then(|map| map.get(WORKSPACE_INDEX))
    else {
        return Some(Primary);
    };
    // Check the wildcard before Rune folds platform aliases or expands digits.
    let prefix = value.as_str()?.strip_suffix("+Digit")?;
    if prefix.contains([' ', '+']) {
        return None;
    }
    let chord = Chord::parse(&format!("{prefix}+1")).ok()?;
    match chord.mods_on(rune::KeyPlatform::current()).as_slice() {
        [key @ (Primary | Ctrl | Alt | Super)] => Some(*key),
        _ => None,
    }
}

pub(crate) fn badge_modifiers(state: &mut State, mods: rune::Mods, tx: &mut Tx) {
    let previous = std::mem::replace(&mut state.badge_hold.previous, mods);
    let key = badge_modifier(state);
    let held = |m: rune::Mods| match key {
        Some(rune::ChordMod::Primary) => m.cmd || if MAC { m.logo } else { m.ctrl },
        Some(rune::ChordMod::Ctrl) => m.ctrl,
        Some(rune::ChordMod::Alt) => m.alt,
        Some(rune::ChordMod::Super) => m.logo,
        _ => false,
    };
    if mods.shift || !held(mods) {
        state.badge_hold.pending = None;
        state.sidebar_numbers = false;
    } else if !held(previous)
        && let Some(key) = key
    {
        let deadline = tx.clock() + 0.150;
        tx.wake_at(deadline);
        state.badge_hold.pending = Some((key, deadline));
        state.sidebar_numbers = false;
    }
}

pub(crate) fn poll_badges(state: &mut State, seconds: f64) -> bool {
    let Some((key, deadline)) = state.badge_hold.pending else {
        return false;
    };
    // Keep checking the binding even after the badges become visible.
    if badge_modifier(state) != Some(key) {
        state.badge_hold.pending = None;
    }
    let visible = state.badge_hold.pending.is_some() && seconds >= deadline;
    std::mem::replace(&mut state.sidebar_numbers, visible) != visible
}

fn adjacent(state: &mut State, reverse: bool) {
    let displayed = state::displayed_host_id(state);
    let rows: Vec<_> = crate::sidebar_layout::blocks(state)
        .into_iter()
        .flat_map(|block| block.rows.leading.into_iter().chain(block.rows.visible))
        .filter(|w| crate::sidebar_model::workspace_host(w, &displayed) == displayed)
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
    BrowserTab,
    NewTerminal,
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
pub(crate) const DRAFT_TAB: &str = if MAC {
    "workspace-tab-target-agent-cmd-shift-a-mac"
} else {
    "workspace-tab-target-agent-ctrl-shift-a-non-mac"
};
pub(crate) const BROWSER_TAB: &str = if MAC {
    "workspace-tab-target-browser-cmd-shift-b-mac"
} else {
    "workspace-tab-target-browser-ctrl-shift-b-non-mac"
};
// Upstream v0.20.3 binds Cmd+Shift+T on macOS and Ctrl+Shift+T elsewhere.
pub(crate) const NEW_TERMINAL: &str = if MAC {
    "workspace-terminal-new-cmd-shift-t-mac"
} else {
    "workspace-terminal-new-ctrl-shift-t-non-mac"
};
pub(crate) const WORKSPACE_INDEX: &str = if MAC {
    "workspace-navigate-index-cmd-digit-mac"
} else {
    "workspace-navigate-index-ctrl-digit-non-mac"
};
const INDEX_KEYS: usize = 9;
use crate::preferences::PreferenceStore;
use Action::*;
const GENERAL: &str = "一般";
const WORKSPACES: &str = "プロジェクト＆ワークスペース";
const TABS: &str = "タブ＆ペイン";
const LAYOUT: &str = "レイアウト";
const INPUT: &str = "エージェント入力";

pub(crate) const SECTIONS: [&str; 5] = [GENERAL, WORKSPACES, TABS, LAYOUT, INPUT];

#[derive(Clone)]
pub(crate) struct Stroke {
    chord: Chord,
    alternatives: Vec<Chord>,
}

impl Stroke {
    fn single(chord: Chord) -> Self {
        Self {
            chord,
            alternatives: Vec::new(),
        }
    }

    pub fn parse(part: &str) -> Option<Self> {
        // Upstream names the shifted key by its character.
        if let Some(prefix) = part.strip_suffix('?') {
            return Self::parse(&format!("{}Shift+/", prefix.replace("Shift+", "")));
        }
        if let Some(prefix) = part.strip_suffix("Digit") {
            let mut stroke = Self::single(Chord::parse(&format!("{prefix}1")).ok()?);
            for digit in 2..=INDEX_KEYS {
                stroke
                    .alternatives
                    .push(Chord::parse(&format!("{prefix}{digit}")).ok()?);
            }
            Some(stroke)
        } else {
            Chord::parse(part).ok().map(Self::single)
        }
    }

    fn chords(&self) -> impl Iterator<Item = &Chord> {
        std::iter::once(&self.chord).chain(&self.alternatives)
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.chords().any(|a| {
            other
                .chords()
                .any(|b| a.same_keys(b, rune::KeyPlatform::current()))
        })
    }

    pub fn label(&self) -> String {
        let mut label = self.chord.label();
        if !self.alternatives.is_empty() {
            label.push_str(&format!("–{INDEX_KEYS}"));
        }
        label
    }
}

pub(crate) struct Binding {
    pub id: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    default: Stroke,
    action: Action,
}

impl Binding {
    pub fn indexed(&self) -> bool {
        matches!(self.action, Workspace(_) | Tab(_))
    }

    fn parse(&self, spec: &str) -> Option<Vec<Stroke>> {
        // Each numbered action owns its final digit. Earlier wildcards match
        // independently, so the prefix never chooses the destination.
        let indexed;
        let spec = if let Workspace(i) | Tab(i) = self.action {
            let prefix = spec.strip_suffix("Digit")?;
            indexed = format!("{prefix}{}", i + 1);
            &indexed
        } else {
            spec
        };
        spec.split(' ').map(Stroke::parse).collect()
    }

    // Borrow the shipped stroke on the common path (including invalid overrides).
    fn effective(&self, prefs: &PreferenceStore) -> Option<Cow<'_, [Stroke]>> {
        if let Some(value) = prefs.shortcut_overrides().and_then(|map| map.get(self.id)) {
            if value.is_null() {
                return None;
            }
            if let Some(strokes) = value.as_str().and_then(|spec| self.parse(spec)) {
                return Some(Cow::Owned(strokes));
            }
        }
        Some(Cow::Borrowed(std::slice::from_ref(&self.default)))
    }

    pub fn labels(&self, prefs: &PreferenceStore) -> Option<Vec<String>> {
        let mut labels: Vec<_> = self.effective(prefs)?.iter().map(Stroke::label).collect();
        if self.indexed()
            && let Some(last) = labels.last_mut()
        {
            last.push_str(&format!("–{INDEX_KEYS}"));
        }
        Some(labels)
    }

    pub fn keys(&self, prefs: &PreferenceStore) -> Option<String> {
        Some(self.labels(prefs)?.join(" "))
    }

    fn matches(&self, state: &State, event: &KeyEvent, tx: &Tx) -> bool {
        !typing(event, tx)
            && self.effective(&state.prefs).is_some_and(
                |strokes| matches!(strokes.as_ref(), [only] if stroke_matches(only, event, tx)),
            )
    }

    pub fn conflict(&self, prefs: &PreferenceStore) -> Option<&'static str> {
        let overrides = prefs.shortcut_overrides()?;
        if overrides.is_empty() {
            return None;
        }
        // Settings groups all nine destinations into the first numbered row.
        if self.indexed() {
            return BINDINGS
                .iter()
                .filter(|b| b.id == self.id)
                .find_map(|b| b.stroke_conflict(prefs));
        }
        self.stroke_conflict(prefs)
    }

    fn stroke_conflict(&self, prefs: &PreferenceStore) -> Option<&'static str> {
        let overrides = prefs.shortcut_overrides()?;
        let keys = self.effective(prefs)?;
        BINDINGS
            .iter()
            .find(|other| {
                other.id != self.id
                    && (overrides.contains_key(self.id) || overrides.contains_key(other.id))
                    && other.effective(prefs).is_some_and(|other| {
                        keys.iter().zip(other.iter()).all(|(a, b)| a.overlaps(b))
                    })
            })
            .map(|other| other.label)
    }
}

/// The label of a core shortcut that shares keys with `strokes`.
pub(crate) fn core_conflict(prefs: &PreferenceStore, strokes: &[Stroke]) -> Option<&'static str> {
    let mut bindings = BINDINGS.iter();
    let shares = |binding: &&Binding| {
        let keys = binding.effective(prefs);
        keys.is_some_and(|keys| keys.iter().zip(strokes).all(|(a, b)| a.overlaps(b)))
    };
    bindings.find(shares).map(|binding| binding.label)
}

fn typing(event: &KeyEvent, tx: &Tx) -> bool {
    let mods = event.mods;
    !(mods.cmd || mods.ctrl || mods.alt || mods.logo)
        && matches!(event.key, Key::Text(_) | Key::Command(_))
        && tx.text_focused()
}

fn stroke_matches(stroke: &Stroke, event: &KeyEvent, tx: &Tx) -> bool {
    // Rune also accepts implicit Shift for punctuation. Keep [ and ⇧[ distinct.
    stroke.chords().any(|chord| {
        chord.has(rune::ChordMod::Shift) == event.mods.shift && chord.matches_tx(event, tx)
    })
}

pub(crate) fn binding(id: &str) -> &'static Binding {
    BINDINGS
        .iter()
        .find(|b| b.id == id)
        .expect("registered shortcut")
}
/// Whether the key opens the search of a pane.
pub(crate) fn finds(state: &State, event: &KeyEvent, tx: &Tx) -> bool {
    let mut bindings = BINDINGS.iter();
    bindings.any(|binding| matches!(binding.action, Find) && binding.matches(state, event, tx))
}
pub(crate) fn matches(id: &str, state: &State, event: &KeyEvent, tx: &Tx) -> bool {
    !state.shortcut_mismatch && binding(id).matches(state, event, tx)
}
pub(crate) fn caps(id: &str, state: &State) -> Vec<String> {
    binding(id)
        .effective(&state.prefs)
        .map(|strokes| match strokes.as_ref() {
            [only] => only.chord.keycaps_on(rune::KeyPlatform::current()),
            sequence => sequence.iter().map(Stroke::label).collect(),
        })
        .unwrap_or_default()
}

static BINDINGS: LazyLock<Vec<Binding>> = LazyLock::new(|| {
    let mut bindings = Vec::new();
    let mut add = |id, section, label, spec: &str, action| {
        bindings.push(Binding {
            id,
            section,
            label,
            default: Stroke::single(Chord::parse(spec).unwrap()),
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
    add(DRAFT_TAB, TABS, "新しいエージェント", "mod+shift+a", Draft);
    add(
        NEW_TERMINAL,
        TABS,
        "新しいターミナル",
        "mod+shift+t",
        NewTerminal,
    );
    add(
        BROWSER_TAB,
        TABS,
        "新しいブラウザ",
        "mod+shift+b",
        BrowserTab,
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
        "ペイン内を検索",
        "mod+f",
        Find,
    );
    for i in 0..INDEX_KEYS {
        add(
            WORKSPACE_INDEX,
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
            default: Stroke::single(pane.chord),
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

pub(crate) struct Capture {
    pub id: String,
    indexed: bool,
    strokes: Vec<String>,
}

impl Capture {
    pub fn new(id: impl Into<String>, indexed: bool) -> Self {
        Self {
            id: id.into(),
            indexed,
            strokes: Vec::new(),
        }
    }

    fn push(&mut self, mut combo: String) {
        if self.indexed && matches!(combo.rsplit('+').next().unwrap().as_bytes(), [b'1'..=b'9']) {
            combo.pop();
            combo.push_str("Digit");
        }
        self.strokes.push(combo);
    }

    pub fn labels(&self) -> Vec<String> {
        self.strokes
            .iter()
            .map(|s| Stroke::parse(s).unwrap().label())
            .collect()
    }

    pub fn combo(&self) -> Option<String> {
        let last = self.strokes.last()?;
        (!self.indexed || last.ends_with("Digit")).then(|| self.strokes.join(" "))
    }
}

fn capture(event: &KeyEvent, tx: &Tx) -> Option<String> {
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
    let matches_key = |name: &str| {
        Chord::parse(&format!("{prefix}{name}")).is_ok_and(|c| c.matches_tx(event, tx))
    };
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

enum Target {
    Core(&'static Binding),
    Plugin { plugin_id: String, action: String },
}

struct Candidate {
    target: Target,
    strokes: Vec<Stroke>,
}

impl Candidate {
    fn prefix_enabled(&self, state: &State, tx: &Tx) -> bool {
        match &self.target {
            Target::Core(binding) => binding.prefix_enabled(state, tx),
            Target::Plugin { plugin_id, action } => {
                plugin_shortcuts::key_can_run(state, plugin_id, action)
            }
        }
    }

    fn run(&self, state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
        match &self.target {
            Target::Core(binding) => run(binding, state, event, tx),
            Target::Plugin { plugin_id, action } => {
                plugin_shortcuts::key_can_run(state, plugin_id, action)
                    && plugin_shortcuts::run_key(state, plugin_id, action)
            }
        }
    }
}

/// What a first key can start, in upstream's order: the innermost scope, then what the user set,
/// then the earliest registered. A plugin's default never takes a key core uses.
fn first_candidates(state: &State, event: &KeyEvent, tx: &Tx) -> Vec<Candidate> {
    let overrides = state.prefs.shortcut_overrides();
    // Core bindings share one registry scope, and only the user's keys make sequences of them.
    let core = BINDINGS.iter().filter_map(|binding| {
        let spec = overrides?.get(binding.id)?.as_str()?;
        let strokes = binding.parse(spec)?;
        let target = Target::Core(binding);
        Some((0, true, Candidate { target, strokes }))
    });
    let mut candidates: Vec<_> = core.collect();
    let find_takes =
        matches!(event.key, Key::Escape | Key::Enter) && state.find.open_for(&state.selected_agent);
    // Whatever covers the app gets its own keys first: the ones without a modifier.
    let covered = state.command_center.is_some()
        || state.switcher.is_some()
        || (state.open_menu.is_some() && state.open_plugin_pill().is_none());
    let mods = &event.mods;
    let covering_takes = covered && !(mods.ctrl || mods.alt || mods.cmd);
    if !find_takes && !covering_takes {
        let core_takes = LazyCell::new(|| {
            BINDINGS.iter().any(|binding| {
                binding.matches(state, event, tx) && (covered || binding.enabled(state, tx))
            })
        });
        for (depth, binding) in plugin_shortcuts::active(state) {
            let Some(strokes) = binding.strokes else {
                continue;
            };
            if !stroke_matches(&strokes[0], event, tx)
                || (depth == 0 && !binding.overridden && *core_takes)
            {
                continue;
            }
            let target = Target::Plugin {
                plugin_id: binding.plugin_id.to_owned(),
                action: binding.action.id.clone(),
            };
            candidates.push((depth, binding.overridden, Candidate { target, strokes }));
        }
    }
    candidates.sort_by_key(|(depth, overridden, _)| (std::cmp::Reverse(*depth), !overridden));
    let candidates = candidates.into_iter();
    candidates.map(|(_, _, candidate)| candidate).collect()
}

pub(crate) struct Pending {
    candidates: Vec<Candidate>,
    step: usize,
    deadline: f64,
}

pub(crate) fn expire(state: &mut State, seconds: f64) {
    if state
        .shortcut_pending
        .as_ref()
        .is_some_and(|p| seconds >= p.deadline)
    {
        state.shortcut_pending = None;
    }
}

impl Binding {
    // Check availability before taking a prefix away from a shorter shortcut.
    fn enabled(&self, state: &State, tx: &Tx) -> bool {
        if state.command_center.is_some() {
            return self.id == COMMAND_CENTER;
        }
        match self.action {
            Fallback => crate::fallback_enabled(self.id, state, tx),
            Switch(_) | Workspace(_) | Adjacent(_) | Pin | Project | Settings | Theme | Focus => {
                true
            }
            // A chat's controls work on any page; one of only a text box has none.
            ModelMenu | CycleThinking | CycleMode
                if let Some(owner) = state.chat_composer_key() =>
            {
                !state.chats.plain(&owner)
                    && match state.open_menu {
                        Some(ShellMenu::ComposerModel) => matches!(self.action, ModelMenu),
                        Some(_) => false,
                        // The fullscreen editor draws no model menu.
                        None if state.compose.fullscreen && matches!(self.action, ModelMenu) => {
                            false
                        }
                        None => tx.focus_within(&state.composer_input_key(&owner)),
                    }
            }
            _ if state.page != Page::Workspace => false,
            ModelMenu if state.open_menu == Some(ShellMenu::ComposerModel) => true,
            ModelMenu if state.compose.fullscreen => false,
            ModelMenu | CycleThinking | CycleMode => {
                state
                    .selected_composer_key()
                    .is_some_and(|owner| tx.focus_within(&state.composer_input_key(&owner)))
                    && state.open_menu.is_none()
            }
            // Vim scrolls with Ctrl+F.
            Find if !MAC
                && state.settings.vim_keybindings
                && tx.focus_within(&state.file_editor_key()) =>
            {
                false
            }
            Find => {
                state.open_menu.is_none()
                    && state.page == Page::Workspace
                    && (state.timeline_active()
                        || state.can_find_in_file()
                        || crate::terminal::focused_terminal(state).is_some())
            }
            // A plugin's panel saves the file itself.
            SaveFile => state
                .shown_file()
                .is_some_and(|(path, _)| state.plugin_file_view(path).is_none()),
            Pane(pane) => {
                panes_available(state)
                    && !(matches!(pane.action, PaneAction::FocusPane(_)) && tx.text_focused())
            }
            NewTab | Explorer | BrowserTab | NewTerminal => {
                state.selected_workspace().is_some()
                    && !matches!(
                        state.active_tab,
                        ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
                    )
            }
            _ => true,
        }
    }

    fn controls(&self, state: &State) -> Option<composer::ControlsView> {
        composer::controls_view(state)
            .filter(|view| !matches!(self.action, CycleMode) || view.modes.len() >= 2)
    }

    fn prefix_enabled(&self, state: &State, tx: &Tx) -> bool {
        self.enabled(state, tx)
            && match self.action {
                ModelMenu if state.open_menu == Some(ShellMenu::ComposerModel) => true,
                ModelMenu | CycleThinking | CycleMode => self.controls(state).is_some(),
                _ => true,
            }
    }
}

// None leaves the existing single-stroke routing intact. Some(false) passes a
// mismatch to the focused control without trying the key as a new shortcut.
fn sequence(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> Option<bool> {
    expire(state, tx.clock());
    if matches!(event.key, Key::Modifier { .. })
        || (tx.key_repeat() && state.shortcut_pending.is_some())
    {
        return state.shortcut_pending.is_some().then_some(true);
    }
    let (step, mut candidates) = if let Some(pending) = state.shortcut_pending.take() {
        (pending.step, pending.candidates)
    } else {
        if typing(event, tx) {
            return None;
        }
        (0, first_candidates(state, event, tx))
    };
    candidates.retain(|c| {
        stroke_matches(&c.strokes[step], event, tx)
            && (c.strokes.len() == step + 1 || c.prefix_enabled(state, tx))
    });
    let own = |c: &Candidate| c.strokes.len() > 1 || matches!(c.target, Target::Plugin { .. });
    if step == 0 && !candidates.iter().any(own) {
        return None;
    }
    for index in 0..candidates.len() {
        if candidates[index].strokes.len() > step + 1 {
            if !tx.key_repeat() {
                wait_for_next(state, candidates, step, tx);
            }
            return Some(true);
        }
        if candidates[index].run(state, event, tx) {
            if matches!(candidates[index].target, Target::Plugin { .. }) {
                candidates.drain(..=index);
                state.plugin_key = Some(PluginKey {
                    run_id: state.plugin_runs,
                    event: event.clone(),
                    rest: candidates,
                    step,
                });
            }
            return Some(true);
        }
    }
    if step == 0 {
        return None;
    }
    state.shortcut_mismatch = true;
    Some(false)
}

/// The key that asked a plugin for an action.
pub(crate) struct PluginKey {
    run_id: u64,
    event: KeyEvent,
    /// What else the key can run, in order.
    rest: Vec<Candidate>,
    /// Which key of a sequence it was. Core's own shortcuts come last, for a first one only.
    step: usize,
}

/// The key began the longer sequences of `candidates`.
fn wait_for_next(state: &mut State, mut candidates: Vec<Candidate>, step: usize, tx: &mut Tx) {
    candidates.retain(|c| c.strokes.len() > step + 1);
    let deadline = tx.clock() + 1.5;
    tx.wake_at(deadline);
    state.shortcut_pending = Some(Pending {
        candidates,
        step: step + 1,
        deadline,
    });
}

/// The plugin passed on the key it was asked with as `run_id`: the next candidate gets it.
pub(crate) fn declined(state: &mut State, run_id: u64, tx: &mut Tx) {
    let Some(PluginKey {
        event,
        mut rest,
        step,
        ..
    }) = state.plugin_key.take_if(|key| key.run_id == run_id)
    else {
        return;
    };
    while !rest.is_empty() {
        if rest[0].strokes.len() > step + 1 {
            wait_for_next(state, rest, step, tx);
            return;
        }
        let next = rest.remove(0);
        if next.run(state, &event, tx) {
            if matches!(next.target, Target::Plugin { .. }) {
                state.plugin_key = Some(PluginKey {
                    run_id: state.plugin_runs,
                    event,
                    rest,
                    step,
                });
            }
            return;
        }
    }
    if step > 0 {
        return;
    }
    let mut bindings = BINDINGS.iter();
    if let Some(binding) = bindings.find(|binding| binding.matches(state, &event, tx)) {
        run(binding, state, &event, tx);
    }
}

pub(crate) fn preview(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    handle_key(state, event, tx, true)
}

pub(crate) fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    // Rune previews a focused key before the app fallback. Without focus
    // there is no preview and the window handler gets the first look.
    // Modifiers bypass previews. The command center has its own dialog preview.
    let first = tx.focused().is_none() || matches!(event.key, Key::Modifier { .. });
    handle_key(state, event, tx, first)
}

fn handle_key(state: &mut State, event: &KeyEvent, tx: &mut Tx, first: bool) -> bool {
    if first {
        state.shortcut_mismatch = false;
    } else if state.shortcut_mismatch {
        return false;
    }
    if let Some(recording) = &mut state.shortcut_capture {
        state.shortcut_pending = None;
        if state.page != Page::Settings
            || state.settings_section != state::SettingsSection::Shortcuts
        {
            state.shortcut_capture = None;
        } else {
            if event.key == Key::Escape {
                state.shortcut_capture = None;
            } else if !tx.key_repeat() {
                if event.key == Key::Backspace && event.mods == rune::Mods::default() {
                    recording.strokes.pop();
                } else if let Some(combo) = capture(event, tx) {
                    recording.push(combo);
                }
            }
            return true;
        }
    }
    if event.key == Key::Escape && state.compose.lightbox.take().is_some() {
        return true;
    }
    if state.service_url_prompt.is_some()
        || state.support.dialog.is_some()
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
        state.shortcut_pending = None;
        return modal_key(state, event, tx);
    }
    if first && let Some(handled) = sequence(state, event, tx) {
        return handled;
    }
    if state.command_center.is_some() {
        return modal_key(state, event, tx);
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
    if tx.focus_within("terminal-find") && !state.terminals.find.input.is_composing() {
        if event.key == Key::Enter && tx.focus_within("terminal-find-input") {
            crate::terminal::step_find(state, event.mods.shift, tx);
            return true;
        }
        if event.key == Key::Escape {
            crate::terminal::close_find(state, tx);
            return true;
        }
    }
    if state.open_menu.is_none() && state.file_find_key(event, tx) {
        return true;
    }
    let Some(binding) = BINDINGS
        .iter()
        .find(|b| !matches!(b.action, Fallback) && b.matches(state, event, tx))
    else {
        return false;
    };
    run(binding, state, event, tx)
}

fn modal_key(state: &mut State, event: &KeyEvent, tx: &Tx) -> bool {
    state.switcher = None;
    // Declining ⌘W lets macOS close the window.
    state.page == Page::Workspace
        && BINDINGS
            .iter()
            .any(|b| matches!(b.action, Close) && b.matches(state, event, tx))
}

fn run(binding: &Binding, state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if !binding.enabled(state, tx) {
        return false;
    }
    let action = &binding.action;
    if tx.key_repeat() {
        match action {
            Close => return state.page == Page::Workspace,
            Pin | Settings | Focus | Theme => return true,
            _ => {}
        }
    }
    match *action {
        Fallback => return crate::run_fallback(binding.id, state, tx),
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
        // The menu itself owns focus once open. Allow a second press to dismiss it.
        ModelMenu if state.open_menu == Some(ShellMenu::ComposerModel) => {
            if !tx.key_repeat() {
                state::set_open_menu(state, None);
                if let Some(owner) = state.selected_composer_key() {
                    let key = state.composer_input_key(&owner);
                    tx.focus(&key, false);
                }
            }
        }
        ModelMenu | CycleThinking | CycleMode => {
            let Some(view) = binding.controls(state) else {
                return false;
            };
            if tx.key_repeat() {
                return true;
            }
            if composer::provider_switch::locked(state, &view.target) {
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
            if !tx.key_repeat() {
                state.save_file(false);
            }
        }
        Pane(binding) => {
            if !tx.key_repeat() || matches!(binding.action, PaneAction::FocusPane(_)) {
                binding.action.run(state);
            }
        }
        NewTab | Explorer | BrowserTab | NewTerminal if tx.key_repeat() => return true,
        Explorer => state.toggle_explorer(),
        NewTab => state::set_open_menu(
            state,
            (state.open_menu != Some(ShellMenu::NewTab)).then_some(ShellMenu::NewTab),
        ),
        Draft => state::open_new_agent_tab(state),
        BrowserTab => state.open_browser_tab(None),
        NewTerminal => crate::terminal::create(state, None),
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
            let chord = binding.default.chord;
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
