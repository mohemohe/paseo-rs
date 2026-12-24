use crate::archive_warnings;
use crate::bridge::{BridgeCommand, ProjectAction, ProjectReply, RemoveProjectError};
use crate::sidebar_project_menu::{blocked_warnings, removal_impact, warning_lines};
use crate::state::host_remote_data::STALE_PROJECT_CONFIG;
use crate::state::{ProjectEditor, ProjectScriptEdit, send_host_command};
use crate::view::action_button;
use base64::prelude::*;
use paseo_protocol::ProjectConfigRevision;
use paseo_protocol::ProjectIconSource;
use rune::TextEdit;
use rune::Tx;
use rune_kit::{TextArea, TextInput};
use serde_json::{Value, json};
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use super::*;
use crate::sidebar_model::project_display_name;
use std::collections::HashMap;

pub(super) fn projects_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let page = page("settings-projects", tr(lang, "プロジェクト"), None, t);
    let project_row = |id: &str, name: &str, root: &str, count: Option<usize>| {
        let display = project_display_name(name, root);
        let open = state.remote_settings.project.id == id;
        let mut actions = row().gap(8.).center_y();
        if let Some(count) = count {
            actions.push_child(value_text(
                format!("settings-project-count-{id}"),
                trf(lang, "ワークスペース {0}件", &[&count.to_string()]),
                t,
            ));
        }
        let label = tr(lang, if open { "閉じる" } else { "編集" });
        let (id, root) = (id.to_owned(), root.to_owned());
        let title = display.clone();
        let hint = root.clone();
        actions.push_child(action_button(
            format!("project-edit-{id}"),
            label,
            label,
            state.settings_online() && state.settings_target_server_id().is_some(),
            t.surface3,
            t.foreground,
            move |s, tx| {
                s.remote_settings.project = ProjectEditor::default();
                if !open {
                    s.remote_settings.project = ProjectEditor {
                        id: id.clone(),
                        root: root.clone(),
                        name: TextEdit::new(&display),
                        original_name: display.clone(),
                        ..Default::default()
                    };
                    read_config(s);
                    if s.managed_host.is_some() && s.settings_supports("projectCustomIcon") {
                        request_icon(s, ProjectAction::GetIcon, tx);
                    }
                }
            },
        ));
        let mut block = col()
            .w_full()
            .child(setting_row(&title, Some(hint), Some(actions), t));
        if open {
            block.push_child(panel(state, &title, t));
        }
        block
    };
    let rows: Vec<_> = if state.managed_host.is_some() {
        match &state.remote_settings.data.projects {
            None => {
                return page.child(value_text(
                    "settings-projects-loading",
                    tr(lang, "読み込み中…"),
                    t,
                ));
            }
            Some(Err(error)) => {
                return page.child(
                    text(trf(lang, "プロジェクトを取得できません: {0}", &[error]))
                        .key("settings-projects-error")
                        .font(type_scale::sm())
                        .color(t.status_danger)
                        .w_full()
                        .wrap(),
                );
            }
            Some(Ok(projects)) => projects
                .iter()
                .map(|p| project_row(&p.id, &p.name, &p.root_path, p.workspace_count))
                .collect(),
        }
    } else {
        // Sidebar groups move pinned workspaces out of their project.
        let mut counts = HashMap::new();
        for workspace in state.visible_workspaces() {
            *counts
                .entry(workspace.project_id.as_str())
                .or_insert(0usize) += 1;
        }
        state
            .projects
            .iter()
            .map(|p| {
                let count = counts.get(p.id.as_str()).copied().unwrap_or_default();
                project_row(&p.id, &p.name, &p.root_path, Some(count))
            })
            .collect()
    };
    if rows.is_empty() {
        return page.child(value_text(
            "settings-projects-empty",
            tr(lang, "プロジェクトがまだありません"),
            t,
        ));
    }
    page.child(card("settings-projects-card", rows, t))
}

const HOOKS: [&str; 2] = ["setup", "teardown"];
const META: [&str; 3] = ["branchName", "commitMessage", "pullRequest"];

impl State {
    pub(crate) fn apply_project_change(
        &mut self,
        server: &str,
        id: &str,
        removed: bool,
        result: Result<(), RemoveProjectError>,
    ) {
        if self.settings_target_server_id() != Some(server) {
            return;
        }
        let warnings = match &result {
            Err(RemoveProjectError::Blocked(blocked)) => {
                warning_lines(self, &blocked_warnings(blocked.clone()))
            }
            _ => String::new(),
        };
        let d = &mut self.remote_settings.project;
        if d.id == id {
            d.pending = false;
            match &result {
                Ok(()) if removed => *d = ProjectEditor::default(),
                Ok(()) => d.original_name = d.name.text.trim().to_owned(),
                Err(RemoveProjectError::Blocked(_)) => d.remove_warnings = warnings,
                Err(RemoveProjectError::Failed(error)) => d.error = Some(error.clone()),
            }
        }
        // The manager's sidebar subscription already receives project changes.
        if result.is_ok() {
            self.fetch_host_remote_data();
        }
    }

    pub(crate) fn apply_project_check(
        &mut self,
        server: &str,
        id: &str,
        result: Result<Vec<(String, Vec<paseo_protocol::WorkspaceArchiveWarning>)>, String>,
    ) {
        let lang = self.settings.lang();
        let current = self.settings_target_server_id() == Some(server);
        let d = &mut self.remote_settings.project;
        if !current || d.id != id || !std::mem::take(&mut d.checking_remove) {
            return;
        }
        d.pending = false;
        match result {
            Ok(workspaces) => {
                d.remove_warnings = archive_warnings::list(
                    lang,
                    workspaces
                        .iter()
                        .map(|(name, warnings)| (name.as_str(), warnings.as_slice())),
                );
                d.confirm_remove = true;
            }
            Err(error) => d.error = Some(error),
        }
    }

    pub(crate) fn apply_project_config(
        &mut self,
        server: &str,
        root: &str,
        result: Result<(Value, Option<ProjectConfigRevision>), String>,
    ) {
        if self.settings_target_server_id() != Some(server) {
            return;
        }
        let d = &mut self.remote_settings.project;
        if d.root != root || !d.config_pending {
            return;
        }
        d.config_pending = false;
        match result {
            Err(error) => d.config_error = Some(error),
            Ok((config, revision)) => {
                d.config_error = None;
                d.hooks = HOOKS.map(|key| TextEdit::new(command_text(&config["worktree"][key])));
                d.metadata = META.map(|key| {
                    TextEdit::new(
                        config["metadataGeneration"][key]["instructions"]
                            .as_str()
                            .unwrap_or_default(),
                    )
                });
                d.scripts = config["scripts"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(name, raw)| ProjectScriptEdit {
                        original_name: Some(name.clone()),
                        name: TextEdit::new(name.as_str()),
                        command: TextEdit::new(command_text(&raw["command"])),
                        port: TextEdit::new(port_text(&raw["port"])),
                        service: raw["type"] == "service",
                        raw: raw.clone(),
                    })
                    .collect();
                d.config = Some(config);
                d.revision = revision;
            }
        }
    }
}

fn read_config(s: &mut State) {
    let Some(server_id) = s.settings_target_server_id().map(str::to_owned) else {
        return;
    };
    let repo_root = s.remote_settings.project.root.clone();
    let sent = send_host_command(
        s,
        BridgeCommand::HostProjectConfigRead {
            server_id,
            repo_root,
        },
    );
    let d = &mut s.remote_settings.project;
    d.config = None;
    d.config_pending = sent;
    d.config_error = (!sent).then(|| "ホストが利用できません".into());
}

/// Asks before removing the project. A host that checks archives answers first.
fn ask_remove(s: &mut State) {
    if !s.settings_supports("workspaceArchiveWarnings") {
        s.remote_settings.project.confirm_remove = true;
        return;
    }
    let Some(server_id) = s.settings_target_server_id().map(str::to_owned) else {
        return;
    };
    let project_id = s.remote_settings.project.id.clone();
    let command = BridgeCommand::HostProjectInspect {
        server_id,
        project_id,
    };
    let sent = send_host_command(s, command);
    let d = &mut s.remote_settings.project;
    d.pending = sent;
    d.checking_remove = sent;
    d.error = (!sent).then(|| "ホストが利用できません".into());
}

fn change_project(s: &mut State, remove: bool) {
    let Some(server_id) = s.settings_target_server_id().map(str::to_owned) else {
        return;
    };
    let d = &s.remote_settings.project;
    let project_id = d.id.clone();
    let command = if remove {
        if !d.confirm_remove || !s.settings_supports("projectRemove") {
            return;
        }
        BridgeCommand::HostProjectRemove {
            server_id,
            project_id,
            force: !d.remove_warnings.is_empty(),
        }
    } else {
        let name = d.name.text.trim();
        if name == d.original_name.trim() {
            return;
        }
        BridgeCommand::HostProjectRename {
            server_id,
            project_id,
            custom_name: (!name.is_empty()).then(|| name.to_owned()),
        }
    };
    let sent = send_host_command(s, command);
    let d = &mut s.remote_settings.project;
    d.pending = sent;
    d.error = (!sent).then(|| "ホストが利用できません".into());
}

// Prune only empty containers on the edited path. Siblings may belong to newer clients.
fn remove_key(value: &mut Value, key: &str) {
    if let Some(map) = value.as_object_mut() {
        map.remove(key);
    }
}
fn prune(value: &mut Value, key: &str) {
    if value[key].as_object().is_some_and(|m| m.is_empty()) {
        remove_key(value, key);
    }
}

// The editor displays one line per array entry, but an entry can itself
// contain newlines. Only convert this lossy projection after an edit.
fn command_text(raw: &Value) -> String {
    match raw {
        Value::String(text) => text.clone(),
        Value::Array(entries) => entries
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn edited_command(raw: &Value, text: &str) -> Option<Value> {
    let lines: Vec<_> = text
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect();
    match lines.as_slice() {
        [] => None,
        _ if raw.is_string() => Some(Value::String(lines.join("\n"))),
        [line] if !raw.is_array() => Some(json!(line)),
        _ => Some(json!(lines)),
    }
}

fn port_text(port: &Value) -> String {
    match port {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

fn edited_port(text: &str) -> Option<Value> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = text.parse::<u64>() {
            return Some(json!(n));
        }
        if let Ok(n) = text.parse::<f64>()
            && n.is_finite()
        {
            return Some(json!(n));
        }
    }
    Some(json!(text))
}

fn edited_config(d: &ProjectEditor, mut config: Value) -> Result<Value, &'static str> {
    for (key, field) in HOOKS.into_iter().zip(&d.hooks) {
        let raw = &config["worktree"][key];
        if field.text == command_text(raw) {
            continue;
        }
        if let Some(command) = edited_command(raw, &field.text) {
            config["worktree"][key] = command;
        } else if let Some(wt) = config.get_mut("worktree") {
            remove_key(wt, key);
        }
    }
    prune(&mut config, "worktree");
    for (key, field) in META.into_iter().zip(&d.metadata) {
        if field.text.trim().is_empty() {
            if let Some(meta) = config.get_mut("metadataGeneration")
                && let Some(item) = meta.get_mut(key)
            {
                remove_key(item, "instructions");
                prune(meta, key);
            }
        } else {
            config["metadataGeneration"][key]["instructions"] = json!(field.text);
        }
    }
    prune(&mut config, "metadataGeneration");
    let mut scripts = serde_json::Map::new();
    for script in &d.scripts {
        let name = script.name.text.as_str();
        let name = if script.original_name.as_deref() == Some(name) {
            name
        } else {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err("名前は必須です");
            }
            trimmed
        };
        if scripts.contains_key(name) {
            return Err("スクリプト名が重複しています");
        }
        let mut raw = script.raw.clone();
        if script.original_name.is_none() || script.command.text != command_text(&raw["command"]) {
            if script.command.text.trim().is_empty() {
                return Err("コマンドは必須です");
            }
            raw["command"] = Value::String(script.command.text.clone());
        }
        if script.port.text != port_text(&raw["port"]) {
            if let Some(port) = edited_port(&script.port.text) {
                raw["port"] = port;
            } else {
                remove_key(&mut raw, "port");
            }
        }
        if script.service {
            raw["type"] = json!("service");
        } else if raw["type"] == "service" {
            remove_key(&mut raw, "type");
        }
        scripts.insert(name.to_owned(), raw);
    }
    if scripts.is_empty() {
        remove_key(&mut config, "scripts");
    } else {
        config["scripts"] = Value::Object(scripts);
    }
    Ok(config)
}

fn save_config(s: &mut State) {
    let Some(server_id) = s.settings_target_server_id().map(str::to_owned) else {
        return;
    };
    let d = &s.remote_settings.project;
    let Some(raw) = d.config.clone() else { return };
    let config = match edited_config(d, raw) {
        Ok(config) => config,
        Err(error) => {
            s.remote_settings.project.config_error = Some(error.into());
            return;
        }
    };
    let sent = send_host_command(
        s,
        BridgeCommand::HostProjectConfigWrite {
            server_id,
            repo_root: d.root.clone(),
            config,
            expected_revision: d.revision.clone(),
        },
    );
    let d = &mut s.remote_settings.project;
    d.config_pending = sent;
    d.config_error = (!sent).then(|| "ホストが利用できません".into());
}

fn field(
    key: impl Into<String>,
    label: &'static str,
    value: &TextEdit,
    access: impl Fn(&mut State) -> &mut TextEdit + 'static,
    multi: bool,
    disabled: bool,
    t: &Theme,
) -> El {
    let kit = crate::theme::kit(t.dark);
    let control = if multi {
        TextArea::new(value)
            .width(None)
            .auto_grow(2, 5)
            .label(label)
            .return_inserts_newline(true)
            .read_only(disabled)
            .on_edit(access)
            .build(&kit)
            .w_full()
    } else {
        TextInput::new(value)
            .width(Some(320.))
            .label(label)
            .text_style(type_scale::base())
            .read_only(disabled)
            .on_edit(access)
            .build(&kit)
    }
    .key(key)
    .disabled(disabled)
    .shrink()
    .min_w(0.);
    col()
        .w_full()
        .gap(4.)
        .child(text(label).font(type_scale::sm()).color(t.foreground_muted))
        .child(control)
}

const ICON_WAIT: Duration = Duration::from_millis(30);

fn request_icon(s: &mut State, action: ProjectAction, tx: &mut Tx) {
    let project_id = s.remote_settings.project.id.clone();
    let Some(server_id) = s.managed_host.clone() else {
        crate::sidebar_project_menu::save(s, project_id, action, tx);
        return;
    };
    let (reply, rx) = ProjectReply::channel();
    if send_host_command(
        s,
        BridgeCommand::HostProjectIcon {
            server_id,
            project_id,
            action,
            reply,
        },
    ) {
        s.remote_settings.project.icon_response = Some(rx);
        tx.wake_after(ICON_WAIT);
    }
}

impl State {
    pub(crate) fn poll_settings_icon(&mut self, tx: &mut Tx) -> bool {
        let d = &mut self.remote_settings.project;
        if let Some(rx) = &d.icon_picker {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {
                    tx.wake_after(ICON_WAIT);
                    return false;
                }
                result => {
                    d.icon_picker = None;
                    match result {
                        Ok(Ok(Some(source))) => {
                            request_icon(self, ProjectAction::SetIcon(source), tx)
                        }
                        Ok(Err(error)) => d.error = Some(error),
                        _ => {}
                    }
                    return true;
                }
            }
        }
        let mut changed = false;
        if let Some(rx) = &d.icon_response {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {
                    tx.wake_after(ICON_WAIT);
                    return false;
                }
                result => {
                    d.icon_response = None;
                    changed = true;
                    match result {
                        Ok(Ok((data, custom))) => {
                            d.custom_icon = custom;
                            d.icon = None;
                            d.decoding_icon = data
                                .and_then(|data| BASE64_STANDARD.decode(data).ok())
                                .map(|bytes| self.compose.image_cache.load_scaled(bytes, 16., 2.));
                        }
                        Ok(Err(error)) => d.error = Some(error),
                        Err(_) => {
                            d.error =
                                Some(tr(self.settings.lang(), "ホストが利用できません").into())
                        }
                    }
                }
            }
        }
        if let Some(image) = &d.decoding_icon {
            if image.is_ready() {
                d.icon = d
                    .decoding_icon
                    .take()
                    .filter(|image| image.error().is_none());
                changed = true;
            } else {
                tx.wake_after(ICON_WAIT);
            }
        }
        changed
    }
}

fn panel(state: &State, title: &str, t: &Theme) -> El {
    let lang = state.settings.lang();
    let d = &state.remote_settings.project;
    let heading = |label: &str| {
        text(label.to_owned())
            .font(type_scale::base())
            .color(t.foreground)
            .w_full()
            .wrap()
    };
    let button = |key: &str, label: &'static str, enabled: bool, press: fn(&mut State)| {
        let label = tr(lang, label);
        action_button(
            key,
            label,
            label,
            enabled,
            t.surface3,
            t.foreground,
            move |s, _| press(s),
        )
    };
    let mut panel = col()
        .w_full()
        .padding(16.)
        .gap(12.)
        .child(field(
            "project-name",
            tr(lang, "名前"),
            &d.name,
            |s| &mut s.remote_settings.project.name,
            false,
            d.pending,
            t,
        ))
        .child(button(
            "project-rename",
            "変更を保存",
            !d.pending && d.name.text.trim() != d.original_name.trim(),
            |s| change_project(s, false),
        ));
    if state.settings_online() && state.settings_supports("projectCustomIcon") {
        let (image, custom) = if state.managed_host.is_some() {
            (d.icon.as_ref(), d.custom_icon)
        } else {
            let project = &state.row_actions.project;
            (
                project.icons.image(&d.id),
                project.headers.icon_state(&d.id).is_some_and(|v| v.1),
            )
        };
        let preview = image
            .map(|i| el().size(16., 16.).radius(4.).pixels(i.pixels()))
            .unwrap_or_else(|| {
                text(crate::sidebar_model::project_initial(title)).color(t.foreground)
            });
        let mut icons = row()
            .center_y()
            .gap(8.)
            .child(preview.key("project-icon-preview"));
        let enabled = d.icon_picker.is_none()
            && d.icon_response.is_none()
            && (state.managed_host.is_some() || !state.row_actions.project.is_saving());
        #[cfg(target_os = "macos")]
        {
            let label = tr(lang, "アイコンを変更…");
            icons.push_child(action_button(
                "project-change-icon",
                label,
                label,
                enabled,
                t.surface3,
                t.foreground,
                |s, tx| {
                    s.remote_settings.project.icon_picker = Some(crate::project_icons::pick());
                    tx.wake_after(ICON_WAIT);
                },
            ));
        }
        if custom {
            let label = tr(lang, "アイコンをリセット");
            icons.push_child(action_button(
                "project-reset-icon",
                label,
                label,
                enabled,
                t.surface3,
                t.foreground,
                |s, tx| {
                    request_icon(s, ProjectAction::SetIcon(ProjectIconSource::Automatic), tx);
                },
            ));
        }
        panel.push_child(icons);
    }
    if let Some(error) = &d.error {
        panel.push_child(heading(tr(lang, error)).color(t.status_danger));
    }
    panel.push_child(heading("paseo.json"));
    let busy = d.config_pending;
    if busy {
        panel.push_child(value_text(
            "project-config-loading",
            tr(
                lang,
                if d.config.is_some() {
                    "保存中..."
                } else {
                    "読み込み中..."
                },
            ),
            t,
        ));
    }
    if let Some(error) = &d.config_error {
        panel.push_child(
            heading(tr(lang, error))
                .key("project-config-error")
                .color(t.status_danger),
        );
        panel.push_child(button("project-reload", "再読み込み", !busy, read_config));
    }
    if d.config.is_some() {
        panel.push_child(heading(tr(lang, "ワークツリーのライフサイクルフック")));
        for (i, label) in ["セットアップ", "テアダウン"].into_iter().enumerate() {
            panel.push_child(field(
                format!("project-{}", HOOKS[i]),
                tr(lang, label),
                &d.hooks[i],
                move |s| &mut s.remote_settings.project.hooks[i],
                true,
                busy,
                t,
            ));
        }
        panel.push_child(heading(tr(lang, "スクリプト")));
        for (i, script) in d.scripts.iter().enumerate() {
            panel.push_child(field(
                format!("script-name-{i}"),
                tr(lang, "名前"),
                &script.name,
                move |s| &mut s.remote_settings.project.scripts[i].name,
                false,
                busy,
                t,
            ));
            panel.push_child(field(
                format!("script-command-{i}"),
                tr(lang, "コマンド"),
                &script.command,
                move |s| &mut s.remote_settings.project.scripts[i].command,
                true,
                busy,
                t,
            ));
            let label = tr(lang, "サービスとして実行");
            let service = script.service;
            if service {
                panel.push_child(field(
                    format!("script-port-{i}"),
                    tr(lang, "ポート"),
                    &script.port,
                    move |s| &mut s.remote_settings.project.scripts[i].port,
                    false,
                    busy,
                    t,
                ));
            }
            let remove = tr(lang, "削除");
            panel.push_child(
                row()
                    .center_y()
                    .gap(8.)
                    .child(text(label).font(type_scale::base()).color(t.foreground))
                    .child(switch(
                        format!("script-service-{i}"),
                        label,
                        service,
                        busy,
                        t,
                        move |s| s.remote_settings.project.scripts[i].service = !service,
                    ))
                    .child(action_button(
                        format!("script-remove-{i}"),
                        remove,
                        remove,
                        !busy,
                        t.surface3,
                        t.status_danger,
                        move |s, _| {
                            s.remote_settings.project.scripts.remove(i);
                        },
                    )),
            );
        }
        panel.push_child(button(
            "script-add",
            "スクリプトを追加",
            !busy,
            |s| {
                s.remote_settings
                    .project
                    .scripts
                    .push(ProjectScriptEdit::default())
            },
        ));
        panel.push_child(heading(tr(lang, "メタデータ生成")));
        for (i, label) in ["ブランチ名の生成", "コミットメッセージ", "プルリクエスト"]
            .into_iter()
            .enumerate()
        {
            panel.push_child(field(
                format!("project-{}", META[i]),
                tr(lang, label),
                &d.metadata[i],
                move |s| &mut s.remote_settings.project.metadata[i],
                true,
                busy,
                t,
            ));
        }
        panel.push_child(button(
            "project-save",
            "保存",
            !busy && d.config_error.as_deref() != Some(STALE_PROJECT_CONFIG),
            save_config,
        ));
    }
    if state.settings_supports("projectRemove") {
        panel.push_child(heading(tr(lang, "危険な操作")).color(t.status_danger));
        if d.confirm_remove {
            panel.push_child(heading(tr(lang, "プロジェクトを削除しますか？")));
            panel.push_child(heading(&if state.settings_supports("workspaceArchiveWarnings") {
                let (rows, agents) = match &state.managed_host {
                    None => {
                        let (rows, agents) = removal_impact(state, &d.id);
                        (Some(rows), agents)
                    }
                    // The list of another host has no agents.
                    Some(_) => {
                        let projects = state.remote_settings.data.projects.as_ref();
                        let rows = projects
                            .and_then(|r| r.as_ref().ok()?.iter().find(|p| p.id == d.id))
                            .and_then(|p| p.workspace_count);
                        (rows, 0)
                    }
                };
                archive_warnings::project_removal(lang, title, rows, agents, &d.remove_warnings)
            } else {
                trf(
                    lang,
                    "「{0}」をサイドバーから削除しますか？\n\nディスク上のファイルは変更されません。",
                    &[title],
                )
            }));
            panel.push_child(
                row()
                    .gap(8.)
                    .child(button("project-confirm", "削除", !d.pending, |s| {
                        change_project(s, true)
                    }))
                    .child(button(
                        "project-cancel",
                        "キャンセル",
                        !d.pending,
                        |s| {
                            let d = &mut s.remote_settings.project;
                            d.confirm_remove = false;
                            d.remove_warnings.clear();
                        },
                    )),
            );
        } else {
            panel.push_child(heading(tr(
                lang,
                "ディスク上のファイルを削除せずに、このプロジェクトを Paseo から削除します",
            )));
            panel.push_child(button(
                "project-remove",
                "プロジェクトを削除",
                !d.pending,
                ask_remove,
            ));
        }
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar_model::ProjectInfo;
    use crate::state::Page;

    #[test]
    fn remote_projects_render_only_the_selected_directory() {
        use crate::state::host_remote_data::RemoteProject;
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Projects;
        state.connected_hosts = crate::state::sample_connected_hosts();
        state.managed_host = state.connected_hosts[0].server_id.0.clone();
        state.projects = vec![ProjectInfo {
            id: "local".into(),
            ..Default::default()
        }];
        let mut rt =
            rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("settings-projects-loading").is_some());
        rt.update(|s, _| {
            s.remote_settings.data.usage = Some(Err("usage unavailable".into()));
            s.remote_settings.data.projects = Some(Ok(vec![RemoteProject {
                id: "remote".into(),
                name: "Remote".into(),
                root_path: "/remote".into(),
                workspace_count: Some(3),
            }]));
        });
        rt.frame(0.);
        assert!(rt.find("settings-project-count-local").is_none());
        assert!(rt.find("settings-project-count-remote").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("ワークスペース 3件"))
        );
        assert_eq!(rt.state.projects[0].id, "local");
        rt.update(|s, _| s.remote_settings.data.projects = Some(Err("offline".into())));
        rt.frame(0.);
        assert!(rt.find("settings-projects-error").is_some());
        rt.update(|s, _| s.remote_settings.data.projects = Some(Ok(vec![])));
        rt.frame(0.);
        assert!(rt.find("settings-projects-empty").is_some());
    }

    #[test]
    fn settings_projects_include_pinned_workspaces_and_empty_projects() {
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Projects;
        state.projects = vec![
            ProjectInfo {
                id: "app".into(),
                name: "アプリ".into(),
                root_path: "/src/app".into(),
                ..Default::default()
            },
            ProjectInfo {
                id: "docs".into(),
                root_path: "/src/docs".into(),
                ..Default::default()
            },
        ];
        state.workspaces.truncate(1);
        state.workspaces[0].project_id = "app".into();
        state.workspaces[0].pinned_at = Some("2026-01-01T00:00:00Z".into());
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for expected in [
            "アプリ",
            "/src/app",
            "ワークスペース 1件",
            "docs",
            "/src/docs",
            "ワークスペース 0件",
        ] {
            assert!(
                rt.elements()
                    .iter()
                    .any(|el| el.text.as_deref() == Some(expected)),
                "{expected}"
            );
        }

        rt.state.projects.clear();
        rt.state.workspaces.clear();
        rt.click("settings-nav-projects");
        assert!(rt.find("settings-projects-empty").is_some());
    }
    fn editor_runtime() -> (
        rune::Runtime<State>,
        std::sync::mpsc::Receiver<BridgeCommand>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut s = State::default();
        s.page = Page::Settings;
        s.settings_section = SettingsSection::Projects;
        s.settings.set_language("en");
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        s.server_info = Some(crate::state::ServerInfoView {
            current_account: None,
            machine_kind: None,
            server_id: "manager".into(),
            hostname: None,
            desktop_managed: false,
            version: None,
            features: Default::default(),
        });
        s.projects = vec![ProjectInfo {
            id: "app".into(),
            name: "App".into(),
            root_path: "/app".into(),
            ..Default::default()
        }];
        let mut rt = rune::Runtime::new(s, crate::view, (1280., 2400.), rune::Env::new(true, 1.));
        rt.frame(0.);
        (rt, rx)
    }

    #[test]
    fn t7_manager_icon_reset_waits_for_pending_write() {
        let (mut rt, rx) = editor_runtime();
        rt.click("project-edit-app");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::HostProjectConfigRead { .. })
        ));
        rt.update(|s, _| {
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("projectCustomIcon".into());
            s.row_actions
                .project
                .headers
                .revisions
                .insert("app".into(), (None, true));
        });
        rt.click("project-reset-icon");
        let first = rx.try_recv().unwrap();
        assert!(matches!(first, BridgeCommand::ProjectAction { .. }));
        rt.frame(0.);
        rt.click("project-reset-icon");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn manager_icons_require_capability_and_reset_requires_custom_icon() {
        let (mut rt, rx) = editor_runtime();
        rt.click("project-edit-app");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::HostProjectConfigRead { .. })
        ));
        rt.frame(0.);
        assert!(rt.find("project-icon-preview").is_none());
        assert!(rt.find("project-change-icon").is_none());
        assert!(rt.find("project-reset-icon").is_none());
        rt.update(|s, _| {
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("projectCustomIcon".into());
        });
        rt.frame(0.);
        assert!(rt.find("project-icon-preview").is_some());
        #[cfg(target_os = "macos")]
        assert!(rt.find("project-change-icon").is_some());
        assert!(rt.find("project-reset-icon").is_none());
        rt.update(|s, _| {
            s.row_actions
                .project
                .headers
                .revisions
                .insert("app".into(), (None, true));
        });
        rt.click("project-reset-icon");
        assert!(matches!(rx.try_recv(), Ok(BridgeCommand::ProjectAction {
            project_id, action: ProjectAction::SetIcon(ProjectIconSource::Automatic), ..
        }) if project_id == "app"));
    }

    #[test]
    fn selected_host_icon_upload_and_reset_preserve_draft() {
        let (mut rt, rx) = editor_runtime();
        rt.update(|s, _| {
            s.connected_hosts = crate::state::sample_connected_hosts();
            s.managed_host = s.connected_hosts[0].server_id.0.clone();
            s.remote_settings.info = Some(crate::state::ServerInfoView {
                current_account: None,
                machine_kind: None,
                server_id: s.managed_host.clone().unwrap(),
                hostname: None,
                desktop_managed: false,
                version: None,
                features: ["projectCustomIcon".into()].into(),
            });
            s.remote_settings.data.projects =
                Some(Ok(vec![crate::state::host_remote_data::RemoteProject {
                    id: "app".into(),
                    name: "Remote".into(),
                    root_path: "/remote".into(),
                    workspace_count: None,
                }]));
        });
        let server = rt.state.managed_host.clone().unwrap();
        rt.click("project-edit-app");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::HostProjectConfigRead { .. })
        ));
        let receive = |expected: ProjectAction| {
            let BridgeCommand::HostProjectIcon {
                server_id,
                project_id,
                action,
                reply,
            } = rx.try_recv().unwrap()
            else {
                panic!("expected routed icon request")
            };
            assert_eq!(server_id, server);
            assert_eq!(project_id, "app");
            assert!(action == expected);
            reply
        };
        receive(ProjectAction::GetIcon).send(Ok((None, false)));
        let source = ProjectIconSource::Upload {
            data: "YWJj".into(),
        };
        rt.update(|s, tx| {
            s.poll_settings_icon(tx);
            s.apply_project_config(&server, "/remote", Ok((json!({}), None)));
            s.remote_settings.project.hooks[0] = TextEdit::new("draft");
            let (send, picker) = std::sync::mpsc::channel();
            send.send(Ok(Some(source.clone()))).unwrap();
            s.remote_settings.project.icon_picker = Some(picker);
            s.poll_settings_icon(tx);
        });
        receive(ProjectAction::SetIcon(source)).send(Ok((None, true)));
        rt.update(|s, tx| {
            s.poll_settings_icon(tx);
        });
        rt.click("project-reset-icon");
        receive(ProjectAction::SetIcon(ProjectIconSource::Automatic)).send(Ok((None, false)));
        rt.update(|s, tx| {
            s.poll_settings_icon(tx);
        });
        rt.frame(0.);
        assert!(rt.find("project-reset-icon").is_none());
        assert_eq!(rt.state.remote_settings.project.hooks[0].text, "draft");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn service_ports_preserve_type_until_edited() {
        for port in [json!(80), json!("0080"), json!("auto")] {
            let (mut rt, _rx) = editor_runtime();
            rt.click("project-edit-app");

            let original =
                json!({"scripts":{"web":{"type":"service","command":"serve","port":port}}});
            rt.state
                .apply_project_config("manager", "/app", Ok((original.clone(), None)));
            let d = &mut rt.state.remote_settings.project;
            assert_eq!(
                edited_config(d, original.clone()).unwrap()["scripts"],
                original["scripts"]
            );
            for (text, expected) in [
                (" 003000 ", json!(3000)),
                (" auto ", json!("auto")),
                (" ", Value::Null),
            ] {
                d.scripts[0].port = TextEdit::new(text);
                let saved = edited_config(d, original.clone()).unwrap();
                assert_eq!(
                    saved["scripts"]["web"].get("port"),
                    (!expected.is_null()).then_some(&expected)
                );
            }
        }
    }

    #[test]
    fn project_commands_preserve_shell_boundaries_until_edited() {
        let (mut rt, _rx) = editor_runtime();
        rt.click("project-edit-app");
        let original = json!({
            "worktree":{"setup":"cd sub\n\nmake","teardown":["cd sub\nmake clean","", "done"]},
            "scripts":{" run ":{"command":["export X=1\nrun", "", "check"],"port":80}}
        });
        rt.state
            .apply_project_config("manager", "/app", Ok((original.clone(), None)));
        let d = &mut rt.state.remote_settings.project;
        assert_eq!(d.hooks[0].text, "cd sub\n\nmake");
        assert_eq!(d.hooks[1].text, "cd sub\nmake clean\n\ndone");
        assert_eq!(d.scripts[0].command.text, "export X=1\nrun\n\ncheck");
        d.metadata[0] = TextEdit::new("prefix");
        let saved = edited_config(d, original.clone()).unwrap();
        assert_eq!(saved["worktree"], original["worktree"]);
        assert_eq!(saved["scripts"], original["scripts"]);

        d.hooks[0] = TextEdit::new("cd src\n \n make");
        d.hooks[1] = TextEdit::new("clean");
        d.scripts[0].command = TextEdit::new("start\n\nstop");
        let saved = edited_config(d, original).unwrap();
        assert_eq!(
            saved["worktree"],
            json!({"setup":"cd src\n make","teardown":["clean"]})
        );
        assert_eq!(
            saved["scripts"][" run "],
            json!({"command":"start\n\nstop","port":80})
        );
        assert_eq!(edited_command(&json!("old"), "a\nb"), Some(json!("a\nb")));
        assert_eq!(
            edited_command(&Value::Null, "a\nb"),
            Some(json!(["a", "b"]))
        );
    }

    #[test]
    fn project_config_round_trip_and_stale_reload() {
        let (mut rt, rx) = editor_runtime();
        rt.click("project-edit-app");
        let read = BridgeCommand::HostProjectConfigRead {
            server_id: "manager".into(),
            repo_root: "/app".into(),
        };
        assert_eq!(rx.try_recv().unwrap(), read);
        assert!(rt.find("project-config-loading").is_some());
        let rev = ProjectConfigRevision {
            mtime_ms: 1.into(),
            size: 42.into(),
        };
        rt.update(|s, _| {
            s.apply_project_config("other", "/app", Err("wrong host".into()));
            assert!(s.remote_settings.project.config_pending);
            s.apply_project_config(
                "manager",
                "/app",
                Ok((
                    json!({
                        "future":42,"worktree":{"setup":["one","two"],"other":true},
                        "metadataGeneration":{"branchName":{"instructions":"prefix","extra":1}},
                        "scripts":{"web":{"command":"serve","port":80,"future":true}}
                    }),
                    Some(rev.clone()),
                )),
            );
            let d = &mut s.remote_settings.project;
            assert_eq!(d.hooks[0].text, "one\ntwo");
            assert_eq!(d.metadata[0].text, "prefix");
            assert_eq!(d.scripts[0].command.text, "serve");
            d.hooks[0] = TextEdit::default();
            d.hooks[1] = TextEdit::new("a\n\nb");
            d.metadata[0] = TextEdit::default();
            d.metadata[1] = TextEdit::new("subject");
            d.scripts[0].name = TextEdit::new(" api ");
        });
        rt.frame(0.);
        rt.click("script-service-0");
        rt.click("project-save");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectConfigWrite {
                server_id: "manager".into(),
                repo_root: "/app".into(),
                expected_revision: Some(rev),
                config: json!({
                    "future":42,"worktree":{"teardown":["a","b"],"other":true},
                    "metadataGeneration":{"branchName":{"extra":1},"commitMessage":{"instructions":"subject"}},
                    "scripts":{"api":{"command":"serve","type":"service","port":80,"future":true}}
                })
            }
        );
        rt.update(|s, _| {
            s.apply_project_config("manager", "/app", Err(STALE_PROJECT_CONFIG.into()))
        });
        rt.frame(0.);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Config changed on disk"))
        );
        rt.click("project-save");
        assert!(rx.try_recv().is_err());
        rt.click("project-reload");
        assert_eq!(rx.try_recv().unwrap(), read);
    }

    #[test]
    fn missing_config_uses_null_revision_then_tracks_saved_revision() {
        let (mut rt, rx) = editor_runtime();
        rt.click("project-edit-app");
        rx.try_recv().unwrap();
        rt.update(|s, _| s.apply_project_config("manager", "/app", Ok((json!({}), None))));
        rt.click("script-add");
        rt.update(|s, _| {
            let script = &mut s.remote_settings.project.scripts[0];
            script.name = TextEdit::new("lint");
            script.command = TextEdit::new("cd src\nmake lint");
        });
        rt.click("project-save");
        let saved = json!({"scripts":{"lint":{"command":"cd src\nmake lint"}}});
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectConfigWrite {
                server_id: "manager".into(),
                repo_root: "/app".into(),
                config: saved.clone(),
                expected_revision: None,
            }
        );
        let revision = ProjectConfigRevision {
            mtime_ms: 2.into(),
            size: 42.into(),
        };
        rt.update(|s, _| {
            s.apply_project_config("manager", "/app", Ok((saved, Some(revision.clone()))))
        });
        rt.click("script-remove-0");
        rt.click("project-save");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectConfigWrite {
                server_id: "manager".into(),
                repo_root: "/app".into(),
                config: json!({}),
                expected_revision: Some(revision),
            }
        );
    }

    #[test]
    fn rename_only_changes_and_remove_only_after_confirmation() {
        let (mut rt, rx) = editor_runtime();
        rt.click("project-edit-app");
        rx.try_recv().unwrap();
        assert!(rt.find("project-remove").is_none());
        rt.update(|s, _| {
            change_project(s, false);
            s.remote_settings.project.name = TextEdit::new("  ");
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("projectRemove".into());
        });
        assert!(rx.try_recv().is_err());
        rt.click("project-rename");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectRename {
                server_id: "manager".into(),
                project_id: "app".into(),
                custom_name: None
            }
        );
        rt.update(|s, _| s.apply_project_change("manager", "app", false, Ok(())));
        rt.click("project-remove");
        assert!(rx.try_recv().is_err());
        rt.click("project-cancel");
        assert!(rx.try_recv().is_err());
        rt.click("project-remove");
        rt.click("project-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectRemove {
                server_id: "manager".into(),
                project_id: "app".into(),
                force: false,
            }
        );
        // The host refused it, so confirming again forces it.
        rt.update(|s, _| {
            let warnings = vec![paseo_protocol::WorkspaceArchiveWarning {
                message: "Paid server".into(),
                ..Default::default()
            }];
            let blocked = vec![paseo_protocol::ProjectRemoveBlockedWorkspace {
                workspace_id: "w".into(),
                warnings,
            }];
            let result = Err(RemoveProjectError::Blocked(blocked));
            s.apply_project_change("manager", "app", true, result);
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("workspaceArchiveWarnings".into());
        });
        rt.frame(0.);
        assert!(rt.elements().iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|t| t.contains("w: Paid server"))
        }));
        rt.click("project-confirm");
        assert!(matches!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectRemove { force: true, .. }
        ));
        rt.update(|s, _| s.apply_project_change("manager", "app", true, Ok(())));
        rt.frame(0.);
        assert!(rt.find("project-name").is_none());

        // A host that checks archives is asked before the question.
        rt.click("project-edit-app");
        rx.try_recv().unwrap();
        rt.click("project-remove");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectInspect {
                server_id: "manager".into(),
                project_id: "app".into(),
            }
        );
        rt.frame(0.);
        assert!(rt.find("project-confirm").is_none());
        let warnings = vec![paseo_protocol::WorkspaceArchiveWarning {
            message: "Agent runs".into(),
            ..Default::default()
        }];
        rt.update(|s, _| {
            s.apply_project_check("manager", "app", Ok(vec![("main".into(), warnings)]))
        });
        rt.frame(0.);
        assert!(rt.elements().iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|t| t.contains("main: Agent runs"))
        }));
        rt.click("project-confirm");
        assert!(matches!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectRemove { force: true, .. }
        ));
    }

    #[test]
    fn remote_edit_targets_selected_host_and_refreshes_snapshot() {
        let (mut rt, rx) = editor_runtime();
        rt.update(|s, _| {
            s.connected_hosts = crate::state::sample_connected_hosts();
            s.managed_host = s.connected_hosts[0].server_id.0.clone();
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("projectRemove".into());
            s.remote_settings.data.projects =
                Some(Ok(vec![crate::state::host_remote_data::RemoteProject {
                    id: "remote".into(),
                    name: "Remote".into(),
                    root_path: "/remote".into(),
                    workspace_count: None,
                }]));
        });
        rt.click("project-edit-remote");
        let server_id = rt.state.managed_host.clone().unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectConfigRead {
                server_id: server_id.clone(),
                repo_root: "/remote".into()
            }
        );
        assert!(rt.find("project-remove").is_none());
        rt.update(|s, _| s.remote_settings.project.name = TextEdit::new("New"));
        rt.click("project-rename");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::HostProjectRename {
                server_id: server_id.clone(),
                project_id: "remote".into(),
                custom_name: Some("New".into())
            }
        );
        rt.update(|s, _| s.apply_project_change(&server_id, "remote", false, Ok(())));
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::FetchHostRemoteData { server_id }
        );
        rt.update(|s, _| s.select_settings_host(None));
        assert!(rt.state.remote_settings.project.id.is_empty());
    }
}
