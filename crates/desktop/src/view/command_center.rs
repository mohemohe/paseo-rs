//! 検索 (⌘K). The query retains keyboard focus while the scope or highlighted row changes.

use crate::i18n::{Lang, tr};
use rune::{Color, El, ScrollSpec, col, el, icon, row, text};
use rune_kit::{Dialog, Kit, TextInput};

use crate::command_center::{
    ActionKind, CommandResult, CommandTab, Sublist, WorkspaceAction, active_command_index,
    archived, close_command_center, command_center_key, command_query_changed, command_results,
    run_command, select_tab,
};
use crate::icons;
use crate::state::State;
use crate::theme::{Theme, metrics, type_scale};
use crate::view::ScrollBarExt;

const QUERY_KEY: &str = "command-center-query";

pub(super) fn command_center(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let Some(center) = &state.command_center else {
        return;
    };
    let results = command_results(state);
    center.remember_targets(&results);
    let active = active_command_index(state, &results);
    let active_key = active.map(|index| results[index].key());
    let input = TextInput::new(&center.query)
        .placeholder(if center.sublist.is_some() {
            tr(lang, "検索...")
        } else if center.tab == CommandTab::Archived {
            tr(lang, "アーカイブを検索...")
        } else {
            tr(lang, "ワークスペースとアクションを検索...")
        })
        .label(tr(lang, "検索"))
        .leading_icon(&icons::SEARCH)
        .plain()
        .width(None)
        .active_descendant(active_key)
        .autofocus()
        .on_edit(|state: &mut State| &mut state.command_center.get_or_insert_default().query)
        .on_change(command_query_changed)
        .on_key(command_center_key)
        .build(kit)
        .key(QUERY_KEY);
    let mut list = col()
        .key("command-center-results")
        .role("listbox")
        .label(tr(lang, "検索結果"))
        .w_full()
        .gap(2.0);
    let notice = archived::notice(state, results.is_empty())
        .or_else(|| results.is_empty().then(|| center.empty_message(lang)));
    if let Some(notice) = notice {
        list.push_child(
            text(notice)
                .key("command-center-empty")
                .font(type_scale::base())
                .color(t.foreground_muted)
                .w_full()
                .wrap()
                .px(12.0)
                .py(10.0),
        );
    }
    let has_agents = matches!(results.first(), Some(CommandResult::ArchivedAgent(_)));
    let mut last_section = (None, "");
    for (index, result) in results.iter().enumerate() {
        let section = match result {
            CommandResult::Workspace { .. }
                if center.tab == CommandTab::All && center.query.text.trim().is_empty() =>
            {
                tr(lang, "最近のワークスペース")
            }
            CommandResult::Workspace { .. } => tr(lang, "ワークスペース"),
            CommandResult::Archived { .. } => tr(lang, "アーカイブ済みのワークスペース"),
            CommandResult::ArchivedAgent(_) | CommandResult::ShowArchivedAgents => {
                tr(lang, "アーカイブ済みのエージェント")
            }
            // The tab's name titles the workspaces unless agents are listed above them.
            CommandResult::ArchivedWorkspace(_) if has_agents => {
                tr(lang, "アーカイブ済みのワークスペース")
            }
            CommandResult::ArchivedWorkspace(_) => "",
            CommandResult::Action(_) if center.sublist.is_some() => "",
            CommandResult::Action(_) => tr(lang, "アクション"),
        };
        let section = result
            .plugin_section()
            .map_or((None, section), |(id, name)| (Some(id), name));
        if section != last_section {
            last_section = section;
            list.push_child(
                text(section.1)
                    .font(type_scale::sm())
                    .color(t.foreground_extra_muted)
                    .px(12.0)
                    .pt(8.0)
                    .pb(4.0),
            );
        }
        list.push_child(result_row(state, result, Some(index) == active, t));
    }
    let body = col()
        .key("command-center")
        .on_key_preview(crate::shortcuts::preview)
        .w_full()
        .child(
            row()
                .w_full()
                .px(8.0)
                .py(6.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(input),
        )
        .child(match center.sublist {
            Some(sublist) => text(sublist.title(lang))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .px(12.0)
                .py(6.0),
            None => tab_strip(center.tab, t, lang),
        })
        .child(
            col()
                .key("command-center-scroll")
                .w_full()
                .max_h(380.0)
                .padding(6.0)
                .scroll(ScrollSpec::default())
                .child(list)
                .with_scroll_bar(t),
        );
    Dialog::new("command-center-dialog", tr(lang, "検索"))
        .open(true)
        .header(false)
        .width(560.0)
        .fit()
        .click_outside(true)
        .child(body)
        .on_close(close_command_center)
        .build(kit, layer);
}

fn tab_strip(selected: CommandTab, t: &Theme, lang: Lang) -> El {
    let mut tabs = row()
        .key("command-center-tabs")
        .role("tablist")
        .label(tr(lang, "検索対象"))
        .w_full()
        .gap(4.0)
        .padding(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border);
    for (tab, key, label) in [
        (
            CommandTab::All,
            "command-center-tab-all",
            match lang {
                Lang::Ja => "すべて",
                Lang::En => "All",
            },
        ),
        (
            CommandTab::Workspaces,
            "command-center-tab-workspaces",
            tr(lang, "ワークスペース"),
        ),
        (
            CommandTab::Archived,
            "command-center-tab-archived",
            tr(lang, "アーカイブ済み"),
        ),
        (
            CommandTab::Actions,
            "command-center-tab-actions",
            tr(lang, "アクション"),
        ),
    ] {
        let active = selected == tab;
        tabs.push_child(
            row()
                .key(key)
                .role("tab")
                .label(label)
                .checked(active)
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .fill(if active {
                    t.surface_selected
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if active {
                    t.surface_selected
                } else {
                    t.surface_hover
                })
                .child(text(label).font(type_scale::sm()).color(if active {
                    t.foreground
                } else {
                    t.foreground_muted
                }))
                .on_press_tx(move |state: &mut State, tx| {
                    select_tab(state, tab, tx);
                    tx.focus(QUERY_KEY, false);
                }),
        );
    }
    tabs
}

fn result_row(state: &State, result: &CommandResult, active: bool, t: &Theme) -> El {
    let symbol = |glyph| icon(glyph, metrics::ICON_SM).color(t.foreground_muted);
    let (glyph, title, subtitle, agent) = match result {
        CommandResult::Workspace {
            title,
            subtitle,
            agent,
            ..
        } => (
            symbol(&icons::FOLDER),
            title.as_str(),
            subtitle.as_str(),
            agent.as_ref(),
        ),
        CommandResult::Archived {
            title, subtitle, ..
        } => (
            symbol(&icons::ARCHIVE),
            title.as_str(),
            subtitle.as_str(),
            None,
        ),
        CommandResult::ArchivedAgent(entry) => (
            crate::plugin_icons::agent_provider_glyph(
                &entry.provider,
                crate::state::displayed_host(state),
                metrics::ICON_SM,
                t.foreground_muted,
            ),
            entry.title.as_str(),
            "",
            None,
        ),
        CommandResult::ShowArchivedAgents => (
            symbol(&icons::CHEVRON_DOWN),
            tr(
                state.settings.lang(),
                "アーカイブ済みエージェントをすべて表示",
            ),
            "",
            None,
        ),
        CommandResult::ArchivedWorkspace(ws) => (
            symbol(&icons::ARCHIVE),
            ws.title.as_str(),
            ws.subtitle.as_str(),
            None,
        ),
        CommandResult::Action(action) => {
            let builtin = |glyph| (symbol(glyph), "");
            let (glyph, subtitle) = match &action.kind {
                ActionKind::Plugin { icon, .. } => (
                    crate::plugin_icons::glyph(
                        state,
                        icon.as_ref(),
                        metrics::ICON_SM,
                        t.foreground_muted,
                    ),
                    "",
                ),
                ActionKind::Settings => builtin(&icons::SETTINGS),
                ActionKind::Sidebar => builtin(&icons::PANEL_LEFT),
                ActionKind::Sublist(Sublist::Models) | ActionKind::Model(_) => builtin(&icons::BOT),
                ActionKind::Sublist(Sublist::Themes)
                | ActionKind::Theme(_)
                | ActionKind::PluginTheme(_) => builtin(&icons::SETTINGS_2),
                ActionKind::Sublist(Sublist::Files) => builtin(&icons::SEARCH),
                ActionKind::File(_) => builtin(&icons::FILE),
                ActionKind::Workspace(kind) => match kind {
                    WorkspaceAction::NewAgent => builtin(&icons::PLUS),
                    WorkspaceAction::Pin(true) => builtin(&icons::PIN),
                    WorkspaceAction::Pin(false) => builtin(&icons::PIN_OFF),
                    WorkspaceAction::Rename => builtin(&icons::PENCIL),
                    WorkspaceAction::CopyPath | WorkspaceAction::CopyBranch => {
                        builtin(&icons::COPY)
                    }
                    WorkspaceAction::Label(_) => builtin(&icons::TAG),
                    WorkspaceAction::Archive => builtin(&icons::ARCHIVE),
                    WorkspaceAction::Pane(_) => builtin(&icons::SPLIT),
                },
                ActionKind::NewWorkspace => builtin(&icons::PLUS),
                ActionKind::ImportSession => builtin(&icons::DOWNLOAD),
                ActionKind::AddProject => builtin(&icons::FOLDER_PLUS),
            };
            (glyph, action.label.as_str(), subtitle, None)
        }
    };
    let mut content = col().grow(1.0).shrink().min_w(0.0).gap(2.0).child(
        text(title.to_owned())
            .font(type_scale::base())
            .color(t.foreground)
            .truncate(),
    );
    let mut label = title.to_owned();
    if !subtitle.is_empty() {
        label.push_str(" · ");
        label.push_str(subtitle);
        content.push_child(
            text(subtitle.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .truncate(),
        );
    }
    if let Some(agent) = agent {
        label.push_str(" · ");
        label.push_str(&agent.title);
        content.push_child(
            row()
                .center_y()
                .gap(4.0)
                .child(icon(&icons::BOT, metrics::ICON_SM).color(t.foreground_muted))
                .child(
                    text(agent.title.clone())
                        .font(type_scale::sm())
                        .color(t.foreground)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    let mut line = row()
        .key(result.key())
        .role("option")
        .label(label)
        .checked(active)
        .w_full()
        .min_h(32.0)
        .px(12.0)
        .py(6.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .fill(if active {
            t.surface_selected
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(t.surface_hover)
        .child(el().size(16.0, 16.0).center().child(glyph))
        .child(content);
    if let CommandResult::Action(action) = result
        && action.checked == Some(true)
    {
        line.push_child(icon(&icons::CHECK, metrics::ICON_SM).color(t.foreground));
    }
    if let CommandResult::Action(action) = result
        && let ActionKind::Plugin {
            plugin_id,
            action: Some(action),
            ..
        } = &action.kind
        && let Some(keys) = crate::plugin_shortcuts::action_labels(state, plugin_id, action)
    {
        line.push_child(super::sidebar::shortcut_chord(keys, t));
    }
    line = line.children(archived_controls(state, result, t));
    let key = result.key();
    line.on_press_tx(move |state: &mut State, tx| {
        if let Some(current) = command_results(state).iter().find(|item| item.key() == key) {
            run_command(state, current, tx);
        }
    })
}

/// The archive time and アーカイブを解除 at the end of an アーカイブ済み row.
fn archived_controls(state: &State, result: &CommandResult, t: &Theme) -> Vec<El> {
    let lang = state.settings.lang();
    let (id, title, at) = match result {
        CommandResult::ArchivedAgent(entry) => (
            None,
            &entry.title,
            entry.archive.as_ref().map_or(&entry.updated, |a| &a.at),
        ),
        CommandResult::ArchivedWorkspace(ws) => (Some(&ws.id), &ws.title, &ws.at),
        _ => return Vec::new(),
    };
    let mut controls = vec![
        text(crate::sidebar_actions::display_timestamp(at))
            .font(type_scale::sm())
            .color(t.foreground_extra_muted),
    ];
    if archived::can_unarchive(state, result) {
        let pending = &state.history_controls.recovery.restoring;
        let restoring = pending
            .as_ref()
            .is_some_and(|(target, _)| Some(target) == id);
        let label = if restoring {
            tr(lang, "アーカイブを解除中")
        } else {
            tr(lang, "アーカイブを解除")
        };
        let target = result.clone();
        controls.push(
            el().key(format!("{}-unarchive", result.key()))
                .role("button")
                .label(format!("{label} {title}"))
                .disabled(pending.is_some())
                .radius(6.0)
                .px(8.0)
                .py(4.0)
                .border(1.0, t.border)
                .hover_fill(t.surface_hover)
                .child(text(label).font(type_scale::sm()).color(t.foreground))
                .on_press_tx(move |state: &mut State, tx| {
                    archived::unarchive(state, &target);
                    if state.command_center.is_some() {
                        tx.focus(QUERY_KEY, false);
                    }
                }),
        );
    }
    controls
}
