use crate::i18n::{Lang, tr, trf};
use crate::{
    bridge::SetupCommand,
    icons,
    state::State,
    theme::{Theme, type_scale},
};
use paseo_protocol::{SetupCommandStatus as Command, WorkspaceSetupStatus as Status};
use rune::{El, ScrollSpec, col, icon, row, spacer, text};

use super::ScrollBarExt;

fn log(key: String, body: &str, t: &Theme) -> El {
    let lines = body
        .lines()
        .map(|line| line.rsplit('\r').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    col()
        .key(key)
        .w_full()
        .max_h(320.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .padding(12.0)
        .fill(t.surface2)
        .child(
            text(lines)
                .font(type_scale::code())
                .color(t.foreground)
                .w_full()
                .wrap()
                .selectable(true),
        )
        .with_scroll_bar(t)
}

pub(super) fn panel(state: &State, t: &Theme) -> El {
    panel_body(state, t).with_scroll_bar(t)
}

fn panel_body(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    // The shared entries for these labels describe actions or inline text.
    let (completed, failed, running) = match lang {
        Lang::Ja => ("完了", "失敗", "実行中"),
        Lang::En => ("Completed", "Failed", "Running"),
    };
    let id = &state.selected_workspace;
    let snapshot = state.setup.snapshots.get(id);
    let status = snapshot.map(|s| &s.status);
    let blocked = snapshot
        .filter(|s| s.status == Status::Blocked)
        .and_then(|s| s.blocked_source.as_ref());
    let pending = state.setup.pending_runs.contains(id);
    let (label, ink) = match status {
        Some(Status::Completed) => (completed, t.status_success),
        Some(Status::Failed) => (failed, t.status_danger),
        Some(Status::Blocked) if blocked.is_some() => (
            tr(lang, "セットアップはブロックされました"),
            t.status_warning,
        ),
        Some(Status::Blocked) => (tr(lang, "ブロック中"), t.status_warning),
        Some(Status::Running) => (running, t.accent),
        None => (tr(lang, "待機中"), t.foreground_muted),
    };
    let mut header = row()
        .w_full()
        .center_y()
        .gap(12.0)
        .child(
            text(tr(lang, "セットアップ"))
                .font(type_scale::lg())
                .color(t.foreground),
        )
        .child(text(label).font(type_scale::base_medium()).color(ink))
        .child(spacer());
    let run_button = || {
        let title = if pending {
            tr(lang, "セットアップを開始中…")
        } else if snapshot.is_some() && blocked.is_none() {
            tr(lang, "セットアップを再実行")
        } else {
            tr(lang, "セットアップを実行")
        };
        super::action_button(
            "setup-run",
            title,
            title,
            !pending && !matches!(status, Some(Status::Running)),
            t.surface3,
            t.foreground,
            |s, _| s.setup_action(SetupCommand::Run(s.selected_workspace.clone())),
        )
    };
    let can_run = state.host_supports("workspaceSetupRun");
    if can_run && blocked.is_none() {
        header.push_child(run_button());
    }
    let mut panel = col()
        .key("workspace-setup-panel")
        .grow(1.0)
        .w_full()
        .scroll(ScrollSpec::default())
        .padding(24.0)
        .gap(14.0)
        .child(header);
    if let Some(source) = blocked {
        let mut notice = col()
            .key("workspace-setup-blocked")
            .w_full()
            .padding(12.0)
            .gap(10.0)
            .border(1.0, t.status_warning)
            .radius(8.0)
            .fill(t.surface2)
            .child(text(tr(lang, "セットアップは実行されませんでした")).font(type_scale::base_medium()).color(t.status_warning).w_full().wrap())
            .child(text(trf(lang, "このPRは別のリポジトリ {0} からのものです。セットアップとスクリプトは未確認のコードを実行する可能性があります。", &[&source.head_repository])).color(t.foreground).w_full().wrap());
        if can_run {
            notice.push_child(run_button());
        }
        panel.push_child(notice);
    }
    if let Some(error) = state.setup.run_errors.get(id) {
        panel.push_child(
            text(tr(lang, error).to_owned())
                .key("setup-run-error")
                .color(t.destructive)
                .w_full()
                .wrap()
                .selectable(true),
        );
    }
    if blocked.is_some() {
        return panel;
    }
    let Some(snapshot) = snapshot else {
        return panel
            .child(text(tr(lang, "セットアップの記録はありません")).color(t.foreground_muted));
    };
    let commands = &snapshot.detail.commands;
    let auto = commands
        .iter()
        .find(|c| c.status == Command::Running)
        .or_else(|| commands.last())
        .map(|c| c.index);
    for c in commands {
        let key = (id.clone(), c.index);
        let expanded = state
            .setup
            .expanded
            .get(&key)
            .copied()
            .unwrap_or(auto == Some(c.index));
        let (status, ink) = match c.status {
            Command::Running => (running, t.accent),
            Command::Completed => (completed, t.status_success),
            Command::Failed => (failed, t.status_danger),
        };
        let mut line = row()
            .key(format!("setup-command-{}", c.index))
            .role("button")
            .label(c.command.clone())
            .expanded(expanded)
            .focusable(true)
            .w_full()
            .center_y()
            .padding(12.0)
            .gap(10.0)
            .hover_fill(t.surface2)
            .on_press(move |s: &mut State| {
                s.setup.expanded.insert(key.clone(), !expanded);
            })
            .child(
                icon(
                    if expanded {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::CHEVRON_RIGHT
                    },
                    14.0,
                )
                .color(t.foreground_muted),
            )
            .child(
                text(c.command.clone())
                    .font(type_scale::code())
                    .color(t.foreground)
                    .shrink()
                    .wrap(),
            )
            .child(spacer())
            .child(text(status).font(type_scale::sm_medium()).color(ink));
        if let Some(code) = c.exit_code.as_option() {
            line.push_child(
                text(trf(lang, "終了コード: {0}", &[&code.to_string()]))
                    .font(type_scale::code())
                    .color(t.foreground_muted),
            );
        }
        if let Some(ms) = c.duration_ms {
            let duration = if ms < 1000.0 {
                format!("{ms:.0} ms")
            } else {
                format!("{:.2} s", ms / 1000.0)
            };
            line.push_child(
                text(duration)
                    .font(type_scale::sm())
                    .color(t.foreground_muted),
            );
        }
        let mut card = col()
            .w_full()
            .border(1.0, t.border)
            .radius(8.0)
            .clip_rounded(8.0)
            .child(line);
        if expanded && !c.log.is_empty() {
            card.push_child(log(format!("setup-log-{}-{}", id, c.index), &c.log, t));
        }
        panel.push_child(card);
    }
    if commands.is_empty() {
        if !snapshot.detail.log.is_empty() {
            panel.push_child(log(format!("setup-log-{id}"), &snapshot.detail.log, t));
        } else if snapshot.status == Status::Completed {
            panel.push_child(
                text(tr(lang, "セットアップコマンドはありません")).color(t.foreground_muted),
            );
        }
    }
    if let Some(error) = snapshot.error.as_option() {
        panel.push_child(
            text(error.clone())
                .color(t.destructive)
                .w_full()
                .wrap()
                .selectable(true),
        );
    }
    panel
}
