//! The header's split buttons (upstream `WorkspaceOpenInEditorButton` and
//! `GitActionsSplitButton`): 26 pt high, `borderAccent` border, radius 6, the primary half
//! beside a chevron that opens the menu.

use rune::{El, Icon, SurfaceFit, el, icon, row, text};
use rune_kit::{Kit, Menu, MenuItem};

use crate::i18n::{tr, trf};
use crate::icons;
use crate::sidebar_actions::{
    choose_editor, git_action_unavailable, open_in_editor, preferred_editor, primary_git_action,
    run_git_action, secondary_git_actions,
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
        "finder" => &icons::FOLDER,
        "terminal" => &icons::SQUARE_TERMINAL,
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
    let preferred = preferred_editor(state)?;
    let label = trf(lang, "{0}でワークスペースを開く", &[&preferred.label]);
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
    if state.available_editors().nth(1).is_some() {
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
        for editor in state.available_editors() {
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
        GitAction::Commit => &icons::GIT_COMMIT_HORIZONTAL,
        GitAction::Pull => &icons::DOWNLOAD,
        GitAction::Push => &icons::UPLOAD,
        GitAction::PullAndPush => &icons::ARROW_DOWN_UP,
        GitAction::MergeLocally => &icons::GIT_MERGE,
        GitAction::UpdateFromBase => &icons::GIT_BRANCH,
        GitAction::Refresh => &icons::ROTATE_CW,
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
    let open = state.open_menu == Some(ShellMenu::Git);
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

pub(super) fn scripts_button(
    state: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    use crate::bridge::SetupCommand;
    use paseo_protocol::WorkspaceScriptLifecycle::Running;
    let scripts = state.workspace_scripts()?;
    let open = state.open_menu == Some(ShellMenu::Scripts);
    let running = scripts.iter().filter(|s| s.lifecycle == Running).count();
    let mut trigger = split_frame("workspace-scripts", t)
        .role("button")
        .label(tr(lang, "スクリプト"))
        .focusable(true)
        .expanded(open)
        .center_y()
        .px(8.0)
        .gap(5.0)
        .hover_fill(t.surface2)
        .child(icon(&icons::SQUARE_TERMINAL, metrics::ICON_MD).color(t.foreground_muted))
        .on_press(|s: &mut State| {
            toggle_menu(s, ShellMenu::Scripts);
            if s.open_menu == Some(ShellMenu::Scripts) {
                s.setup_action(SetupCommand::List(s.selected_workspace.clone()));
            }
        });
    if running > 0 {
        trigger.push_child(
            text(format!("● {running}"))
                .font(type_scale::sm_medium())
                .color(t.status_success),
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
        let (action, glyph, color) = if running {
            (tr(lang, "実行中 · 停止"), &icons::SQUARE, t.status_success)
        } else {
            (tr(lang, "開始"), &icons::TERMINAL, t.foreground_muted)
        };
        menu = menu.item(
            MenuItem::new(format!("{name}    {action}"))
                .key(format!("workspace-script-{name}"))
                .lead(icon(glyph, metrics::ICON_MD).color(color))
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
    }
    Some(
        menu.on_close(|s: &mut State| set_open_menu(s, None))
            .build(kit, layer),
    )
}
