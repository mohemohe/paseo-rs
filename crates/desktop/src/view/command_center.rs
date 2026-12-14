//! 検索: the quick switcher (upstream command center, ⌘K). Typing filters the workspaces, their
//! agents and the new-workspace actions; ↑/↓ move the highlight, Return opens it, Escape closes.

use rune::{Color, El, Icon, ScrollSpec, col, el, icon, row, text};
use rune_kit::{Dialog, Kit, TextInput};

use crate::icons;
use crate::sidebar_actions::{
    CommandResult, close_command_center, command_center_key, command_query_changed,
    command_results, run_command,
};
use crate::state::State;
use crate::theme::{Theme, metrics, type_scale};

pub(super) fn command_center(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let Some(center) = &state.command_center else {
        return;
    };
    let results = command_results(state);
    let active_key = results.get(center.active).map(CommandResult::key);
    let input = TextInput::new(&center.query)
        .placeholder("ワークスペースとアクションを検索...")
        .label("検索")
        .leading_icon(&icons::SEARCH)
        .plain()
        .width(None)
        .active_descendant(active_key.clone())
        .autofocus()
        .on_edit(|state: &mut State| {
            &mut state
                .command_center
                .get_or_insert_with(|| crate::state::CommandCenter {
                    query: rune::TextEdit::new(""),
                    active: 0,
                })
                .query
        })
        .on_change(|state: &mut State, _| command_query_changed(state))
        .on_key(command_center_key)
        .build(kit);
    let mut list = col()
        .key("command-center-results")
        .role("listbox")
        .label("検索結果")
        .w_full()
        .gap(2.0);
    if results.is_empty() {
        list.push_child(
            text("一致なし")
                .key("command-center-empty")
                .font(type_scale::BASE)
                .color(t.foreground_muted)
                .px(12.0)
                .py(10.0),
        );
    }
    let mut last_section = "";
    for (index, result) in results.iter().enumerate() {
        let section = match result {
            CommandResult::Workspace { .. } => "ワークスペース",
            CommandResult::Agent { .. } => "エージェント",
            CommandResult::NewWorkspace | CommandResult::AddProject => "アクション",
        };
        if section != last_section {
            last_section = section;
            list.push_child(
                text(section)
                    .font(type_scale::SM)
                    .color(t.foreground_extra_muted)
                    .px(12.0)
                    .pt(8.0)
                    .pb(4.0),
            );
        }
        list.push_child(result_row(result, index == center.active, t));
    }
    let body = col()
        .key("command-center")
        .w_full()
        .child(
            row()
                .w_full()
                .px(8.0)
                .py(6.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(input),
        )
        .child(
            col()
                .key("command-center-scroll")
                .w_full()
                .max_h(380.0)
                .padding(6.0)
                .scroll(ScrollSpec::default())
                .child(list),
        );
    Dialog::new("command-center-dialog", "検索")
        .open(true)
        .header(false)
        .width(560.0)
        .fit()
        .click_outside(true)
        .child(body)
        .on_close(close_command_center)
        .build(kit, layer);
}

fn result_row(result: &CommandResult, active: bool, t: &Theme) -> El {
    let (glyph, title, subtitle): (&'static Icon, String, Option<String>) = match result {
        CommandResult::Workspace {
            title, subtitle, ..
        } => (&icons::FOLDER, title.clone(), Some(subtitle.clone())),
        CommandResult::Agent {
            title, subtitle, ..
        } => (&icons::BOT, title.clone(), Some(subtitle.clone())),
        CommandResult::NewWorkspace => (&icons::PLUS, "新しいワークスペース".to_owned(), None),
        CommandResult::AddProject => (&icons::FOLDER_PLUS, "プロジェクトを追加".to_owned(), None),
    };
    let mut line = row()
        .key(result.key())
        .role("option")
        .label(title.clone())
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
        .child(
            el().size(16.0, 16.0)
                .center()
                .child(icon(glyph, metrics::ICON_SM).color(t.foreground_muted)),
        )
        .child(
            text(title)
                .font(type_scale::BASE)
                .color(t.foreground)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    if let Some(subtitle) = subtitle.filter(|subtitle| !subtitle.is_empty()) {
        line.push_child(
            text(subtitle)
                .font(type_scale::SM)
                .color(t.foreground_muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    let result = result.clone();
    line.on_press(move |state: &mut State| run_command(state, &result))
}
