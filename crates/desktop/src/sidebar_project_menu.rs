//! Project header actions on the current host.
use crate::archive_warnings::{self, ArchiveWarnings};
use crate::bridge::{
    BridgeCommand, ProjectAction, ProjectHeaders, ProjectReply, RemoveProjectError, WorkspaceAction,
};
use crate::i18n::{tr, trf};
use crate::project_icons::{self, HostIcons, Icons, Picker, Response};
use crate::sidebar_model::{ProjectGroup, workspace_host};
use crate::state::{State, Workspace, displayed_host, host_id};
use crate::theme::{Theme, metrics, type_scale};
use crate::view::action_button;
use crate::{icons, sidebar_actions, sidebar_archive, sidebar_rows};
use paseo_protocol::{ProjectIconSource, ProjectRemoveBlockedWorkspace};
use rune::Tx;
use rune::{Color, El, PointerPress, col, el, icon, row, text};
use rune::{Key, TextEdit};
use rune_kit::TextInput;
use rune_kit::{Dialog, Kit, Menu, MenuItem, Placement};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

struct Confirmation {
    project_id: String,
    name: String,
    /// What the host warned about, by workspace.
    warnings: ArchiveWarnings,
    /// The host refused the removal with these warnings, so confirming them forces it. A check
    /// is not enough: the sidebar may not list every workspace of the project.
    refused: bool,
}

#[derive(Default)]
pub(crate) struct ProjectActions {
    menu: Option<(String, Option<PointerPress>)>,
    /// Waits for the host's check, which has this correlation key.
    checking: Option<(String, Confirmation)>,
    confirmation: Option<Confirmation>,
    supported: bool,
    support: Option<Receiver<ProjectHeaders>>,
    pub(crate) headers: ProjectHeaders,
    pub(crate) icons: Icons,
    pub(crate) host_icons: HostIcons,
    editing: Option<String>,
    input: TextEdit,
    picker: Option<(String, Picker)>,
    saving: Option<Response>,
    pending: Option<Receiver<Result<(), RemoveProjectError>>>,
}

impl ProjectActions {
    pub(crate) fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(crate) fn mock() -> Self {
        Self {
            supported: true,
            ..Self::default()
        }
    }
}

pub(crate) fn open(s: &mut State, id: &str, point: Option<PointerPress>) {
    if sidebar_archive::selecting(s) {
        return;
    }
    sidebar_actions::close_row_menu(s);
    s.open_menu = None;
    s.row_actions.project.menu = Some((id.to_owned(), point));
}

fn close(s: &mut State) {
    s.row_actions.project.menu = None;
}

fn cancel(s: &mut State) {
    if s.row_actions.project.pending.is_none() {
        s.row_actions.project.confirmation = None;
    }
}

pub(crate) fn escape(s: &mut State) -> bool {
    if s.row_actions.project.confirmation.is_some() {
        cancel(s);
        return true;
    }
    s.row_actions.project.editing.take().is_some() || s.row_actions.project.menu.take().is_some()
}

fn can_open(local: bool, path: &str) -> bool {
    local && Path::new(path).is_absolute()
}

pub(crate) fn button(
    s: &State,
    group: &ProjectGroup<'_>,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = s.settings.lang();
    let id = group.key.clone();
    let target = s
        .row_actions
        .project
        .menu
        .as_ref()
        .filter(|(key, _)| key == &id);
    let expanded = target.is_some();
    let trigger_id = id.clone();
    let label = tr(lang, "プロジェクトアクション");
    let trigger = el()
        .key(format!("project-{id}-menu-button"))
        .role("button")
        .label(label)
        .focusable(true)
        .size(24.0, 24.0)
        .center()
        .radius(6.0)
        .hover_fill(t.interaction_highlight)
        .group_opacity(if expanded { 1.0 } else { 0.0 }, 1.0)
        .expanded(expanded)
        .child(icon(&icons::ELLIPSIS_VERTICAL, metrics::ICON_SM).color(t.foreground_muted))
        .on_press(move |s: &mut State| {
            if expanded {
                close(s)
            } else {
                open(s, &trigger_id, None)
            }
        });
    let mut menu = Menu::new(format!("project-{id}-menu"))
        .trigger(trigger)
        .label(label)
        .open(expanded)
        .placement(Placement::BottomEnd);
    if let Some((_, point)) = target {
        if let Some(p) = point {
            menu = menu.at(p.x, p.y);
        }
        menu = menu
            .min_width(232.0)
            .padding(4.0)
            .surface_fill(t.surface1)
            .inner_border(1.0);
        if !group.root_path.trim().is_empty() {
            let project = id.clone();
            menu = menu.item(
                MenuItem::new(tr(lang, "新しいウィンドウで開く"))
                    .key(format!("project-menu-open-new-window-{id}"))
                    .icon(&icons::EXTERNAL_LINK)
                    .on_select(move |s: &mut State| {
                        close(s);
                        sidebar_actions::open_project_window(s, project.clone());
                    }),
            );
        }
        if can_open(s.row_actions.local, &group.root_path) {
            let path = group.root_path.clone();
            menu = menu.item(
                MenuItem::new(tr(lang, "Open in file manager"))
                    .key(format!("project-menu-open-folder-{id}"))
                    .icon(&icons::FOLDER_OPEN)
                    .on_select_tx(move |s: &mut State, tx| {
                        close(s);
                        sidebar_rows::open_folder(s, path.clone(), tx);
                    }),
            );
        }
        let project = &s.row_actions.project;
        let busy = project.saving.is_some() || project.picker.is_some();
        if s.is_connected()
            && (s.projects.iter().any(|p| p.id == id)
                || s.visible_workspaces().any(|w| w.project_id == id))
        {
            let key = id.clone();
            let name = group.name.clone();
            menu = menu.item(
                MenuItem::new(tr(lang, "Rename project…"))
                    .key(format!("project-menu-rename-{id}"))
                    .disabled(busy)
                    .on_select_tx(move |s: &mut State, tx| {
                        close(s);
                        let project = &mut s.row_actions.project;
                        project.editing = Some(key.clone());
                        project.input = TextEdit::new(&name);
                        project.input.set_selection(0, name.len());
                        tx.focus(format!("project-rename-{key}"), false);
                    }),
            );
            if project.headers.icons {
                let key = id.clone();
                menu = menu.item(
                    MenuItem::new(tr(lang, "アイコンを変更…"))
                        .key(format!("project-menu-change-icon-{id}"))
                        .disabled(busy)
                        .on_select_tx(move |s: &mut State, tx| {
                            close(s);
                            s.row_actions.project.picker =
                                Some((key.clone(), project_icons::pick()));
                            tx.wake_after(WAIT);
                        }),
                );
                if project.headers.revisions.get(&id).is_some_and(|v| v.1) {
                    let key = id.clone();
                    menu = menu.item(
                        MenuItem::new(tr(lang, "アイコンをリセット"))
                            .key(format!("project-menu-reset-icon-{id}"))
                            .disabled(busy)
                            .on_select_tx(move |s: &mut State, tx| {
                                close(s);
                                save(
                                    s,
                                    key.clone(),
                                    ProjectAction::SetIcon(ProjectIconSource::Automatic),
                                    tx,
                                );
                            }),
                    );
                }
            }
        }
        let name = group.name.clone();
        let enabled = s.row_actions.project.supported
            && s.is_connected()
            && (s.projects.iter().any(|p| p.id == id)
                || s.visible_workspaces().any(|w| w.project_id == id));
        menu = menu.item(
            MenuItem::new(tr(lang, "プロジェクトを削除"))
                .key(format!("project-menu-remove-{id}"))
                .danger(true)
                .disabled(!enabled)
                .on_select(move |s: &mut State| {
                    close(s);
                    ask(s, id.clone(), name.clone());
                }),
        );
    }
    menu.on_close(close).build(kit, layer)
}

pub(crate) fn save(s: &mut State, id: String, action: ProjectAction, tx: &mut Tx) {
    s.row_actions.project.saving = Some(project_icons::request(
        s.bridge_commands.as_ref(),
        id,
        action,
    ));
    tx.wake_after(WAIT);
}

fn commit(s: &mut State, tx: &mut Tx) {
    let project = &mut s.row_actions.project;
    if let Some(id) = project.editing.take() {
        let name = project.input.text.trim();
        let name = (!name.is_empty()).then(|| name.to_owned());
        save(s, id, ProjectAction::Rename(name), tx);
    }
}

pub(crate) fn editor(s: &State, id: &str, kit: &Kit) -> Option<El> {
    let project = &s.row_actions.project;
    (project.editing.as_deref() == Some(id)).then(|| {
        TextInput::new(&project.input)
            .plain()
            .label(tr(s.settings.lang(), "Rename project"))
            .width(None)
            .height(20.)
            .text_style(type_scale::base())
            .on_edit(|s: &mut State| &mut s.row_actions.project.input)
            .on_key(|s: &mut State, event, _| {
                if event.key == Key::Escape {
                    s.row_actions.project.editing = None;
                    true
                } else {
                    false
                }
            })
            .on_submit(|s: &mut State, tx| {
                commit(s, tx);
                tx.blur();
            })
            .on_blur(commit)
            .build(kit)
            .key(format!("project-rename-{id}"))
            .grow(1.)
            .shrink()
            .min_w(0.)
    })
}

/// The project's workspaces an archive would take, on the displayed host.
fn workspaces<'a>(s: &'a State, id: &'a str) -> impl Iterator<Item = &'a Workspace> {
    let displayed = crate::state::displayed_host_id(s);
    s.workspaces.iter().filter(move |w| {
        w.project_id == id && w.archiving_at.is_none() && workspace_host(w, &displayed) == displayed
    })
}

/// How many workspaces and agents a removal archives on the displayed host.
pub(crate) fn removal_impact(s: &State, id: &str) -> (usize, usize) {
    workspaces(s, id).fold((0, 0), |(rows, agents), w| {
        (rows + 1, agents + w.agents.len())
    })
}

/// Asks before removing a project. A host that checks archives answers first.
fn ask(s: &mut State, project_id: String, name: String) {
    let ids = workspaces(s, &project_id)
        .map(|w| w.id.clone())
        .collect::<Vec<_>>();
    let confirmation = Confirmation {
        project_id,
        name,
        warnings: ArchiveWarnings::new(),
        refused: false,
    };
    if !s.live_mode || !s.row_actions.archive_warnings || ids.is_empty() {
        s.row_actions.project.confirmation = Some(confirmation);
        return;
    }
    static NEXT_CHECK: AtomicU64 = AtomicU64::new(1);
    let key = format!("{CHECK}{}", NEXT_CHECK.fetch_add(1, Ordering::Relaxed));
    if sidebar_actions::send_workspace_action(
        s,
        WorkspaceAction::Inspect {
            key: key.clone(),
            workspace_ids: ids,
        },
    ) {
        s.row_actions.project.checking = Some((key, confirmation));
    } else {
        let offline = tr(s.settings.lang(), OFFLINE);
        sidebar_archive::toast(s, offline);
    }
}

pub(crate) fn is_check(key: &str) -> bool {
    key.starts_with(CHECK)
}

pub(crate) fn inspected(s: &mut State, key: &str, result: Result<ArchiveWarnings, String>) {
    let Some((_, mut confirmation)) = s
        .row_actions
        .project
        .checking
        .take_if(|(current, _)| current == key)
    else {
        return;
    };
    match result {
        Ok(warnings) => {
            confirmation.warnings = warnings;
            s.row_actions.project.confirmation = Some(confirmation);
        }
        Err(error) => sidebar_archive::toast(s, error),
    }
}

pub(crate) fn blocked_warnings(blocked: Vec<ProjectRemoveBlockedWorkspace>) -> ArchiveWarnings {
    blocked
        .into_iter()
        .map(|entry| (entry.workspace_id, entry.warnings))
        .collect()
}

/// The names come from the sidebar; a workspace it does not list shows its ID.
pub(crate) fn warning_lines(s: &State, warnings: &ArchiveWarnings) -> String {
    archive_warnings::list(
        s.settings.lang(),
        warnings.iter().map(|(id, warnings)| {
            let row = s.workspaces.iter().find(|w| &w.id == id);
            (row.map_or(id, |w| &w.name).as_str(), warnings.as_slice())
        }),
    )
}

pub(crate) fn dialog(s: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = s.settings.lang();
    let Some(confirmation) = &s.row_actions.project.confirmation else {
        return;
    };
    let pending = s.row_actions.project.pending.is_some();
    let title = tr(lang, "プロジェクトを削除しますか？");
    let message = if s.row_actions.archive_warnings {
        let (rows, agents) = removal_impact(s, &confirmation.project_id);
        archive_warnings::project_removal(
            lang,
            &confirmation.name,
            Some(rows),
            agents,
            &warning_lines(s, &confirmation.warnings),
        )
    } else {
        trf(
            lang,
            "\"{0}\"をサイドバーから削除しますか？\n\nディスク上のファイルは変更されません。",
            &[&confirmation.name],
        )
    };
    let label = if pending {
        tr(lang, "削除中...")
    } else {
        tr(lang, "削除")
    };
    Dialog::new("project-remove-dialog", title)
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(
            col()
                .w_full()
                .padding(20.0)
                .gap(12.0)
                .child(
                    text(title)
                        .w_full()
                        .wrap()
                        .font(type_scale::xl())
                        .color(t.foreground),
                )
                .child(
                    text(message)
                        .w_full()
                        .wrap()
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                ),
        )
        .footer(
            row()
                .gap(8.0)
                .child(action_button(
                    "project-remove-cancel",
                    tr(lang, "キャンセル"),
                    tr(lang, "キャンセル"),
                    !pending,
                    t.surface3,
                    t.foreground,
                    |s, _| cancel(s),
                ))
                .child(action_button(
                    "project-remove-confirm",
                    label,
                    label,
                    !pending,
                    t.destructive,
                    Color::WHITE,
                    confirm,
                )),
        )
        .on_close(cancel)
        .build(kit, layer);
}

const WAIT: Duration = Duration::from_millis(50);
/// Tells a project's checks from the sidebar's own archive checks.
const CHECK: &str = "project:";
const OFFLINE: &str = "ホストが接続されていません";

pub(crate) fn query_support(s: &mut State, tx: &mut Tx) {
    let (reply, rx) = ProjectReply::channel();
    let project = &mut s.row_actions.project;
    project.supported = false;
    project.headers = ProjectHeaders::default();
    project.icons = Icons::default();
    project.picker = None;
    project.editing = None;
    if let Some(commands) = &s.bridge_commands
        && commands
            .send(BridgeCommand::WatchProjectHeaders(reply))
            .is_ok()
    {
        project.support = Some(rx);
        tx.wake_after(WAIT);
    }
}

fn confirm(s: &mut State, tx: &mut Tx) {
    let project = &s.row_actions.project;
    let Some(confirmation) = &project.confirmation else {
        return;
    };
    if project.pending.is_some() || !project.supported {
        return;
    }
    let (reply, rx) = ProjectReply::channel();
    if s.is_connected()
        && let Some(commands) = &s.bridge_commands
        && commands
            .send(BridgeCommand::RemoveProject {
                project_id: confirmation.project_id.clone(),
                force: confirmation.refused,
                reply,
            })
            .is_ok()
    {
        s.row_actions.project.pending = Some(rx);
        tx.wake_after(WAIT);
    } else {
        cancel(s);
        let offline = tr(s.settings.lang(), OFFLINE);
        sidebar_archive::toast(s, offline);
    }
}

fn poll_host_icons(s: &mut State, tx: &mut Tx, changed: &mut bool) {
    if !s.live_mode {
        return;
    }
    let mut icons = std::mem::take(&mut s.row_actions.project.host_icons);
    let connected = s.is_connected();
    let manager = host_id(s);
    let online = |host: &str| {
        let mut hosts = s.connected_hosts.iter();
        connected
            && (manager == Some(host)
                || hosts.any(|other| {
                    other.server_id.as_option().is_some_and(|id| id == host)
                        && other.enabled
                        && other.status == paseo_protocol::HostStatus::Online
                }))
    };
    let commands = s.bridge_commands.as_ref();
    icons.update(&s.host_directories, displayed_host(s), online, commands);
    let (ready, pending) = icons.poll(&s.compose.image_cache);
    *changed |= ready;
    if pending {
        tx.wake_after(WAIT);
    }
    s.row_actions.project.host_icons = icons;
}

pub(crate) fn poll(s: &mut State, tx: &mut Tx) -> bool {
    let lang = s.settings.lang();
    let mut changed = s.poll_settings_icon(tx);
    let project = &mut s.row_actions.project;
    if let Some(rx) = &project.support
        && let Some(headers) = rx.try_iter().last()
    {
        project.supported = headers.remove;
        project.icons.update(&headers, s.bridge_commands.as_ref());
        project.headers = headers;
        changed = true;
    }
    let (ready, pending) = project.icons.poll(&s.compose.image_cache);
    changed |= ready;
    poll_host_icons(s, tx, &mut changed);
    let project = &mut s.row_actions.project;
    if pending {
        tx.wake_after(WAIT);
    }
    let mut failure = None;
    if let Some((id, rx)) = &project.picker {
        match rx.try_recv() {
            Err(TryRecvError::Empty) => tx.wake_after(WAIT),
            result => {
                match result.unwrap_or_else(|_| Err(tr(lang, "File picker failed").into())) {
                    Ok(Some(source)) => {
                        project.saving = Some(project_icons::request(
                            s.bridge_commands.as_ref(),
                            id.clone(),
                            ProjectAction::SetIcon(source),
                        ))
                    }
                    Ok(None) => {}
                    Err(error) => failure = Some(error),
                }
                project.picker = None;
                changed = true;
            }
        }
    }
    if let Some(rx) = &project.saving {
        match rx.try_recv() {
            Err(TryRecvError::Empty) => tx.wake_after(WAIT),
            result => {
                failure = result
                    .unwrap_or_else(|_| Err(tr(lang, OFFLINE).into()))
                    .err();
                project.saving = None;
                changed = true;
            }
        }
    }
    if let Some(rx) = &project.pending {
        match rx.try_recv() {
            Err(TryRecvError::Empty) => tx.wake_after(WAIT),
            result => {
                project.pending = None;
                let offline = || tr(lang, OFFLINE).to_owned().into();
                match result.unwrap_or_else(|_| Err(offline())) {
                    Err(RemoveProjectError::Blocked(blocked)) => {
                        if let Some(confirmation) = &mut project.confirmation {
                            let warnings = blocked_warnings(blocked);
                            // Ask again only about what the dialog did not show.
                            let confirmed = !confirmation.refused
                                && warnings
                                    .iter()
                                    .all(|(id, w)| confirmation.warnings.get(id) == Some(w));
                            confirmation.warnings = warnings;
                            confirmation.refused = true;
                            if confirmed {
                                confirm(s, tx);
                            }
                        }
                    }
                    result => {
                        project.confirmation = None;
                        if let Err(RemoveProjectError::Failed(error)) = result {
                            sidebar_archive::toast(s, error);
                        }
                    }
                }
                changed = true;
            }
        }
    }
    if let Some(error) = failure {
        sidebar_archive::toast(s, error);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_sidebar::SidebarRequests;
    use paseo_protocol::SessionInboundMessage;
    use rune::{Env, Runtime};

    fn runtime() -> (Runtime<State>, Receiver<BridgeCommand>) {
        let mut state = State::default();
        let (commands, rx) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        for w in &mut state.workspaces {
            if w.project_id == "proj-awayuki" {
                w.project_root_path = std::env::temp_dir()
                    .join("missing-paseo-directory-for-test")
                    .to_string_lossy()
                    .into_owned();
            }
        }
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        (rt, rx)
    }

    #[test]
    fn new_window_precedes_folder_and_dispatches_without_switching() {
        let (mut rt, rx) = runtime();
        rt.state.live_mode = false;
        let original = rt.state.selected_workspace.clone();
        rt.click("project-proj-awayuki-menu-button");
        let key = "project-menu-open-new-window-proj-awayuki";
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("新しいウィンドウで開く"))
        );
        assert!(
            rt.find(key).unwrap().1 < rt.find("project-menu-open-folder-proj-awayuki").unwrap().1
        );
        rt.click(key);
        assert!(rt.state.row_actions.project.menu.is_none());
        assert_eq!(rt.state.selected_workspace, original);
        assert_eq!(
            rt.state.outgoing_actions,
            [crate::state::MockOutgoingAction::OpenProjectWindow {
                project_id: "proj-awayuki".into(),
                workspace_id: Some("ws-plugins".into()),
            }]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn project_window_respects_source_background_visibility() {
        let mut source = State::default();
        source.sidebar_layout.show_background = true;
        for workspace in &mut source.workspaces {
            workspace.background = true;
        }
        sidebar_actions::open_project_window(&mut source, "proj-awayuki".into());
        let Some(crate::state::MockOutgoingAction::OpenProjectWindow {
            project_id,
            workspace_id,
        }) = source.outgoing_actions.pop()
        else {
            panic!("expected project window");
        };
        let mut window = State::for_project_window(project_id, workspace_id);
        window.enter_live_mode();
        assert!(!window.sidebar_layout.show_background);
        window.replace_live_workspaces(source.workspaces);
        assert_eq!(window.selected_workspace, "ws-plugins");
    }

    #[test]
    fn project_window_waits_for_its_first_row_and_selects_only_once() {
        let mut state = State::for_project_window("proj-awayuki".into(), Some("gone".into()));
        let rows = state.workspaces.clone();
        state.enter_live_mode();
        state.replace_live_workspaces(vec![]);
        assert!(state.replace_live_workspaces(rows.clone()));
        assert_eq!(state.selected_workspace, "ws-plugins");
        assert_eq!(state.selected_agent, "agent-counter");
        assert_eq!(state.workspaces.len(), rows.len());
        sidebar_actions::open_workspace(&mut state, "ws-archlinux");
        state.replace_live_workspaces(rows);
        assert_eq!(state.selected_workspace, "ws-archlinux");
    }

    #[test]
    fn project_window_pinned_only_and_empty_projects() {
        let mut state = State::for_project_window("proj-tsukumo".into(), None);
        let rows = state.workspaces.clone();
        state.enter_live_mode();
        state.replace_live_workspaces(rows.clone());
        assert_eq!(state.selected_workspace, "ws-archlinux");

        let mut empty = State::for_project_window("empty".into(), None);
        empty.enter_live_mode();
        empty.replace_live_workspaces(rows.clone());
        assert!(empty.selected_workspace().is_none());
        assert!(sidebar_actions::current_project(&empty).is_none());
        empty.projects.push(crate::sidebar_model::ProjectInfo {
            id: "empty".into(),
            root_path: "/empty".into(),
            ..Default::default()
        });
        assert_eq!(
            sidebar_actions::current_project(&empty).unwrap().id,
            "empty"
        );
        sidebar_actions::open_workspace(&mut empty, "ws-paseo");
        empty.replace_live_workspaces(rows);
        assert!(empty.initial_project.is_none());
        assert_eq!(empty.selected_workspace, "ws-paseo");
    }

    #[test]
    fn header_actions_cancel_then_submit_once() {
        let (mut rt, rx) = runtime();
        rt.click("project-proj-awayuki-menu-button");
        assert!(rt.find("project-menu-open-folder-proj-awayuki").is_some());
        rt.click("project-menu-remove-proj-awayuki");
        assert!(rt.find("project-remove-confirm").is_some());
        rt.click("project-remove-cancel");
        assert!(rt.state.row_actions.project.confirmation.is_none());
        assert!(rx.try_recv().is_err());

        let (x, y) = rt.find("project-proj-awayuki").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("project-menu-open-folder-proj-awayuki").is_some());
        rt.click("project-menu-remove-proj-awayuki");
        rt.click("project-remove-confirm");
        assert!(rt.state.row_actions.project.pending.is_some());
        rt.update(confirm);
        let BridgeCommand::RemoveProject {
            project_id,
            force: false,
            reply,
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(project_id, "proj-awayuki");
        assert!(rx.try_recv().is_err());
        reply.send(Err("failed".to_owned().into()));
        rt.update(|s, tx| {
            assert!(poll(s, tx));
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("sidebar-toast-stage").is_some());
        assert!(rt.state.row_actions.project.confirmation.is_none());
        assert!(rt.find("project-proj-awayuki").is_some());
    }

    #[test]
    fn a_checking_host_lists_what_a_removal_loses_and_a_refusal_asks_again() {
        let warning = |message: &str| {
            vec![paseo_protocol::WorkspaceArchiveWarning {
                message: message.into(),
                ..Default::default()
            }]
        };
        let (mut rt, rx) = runtime();
        rt.state.row_actions.archive_warnings = true;
        rt.click("project-proj-awayuki-menu-button");
        rt.click("project-menu-remove-proj-awayuki");
        assert!(rt.state.row_actions.project.confirmation.is_none());
        let BridgeCommand::WorkspaceAction(WorkspaceAction::Inspect { key, workspace_ids }) =
            rx.try_recv().unwrap()
        else {
            panic!()
        };
        assert!(is_check(&key));
        assert!(workspace_ids.contains(&"ws-plugins".to_owned()));
        rt.update(|s, _| {
            let warnings = [("ws-plugins".to_owned(), warning("Paid server"))].into();
            inspected(s, &key, Ok(warnings));
        });
        rt.frame(1.0 / 60.0);
        let shows = |rt: &Runtime<State>, text: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.contains(text)))
        };
        assert!(shows(&rt, "Paseo の worktree を削除します"));
        assert!(shows(&rt, "：Paid server"));
        // The host's own list decides: only shown warnings are already confirmed.
        for (id, message, confirmed) in [
            ("unlisted", "Agent runs", false),
            ("ws-plugins", "Paid server", true),
        ] {
            rt.click("project-remove-confirm");
            let BridgeCommand::RemoveProject {
                force: false,
                reply,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!()
            };
            let blocked = vec![ProjectRemoveBlockedWorkspace {
                workspace_id: id.into(),
                warnings: warning(message),
            }];
            reply.send(Err(RemoveProjectError::Blocked(blocked)));
            rt.update(|s, tx| {
                assert!(poll(s, tx));
            });
            rt.frame(1.0 / 60.0);
            assert_eq!(shows(&rt, "unlisted：Agent runs"), !confirmed);
            if !confirmed {
                assert!(rx.try_recv().is_err());
                rt.click("project-remove-confirm");
            }
            assert!(matches!(
                rx.try_recv().unwrap(),
                BridgeCommand::RemoveProject { force: true, .. }
            ));
            rt.update(|s, _| {
                s.row_actions.project.pending = None;
                let confirmation = s.row_actions.project.confirmation.as_mut().unwrap();
                confirmation.warnings = [("ws-plugins".to_owned(), warning("Paid server"))].into();
                confirmation.refused = false;
            });
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn project_rename_trims_and_resets() {
        for (input, expected) in [("  New name  ", Some("New name")), ("   ", None)] {
            let (mut rt, rx) = runtime();
            rt.click("project-proj-awayuki-menu-button");
            assert!(rt.find("project-menu-change-icon-proj-awayuki").is_none());
            rt.click("project-menu-rename-proj-awayuki");
            assert!(rt.find("project-rename-proj-awayuki").is_some());
            rt.update(|s, tx| {
                s.row_actions.project.input = TextEdit::new(input);
                commit(s, tx);
            });
            let BridgeCommand::ProjectAction {
                project_id,
                action,
                reply,
            } = rx.try_recv().unwrap()
            else {
                panic!()
            };
            let mut sidebar = SidebarRequests::default();
            let SessionInboundMessage::ProjectRename(req) =
                sidebar.project_request(project_id, action, reply)
            else {
                panic!()
            };
            assert_eq!(req.project_id, "proj-awayuki");
            assert_eq!(req.custom_name.as_option().map(String::as_str), expected);
        }
    }

    #[test]
    fn icon_actions_require_support_and_reset_requires_custom_revision() {
        for (revision, custom) in [
            (None, false),
            (None, true),
            (Some("automatic:none:v1"), false),
            (Some("custom:none:1"), true),
        ] {
            let (mut rt, rx) = runtime();
            let headers = &mut rt.state.row_actions.project.headers;
            headers.icons = true;
            headers
                .revisions
                .insert("proj-awayuki".into(), (revision.map(String::from), custom));
            rt.click("project-proj-awayuki-menu-button");
            assert!(rt.find("project-menu-change-icon-proj-awayuki").is_some());
            assert_eq!(
                rt.find("project-menu-reset-icon-proj-awayuki").is_some(),
                custom
            );
            if custom {
                rt.click("project-menu-reset-icon-proj-awayuki");
                let BridgeCommand::ProjectAction {
                    project_id,
                    action: ProjectAction::SetIcon(ProjectIconSource::Automatic),
                    reply,
                } = rx.try_recv().unwrap()
                else {
                    panic!()
                };
                assert_eq!(project_id, "proj-awayuki");
                reply.send(Err("invalid icon".into()));
                rt.update(|s, tx| {
                    assert!(poll(s, tx));
                });
                rt.frame(1. / 60.);
                assert!(rt.find("sidebar-toast-stage").is_some());
            }
        }
    }

    #[test]
    fn unavailable_actions() {
        assert!(!can_open(true, "."));
        let (mut rt, rx) = runtime();
        rt.update(|s, tx| {
            s.row_actions.local = false;
            query_support(s, tx);
        });
        let BridgeCommand::WatchProjectHeaders(reply) = rx.try_recv().unwrap() else {
            panic!()
        };
        reply.send(ProjectHeaders::default());
        rt.update(|s, tx| {
            poll(s, tx);
        });
        rt.click("project-proj-awayuki-menu-button");
        assert!(rt.find("project-menu-open-folder-proj-awayuki").is_none());
        rt.click("project-menu-remove-proj-awayuki");
        assert!(rt.state.row_actions.project.confirmation.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn only_accepted_response_drops_project() {
        let mut sidebar = SidebarRequests::default();
        for (accepted, error, removed) in [
            (true, None, true),
            (false, None, false),
            (true, Some("error"), false),
        ] {
            let (reply, rx) = ProjectReply::channel();
            let SessionInboundMessage::ProjectRemove(request) =
                sidebar.remove_project_request("second".into(), false, reply)
            else {
                panic!()
            };
            assert_eq!(request.project_id, "second");
            let response = serde_json::from_value(serde_json::json!({
                "requestId":request.request_id,"projectId":"second","accepted":accepted,"error":error
            })).unwrap();
            assert_eq!(
                sidebar.finish_project_remove(&response).as_deref(),
                removed.then_some("second")
            );
            assert_eq!(rx.try_recv().unwrap().is_ok(), removed);
        }
    }
}
