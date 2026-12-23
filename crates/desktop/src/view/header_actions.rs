//! The header's split buttons (upstream `WorkspaceOpenInEditorButton` and
//! `GitActionsSplitButton`): 26 pt high, `borderAccent` border, radius 6, the primary half
//! beside a chevron that opens the menu.

use paseo_protocol::{
    WorkspaceScript, WorkspaceScriptHealth, WorkspaceScriptLifecycle::Running,
    WorkspaceScriptType::Service,
};
use rune::{Color, El, Icon, SurfaceFit, el, icon, row, text};
use rune_kit::{Kit, Menu, MenuItem};

use crate::i18n::{tr, trf};
use crate::icons;
use crate::sidebar_actions::{
    choose_editor, git_action_unavailable, open_in_editor, open_targets, preferred_target,
    primary_git_action, run_git_action, secondary_git_actions,
};
use crate::state::{
    EditorTarget, GitAction, GitActionStatus, ShellMenu, State, Workspace, set_open_menu,
};
use crate::theme::{Theme, metrics, type_scale};

fn toggle_menu(state: &mut State, menu: ShellMenu) {
    let next = (state.open_menu != Some(menu)).then_some(menu);
    set_open_menu(state, next);
}

fn split_frame(key: &str, t: &Theme) -> El {
    row()
        .key(key)
        .h(metrics::HEADER_BUTTON.max(type_scale::base().line_height + 4.0))
        .radius(6.0)
        .border(1.0, t.border_accent)
        .clip_rounded(6.0)
}

fn split_primary(key: &str, label: String, glyph: El, caption: El, t: &Theme) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .h_full()
        .px(8.0)
        .gap(4.0)
        .center_y()
        .hover_fill(t.surface2)
        .child(glyph)
        .child(caption)
}

fn split_caret(key: &str, label: &str, open: bool, t: &Theme) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .expanded(open)
        .w(metrics::HEADER_BUTTON)
        .h_full()
        .center()
        .border_sides([0.0, 0.0, 0.0, 1.0], t.border_accent)
        .fill(if open {
            t.surface2
        } else {
            rune::Color::TRANSPARENT
        })
        .hover_fill(t.surface2)
        .child(icon(&icons::CHEVRON_DOWN, metrics::ICON_MD).color(t.foreground_extra_muted))
}

/// Keep the code glyph while Rune decodes an application icon or if decoding fails.
fn editor_icon(state: &State, editor: &EditorTarget, t: &Theme) -> El {
    let glyph = match editor.id.as_str() {
        id if id == crate::editors::FILE_MANAGER.0 => &icons::FOLDER,
        "terminal" => &icons::SQUARE_TERMINAL,
        "github" => &icons::GITHUB,
        "gitlab" | "gitea" | "forgejo" | "codeberg" => &icons::GIT_BRANCH,
        _ => {
            if let Some(image) = state
                .editor_icons
                .get(&editor.id)
                .filter(|image| image.size().is_some())
            {
                return el()
                    .size(metrics::ICON_MD, metrics::ICON_MD)
                    .pixels_fit(image.pixels(), SurfaceFit::Fill);
            }
            &icons::CODE_XML
        }
    };
    icon(glyph, metrics::ICON_MD).color(t.foreground_muted)
}

/// The preferred editor's icon alone (upstream's header renders the button with `hideLabels`, a
/// 26 pt square primary half); the chevron picks the editor the button opens.
pub(super) fn open_in_editor_button(
    state: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    let targets = open_targets(state);
    let preferred = preferred_target(state, &targets.iter().collect::<Vec<_>>())?;
    let file = state.shown_file().map(|(path, _)| {
        path.rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or(path)
    });
    let label = match file {
        Some(name) => trf(lang, "{0}で{1}を開く", &[&preferred.label, name]),
        None => trf(lang, "{0}でワークスペースを開く", &[&preferred.label]),
    };
    let primary = el()
        .key("workspace-open-in-editor-primary")
        .role("button")
        .label(label.clone())
        .focusable(true)
        .w(metrics::HEADER_BUTTON)
        .h_full()
        .center()
        .hover_fill(t.surface2)
        .child(editor_icon(state, preferred, t))
        .help(label)
        .on_press(open_in_editor);
    let mut frame = split_frame("workspace-open-in-editor", t).child(primary);
    if targets.len() > 1 {
        let open = state.open_menu == Some(ShellMenu::Editor);
        let caret = split_caret(
            "workspace-open-in-editor-caret",
            tr(lang, "エディタを選択"),
            open,
            t,
        )
        .on_press(|state: &mut State| toggle_menu(state, ShellMenu::Editor));
        let mut menu = Menu::new("workspace-open-in-editor-menu")
            .label(tr(lang, "エディタを選択"))
            .trigger(caret)
            .open(open)
            .min_width(148.0);
        for editor in &targets {
            let id = editor.id.clone();
            menu = menu.item(
                MenuItem::new(editor.label.clone())
                    .key(format!("workspace-open-in-editor-item-{}", editor.id))
                    .lead(editor_icon(state, editor, t))
                    .checked(editor.id == preferred.id)
                    .on_select(move |state: &mut State| choose_editor(state, &id)),
            );
        }
        frame.push_child(
            menu.on_close(|state: &mut State| set_open_menu(state, None))
                .build(kit, layer)
                .h_full(),
        );
    }
    Some(frame)
}

/// Upstream `GIT_ACTION_ICONS`.
fn git_icon(action: GitAction) -> &'static Icon {
    match action {
        GitAction::Branch(_) => &icons::GIT_BRANCH,
        GitAction::Commit => &icons::GIT_COMMIT_HORIZONTAL,
        GitAction::Pull => &icons::DOWNLOAD,
        GitAction::Push => &icons::UPLOAD,
        GitAction::PullAndPush => &icons::ARROW_DOWN_UP,
        GitAction::CreatePr | GitAction::ViewPr => &icons::GIT_BRANCH,
        GitAction::MergeLocally | GitAction::MergePr(_) => &icons::GIT_MERGE,
        GitAction::UpdateFromBase => &icons::GIT_BRANCH,
        GitAction::SetBase | GitAction::Refresh => &icons::ROTATE_CW,
    }
}

fn base_label(base: &str) -> &str {
    let name = base
        .strip_prefix("refs/heads/")
        .or_else(|| base.strip_prefix("refs/remotes/"))
        .unwrap_or(base);
    name.strip_prefix("origin/").unwrap_or(name)
}

/// A checkout always has a menu, even when there is no primary action.
pub(super) fn git_actions_button(
    state: &State,
    workspace: &Workspace,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    let actions = git_split(state, workspace, t, kit, layer)?;
    let Some(branch) = workspace.branch.as_deref().filter(|name| !name.is_empty()) else {
        return Some(actions);
    };
    use crate::state::BranchStep;
    if let Some(switch) = &state.branch_switch
        && switch.workspace_id == workspace.id
        && let Some(prompt) = switch.prompt
    {
        let (title, body, accept, cancel) = match prompt {
            BranchStep::Save => (
                "未コミットの変更",
                "未コミットの変更があります。ブランチを切り替える前にスタッシュしますか？",
                "スタッシュして切り替え",
                "キャンセル",
            ),
            _ => (
                "スタッシュした変更を復元しますか？",
                "このブランチには前のセッションからスタッシュした変更があります。復元しますか？",
                "復元",
                "後で",
            ),
        };
        rune_kit::Dialog::new("branch-confirm", tr(lang, title))
            .open(true)
            .width(480.)
            .fit()
            .child(text(tr(lang, body)).wrap().w_full().color(t.foreground))
            .footer(
                row()
                    .gap(8.)
                    .child(super::action_button(
                        "branch-cancel",
                        tr(lang, cancel),
                        tr(lang, cancel),
                        true,
                        t.surface3,
                        t.foreground,
                        |s, _| s.branch_switch = None,
                    ))
                    .child(super::action_button(
                        "branch-accept",
                        tr(lang, accept),
                        tr(lang, accept),
                        true,
                        t.accent,
                        t.accent_foreground,
                        |s, _| crate::sidebar_actions::confirm_branch(s),
                    )),
            )
            .on_close(|s: &mut State| s.branch_switch = None)
            .build(kit, layer);
    }
    let open = state.open_menu == Some(ShellMenu::GitBranch);
    let disabled = !state.is_connected()
        || state.branch_switch.is_some()
        || crate::sidebar_actions::git_pending(state, &workspace.id);
    let trigger = split_primary(
        "changes-branch-switcher",
        trf(
            lang,
            "現在のブランチ: {0}。押してブランチを切り替えてください。",
            &[branch],
        ),
        icon(&icons::GIT_BRANCH, metrics::ICON_MD).color(t.foreground_muted),
        text(branch.to_owned())
            .font(type_scale::base())
            .color(t.foreground)
            .truncate(),
        t,
    )
    .child(icon(&icons::CHEVRON_DOWN, metrics::ICON_MD).color(t.foreground_muted))
    .max_w(180.)
    .expanded(open)
    .disabled(disabled)
    .help(tr(lang, "ワークスペースのブランチを切り替え"))
    .on_press(crate::sidebar_actions::open_branches);
    let mut menu = Menu::new("branch-options")
        .trigger(trigger)
        .open(open)
        .label(tr(lang, "ブランチを切り替え"))
        .min_width(280.);
    if open {
        let placeholder = tr(lang, "ブランチをフィルタ...");
        let search = rune_kit::TextInput::new(&state.base_search)
            .label(placeholder)
            .placeholder(placeholder)
            .leading_icon(&icons::SEARCH)
            .width(None)
            .on_edit(|s: &mut State| &mut s.base_search)
            .build(kit)
            .key("branch-filter");
        menu = menu.custom(rune::col().w_full().px(8.).pt(8.).child(search));
        let query = state.base_search.text.trim().to_lowercase();
        let mut empty = true;
        if let Some(Ok(names)) = state.base_refs.get() {
            for name in names
                .iter()
                .filter(|name| name.to_lowercase().contains(&query))
            {
                empty = false;
                let target = name.clone();
                menu = menu.item(
                    MenuItem::new(name.clone())
                        .key(format!("switch-{name}"))
                        .icon(&icons::GIT_BRANCH)
                        .checked(name == branch)
                        .on_select(move |s: &mut State| {
                            crate::sidebar_actions::switch_branch(s, &target)
                        }),
                );
            }
        }
        if empty {
            let label = match state.base_refs.get() {
                None => "読み込み中...",
                Some(Err(_)) => {
                    "ブランチを読み込めませんでした。選択画面を開き直してお試しください。"
                }
                _ => "ブランチが見つかりません。",
            };
            menu = menu.item(MenuItem::new(tr(lang, label)).disabled(true));
        }
    }
    let picker = menu
        .on_close(|s: &mut State| set_open_menu(s, None))
        .build(kit, layer);
    Some(
        row()
            .h(metrics::HEADER_BUTTON)
            .center_y()
            .gap(6.)
            .child(picker)
            .child(actions),
    )
}

fn git_split(
    state: &State,
    workspace: &Workspace,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    let git = workspace.git.as_ref()?;
    let primary = primary_git_action(workspace);
    let progress = state.git_actions.get(&workspace.id);
    let pending = progress.is_some_and(|entry| entry.status == GitActionStatus::Pending);
    let caption = |action: GitAction| match progress {
        Some(entry) if entry.action == action => match entry.status {
            GitActionStatus::Pending => tr(lang, action.pending_label()).to_owned(),
            GitActionStatus::Succeeded => tr(lang, action.success_label()).to_owned(),
        },
        _ if action == GitAction::UpdateFromBase => trf(
            lang,
            "{0}から更新",
            &[git
                .base_ref
                .as_deref()
                .map(base_label)
                .unwrap_or(tr(lang, "ベース"))],
        ),
        _ => tr(lang, action.label()).to_owned(),
    };
    let mut frame = split_frame("changes-actions", t);
    let picking = state.open_menu == Some(ShellMenu::GitBase);
    let open = picking || state.open_menu == Some(ShellMenu::Git);
    // Retain the running action's caption when the checkout update changes the primary.
    let caret = if let Some(action) = progress.map(|entry| entry.action).or(primary) {
        let glyph = if pending {
            icon(&icons::LOADER_CIRCLE, metrics::ICON_MD).color(t.foreground)
        } else {
            icon(git_icon(action), metrics::ICON_MD).color(t.foreground_muted)
        };
        let button = split_primary(
            "changes-primary-cta",
            caption(action),
            glyph,
            text(caption(action))
                .key("changes-primary-cta-label")
                .font(type_scale::base())
                .color(t.foreground)
                .truncate(),
            t,
        )
        .max_w(240.0);
        frame.push_child(if pending || Some(action) != primary {
            button.disabled(true).opacity(0.6)
        } else {
            button.on_press(move |state: &mut State| run_git_action(state, action))
        });
        split_caret(
            "changes-primary-cta-caret",
            tr(lang, "その他のオプション"),
            open,
            t,
        )
    } else {
        row()
            .key("changes-primary-cta-caret")
            .role("button")
            .label(tr(lang, "Git 操作"))
            .focusable(true)
            .expanded(open)
            .h_full()
            .px(8.0)
            .gap(4.0)
            .center_y()
            .hover_fill(t.surface2)
            .child(icon(&icons::GIT_BRANCH, metrics::ICON_MD).color(t.foreground_muted))
            .child(icon(&icons::CHEVRON_DOWN, metrics::ICON_MD).color(t.foreground_extra_muted))
    }
    .on_press(|state: &mut State| toggle_menu(state, ShellMenu::Git));
    let mut menu = Menu::new("changes-primary-cta-menu")
        .label(tr(lang, "その他のオプション"))
        .trigger(caret)
        .open(open)
        .min_width(200.0);
    if workspace.kind == crate::state::WorkspaceKind::Worktree
        && let Some(base) = git.base_ref.as_deref().filter(|base| !base.is_empty())
    {
        let enabled =
            state.host_supports("workspaceBaseBranch") && state.is_connected() && !pending;
        let updating = state
            .base_pending
            .as_ref()
            .is_some_and(|(id, _)| id == &workspace.id);
        if picking {
            let placeholder = tr(lang, "ブランチを検索");
            let search = rune_kit::TextInput::new(&state.base_search)
                .label(placeholder)
                .placeholder(placeholder)
                .leading_icon(&icons::SEARCH)
                .width(None)
                .on_edit(|s: &mut State| &mut s.base_search)
                .on_change(|s: &mut State, tx| {
                    let delay = std::time::Duration::from_millis(200);
                    s.base_refs = Default::default();
                    s.base_due = Some(std::time::Instant::now() + delay);
                    tx.wake_after(delay);
                })
                .build(kit)
                .key("git-base-search");
            menu = menu
                .min_width(320.0)
                .custom(rune::col().w_full().px(8.0).pt(8.0).child(search));
            match state.base_refs.get() {
                Some(Ok(refs)) if !refs.is_empty() => {
                    for reference in refs {
                        let label = reference
                            .strip_prefix("refs/heads/")
                            .or_else(|| reference.strip_prefix("refs/remotes/"))
                            .unwrap_or(reference);
                        let selected = reference.clone();
                        menu = menu.item(
                            MenuItem::new(label.to_owned())
                                .key(format!("git-base-{reference}"))
                                .checked(reference == base)
                                .disabled(updating || !enabled)
                                .on_select(move |s: &mut State| {
                                    if let Some(ws) = s.selected_workspace() {
                                        let id = ws.id.clone();
                                        let path = ws.path.clone();
                                        crate::sidebar_actions::dispatch_git(
                                            s,
                                            id,
                                            path,
                                            crate::state::GitRequest::SetBase(selected.clone()),
                                        );
                                    }
                                }),
                        );
                    }
                }
                result => {
                    let message = match result {
                        None => tr(lang, "検索中..."),
                        Some(Err(error)) => error,
                        _ => tr(lang, "一致するブランチがありません。"),
                    };
                    menu = menu.item(MenuItem::new(message.to_owned()).disabled(true));
                }
            }
            if updating {
                menu = menu.custom(
                    text(tr(lang, GitAction::SetBase.pending_label()))
                        .key("git-base-pending")
                        .color(t.foreground_muted),
                );
            } else if let Some((id, message)) = &state.base_error
                && id == &workspace.id
            {
                menu = menu.custom(
                    text(message.clone())
                        .key("git-base-error")
                        .color(t.destructive),
                );
            }
            let caret = menu
                .on_close(|s: &mut State| set_open_menu(s, None))
                .build(kit, layer)
                .h_full();
            return Some(frame.child(caret));
        }
        let label = match base.strip_prefix("refs/heads/") {
            Some(name) if git.has_remote => trf(lang, "{0}（ローカル）", &[name]),
            Some(name) => name.to_owned(),
            None => base_label(base).to_owned(),
        };
        menu = menu
            .item(
                MenuItem::new(format!("{}  {label}", tr(lang, "ベース")))
                    .key("git-base-picker")
                    .icon(&icons::GIT_BRANCH)
                    .disabled(!enabled || updating)
                    .on_select(|s: &mut State| {
                        set_open_menu(s, Some(ShellMenu::GitBase));
                        s.base_error = None;
                        s.base_search = Default::default();
                        s.base_refs = Default::default();
                        crate::sidebar_actions::query_base_refs(s);
                    }),
            )
            .separator();
    }
    for action in secondary_git_actions(state, git) {
        if matches!(action, GitAction::UpdateFromBase | GitAction::Refresh) {
            menu = menu.separator();
        }
        let item = MenuItem::new(caption(action)).key(format!("changes-menu-{}", action.key()));
        // Upstream mutes an unavailable action; choosing it shows why instead of running it.
        let item = match git_action_unavailable(git, action) {
            Some(message) => item
                .lead(icon(git_icon(action), metrics::ICON_SM).color(t.foreground_extra_muted))
                .help(tr(lang, message)),
            None => item.icon(git_icon(action)),
        };
        menu = menu.item(if pending {
            item.disabled(true)
        } else {
            item.on_select(move |state: &mut State| run_git_action(state, action))
        });
    }
    // Archive has its own preflight and pending state, independent of checkout actions.
    let label = if crate::sidebar_archive::row_busy(state, workspace) {
        tr(lang, "アーカイブ中...")
    } else {
        tr(lang, "ワークスペースをアーカイブ")
    };
    let archive = MenuItem::new(label)
        .key("workspace-archive-action")
        .icon(&icons::ARCHIVE);
    menu = menu
        .separator()
        .item(if crate::sidebar_archive::can_start(state, workspace) {
            archive.on_select(crate::sidebar_actions::archive_from_git_menu)
        } else {
            archive.disabled(true)
        });
    let caret = menu
        .on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
        .h_full();
    Some(frame.child(caret))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptTone {
    Idle,
    Running,
    Healthy,
    Unhealthy,
}

impl ScriptTone {
    fn color(self, t: &Theme) -> Color {
        match self {
            Self::Idle => t.foreground_muted,
            Self::Running => t.status_dot_running,
            Self::Healthy => t.status_dot_success,
            Self::Unhealthy => t.status_dot_danger,
        }
    }
}

fn script_status(script: &WorkspaceScript) -> ScriptTone {
    match (script.lifecycle, script.kind, script.health.0) {
        (Running, Service, Some(WorkspaceScriptHealth::Healthy)) => ScriptTone::Healthy,
        (Running, Service, Some(WorkspaceScriptHealth::Unhealthy)) => ScriptTone::Unhealthy,
        (Running, _, _) => ScriptTone::Running,
        _ => ScriptTone::Idle,
    }
}

fn scripts_summary(scripts: &[WorkspaceScript]) -> (usize, ScriptTone) {
    let running = scripts.iter().filter(|s| s.lifecycle == Running);
    let count = running.clone().count();
    if count == 0 {
        return (0, ScriptTone::Idle);
    }
    let mut healthy = false;
    let mut pending = false;
    for service in running.filter(|s| s.kind == Service) {
        match script_status(service) {
            ScriptTone::Unhealthy => return (count, ScriptTone::Unhealthy),
            ScriptTone::Healthy => healthy = true,
            ScriptTone::Running => pending = true,
            ScriptTone::Idle => {}
        }
    }
    if healthy && !pending {
        (count, ScriptTone::Healthy)
    } else {
        (count, ScriptTone::Running)
    }
}

fn direct_host(endpoint: &str) -> Option<String> {
    let ws = endpoint
        .strip_prefix("http://")
        .map(|rest| format!("ws://{rest}"));
    let target = paseo_client::parse_daemon_endpoint(ws.as_deref().unwrap_or(endpoint)).ok()?;
    let paseo_client::DaemonTransport::Tcp { authority, .. } = target.transport else {
        return None;
    };
    // The client parser validates the authority and preserves IPv6 brackets.
    if target.local {
        return None;
    }
    if !authority.ends_with(']')
        && let Some((host, _)) = authority.rsplit_once(':')
    {
        return Some(host.to_owned());
    }
    Some(authority)
}

fn script_link(script: &WorkspaceScript, endpoint: Option<&str>) -> Option<String> {
    if script.kind != Service || script.lifecycle != Running {
        return None;
    }
    let port = script.port.0?;
    let host = endpoint.and_then(direct_host);
    Some(format!(
        "http://{}:{port}",
        host.as_deref().unwrap_or("localhost")
    ))
}

fn service_url_dialog(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    if let Some(prompt) = &state.service_url_prompt {
        use crate::preferences::ServiceUrlBehavior;
        use crate::sidebar_actions::choose_service_url;
        let open_external = |s: &mut State, tx: &mut rune::Tx| {
            choose_service_url(s, tx, ServiceUrlBehavior::External);
        };
        let external = tr(lang, "外部ブラウザ");
        let internal = tr(lang, "Paseoで");
        rune_kit::Dialog::new("service-url-dialog", tr(lang, "サービスURLを開く"))
            .open(true)
            .width(480.)
            .fit()
            .child(
                text(trf(lang, "{0}を開きますか？", &[&prompt.url]))
                    .w_full()
                    .wrap()
                    .color(t.foreground),
            )
            .child(
                rune_kit::Checkbox::new(prompt.remember)
                    .label(tr(lang, "次回から確認しない"))
                    .on_toggle(|s: &mut State| {
                        if let Some(prompt) = &mut s.service_url_prompt {
                            prompt.remember = !prompt.remember;
                        }
                    })
                    .build(kit)
                    .key("service-url-remember"),
            )
            .footer(
                row()
                    .gap(8.)
                    .on_escape(open_external)
                    .child(
                        super::action_button(
                            "service-url-external",
                            external,
                            external,
                            true,
                            t.surface3,
                            t.foreground,
                            open_external,
                        )
                        .tab_always(true),
                    )
                    .child(
                        super::action_button(
                            "service-url-in-app",
                            internal,
                            internal,
                            true,
                            t.accent,
                            t.accent_foreground,
                            |s, tx| choose_service_url(s, tx, ServiceUrlBehavior::InApp),
                        )
                        .tab_always(true)
                        .default_button(),
                    ),
            )
            .on_close(|s: &mut State| s.service_url_prompt = None)
            .build(kit, layer);
    }
}

pub(super) fn scripts_button(
    state: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    use crate::bridge::SetupCommand;
    service_url_dialog(state, t, kit, layer);
    let scripts = state.workspace_scripts()?;
    let open = state.open_menu == Some(ShellMenu::Scripts);
    let (running, tone) = scripts_summary(scripts);
    let endpoint = match &state.connection {
        crate::state::ConnectionStatus::Connected { endpoint } => Some(endpoint.as_str()),
        _ => None,
    };
    let mut trigger = split_frame("workspace-scripts", t)
        .role("button")
        .label(tr(lang, "スクリプト"))
        .focusable(true)
        .expanded(open)
        .center_y()
        .px(8.0)
        .gap(5.0)
        .hover_fill(t.surface2)
        .child(text("▶").font(type_scale::sm_medium()).color(tone.color(t)))
        .on_press(|s: &mut State| {
            toggle_menu(s, ShellMenu::Scripts);
            if s.open_menu == Some(ShellMenu::Scripts) {
                s.setup_action(SetupCommand::List(s.selected_workspace.clone()));
            }
        });
    if running > 0 {
        trigger.push_child(
            text(running.to_string())
                .font(type_scale::sm_medium())
                .color(tone.color(t)),
        );
    }
    trigger.push_child(icon(&icons::CHEVRON_DOWN, metrics::ICON_MD).color(t.foreground_muted));
    let mut menu = Menu::new("workspace-scripts-menu")
        .label(tr(lang, "スクリプト"))
        .trigger(trigger)
        .open(open)
        .min_width(208.0);
    for script in scripts {
        let name = script.script_name.clone();
        let running = script.lifecycle == Running;
        let tone = script_status(script);
        let action = match tone {
            ScriptTone::Idle => tr(lang, "開始"),
            ScriptTone::Running => tr(lang, "実行中 · 停止"),
            ScriptTone::Healthy => tr(lang, "正常 · 停止"),
            ScriptTone::Unhealthy => tr(lang, "異常 · 停止"),
        };
        let glyph = if script.kind == Service {
            &icons::GLOBE
        } else {
            &icons::SQUARE_TERMINAL
        };
        let color = tone.color(t);
        menu = menu.item(
            MenuItem::new(format!("{name}    {action}"))
                .key(format!("workspace-script-{name}"))
                .lead(
                    row()
                        .center_y()
                        .gap(5.0)
                        .child(el().size(6.0, 6.0).radius(3.0).fill(color))
                        .child(icon(glyph, metrics::ICON_MD).color(color)),
                )
                .on_select(move |s: &mut State| {
                    set_open_menu(s, None);
                    let id = s.selected_workspace.clone();
                    s.setup_action(if running {
                        SetupCommand::Stop(id, name.clone())
                    } else {
                        SetupCommand::Start(id, name.clone())
                    });
                }),
        );
        if let Some(url) = script_link(script, endpoint) {
            menu = menu.item(
                MenuItem::new(url.trim_start_matches("http://").to_owned())
                    .key(format!("workspace-service-open-{}", script.script_name))
                    .lead(icon(&icons::EXTERNAL_LINK, metrics::ICON_MD).color(t.foreground_muted))
                    .on_select_tx(move |s: &mut State, tx| {
                        set_open_menu(s, None);
                        crate::sidebar_actions::open_service_url(s, tx, &url);
                    }),
            );
        }
    }
    Some(
        menu.on_close(|s: &mut State| set_open_menu(s, None))
            .build(kit, layer),
    )
}

#[cfg(test)]
mod workspace_scripts {
    use super::*;
    use paseo_protocol::{
        WorkspaceScriptHealth::*, WorkspaceScriptLifecycle::Stopped, WorkspaceScriptType::Script,
    };

    fn service() -> WorkspaceScript {
        serde_json::from_value(serde_json::json!({
            "scriptName":"web", "type":"service", "hostname":"localhost", "port":3000,
            "health":null, "lifecycle":"running", "proxyUrl":"https://proxy.example"
        }))
        .unwrap()
    }

    #[test]
    fn links_follow_direct_tcp_only() {
        let mut script = service();
        for (endpoint, host) in [
            (None, "localhost"),
            (Some("192.168.1.5:6767"), "192.168.1.5"),
            (Some("127.0.0.1:6767"), "localhost"),
            (Some("[::1]:6767"), "localhost"),
            (Some("[2001:db8::1]:6767"), "[2001:db8::1]"),
            (Some("ws://dev.example:6767/ws"), "dev.example"),
            (Some("ws://dev.example/ws"), "dev.example"),
            (Some("ws://dev.example:6767"), "dev.example"),
            (Some("ws://[fe80::1]:6767"), "[fe80::1]"),
            (Some("ws://[fe80::1]/ws"), "[fe80::1]"),
            (Some("ws://[::1]/ws"), "localhost"),
            (Some("ssh://dev.example"), "localhost"),
            (Some("bad endpoint"), "localhost"),
        ] {
            assert_eq!(
                script_link(&script, endpoint),
                Some(format!("http://{host}:3000"))
            );
        }
        script.lifecycle = Stopped;
        assert_eq!(script_link(&script, None), None);
        script.lifecycle = Running;
        script.kind = Script;
        assert_eq!(script_link(&script, None), None);
        script.kind = Service;
        script.port.0 = None;
        assert_eq!(script_link(&script, None), None);
    }

    #[test]
    fn only_running_services_affect_health() {
        let mut plain = service();
        plain.kind = Script;
        plain.health.0 = Some(Unhealthy);
        let mut stopped = service();
        stopped.lifecycle = Stopped;
        stopped.health.0 = Some(Unhealthy);
        assert_eq!(script_status(&stopped), ScriptTone::Idle);
        assert_eq!(scripts_summary(&[stopped]), (0, ScriptTone::Idle));
        assert_eq!(script_status(&plain), ScriptTone::Running);
        let mut scripts = vec![plain];
        assert_eq!(scripts_summary(&scripts), (1, ScriptTone::Running));
        scripts.push(service());
        assert_eq!(script_status(&scripts[1]), ScriptTone::Running);
        scripts[1].health.0 = Some(Healthy);
        assert_eq!(script_status(&scripts[1]), ScriptTone::Healthy);
        assert_eq!(scripts_summary(&scripts), (2, ScriptTone::Healthy));
        scripts.push(service());
        assert_eq!(scripts_summary(&scripts), (3, ScriptTone::Running));
        scripts[1].health.0 = Some(Unhealthy);
        assert_eq!(script_status(&scripts[1]), ScriptTone::Unhealthy);
        assert_eq!(scripts_summary(&scripts), (3, ScriptTone::Unhealthy));
    }
}
