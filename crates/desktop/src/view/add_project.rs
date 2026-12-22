//! Host-side project registration. Each new query drops the previous reply channel.
use crate::i18n::tr;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use rune::{El, ScrollSpec, TextEdit, Tx, col, row, text};
use rune_kit::{Dialog, Kit, TextInput};

use super::{ScrollBarExt, action_button};
use crate::bridge::{
    AddProjectAction as Action, AddProjectResult as Response, BridgeCommand, ProjectReply,
    supports_project_add,
};
use crate::sidebar_actions::{create_workspace_in_project, send};
use crate::state::{State, VisibleError};
use crate::theme::{Theme, type_scale};

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    #[default]
    Existing,
    New,
    Github,
}

type Reply = Receiver<Result<Response, String>>;

#[derive(Default)]
pub(crate) struct Form {
    mode: Mode,
    path: TextEdit,
    name: TextEdit,
    repo: TextEdit,
    recent: Vec<(String, String)>,
    directories: Vec<String>,
    repositories: Vec<(String, String)>,
    selected_clone_url: Option<String>,
    recent_reply: Option<Reply>,
    directory_reply: Option<Reply>,
    search_reply: Option<Reply>,
    submission: Option<Reply>,
    picker: Option<Receiver<Option<String>>>,
    due: Option<Instant>,
    error: Option<String>,
}

pub(crate) fn open(state: &mut State) {
    state.add_project_dialog = Some(Form::default());
    if state.host_supports("projectSuggestions") {
        request(state, Action::Recent);
    }
}

#[cfg(test)]
pub(crate) fn submit_path(state: &mut State, path: &str) {
    request(state, Action::Add(path.to_owned()));
}

fn close(state: &mut State) {
    state.add_project_dialog = None;
}

fn request(state: &mut State, action: Action) {
    let lang = state.settings.lang();
    let Some(form) = &state.add_project_dialog else {
        return;
    };
    if form.submission.is_some() {
        return;
    }
    if let Action::Add(path) = &action
        && !state
            .server_info
            .as_ref()
            .is_some_and(|s| supports_project_add(&s.features))
    {
        close(state);
        create_workspace_in_project(state, "", path);
        return;
    }
    let (reply, rx) = ProjectReply::channel();
    let sent = state.is_connected()
        && send(
            state,
            BridgeCommand::AddProject {
                action: action.clone(),
                reply,
            },
        );
    let form = state.add_project_dialog.as_mut().unwrap();
    if !sent {
        form.error = Some(tr(lang, "ホストに接続できません").into());
        return;
    }
    form.error = None;
    match action {
        Action::Recent => form.recent_reply = Some(rx),
        Action::Directories(_) => form.directory_reply = Some(rx),
        Action::Search(_) => form.search_reply = Some(rx),
        _ => form.submission = Some(rx),
    }
}

fn set_path(form: &mut Form, path: &str) {
    form.path = TextEdit::new(path);
    form.directory_reply = None;
    form.due = None;
    form.directories.clear();
}

#[cfg(target_os = "macos")]
fn choose(state: &mut State, tx: &mut Tx) {
    let lang = state.settings.lang();
    let Some(form) = &mut state.add_project_dialog else {
        return;
    };
    let (sender, rx) = std::sync::mpsc::channel();
    form.picker = Some(rx);
    std::thread::spawn(move || {
        let path = rfd::FileDialog::new()
            .set_title(tr(lang, "フォルダを選択"))
            .pick_folder();
        let _ = sender.send(path.map(|p| p.to_string_lossy().into_owned()));
    });
    tx.wake_after(Duration::from_millis(50));
}

pub(crate) fn poll(state: &mut State, tx: &mut Tx) -> bool {
    let lang = state.settings.lang();
    let Some(form) = &mut state.add_project_dialog else {
        return false;
    };
    let mut changed = false;
    let mut waiting = false;
    if let Some(rx) = &form.picker {
        match rx.try_recv() {
            Err(TryRecvError::Empty) => waiting = true,
            result => {
                form.picker = None;
                if let Ok(Some(path)) = result {
                    set_path(form, &path);
                }
                changed = true;
            }
        }
    }
    let mut registered = None;
    for slot in [
        &mut form.recent_reply,
        &mut form.directory_reply,
        &mut form.search_reply,
        &mut form.submission,
    ] {
        let Some(rx) = slot else { continue };
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => {
                waiting = true;
                continue;
            }
            Err(TryRecvError::Disconnected) => Err(tr(lang, "ホストに接続できません").into()),
            Ok(result) => result,
        };
        *slot = None;
        changed = true;
        match result {
            Err(message) => {
                form.error = Some(message.clone());
                state.visible_error = Some(VisibleError {
                    title: tr(lang, "プロジェクトを追加できません").into(),
                    message,
                });
            }
            Ok(Response::Added(project)) => {
                registered = Some(project);
                break;
            }
            Ok(Response::Recent(items)) => {
                form.recent = items
                    .into_iter()
                    .map(|p| (p.display_name, p.root_path))
                    .collect()
            }
            Ok(Response::Directories(paths)) => form.directories = paths,
            Ok(Response::Repositories(items)) => form.repositories = items,
        }
    }
    // Upstream goes on to the New workspace form of the project it added.
    if let Some(project) = registered {
        close(state);
        state.expanded_groups.insert(project.id.clone());
        crate::sidebar_actions::new_workspace_in(state, project);
        return true;
    }
    if waiting {
        tx.wake_after(Duration::from_millis(50));
    }
    if let Some(due) = form.due {
        let remaining = due.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            form.due = None;
            let query = form.path.text.trim().to_owned();
            request(state, Action::Directories(query));
            tx.wake_after(Duration::from_millis(50));
            return true;
        }
        tx.wake_after(remaining);
    }
    changed
}

impl Form {
    fn select_repository(&mut self, index: usize, name: &str) {
        self.repo = TextEdit::new(name);
        self.selected_clone_url = self
            .repositories
            .get(index)
            .filter(|(owner_repo, _)| owner_repo == name)
            .map(|(_, url)| url.clone());
        self.repositories.clear();
    }

    fn action(&self) -> Option<Action> {
        let path = self.path.text.trim().to_owned();
        if path.is_empty() || self.submission.is_some() || self.picker.is_some() {
            return None;
        }
        let name = self.name.text.trim();
        let repo = self.repo.text.trim();
        match self.mode {
            Mode::Existing => Some(Action::Add(path)),
            Mode::New if !name.is_empty() => Some(Action::Create {
                parent_path: path,
                name: name.into(),
            }),
            Mode::Github
                if repo
                    .split_once('/')
                    .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty()) =>
            {
                Some(Action::Clone {
                    repo: self.selected_clone_url.as_deref().unwrap_or(repo).into(),
                    target_directory: path,
                })
            }
            _ => None,
        }
    }
}

fn choices(
    t: &Theme,
    key: &'static str,
    values: &[String],
    select: fn(&mut Form, usize, &str),
) -> El {
    let mut list = col()
        .key(key)
        .w_full()
        .h(32. * values.len().min(4) as f32)
        .scroll(ScrollSpec::default())
        .fill(t.surface1);
    for (index, value) in values.iter().enumerate() {
        let value = value.clone();
        list.push_child(
            row()
                .key(format!("{key}-{index}"))
                .role("button")
                .label(value.clone())
                .focusable(true)
                .w_full()
                .h(32.)
                .px(8.)
                .center_y()
                .hover_fill(t.interaction_highlight)
                .child(
                    text(value.clone())
                        .font(type_scale::base())
                        .color(t.foreground)
                        .truncate()
                        .shrink(),
                )
                .on_press(move |s: &mut State| {
                    if let Some(form) = &mut s.add_project_dialog {
                        select(form, index, &value)
                    }
                }),
        );
    }
    list.with_scroll_bar(t)
}

pub(crate) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let Some(form) = &state.add_project_dialog else {
        return;
    };
    let busy = form.submission.is_some() || form.picker.is_some();
    let mut body = col().w_full().padding(20.).gap(12.).child(
        text(tr(lang, "プロジェクトを追加"))
            .font(type_scale::xl())
            .color(t.foreground),
    );
    let mut modes = row().gap(6.);
    for (mode, key, title, available) in [
        (Mode::Existing, "existing", tr(lang, "既存のフォルダ"), true),
        (
            Mode::New,
            "new",
            tr(lang, "新規フォルダ"),
            state.host_supports("projectCreateDirectory"),
        ),
        (
            Mode::Github,
            "github",
            "GitHub",
            state.host_supports("projectGithubClone"),
        ),
    ] {
        if available {
            modes.push_child(action_button(
                format!("add-project-{key}"),
                title,
                title,
                !busy,
                if form.mode == mode {
                    t.surface3
                } else {
                    t.surface1
                },
                t.foreground,
                move |s, _| {
                    if let Some(f) = &mut s.add_project_dialog {
                        f.mode = mode;
                        f.error = None;
                        f.directories.clear();
                        f.directory_reply = None;
                        f.due = None;
                    }
                },
            ));
        }
    }
    body.push_child(modes);
    let (label, submit) = match form.mode {
        Mode::Existing => (tr(lang, "フォルダのパス"), tr(lang, "追加")),
        Mode::New => (tr(lang, "親フォルダ"), tr(lang, "作成して追加")),
        Mode::Github => (tr(lang, "クローン先の親フォルダ"), tr(lang, "クローン")),
    };
    body.push_child(
        text(label)
            .font(type_scale::base_medium())
            .color(t.foreground),
    );
    let path = TextInput::new(&form.path)
        .width(None)
        .label(label)
        .placeholder("~/Projects")
        .read_only(busy)
        .on_edit(|s: &mut State| &mut s.add_project_dialog.as_mut().unwrap().path)
        .on_change(|s: &mut State, tx| {
            let f = s.add_project_dialog.as_mut().unwrap();
            f.directories.clear();
            f.directory_reply = None;
            let delay = Duration::from_millis(200);
            f.due = (!f.path.text.trim().is_empty()).then(|| Instant::now() + delay);
            tx.wake_after(delay);
        })
        .build(kit)
        .key("add-project-path")
        .grow(1.)
        .min_w(0.)
        .autofocus();
    let location = row().w_full().center_y().gap(8.).child(path);
    #[cfg(target_os = "macos")]
    let location = location.child(action_button(
        "add-project-choose",
        tr(lang, "フォルダを選択…"),
        tr(lang, "フォルダを選択"),
        !busy,
        t.surface3,
        t.foreground,
        choose,
    ));
    body.push_child(location);
    if !busy && !form.directories.is_empty() {
        body.push_child(choices(
            t,
            "add-project-directories",
            &form.directories,
            |f, _, path| set_path(f, path),
        ));
    }
    match form.mode {
        Mode::New => {
            body.push_child(
                TextInput::new(&form.name)
                    .label(tr(lang, "フォルダ名"))
                    .placeholder(tr(lang, "新しいフォルダ名"))
                    .width(None)
                    .read_only(busy)
                    .on_edit(|s: &mut State| &mut s.add_project_dialog.as_mut().unwrap().name)
                    .build(kit)
                    .key("add-project-name")
                    .w_full(),
            );
        }
        Mode::Github => {
            let input = TextInput::new(&form.repo)
                .width(None)
                .label(tr(lang, "GitHub リポジトリ"))
                .placeholder("owner/repository")
                .read_only(busy)
                .on_edit(|s: &mut State| &mut s.add_project_dialog.as_mut().unwrap().repo)
                .on_change(|s: &mut State, _| {
                    let f = s.add_project_dialog.as_mut().unwrap();
                    f.repositories.clear();
                    f.selected_clone_url = None;
                    f.search_reply = None;
                })
                .build(kit)
                .key("add-project-repo")
                .grow(1.)
                .min_w(0.);
            let mut bar = row().w_full().gap(8.).center_y().child(input);
            if state.host_supports("workspaceGithubRepositorySearch") {
                let query = form.repo.text.trim().to_owned();
                bar.push_child(action_button(
                    "add-project-search",
                    tr(lang, "検索"),
                    tr(lang, "GitHub を検索"),
                    !busy && !query.is_empty(),
                    t.surface3,
                    t.foreground,
                    move |s, _| request(s, Action::Search(query.clone())),
                ));
            }
            body.push_child(bar);
            if !busy && !form.repositories.is_empty() {
                body.push_child(choices(
                    t,
                    "add-project-results",
                    &form
                        .repositories
                        .iter()
                        .map(|(name, _)| name.clone())
                        .collect::<Vec<_>>(),
                    Form::select_repository,
                ));
            }
        }
        Mode::Existing if !busy && !form.recent.is_empty() && form.directories.is_empty() => {
            body.push_child(
                text(tr(lang, "最近のプロジェクト"))
                    .font(type_scale::base_medium())
                    .color(t.foreground),
            );
            let paths = form
                .recent
                .iter()
                .map(|(name, path)| format!("{name}   {path}"))
                .collect::<Vec<_>>();
            body.push_child(choices(t, "add-project-recent", &paths, |f, index, _| {
                if let Some((_, path)) = f.recent.get(index).cloned() {
                    set_path(f, &path);
                }
            }));
        }
        _ => {}
    }
    if let Some(error) = &form.error {
        body.push_child(
            text(error.clone())
                .role("alert")
                .font(type_scale::base())
                .color(t.status_danger)
                .w_full()
                .wrap(),
        );
    }
    let action = form.action();
    let actions = row()
        .gap(8.)
        .child(action_button(
            "add-project-cancel",
            tr(lang, "キャンセル"),
            tr(lang, "キャンセル"),
            !busy,
            t.surface3,
            t.foreground,
            |s, _| close(s),
        ))
        .child(action_button(
            "add-project-submit",
            if busy {
                tr(lang, "処理中…")
            } else {
                submit
            },
            submit,
            action.is_some(),
            t.accent,
            t.accent_foreground,
            move |s, _| {
                if let Some(a) = action.clone() {
                    request(s, a)
                }
            },
        ));
    Dialog::new("add-project-dialog", tr(lang, "プロジェクトを追加"))
        .open(true)
        .width(560.)
        .fit()
        .header(false)
        .child(body)
        .footer(actions)
        .on_close(|s: &mut State| {
            if s.add_project_dialog
                .as_ref()
                .is_some_and(|f| f.submission.is_none())
            {
                close(s)
            }
        })
        .build(kit, layer);
}

pub(crate) fn scene(state: &mut State) {
    *state = State::default();
    state.server_info.get_or_insert_default().features.extend(
        [
            "projectAdd",
            "projectSuggestions",
            "projectCreateDirectory",
            "workspaceGithubRepositorySearch",
            "projectGithubClone",
        ]
        .map(String::from),
    );
    state.add_project_dialog = Some(Form {
        recent: vec![
            ("paseo".into(), "~/Projects/paseo".into()),
            ("website".into(), "~/Projects/website".into()),
        ],
        ..Default::default()
    });
}

#[test]
fn add_project_routes_the_selected_folder_by_host_capability() {
    for modern in [false, true] {
        let mut state = State::default();
        let (commands, requests) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        state.live_mode = true;
        if modern {
            state
                .server_info
                .get_or_insert_default()
                .features
                .insert("projectAdd".into());
        }
        crate::sidebar_actions::add_project(&mut state);
        let form = state.add_project_dialog.as_mut().unwrap();
        set_path(form, "/projects/sample");
        let action = form.action().unwrap();
        request(&mut state, action);
        let command = requests.try_recv().unwrap();
        if modern {
            assert!(
                matches!(command, BridgeCommand::AddProject { action: Action::Add(path), .. } if path == "/projects/sample")
            );
        } else {
            assert!(
                matches!(command, BridgeCommand::CreateWorkspace { project_id: None, path } if path == "/projects/sample")
            );
        }
        assert!(requests.try_recv().is_err());
    }
}

#[test]
fn add_project_github_selection_preserves_search_clone_url() {
    let url = "git@github.com:owner/repo.git";
    let mut form = Form {
        mode: Mode::Github,
        repositories: vec![("owner/repo".into(), url.into())],
        ..Default::default()
    };
    set_path(&mut form, "/projects");
    form.select_repository(0, "owner/repo");
    let paseo_protocol::SessionInboundMessage::ProjectGithubClone(request) =
        form.action().unwrap().request("clone").unwrap()
    else {
        panic!("missing clone request");
    };
    assert_eq!(request.repo, url);
    assert_eq!(request.clone_protocol, None);
}
