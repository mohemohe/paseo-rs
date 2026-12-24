//! Tab actions keep identities across reordering and directory updates.
use crate::i18n::{Lang, tr, trf};
use crate::shortcuts::{PANE_BINDINGS, PaneAction};
use crate::state::{
    ActiveTab, AgentSession, ComposerDraftKey, State, WorkspaceTab, WorkspaceTabSlot as Slot,
    remove_workspace_tab, select_agent, select_workspace_tab,
};
use crate::view::pane_key;
use crate::{bridge::BridgeCommand, sidebar_archive::toast, theme::Theme, view::action_button};
use rune::{Color, El, Key, PointerPress, TextEdit, Tx, row, text};
use rune_kit::{Dialog, Kit, MenuItem, TextInput, context_menu};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum RenameTarget {
    Agent(String),
    Terminal(String),
}

#[derive(Default)]
pub(crate) struct TabActions {
    menu: Option<(String, Slot, PointerPress)>,
    confirm: Option<(String, Vec<Slot>, CloseWarning)>,
    rename: Option<(String, RenameTarget)>,
    input: TextEdit,
}

impl TabActions {
    pub(crate) fn asks_to_close(&self) -> bool {
        self.confirm.is_some()
    }

    pub(crate) fn restore_confirmation(&mut self, previous: Self) {
        self.confirm = previous.confirm;
    }
}

pub(crate) fn resume_command(provider: &str, session_id: &str) -> Option<String> {
    let id = session_id.trim();
    if id.is_empty() {
        return None;
    }
    let prefix = match provider.to_ascii_lowercase().as_str() {
        "claude" | "claude code" => "claude --resume",
        "codex" => "codex resume",
        "hermes" => "hermes --resume",
        "pi" => "pi --session",
        "omp" => "omp --session",
        "opencode" => "opencode --session",
        _ => return None,
    };
    Some(format!("{prefix} {id}"))
}

#[derive(Clone, Copy)]
enum Scope {
    Left,
    Right,
    Others,
    Single,
}

fn targets(tabs: &[Slot], anchor: &Slot, scope: Scope) -> Vec<Slot> {
    let Some(index) = tabs.iter().position(|tab| tab == anchor) else {
        return vec![];
    };
    tabs.iter()
        .enumerate()
        .filter(|(i, tab)| {
            !matches!(tab, Slot::PendingAgent(_))
                && match scope {
                    Scope::Left => *i < index,
                    Scope::Right => *i > index,
                    Scope::Others => *i != index,
                    Scope::Single => *i == index,
                }
        })
        .map(|(_, tab)| tab.clone())
        .collect()
}

fn agent<'a>(s: &'a State, id: &str) -> Option<&'a AgentSession> {
    s.selected_workspace()?.agents.iter().find(|a| a.id == id)
}

fn send(s: &mut State, command: BridgeCommand) -> bool {
    let lang = s.settings.lang();
    if !s.live_mode
        || (s.is_connected()
            && s.bridge_commands
                .as_ref()
                .is_some_and(|tx| tx.send(command).is_ok()))
    {
        return true;
    }
    toast(s, tr(lang, "ホストが接続されていません"));
    false
}

pub(crate) fn close(s: &mut State, tab: Slot) -> bool {
    request_close(s, targets(s.selected_workspace_tabs(), &tab, Scope::Single))
}

fn archive_id<'a>(s: &State, tab: &'a Slot) -> Option<&'a str> {
    let id = tab.agent_id()?;
    agent(s, id)
        .is_none_or(|a| a.parent_agent_id.is_none())
        .then_some(id)
}

struct CloseWarning {
    title: String,
    message: String,
    action: &'static str,
}

fn close_warning(s: &State, tabs: &[Slot], pane: bool) -> Option<CloseWarning> {
    let lang = s.settings.lang();
    let dirty_files: Vec<_> = tabs
        .iter()
        .filter_map(|tab| match tab {
            Slot::Other(WorkspaceTab::File { path }) if s.file_tab(path)?.unsaved() => {
                Some(path.as_str())
            }
            Slot::Other(tab) => Some(s.modified_plugin_panel(tab)?.title.as_str()),
            _ => None,
        })
        .collect();
    let modified = tabs
        .iter()
        .filter(|tab| {
            let Slot::Other(WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id }) =
                tab
            else {
                return false;
            };
            let key = ComposerDraftKey::draft_tab(&s.selected_workspace, *id);
            !s.compose.creating.contains_key(&key)
                && (!s.composer_is_empty(&key)
                    || s.compose
                        .drafts
                        .get(&key)
                        .and_then(|draft| draft.fork.as_ref())
                        .is_some_and(|fork| fork.history.is_some()))
        })
        .count();
    let agents = tabs.iter().filter_map(|tab| archive_id(s, tab)).count();
    let terminals = tabs
        .iter()
        .filter(|tab| matches!(tab, Slot::Other(WorkspaceTab::Terminal { .. })))
        .count();
    // Upstream `closeTerminalMessage`.
    let terminal_notice = if terminals > 1 {
        trf(
            lang,
            "{0}件のターミナルで実行中のプロセスはすぐに停止されます。",
            &[&terminals.to_string()],
        )
    } else {
        tr(
            lang,
            "このターミナルで実行中のプロセスはすぐに停止されます。",
        )
        .to_owned()
    };
    if pane {
        let others = tabs.len() - agents;
        let mut message = match (agents, others) {
            (0, _) => trf(lang, "{0}件のタブを閉じます。", &[&others.to_string()]),
            (_, 0) => trf(
                lang,
                "{0}件のエージェントをアーカイブします。",
                &[&agents.to_string()],
            ),
            _ => trf(
                lang,
                "{0}件のエージェントをアーカイブし、{1}件のタブを閉じます。",
                &[&agents.to_string(), &others.to_string()],
            ),
        };
        let unsaved = modified + dirty_files.len();
        if unsaved > 0 {
            message.push_str("\n\n");
            message.push_str(&trf(
                lang,
                "{0} 個のタブに未保存の変更があります。閉じると下書きが破棄されます。",
                &[&unsaved.to_string()],
            ));
        }
        if terminals > 0 {
            message.push_str("\n\n");
            message.push_str(&terminal_notice);
        }
        return Some(CloseWarning {
            title: tr(lang, "ペインを閉じますか？").to_owned(),
            message,
            action: tr(lang, "閉じる"),
        });
    }
    let running = tabs.iter().any(|tab| {
        archive_id(s, tab)
            .and_then(|id| agent(s, id))
            .is_some_and(AgentSession::turn_running)
    });
    if modified == 0 && !running && dirty_files.is_empty() {
        // Upstream confirms closing a terminal tab: its process is killed.
        return (terminals > 0).then(|| CloseWarning {
            title: if terminals > 1 {
                trf(
                    lang,
                    "{0}件のターミナルを閉じますか？",
                    &[&terminals.to_string()],
                )
            } else {
                tr(lang, "ターミナルを閉じますか？").to_owned()
            },
            message: terminal_notice,
            action: tr(lang, "閉じる"),
        });
    }
    let mut message = String::new();
    let mut append = |part: &str| {
        if lang == Lang::En && !message.is_empty() {
            message.push(' ');
        }
        message.push_str(part);
    };
    if agents > 0 {
        append(&trf(
            lang,
            "{0}件のエージェントをアーカイブします。",
            &[&agents.to_string()],
        ));
        if running {
            append(tr(lang, "実行中のエージェントは停止します。"));
        }
    }
    if modified > 0 {
        if tabs.len() == 1 {
            append(tr(
                lang,
                "このタブには未保存の変更があります。閉じると下書きの本文と添付ファイルが破棄されます。",
            ));
        } else {
            append(&trf(
                lang,
                "{0} 個のタブに未保存の変更があります。閉じると下書きの本文と添付ファイルが破棄されます。",
                &[&modified.to_string()],
            ));
        }
    }
    if let [path] = dirty_files.as_slice() {
        append(&trf(
            lang,
            "「{0}」には未保存の変更があります。閉じると下書きが破棄されます。",
            &[path],
        ));
    } else if !dirty_files.is_empty() {
        append(&trf(
            lang,
            "{0} 件のファイルの未保存の変更が破棄されます（{1}）。",
            &[
                &dirty_files.len().to_string(),
                &dirty_files.join(tr(lang, "、")),
            ],
        ));
    }
    if terminals > 0 {
        append(&terminal_notice);
    }
    Some(CloseWarning {
        title: if running {
            tr(lang, "実行中のエージェントをアーカイブしますか？").to_owned()
        } else {
            tr(lang, "未保存の変更").to_owned()
        },
        message,
        action: if modified > 0 || !dirty_files.is_empty() {
            tr(lang, "保存せずに閉じる")
        } else {
            tr(lang, "アーカイブ")
        },
    })
}

fn request_close(s: &mut State, tabs: Vec<Slot>) -> bool {
    let warning = close_warning(s, &tabs, false);
    request_close_with_warning(s, tabs, warning)
}

pub(crate) fn request_pane_close(s: &mut State) -> bool {
    let tabs = s.selected_workspace_tabs().to_vec();
    let warning = close_warning(s, &tabs, true);
    request_close_with_warning(s, tabs, warning)
}

fn request_close_with_warning(
    s: &mut State,
    tabs: Vec<Slot>,
    warning: Option<CloseWarning>,
) -> bool {
    if tabs.is_empty() || s.tab_actions.confirm.is_some() {
        return false;
    }
    if let Some(warning) = warning {
        s.tab_actions.confirm = Some((s.selected_workspace.clone(), tabs, warning));
    } else {
        commit_close(s, tabs);
    }
    true
}

pub(crate) fn archive_agent_tab(s: &mut State, id: &str) -> bool {
    if !send(s, BridgeCommand::ArchiveAgents(vec![id.to_owned()])) {
        return false;
    }
    finish_close(s, vec![Slot::Agent(id.to_owned())], true);
    true
}

fn commit_close(s: &mut State, mut tabs: Vec<Slot>) {
    let current = s.selected_workspace_tabs();
    tabs.retain_mut(|tab| {
        if let Slot::PendingAgent(id) = tab
            && let Some(listed) = current
                .iter()
                .find(|slot| matches!(slot, Slot::Agent(a) if a == id))
        {
            *tab = listed.clone();
            return true;
        }
        current.contains(tab)
    });
    let agents: Vec<_> = tabs
        .iter()
        .filter_map(|tab| archive_id(s, tab))
        .map(str::to_owned)
        .collect();
    if !agents.is_empty() && !send(s, BridgeCommand::ArchiveAgents(agents)) {
        tabs.retain(|tab| archive_id(s, tab).is_none());
    }
    let terminals: Vec<String> = tabs
        .iter()
        .filter_map(|tab| match tab {
            Slot::Other(WorkspaceTab::Terminal { terminal_id }) => Some(terminal_id.clone()),
            _ => None,
        })
        .collect();
    crate::terminal::closed(s, &terminals);
    finish_close(s, tabs, false);
}

/// Closes the tabs. An active one gives way to the tab it was opened from, then to the tab on its
/// right, then on its left. A pane that loses its last tab returns to that opener anywhere.
pub(crate) fn finish_close(s: &mut State, tabs: Vec<Slot>, archive_children: bool) {
    let ws = s.selected_workspace.clone();
    let order = s.selected_workspace_tabs().to_vec();
    let active = match &s.active_tab {
        ActiveTab::Other(tab) => Slot::Other(tab.clone()),
        ActiveTab::Agent => s.compose.pending_selection.as_ref().map_or_else(
            || Slot::Agent(s.selected_agent.clone()),
            |(_, id)| Slot::PendingAgent(id.clone()),
        ),
    };
    let survivor = |tab: &&Slot| !tabs.contains(tab) && !matches!(tab, Slot::PendingAgent(_));
    let parent = s
        .tab_parents
        .iter()
        .find(|(workspace, tab, _)| *workspace == ws && *tab == active && tabs.contains(tab))
        .map(|(_, _, parent)| parent.clone());
    s.tab_parents.retain(|(workspace, tab, parent)| {
        *workspace != ws || !(tabs.contains(tab) || tabs.contains(parent))
    });
    let fallback = order
        .iter()
        .position(|slot| slot == &active)
        .filter(|_| tabs.contains(&active))
        .and_then(|i| {
            order
                .iter()
                .filter(|tab| parent.as_ref() == Some(*tab))
                .chain(&order[i + 1..])
                .chain(order[..i].iter().rev())
                .find(survivor)
        });
    for tab in &tabs {
        if let Slot::Other(other) = tab {
            remove_workspace_tab(s, other);
        }
    }
    for (index, slot) in order.iter().enumerate() {
        if let Slot::Agent(id) | Slot::PendingAgent(id) = slot
            && tabs.contains(slot)
        {
            if !archive_children && archive_id(s, slot).is_none() {
                s.closed_child_tabs.insert(id.clone());
                continue;
            }
            let pane_id = s.workspace_tabs[&ws].focused_pane_id;
            s.pending_archives
                .insert(id.clone(), (ws.clone(), pane_id, index));
        }
    }
    if tabs.iter().any(|tab| tab.agent_id().is_some()) {
        s.reconcile_workspace_tabs();
        if !s.live_mode {
            for id in tabs.iter().filter_map(Slot::agent_id) {
                s.finish_tab_archive(id, None);
            }
        }
    }
    let lost_agent = tabs.contains(&Slot::Agent(s.selected_agent.clone()));
    if lost_agent {
        s.selected_agent = s
            .selected_workspace_tabs()
            .iter()
            .find_map(|tab| match tab {
                Slot::Agent(id) => Some(id.clone()),
                _ => None,
            })
            .unwrap_or_default();
    }
    if fallback.is_none()
        && let Some(parent) = parent.filter(|tab| !tabs.contains(tab))
        && let Some(pane) = s.selected_workspace_layout().and_then(|layout| {
            let mut panes = layout.panes();
            panes.find(|(pane, _)| pane.slots.contains(&parent))
        })
    {
        let pane = pane.0.id;
        s.focus_pane(pane);
        s.select_slot(Some(parent));
        return;
    }
    match fallback {
        Some(Slot::Agent(id)) => select_agent(s, &ws, id),
        other => {
            if let Some(Slot::Other(tab)) = other {
                select_workspace_tab(s, tab);
            }
            if lost_agent {
                s.notify_selected_agent();
            }
        }
    }
    s.sync_composer_owner();
}

pub(crate) fn dismiss(s: &mut State) {
    s.tab_actions.menu = None;
}

pub(crate) fn open(s: &mut State, slot: Slot, point: PointerPress) {
    s.open_menu = None;
    s.file_panels.open_with = false;
    s.tab_actions.menu = Some((s.selected_workspace.clone(), slot, point));
}

fn save(s: &mut State, tx: &mut Tx) {
    let Some((ws, target)) = s.tab_actions.rename.take() else {
        return;
    };
    tx.blur();
    let name = s.tab_actions.input.text.trim().to_owned();
    if ws != s.selected_workspace || name.is_empty() {
        return;
    }
    match target {
        RenameTarget::Agent(id) => {
            if agent(s, &id).is_none_or(|a| a.title == name) {
                return;
            }
            if s.live_mode {
                send(s, BridgeCommand::RenameAgent { agent_id: id, name });
            } else if let Some(a) = s
                .workspaces
                .iter_mut()
                .find(|w| w.id == ws)
                .and_then(|w| w.agents.iter_mut().find(|a| a.id == id))
            {
                a.title = name;
            }
        }
        RenameTarget::Terminal(id) => {
            crate::terminal::rename(s, &id, name);
        }
    }
}

// Each Rune window owns its buffers. Share only the dirty count
// with project windows, including those opened from another project window.
#[derive(Default)]
pub(crate) struct QuitGuard {
    total: Arc<AtomicUsize>,
    local: usize,
    /// The release that the primary window found, for the windows opened later.
    pub(crate) update: Arc<std::sync::Mutex<Option<crate::updates::AvailableUpdate>>>,
    pub(crate) role: crate::live::WindowRole,
}

impl QuitGuard {
    pub(crate) fn project(&self) -> Self {
        Self {
            total: self.total.clone(),
            local: 0,
            update: self.update.clone(),
            role: crate::live::WindowRole::Project,
        }
    }

    fn publish(&mut self, count: usize) {
        if count > self.local {
            self.total.fetch_add(count - self.local, Ordering::Relaxed);
        } else if count < self.local {
            self.total.fetch_sub(self.local - count, Ordering::Relaxed);
        }
        self.local = count;
    }
}

impl Drop for QuitGuard {
    fn drop(&mut self) {
        self.total.fetch_sub(self.local, Ordering::Relaxed);
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum QuitConfirmation {
    App(usize),
    Window(usize),
}

pub(crate) fn request_window_close(s: &mut State) -> rune::QuitResponse {
    if s.quit_guard.role == crate::live::WindowRole::Primary {
        return request_quit(s);
    }
    let count = s.publish_unsaved();
    request_discard(s, QuitConfirmation::Window(count))
}

impl State {
    /// Counts the files and plugin panels of this window that have unsaved edits.
    pub(crate) fn publish_unsaved(&mut self) -> usize {
        let files = self.files.values().filter(|file| file.unsaved()).count();
        let plugins = self.plugin_runtime_snapshots.iter();
        let panels = plugins.flat_map(|plugin| &plugin.panels);
        let count = files + panels.filter(|panel| panel.modified).count();
        self.quit_guard.publish(count);
        count
    }
}

/// The files and plugin panels with unsaved edits in every window.
pub(crate) fn unsaved_tabs(s: &mut State) -> usize {
    s.publish_unsaved();
    s.quit_guard.total.load(Ordering::Relaxed)
}

pub(crate) fn request_quit(s: &mut State) -> rune::QuitResponse {
    let count = unsaved_tabs(s);
    request_discard(s, QuitConfirmation::App(count))
}

fn request_discard(s: &mut State, request: QuitConfirmation) -> rune::QuitResponse {
    let (QuitConfirmation::App(count) | QuitConfirmation::Window(count)) = request;
    if count == 0 {
        s.quit_confirmation = None;
        return rune::QuitResponse::Quit;
    }
    s.tab_actions.confirm = None;
    s.quit_confirmation = Some(request);
    rune::QuitResponse::Defer
}

fn cancel_confirmation(s: &mut State, quit: bool) {
    if quit {
        s.quit_confirmation = None;
        crate::updates::flow::cancelled(s);
    } else {
        s.tab_actions.confirm = None;
    }
}

fn confirm_quit(s: &mut State, tx: &mut Tx) {
    match s.quit_confirmation.take() {
        Some(QuitConfirmation::App(_)) => {
            // An update restarts the app itself.
            if !crate::updates::flow::confirmed(s, tx) {
                tx.quit();
            }
        }
        Some(QuitConfirmation::Window(_)) => tx.close_window(),
        None => {}
    }
}

pub(crate) fn quit_dialog(s: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    if let Some(QuitConfirmation::App(count) | QuitConfirmation::Window(count)) =
        s.quit_confirmation
    {
        let lang = s.settings.lang();
        let warning = CloseWarning {
            title: tr(lang, "未保存の変更").to_owned(),
            message: trf(
                lang,
                "{0} 個のタブに未保存の変更があります。閉じると下書きが破棄されます。",
                &[&count.to_string()],
            ),
            action: tr(lang, "保存せずに閉じる"),
        };
        confirmation_dialog(&warning, true, lang, t, kit, layer);
    }
}

fn confirmation_dialog(
    warning: &CloseWarning,
    quit: bool,
    lang: Lang,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) {
    Dialog::new(
        if quit { "quit-confirm" } else { "tab-confirm" },
        warning.title.as_str(),
    )
    .open(true)
    .width(480.)
    .fit()
    .child(
        text(warning.message.clone())
            .w_full()
            .wrap()
            .color(t.foreground),
    )
    .footer(
        row()
            .gap(8.)
            .child(action_button(
                "tab-cancel",
                tr(lang, "キャンセル"),
                tr(lang, "キャンセル"),
                true,
                t.surface3,
                t.foreground,
                move |s, _| cancel_confirmation(s, quit),
            ))
            .child(action_button(
                "tab-archive",
                warning.action,
                warning.action,
                true,
                t.destructive,
                Color::WHITE,
                move |s, tx| {
                    if quit {
                        confirm_quit(s, tx);
                    } else if let Some((ws, tabs, _)) = s.tab_actions.confirm.take()
                        && ws == s.selected_workspace
                    {
                        commit_close(s, tabs);
                    }
                },
            )),
    )
    .on_close(move |s: &mut State| cancel_confirmation(s, quit))
    .build(kit, layer);
}

pub(crate) fn dialogs(s: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = s.settings.lang();
    crate::file_panels::picker(s, t, kit, layer);
    if let Some((ws, _, warning)) = &s.tab_actions.confirm
        && ws == &s.selected_workspace
    {
        confirmation_dialog(warning, false, lang, t, kit, layer);
    }
    if let Some((ws, target)) = &s.tab_actions.rename
        && ws == &s.selected_workspace
    {
        let dialog_title = match target {
            RenameTarget::Agent(_) => tr(lang, "エージェントの名前を変更"),
            RenameTarget::Terminal(_) => tr(lang, "ターミナルの名前を変更"),
        };
        Dialog::new("tab-rename-dialog", dialog_title)
            .open(true)
            .width(400.)
            .fit()
            .child(
                TextInput::new(&s.tab_actions.input)
                    .autofocus()
                    .label(dialog_title)
                    .on_edit(|s: &mut State| &mut s.tab_actions.input)
                    .on_key(|s: &mut State, e, _| {
                        if e.key == Key::Escape {
                            s.tab_actions.rename = None;
                            true
                        } else {
                            false
                        }
                    })
                    .on_submit(save)
                    .build(kit)
                    .key("tab-name"),
            )
            .footer(action_button(
                "tab-save",
                tr(lang, "名前を変更"),
                tr(lang, "名前を変更"),
                true,
                t.surface_selected,
                t.foreground,
                save,
            ))
            .on_close(|s: &mut State| s.tab_actions.rename = None)
            .build(kit, layer);
    }
}

pub(crate) fn wrap(
    s: &State,
    rail: El,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    pane: Option<u64>,
    focused: bool,
) -> El {
    let lang = s.settings.lang();
    if focused {
        dialogs(s, t, kit, layer);
    }
    let target = s.tab_actions.menu.as_ref().filter(|(ws, slot, _)| {
        focused && ws == &s.selected_workspace && s.selected_workspace_tabs().contains(slot)
    });
    let mut menu = context_menu(pane_key(pane, "tab-menu"), rail, target.map(|v| v.2))
        .label(tr(lang, "タブアクション"));
    if let Some((ws, slot, _)) = target {
        if let Slot::Agent(id) = slot {
            for (key, label) in [
                ("resume", tr(lang, "再開コマンドをコピー")),
                ("id", tr(lang, "エージェントIDをコピー")),
                ("rename", tr(lang, "名前を変更")),
            ] {
                let id = id.clone();
                let ws = ws.clone();
                menu = menu.item(
                    MenuItem::new(label)
                        .key(pane_key(pane, &format!("tab-menu-{key}")))
                        .on_select_tx(move |s: &mut State, tx| {
                            s.tab_actions.menu = None;
                            if ws != s.selected_workspace {
                                return;
                            }
                            let Some(a) = agent(s, &id) else { return };
                            match key {
                                "id" => {
                                    tx.copy(id.clone());
                                    toast(s, tr(lang, "エージェントIDをコピーしました"));
                                }
                                "resume" => {
                                    if let Some(cmd) = a
                                        .provider_session_id
                                        .as_deref()
                                        .and_then(|sid| resume_command(&a.provider, sid))
                                    {
                                        tx.copy(cmd);
                                        toast(s, tr(lang, "再開コマンドをコピーしました"));
                                    } else {
                                        toast(s, tr(lang, "再開コマンドを取得できません"));
                                    }
                                }
                                _ => {
                                    let mut input = TextEdit::new(&a.title);
                                    input.set_selection(0, a.title.len());
                                    s.tab_actions.input = input;
                                    s.tab_actions.rename =
                                        Some((ws.clone(), RenameTarget::Agent(id.clone())));
                                }
                            }
                        }),
                );
            }
            menu = menu.separator();
        } else if let Slot::Other(WorkspaceTab::Terminal { terminal_id }) = slot {
            let terminal_id = terminal_id.clone();
            let ws = ws.clone();
            menu = menu
                .item(
                    MenuItem::new(tr(lang, "名前を変更"))
                        .key(pane_key(pane, "tab-menu-rename"))
                        .on_select(move |s: &mut State| {
                            s.tab_actions.menu = None;
                            if ws != s.selected_workspace {
                                return;
                            }
                            let current = s.terminals.title(&terminal_id).unwrap_or_default();
                            let mut input = TextEdit::new(&current);
                            input.set_selection(0, current.len());
                            s.tab_actions.input = input;
                            s.tab_actions.rename =
                                Some((ws.clone(), RenameTarget::Terminal(terminal_id.clone())));
                        }),
                )
                .separator();
        }
        if let Slot::Other(WorkspaceTab::File { path }) = slot
            && let key = pane_key(pane, "tab-menu-open-with")
            && let Some(item) = crate::file_panels::open_with(s, path, &key, t)
        {
            menu = menu.item(item).separator();
        }
        if let Some(id) = pane
            && s.can_maximize_pane()
        {
            let label = if s.maximized_pane().is_some() {
                "ペインを元に戻す"
            } else {
                "ペインを最大化"
            };
            menu = menu.item(
                MenuItem::new(tr(lang, label))
                    .key(pane_key(pane, "tab-menu-maximize-pane"))
                    .on_select(move |s: &mut State| {
                        s.tab_actions.menu = None;
                        s.toggle_pane_maximized(id);
                    }),
            );
        }
        // Upstream's tab rail splits to an empty pane, leaving the target tab in place.
        for binding in PANE_BINDINGS.iter().filter(|b| match b.action {
            PaneAction::Split(_) => true,
            PaneAction::ClosePane => pane.is_some(),
            _ => false,
        }) {
            menu = menu.item(
                MenuItem::new(tr(lang, binding.label))
                    .key(pane_key(pane, &format!("tab-menu-{}", binding.id)))
                    .on_select(move |s: &mut State| {
                        s.tab_actions.menu = None;
                        binding.action.run(s);
                    }),
            );
        }
        menu = menu.separator();
        for (key, label, scope) in [
            ("left", tr(lang, "左のタブを閉じる"), Scope::Left),
            ("right", tr(lang, "右のタブを閉じる"), Scope::Right),
            ("others", tr(lang, "他のタブを閉じる"), Scope::Others),
            ("close", tr(lang, "閉じる"), Scope::Single),
        ] {
            if matches!(scope, Scope::Single) {
                menu = menu.separator();
            }
            let slot = slot.clone();
            let ws = ws.clone();
            menu = menu.item(
                MenuItem::new(label)
                    .key(pane_key(pane, &format!("tab-menu-{key}")))
                    .disabled(targets(s.selected_workspace_tabs(), &slot, scope).is_empty())
                    .on_select(move |s: &mut State| {
                        s.tab_actions.menu = None;
                        if ws == s.selected_workspace {
                            request_close(s, targets(s.selected_workspace_tabs(), &slot, scope));
                        }
                    }),
            );
        }
    }
    menu.on_close(|s: &mut State| s.tab_actions.menu = None)
        .build(kit, layer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_f12_quit_counts_all_windows_but_project_close_is_local() {
        use crate::state::file_tab::open_dirty_file;
        use rune::QuitResponse::Defer;

        let mut primary = State::default();
        let window = crate::project_window(
            crate::app(crate::spec()),
            primary.quit_guard.project(),
            "proj-awayuki".into(),
            None,
        );
        let mut rt = window
            .app
            .headless_runtime((1280., 800.), rune::Env::default());
        let project = &mut rt.state;
        open_dirty_file(project, "project.txt");
        assert_eq!(request_window_close(&mut primary), Defer);
        assert_eq!(primary.quit_confirmation, Some(QuitConfirmation::App(1)));
        assert!(project.quit_confirmation.is_none());
        cancel_confirmation(&mut primary, true);
        assert!(project.file_tab("project.txt").unwrap().dirty());

        open_dirty_file(&mut primary, "main.txt");
        assert_eq!(request_quit(&mut primary), Defer);
        assert_eq!(primary.quit_confirmation, Some(QuitConfirmation::App(2)));
        cancel_confirmation(&mut primary, true);
        assert_eq!(request_quit(project), Defer);
        assert_eq!(project.quit_confirmation, Some(QuitConfirmation::App(2)));
        cancel_confirmation(project, true);
        assert_eq!(rt.request_close(), rune::CloseResponse::Defer);
        assert_eq!(
            rt.state.quit_confirmation,
            Some(QuitConfirmation::Window(1))
        );
        rt.click("tab-archive");
        assert!(!rt.quitted());
        assert!(rt.state.quit_confirmation.is_none());
        drop(rt);
        assert_eq!(request_quit(&mut primary), Defer);
        assert_eq!(primary.quit_confirmation, Some(QuitConfirmation::App(1)));
    }

    #[test]
    fn explorer_d1_close_and_quit_hooks_share_the_discard_dialog() {
        let mut rt =
            crate::app(crate::spec()).headless_runtime((1280., 800.), rune::Env::default());
        crate::state::file_tab::open_dirty_file(&mut rt.state, "notes.txt");
        assert_eq!(rt.request_close(), rune::CloseResponse::Defer);
        assert_eq!(
            rt.request_quit(rune::QuitReason::User),
            rune::QuitResponse::Defer
        );
        rt.click("tab-cancel");
        assert!(!rt.quitted());
        assert!(rt.state.quit_confirmation.is_none());
        assert!(rt.state.file_tab("notes.txt").unwrap().dirty());
        assert_eq!(
            rt.request_quit(rune::QuitReason::User),
            rune::QuitResponse::Defer
        );
        rt.click("tab-archive");
        assert!(rt.state.quit_confirmation.is_none());
    }

    #[test]
    fn explorer_d1_confirm_sends_programmatic_quit() {
        // Rune records quitted() only for request_quit. A Tx::quit inside
        // that hook overrides Defer, making the shell request observable.
        let mut rt = crate::app(crate::spec())
            .on_quit_request(|s, tx| {
                confirm_quit(s, tx);
                rune::QuitResponse::Defer
            })
            .headless_runtime((1280., 800.), rune::Env::default());
        rt.state.quit_confirmation = Some(QuitConfirmation::App(1));
        assert_eq!(
            rt.request_quit(rune::QuitReason::User),
            rune::QuitResponse::Quit
        );
        assert!(rt.quitted());
    }

    #[test]
    fn explorer_d1_quit_checks_inactive_workspaces_and_keeps_edits_on_cancel() {
        let mut s = State::default();
        assert!(matches!(request_quit(&mut s), rune::QuitResponse::Quit));
        crate::state::file_tab::open_dirty_file(&mut s, "notes.txt");
        let workspace = std::mem::replace(&mut s.selected_workspace, "other".into());
        for _ in 0..2 {
            assert!(matches!(request_quit(&mut s), rune::QuitResponse::Defer));
            assert_eq!(s.quit_confirmation, Some(QuitConfirmation::App(1)));
        }
        cancel_confirmation(&mut s, true);
        assert!(s.quit_confirmation.is_none());
        assert_eq!(
            s.files[&(workspace, "notes.txt".into())].edit.text,
            "edited"
        );
        assert!(matches!(request_quit(&mut s), rune::QuitResponse::Defer));
        confirm_quit(&mut s, &mut Tx::default());
        assert!(s.quit_confirmation.is_none());
    }

    #[test]
    fn closing_a_tab_returns_to_its_opener_then_the_right_then_the_left() {
        let close = |s: &mut State| assert!(s.close_active_tab());
        let mut s = State::default();
        let (first, second) = ("agent-claude", "agent-review");
        crate::state::open_new_agent_tab(&mut s);
        let draft = s.active_slot().unwrap();
        // Nothing to its right: the left neighbor, although another agent was used last.
        close(&mut s);
        assert_eq!(s.active_slot(), Some(Slot::Agent(second.into())));

        s.open_file_tab("right.txt");
        let right = s.active_slot().unwrap();
        s.select_slot(Some(Slot::Agent(first.into())));
        s.open_file_tab_from_link("linked.txt", None);
        s.rename_file_tabs(&s.selected_workspace.clone(), "linked.txt", "renamed.txt");
        close(&mut s);
        assert_eq!(s.active_slot(), Some(Slot::Agent(first.into())));

        // A tab closed other than from its menu, as an exited terminal is, follows the policy too.
        s.open_file_tab("left.txt");
        s.move_workspace_tab(&s.selected_workspace.clone(), 3, 0);
        let left = WorkspaceTab::File {
            path: "left.txt".into(),
        };
        crate::state::close_workspace_tab(&mut s, &left);
        assert_eq!(s.active_slot(), Some(Slot::Agent(first.into())));
        assert!(s.selected_workspace_tabs().contains(&right));
        assert!(!s.selected_workspace_tabs().contains(&draft));
        assert!(s.tab_parents.is_empty());
    }

    #[test]
    fn closing_a_panes_last_tab_returns_to_its_opener_in_another_pane() {
        use crate::state::PaneDirection;
        let mut s = State::default();
        let opener = Slot::Agent("agent-claude".into());
        s.select_slot(Some(opener.clone()));
        s.open_file_tab_from_link("linked.txt", None);
        assert!(s.split_pane(PaneDirection::Right));
        assert!(s.focus_adjacent_pane(PaneDirection::Left));
        assert!(s.move_active_tab_to_adjacent_pane(PaneDirection::Right));
        assert!(s.focus_adjacent_pane(PaneDirection::Left));
        s.select_slot(Some(Slot::Agent("agent-review".into())));
        assert!(s.focus_adjacent_pane(PaneDirection::Right));
        assert!(s.close_active_tab());
        assert_eq!(s.active_slot(), Some(opener));
    }

    #[test]
    fn bulk_close_confirms_all_dirty_files_before_closing_clean_tabs_or_agents() {
        for scope in [Scope::Others, Scope::Right] {
            let mut s = State::default();
            let anchor = s.selected_workspace_tabs()[0].clone();
            s.open_file_tab("clean.txt");
            crate::state::file_tab::open_dirty_file(&mut s, "one.txt");
            crate::state::file_tab::open_dirty_file(&mut s, "two.txt");
            let original = s.selected_workspace_tabs().to_vec();
            let tabs = targets(&original, &anchor, scope);

            assert!(request_close(&mut s, tabs.clone()));
            let (_, _, warning) = s.tab_actions.confirm.take().unwrap();
            assert_eq!(warning.action, "保存せずに閉じる");
            assert!(warning.message.contains("2 件のファイル"));
            assert!(warning.message.contains("one.txt"));
            assert!(warning.message.contains("two.txt"));
            assert_eq!(s.selected_workspace_tabs(), original);
            assert!(agent(&s, "agent-review").is_some());
            assert!(s.file_tab("clean.txt").is_some());
            assert!(s.file_tab("one.txt").unwrap().dirty());
            assert!(s.file_tab("two.txt").unwrap().dirty());

            assert!(request_close(&mut s, tabs));
            let (_, confirmed, _) = s.tab_actions.confirm.take().unwrap();
            commit_close(&mut s, confirmed);
            assert_eq!(s.selected_workspace_tabs(), &[anchor]);
            assert!(s.files.is_empty());
            assert!(s.file_discard.is_none());
            assert!(agent(&s, "agent-review").is_none());
        }
    }

    #[test]
    fn draft_close_checks_visible_text_and_preserves_in_flight_creation() {
        let mut s = State::default();
        crate::state::open_new_agent_tab(&mut s);
        let key = s.selected_composer_key().unwrap();
        s.set_composer_text(&key, "unsent".into());
        assert!(s.close_active_tab());
        let (_, tabs, warning) = s.tab_actions.confirm.take().unwrap();
        assert_eq!(warning.action, "保存せずに閉じる");
        assert_eq!(s.composer_text(&key), "unsent");
        assert!(s.selected_workspace_tabs().contains(&tabs[0]));
        s.set_composer_text(&key, String::new());
        s.compose.creating.insert(key.clone(), Default::default());
        assert!(s.close_active_tab());
        assert!(s.tab_actions.confirm.is_none());
        assert!(s.compose.creating[&key].tab_closed);
    }

    #[test]
    fn fork_history_alone_warns_unless_creation_is_in_flight() {
        use crate::composer::{Creation, mock_agent_config, open_fork_draft};
        let mut s = State::default();
        let history = serde_json::from_value(serde_json::json!({
            "type": "text", "mimeType": "text/plain", "contextKind": "chat_history",
            "title": "Chat history", "text": "history"
        }))
        .unwrap();
        open_fork_draft(
            &mut s,
            "ws-paseo",
            mock_agent_config("high", false, false),
            history,
            false,
        );
        let key = s.selected_composer_key().unwrap();
        assert!(s.composer_is_empty(&key));
        assert!(s.close_active_tab());
        let (_, tabs, _) = s.tab_actions.confirm.take().unwrap();
        s.compose.creating.insert(
            key,
            Creation {
                prompt: String::new(),
                tab_closed: false,
                attachments: vec![],
            },
        );
        assert!(close_warning(&s, &tabs, false).is_none());
    }

    #[test]
    fn pane_reconciliation_closes_pending_agent_even_after_promotion() {
        for listed in [false, true] {
            let mut s = State::default();
            assert!(s.split_pane(crate::state::PaneDirection::Right));
            let key = s.selected_composer_key().unwrap();
            crate::composer::agent_created(&mut s, &key.workspace_id, &key.agent_id, "created");
            assert_eq!(
                s.selected_workspace_tabs(),
                [Slot::PendingAgent("created".into())]
            );
            let (tx, rx) = std::sync::mpsc::channel();
            s.live_mode = true;
            s.bridge_commands = Some(tx);
            assert!(s.close_pane());
            if listed {
                let mut rows = s.workspaces.clone();
                rows[0].agents.push(AgentSession {
                    id: "created".into(),
                    ..Default::default()
                });
                s.replace_live_workspaces(rows);
                assert_eq!(s.selected_workspace_tabs(), [Slot::Agent("created".into())]);
            }
            let (_, tabs, _) = s.tab_actions.confirm.take().unwrap();
            commit_close(&mut s, tabs);
            assert!(!s.can_maximize_pane());
            assert!(rx.try_iter().any(|command| {
                command == BridgeCommand::ArchiveAgents(vec!["created".into()])
            }));
        }
    }

    #[test]
    fn close_pane_archives_only_unparented_agents() {
        use crate::state::PaneDirection::{Left, Right};
        let mut s = State::default();
        s.workspaces[0].agents[1].parent_agent_id = Some("agent-claude".into());
        assert!(s.split_pane(Right));
        let remaining = s.selected_workspace_tabs().to_vec();
        assert!(s.focus_adjacent_pane(Left));
        let (tx, rx) = std::sync::mpsc::channel();
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        assert!(s.close_pane());
        let (_, tabs, warning) = s.tab_actions.confirm.take().unwrap();
        assert_eq!(
            warning.message,
            "1件のエージェントをアーカイブし、1件のタブを閉じます。"
        );
        commit_close(&mut s, tabs);
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::ArchiveAgents(vec!["agent-claude".into()])
        );
        assert!(
            !rx.try_iter()
                .any(|cmd| matches!(cmd, BridgeCommand::ArchiveAgents(_)))
        );
        assert!(!s.pending_archives.contains_key("agent-review"));
        s.reconcile_workspace_tabs();
        assert!(agent(&s, "agent-review").is_some());
        assert_eq!(s.selected_workspace_layout().unwrap().panes().count(), 1);
        assert_eq!(s.selected_workspace_tabs(), remaining);
    }

    #[test]
    fn running_child_tab_closes_without_archive_and_can_reopen() {
        let mut s = State::default();
        let child = &mut s.workspaces[0].agents[1];
        child.parent_agent_id = Some("agent-claude".into());
        child.turn_open = true;
        let tab = Slot::Agent(child.id.clone());
        assert!(close(&mut s, tab.clone()));
        assert!(s.tab_actions.confirm.is_none());
        assert!(!s.selected_workspace_tabs().contains(&tab));
        let ws = s.selected_workspace.clone();
        select_agent(&mut s, &ws, "agent-review");
        s.reconcile_workspace_tabs();
        assert!(s.selected_workspace_tabs().contains(&tab));
    }

    #[test]
    fn close_pane_confirms_once_then_discards_draft_and_archives_only_its_agent() {
        use crate::state::PaneDirection::{Left, Right};
        let mut s = State::default();
        assert!(!s.close_pane());
        assert!(s.tab_actions.confirm.is_none());
        assert!(s.split_pane(Right));
        assert!(s.focus_adjacent_pane(Left));
        assert!(s.move_active_tab_to_adjacent_pane(Right));
        crate::state::open_new_agent_tab(&mut s);
        s.selected_composer_mut().replace_text("work");
        let original = s.selected_workspace_tabs().to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        assert!(s.close_pane());
        let (_, tabs, warning) = s.tab_actions.confirm.as_ref().unwrap();
        assert_eq!(tabs, &original);
        assert_eq!(warning.title, "ペインを閉じますか？");
        assert_eq!(warning.action, "閉じる");
        assert_eq!(
            warning.message,
            "1件のエージェントをアーカイブし、1件のタブを閉じます。\n\n1 個のタブに未保存の変更があります。閉じると下書きが破棄されます。"
        );
        cancel_confirmation(&mut s, false);
        assert_eq!(s.selected_workspace_tabs(), original);
        assert_eq!(s.composer.text, "work");
        assert!(rx.try_recv().is_err());
        assert!(s.close_pane());
        let (_, tabs, _) = s.tab_actions.confirm.take().unwrap();
        commit_close(&mut s, tabs);
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::ArchiveAgents(vec!["agent-claude".into()])
        );
        assert_eq!(s.selected_workspace_layout().unwrap().panes().count(), 1);
        assert_eq!(
            s.selected_workspace_tabs(),
            [Slot::Agent("agent-review".into())]
        );
        assert!(s.tab_actions.confirm.is_none());
    }

    #[test]
    fn attachment_only_draft_and_running_agent_share_one_warning() {
        use crate::composer::{AttachmentKind, ComposerAttachment, UploadStatus};
        let mut s = State::default();
        crate::state::open_new_agent_tab(&mut s);
        let key = s.selected_composer_key().unwrap();
        s.compose.attachments.insert(
            key.clone(),
            vec![ComposerAttachment {
                id: 1,
                name: "a.txt".into(),
                size: 1,
                mime_type: "text/plain".into(),
                kind: AttachmentKind::File {
                    path: "a.txt".into(),
                    status: UploadStatus::Uploading(1),
                },
            }],
        );
        assert!(s.close_active_tab());
        assert!(s.tab_actions.confirm.take().is_some());
        crate::state::open_new_agent_tab(&mut s);
        let anchor = s.selected_workspace_tabs().last().unwrap().clone();
        let tabs = targets(s.selected_workspace_tabs(), &anchor, Scope::Left);
        assert!(
            close_warning(&s, &tabs, false)
                .unwrap()
                .message
                .contains("下書き")
        );
        s.workspaces[0].agents[0].turn_open = true;
        assert!(request_close(&mut s, tabs.clone()));
        let (_, confirmed, warning) = s.tab_actions.confirm.take().unwrap();
        assert_eq!(confirmed, tabs);
        assert!(warning.message.contains("停止"));
        assert!(warning.message.contains("1 個のタブ"));
        assert!(s.compose.attachments.contains_key(&key));
        commit_close(&mut s, confirmed);
        assert!(!s.compose.attachments.contains_key(&key));
        assert_eq!(s.selected_workspace_tabs(), &[anchor]);
    }

    #[test]
    fn archive_batch_larger_than_control_capacity_is_one_command() {
        let mut s = State::default();
        let (tx, rx) = std::sync::mpsc::channel();
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        let ids: Vec<_> = (0..40).map(|i| format!("batch-{i}")).collect();
        s.workspaces[0]
            .agents
            .extend(ids.iter().map(|id| AgentSession {
                id: id.clone(),
                ..Default::default()
            }));
        s.reconcile_workspace_tabs();
        let tabs = targets(
            s.selected_workspace_tabs(),
            &Slot::Agent("agent-review".into()),
            Scope::Right,
        );
        assert!(request_close(&mut s, tabs));
        assert_eq!(rx.try_recv().unwrap(), BridgeCommand::ArchiveAgents(ids));
        assert!(rx.try_recv().is_err());
        assert_eq!(s.pending_archives.len(), 40);
        s.fail_tab_archives("disconnected");
        assert_eq!(s.selected_workspace_tabs().len(), 42);
    }

    #[test]
    fn archive_results_preserve_pending_timeline_and_restore_only_failed_tab() {
        let mut s = State::default();
        let (tx, _rx) = std::sync::mpsc::channel();
        crate::state::open_new_agent_tab(&mut s);
        crate::state::open_new_agent_tab(&mut s);
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        let original = s.selected_workspace_tabs().to_vec();
        let history = agent(&s, "agent-review").unwrap().timeline.clone();
        let mut directory = s.workspaces.clone();
        directory[0].agents[1].timeline.clear();
        commit_close(&mut s, original[..2].to_vec());
        s.finish_tab_archive("agent-claude", None);
        s.replace_live_workspaces(directory.clone());
        assert_eq!(s.selected_workspace_tabs(), &original[2..]);
        assert!(agent(&s, "agent-claude").is_none());
        directory[0].agents.clear();
        s.replace_live_workspaces(directory);
        assert_eq!(s.selected_workspace_tabs(), &original[2..]);
        s.finish_tab_archive("agent-review", Some("rejected".into()));
        assert_eq!(agent(&s, "agent-review").unwrap().timeline, history);
        assert_eq!(
            s.selected_workspace_tabs(),
            &[
                original[2].clone(),
                original[1].clone(),
                original[3].clone()
            ]
        );
        assert!(s.pending_archives.is_empty());
    }

    #[test]
    fn commands() {
        for (provider, prefix) in [
            ("claude", "claude --resume"),
            ("codex", "codex resume"),
            ("pi", "pi --session"),
            ("omp", "omp --session"),
            ("hermes", "hermes --resume"),
            ("opencode", "opencode --session"),
        ] {
            assert_eq!(
                resume_command(provider, "abc"),
                Some(format!("{prefix} abc"))
            );
        }
        assert_eq!(resume_command("unknown", "abc"), None);
        assert_eq!(resume_command("codex", " "), None);
    }
    #[test]
    fn mixed_targets() {
        let a = Slot::Agent("a".into());
        let b = Slot::Other(crate::state::WorkspaceTab::NewAgent { id: 42 });
        let c = Slot::Agent("c".into());
        let tabs = [a.clone(), b.clone(), c.clone()];
        assert_eq!(targets(&tabs, &b, Scope::Left), std::slice::from_ref(&a));
        assert_eq!(targets(&tabs, &b, Scope::Right), std::slice::from_ref(&c));
        assert_eq!(targets(&tabs, &b, Scope::Others), [a, c]);
        assert!(targets(&tabs[..1], &b, Scope::Others).is_empty());
    }
}
