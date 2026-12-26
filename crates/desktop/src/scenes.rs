//! Deterministic scenes exposed to Rune's headless tooling.
//!
//! Scene functions mutate only the mock UI model. They never start services, wait on
//! clocks, spawn child processes, or construct daemon/plugin runtime objects.

use std::collections::BTreeMap;

use paseo_plugin_ui::{
    ComposerPillBehavior, ComposerPillContribution, ComposerSurface, HostComponentKind,
    NeutralNode, NeutralUiTree,
};
use paseo_protocol::{AgentMetric, AgentMetricTone};
use serde_json::{Value, json};

use crate::composer::{self, AttachmentKind, ComposerAttachment, UploadStatus, UploadedFile};
use crate::schedules::{ScheduleKey, ScheduleList};
use crate::state::{
    AgentStatus, ComposerDraftKey, ConnectionStatus, MOCK_COUNTER_PANEL_ID, MOCK_COUNTER_PLUGIN_ID,
    MockOutgoingAction, PluginCounterState, PluginEvent, PluginInstallation, PluginLogEntry,
    PluginLogStream, PluginRuntimeSnapshot, PluginStatus, PluginWorkspacePanelSnapshot,
    SettingsSection, ShellMenu, State, TimelineEntry, TimelineKind, VisibleError,
    open_plugin_panel_tab, open_settings, sample_permission, select_settings_section,
};

pub(crate) type SceneMutator = fn(&mut State);
pub(crate) type SceneEntry = (&'static str, SceneMutator);
pub(crate) type SceneTable = &'static [SceneEntry];

pub(crate) fn default_scene(state: &mut State) {
    crate::locale_time::set_fixed_locale_for_tests();
    *state = State::default();
}

fn provider_toast_scene(state: &mut State) {
    default_scene(state);
    let agent = state.selected_agent.clone();
    crate::composer::finish_config_change(
        state,
        &agent,
        1,
        None,
        Some(crate::composer::ProviderNotice {
            level: crate::timeline::NoticeLevel::Warning,
            message: "Thinking level applies next turn".to_owned(),
        }),
    );
}

pub(crate) fn split_panes_scene(state: &mut State) {
    use crate::state::PaneDirection;
    default_scene(state);
    state.split_pane(PaneDirection::Right);
    open_plugin_panel_tab(state, MOCK_COUNTER_PLUGIN_ID, MOCK_COUNTER_PANEL_ID);
    state.focus_adjacent_pane(PaneDirection::Left);
}

pub(crate) fn session_streaming_scene(state: &mut State) {
    default_scene(state);
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    state.append_selected_entry(
        TimelineKind::User,
        "You",
        "README にもフィルタの書き方を追記してください。".to_owned(),
        false,
    );
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Streaming);
    state.append_streaming_mock_reply(State::MOCK_README_REPLY);
    // Fast mode and Ultracode on, so the toggles show their highlight colours.
    if let Some(agent) = state.agent_mut(&workspace_id, &agent_id) {
        agent.config = composer::mock_agent_config("high", true, true);
    }
}

/// The composer with a typed prompt, a pasted image and an uploaded file.
pub(crate) fn composer_attachments_scene(state: &mut State) {
    default_scene(state);
    let key = ComposerDraftKey::new(&state.selected_workspace, &state.selected_agent);
    state
        .selected_composer_mut()
        .replace_text("このスクリーンショットとログを見て、原因を調べてください。".to_owned());
    // A deterministic 48x48 thumbnail: small images finish decoding inline.
    let (width, height) = (48u32, 48u32);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let r = u8::try_from(40 + x * 3).unwrap_or(u8::MAX);
            let g = u8::try_from(90 + y * 2).unwrap_or(u8::MAX);
            rgba.extend_from_slice(&[r, g, 160, 255]);
        }
    }
    let pixels = rune::Pixels::new();
    state
        .compose
        .image_cache
        .rgba_into(&pixels, width, height, rgba);
    composer::add_image_with_pixels(
        state,
        &key,
        "screenshot.png",
        std::sync::Arc::from(&[0u8; 2_048][..]),
        pixels,
    );
    let attachments = state.compose.attachments.entry(key).or_default();
    attachments.push(ComposerAttachment {
        id: 900,
        name: "daemon.log".to_owned(),
        size: 18_432,
        mime_type: "text/plain".to_owned(),
        kind: AttachmentKind::File {
            path: "/workspaces/awayuki-desktop/daemon.log".into(),
            status: UploadStatus::Uploaded(UploadedFile {
                id: "upload_mock_900".to_owned(),
                file_name: "daemon.log".to_owned(),
                mime_type: "text/plain".to_owned(),
                size: 18_432,
                path: "/mock/uploads/upload_mock_900/daemon.log".to_owned(),
            }),
        },
    });
}

/// Workspace entries open above the input.
pub(crate) fn composer_autocomplete_scene(state: &mut State) {
    *state = State::default();
    crate::completion::mock_files(state);
}

/// A dispatching message, an editable attachment and a message from another agent.
fn composer_queue_scene(state: &mut State) {
    use paseo_protocol::{AgentAttachment, QueuedItem, QueuedMessageSender, QueuedMessageState};

    session_streaming_scene(state);
    let user = |seq, text: &str| QueuedItem {
        id: format!("queued-{seq}"),
        seq,
        enqueued_at: "2026-06-01T12:30:00Z".into(),
        text: text.into(),
        attachments: None,
        sender: QueuedMessageSender::User,
        held: false,
        state: QueuedMessageState::Queued,
        provider_switch: None,
    };
    state.mock_queue(
        state.selected_agent.clone(),
        vec![
            QueuedItem {
                state: QueuedMessageState::Dispatching,
                ..user(1, "フィルタの使用例も追加してください。")
            },
            QueuedItem {
                attachments: Some(vec![AgentAttachment::UploadedFile {
                    id: "examples".into(),
                    file_name: "examples.md".into(),
                    mime_type: "text/markdown".into(),
                    size: 128,
                    path: "/mock/examples.md".into(),
                    role: None,
                }]),
                ..user(2, "添付のサンプルと説明が一致するか確認してください。")
            },
            QueuedItem {
                sender: QueuedMessageSender::AgentMessage {
                    agent_id: "reviewer".into(),
                    server_id: None,
                    title: Some("レビュー担当".into()),
                },
                ..user(3, "複数の条件を指定する場合のテストを追加しました。")
            },
        ],
    );
}

/// More tracks than fit in the conversation column, including the right edge fade.
fn composer_tracks_scene(state: &mut State) {
    *state = State::default();
    state.apply_track(crate::bridge::TrackEvent::Features {
        detach: true,
        provider: true,
        background: true,
        projected: true,
        nesting: true,
        stop: true,
    });
    let parent = state.selected_agent.clone();
    if let Some(agent) = state.agent_by_id_mut(&parent) {
        agent.background_count = 2;
    }
    if let Some(child) = state.agent_by_id_mut("agent-review") {
        child.parent_agent_id = Some(parent);
    }
    let checks = [
        "Desktop snapshots",
        "Protocol compatibility",
        "Integration tests",
        "Workspace checks",
        "Documentation preview",
        "Release notes",
    ];
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "checks".to_owned(),
        composer_pills: checks
            .into_iter()
            .enumerate()
            .map(|(i, title)| ComposerPillContribution {
                key: format!("check-{i}"),
                id: format!("check-{i}"),
                workspace_id: state.selected_workspace.clone(),
                agent_id: state.selected_agent.clone(),
                title: title.to_owned(),
                icon: None,
                label: None,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }];
}

/// A pill of each kind, with a plugin's popover open over the one that shows a countdown.
fn composer_plugin_popover_scene(state: &mut State) {
    composer_tracks_scene(state);
    let agent = state.selected_agent.clone();
    let workspace = state.selected_workspace.clone();
    state.set_agent_status(&workspace, &agent, AgentStatus::Streaming);
    state.set_agent_status(&workspace, "agent-review", AgentStatus::Error);
    if let Some(agent) = state.agent_by_id_mut(&agent) {
        agent.background_count = 1;
        agent.timeline.push(TimelineEntry {
            id: "tasks".into(),
            kind: TimelineKind::Todo,
            title: "2件のタスクを作成".into(),
            todos: serde_json::from_value(json!([
                {"text":"検索条件を確認する","completed":true},
                {"text":"テストを実行する","completed":false}
            ]))
            .expect("scene tasks"),
            ..Default::default()
        });
    }
    // The trees a countdown plugin drew, from its component icon and popover content.
    let trees: serde_json::Value =
        serde_json::from_str(include_str!("scenes/countdown_pill.json")).expect("scene trees");
    let tree = |name: &str, instance_id| {
        std::sync::Arc::new(NeutralUiTree {
            panel_id: name.to_owned(),
            instance_id,
            revision: 1,
            root: serde_json::from_value(trees[name].clone()).expect("scene tree"),
            shortcuts: Default::default(),
        })
    };
    let pill = |id: &str, title: &str, label: &str| ComposerPillContribution {
        key: id.to_owned(),
        id: id.to_owned(),
        workspace_id: workspace.clone(),
        agent_id: agent.clone(),
        title: title.to_owned(),
        label: Some(label.to_owned()),
        ..Default::default()
    };
    let popover = ComposerSurface::PillPopover {
        key: "countdown".to_owned(),
        path: Vec::new(),
    };
    let plugin = &mut state.plugin_runtime_snapshots[0];
    plugin.composer_pills = vec![
        ComposerPillContribution {
            icon: Some(paseo_plugin_ui::PluginIcon::Named("Gauge".to_owned())),
            ..pill("tps", "TTFT 1.00s", "42.3 TPS")
        },
        ComposerPillContribution {
            component_icon: true,
            behavior: ComposerPillBehavior::Popover,
            ..pill("countdown", "Claude Code prompt cache countdown", "45:00")
        },
    ];
    plugin.composer.surfaces = [
        (
            ComposerSurface::Icon {
                key: "countdown".to_owned(),
            },
            Ok(tree("icon", 1)),
        ),
        (popover.clone(), Ok(tree("popover", 2))),
    ]
    .into();
    state.show_plugin_pill("checks", popover, None);
}

/// Plugin buttons in the header: with a label, with an icon only, one that opens a menu, and the
/// rest in a menu of their own.
fn header_plugin_buttons_scene(state: &mut State) {
    let button = |id: &str, title: &str, icon: &str| ComposerPillContribution {
        key: id.to_owned(),
        id: id.to_owned(),
        workspace_id: state.selected_workspace.clone(),
        title: title.to_owned(),
        icon: Some(paseo_plugin_ui::PluginIcon::Named(icon.to_owned())),
        ..Default::default()
    };
    let menu = ComposerPillBehavior::Menu { items: Vec::new() };
    let buttons = vec![
        ComposerPillContribution {
            label: Some("Deploy".to_owned()),
            behavior: menu.clone(),
            ..button("deploy", "Deploy the workspace", "Rocket")
        },
        button("gauge", "Performance", "Gauge"),
        ComposerPillContribution {
            disabled: true,
            label: Some("Preview".to_owned()),
            ..button("preview", "Open the preview", "Eye")
        },
        ComposerPillContribution {
            behavior: menu,
            ..button("reports", "Reports", "FileText")
        },
        button("share", "Share the workspace", "Share2"),
    ];
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "ops".to_owned(),
        composer_pills: buttons,
        ..Default::default()
    }];
    state.open_menu = Some(ShellMenu::PluginHeader);
}

/// The pointer resting on a plugin's pill, whose title shows over it.
fn composer_plugin_tooltip_scene(state: &mut State) {
    composer_plugin_popover_scene(state);
    state.close_plugin_pill();
    state.hint_plugin_pill("composer-plugin-pill-checks-tps", true);
}

/// The subagent list open over its pill, from inside a subagent of another agent.
fn composer_subagents_scene(state: &mut State) {
    composer_plugin_popover_scene(state);
    state.close_plugin_pill();
    let provider = |id: &str, title: &str, status: &str| {
        serde_json::from_value(json!({
            "id": id, "parentAgentId": state.selected_agent, "provider": "claude",
            "title": "Explore", "description": title, "status": status, "toolCallId": null,
            "createdAt": "2026-12-12T12:00:00Z", "updatedAt": "2026-12-12T12:00:00Z"
        }))
        .expect("scene subagent")
    };
    let rows = [
        provider("research", "変更箇所を調査する", "running"),
        provider("done", "既存のテストを確認する", "completed"),
    ];
    for row in rows {
        state.apply_track(crate::bridge::TrackEvent::Upsert(row));
    }
    state.open_menu = Some(ShellMenu::Subagents);
}

fn composer_cancelling_scene(state: &mut State) {
    session_streaming_scene(state);
    state
        .compose
        .cancelling
        .insert(state.selected_agent.clone());
}

/// The composer's model selector open above it.
pub(crate) fn model_menu_scene(state: &mut State) {
    default_scene(state);
    state.open_menu = Some(ShellMenu::ComposerModel);
}

/// The permission mode selector with an empty search field.
fn mode_menu_scene(state: &mut State) {
    *state = State::default();
    state.open_menu = Some(ShellMenu::ComposerMode);
}

pub(crate) fn pending_permission_scene(state: &mut State) {
    default_scene(state);
    let request = sample_permission(state);
    let workspace_id = request.workspace_id.clone();
    let agent_id = request.agent_id.clone();
    state.append_permission_tool_entry(&request);
    state.pending_permission = Some(request);
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::WaitingForPermission);
}

pub(crate) fn plugin_counter_scene(state: &mut State) {
    default_scene(state);
    state.counter = PluginCounterState {
        value: 7,
        handled_by: Some("mock UI state (no daemon RPC)".to_owned()),
    };
    let plugin_id = state.selected_plugin.clone();
    state
        .outgoing_actions
        .push(MockOutgoingAction::PluginCounterIncrementRequested {
            plugin_id,
            input_value: 6,
        });
    state.plugin_events.push(PluginEvent::CounterIncremented {
        value: 7,
        handled_by: "mock UI state (no daemon RPC)".to_owned(),
    });
    open_plugin_panel_tab(state, MOCK_COUNTER_PLUGIN_ID, MOCK_COUNTER_PANEL_ID);
}

/// The Settings page as the sidebar gear opens it, on 一般.
pub(crate) fn settings_scene(state: &mut State) {
    default_scene(state);
    open_settings(state);
}

fn connected_hosts_scene(state: &mut State) {
    settings_scene(state);
    crate::state::apply_server_info(
        state,
        crate::state::ServerInfoView {
            current_account: None,
            machine_kind: None,
            server_id: "demo".into(),
            hostname: Some("MacBook Pro".into()),
            desktop_managed: true,
            version: Some("0.20.3".into()),
            features: ["connectedHosts".into()].into(),
        },
        crate::state::ServerInfoRole::Manager,
    );
    state.connected_hosts = crate::state::sample_connected_hosts();
    select_settings_section(state, SettingsSection::Daemon);
}

/// A dark and a light plugin theme.
pub(crate) fn sample_themes() -> [paseo_plugin_ui::PluginThemeContribution; 2] {
    let theme = |name: &str, appearance: &str, colors: [&str; 8]| {
        let names = [
            "background",
            "foreground",
            "raised",
            "control",
            "border",
            "accent",
            "mutedForeground",
            "ring",
        ];
        let colors: BTreeMap<_, _> = names.into_iter().zip(colors).collect();
        let theme = json!({
            "id": name.to_lowercase(),
            "name": name,
            "appearance": appearance,
            "colors": colors,
        });
        serde_json::from_value(theme).expect("a whole theme")
    };
    [
        theme(
            "Mocha",
            "dark",
            [
                "#1e1e2e", "#cdd6f4", "#313244", "#45475a", "#45475a", "#cba6f7", "#a6adc8",
                "#6c7086",
            ],
        ),
        theme(
            "Latte",
            "light",
            [
                "#eff1f5", "#4c4f69", "#e6e9ef", "#dce0e8", "#ccd0da", "#8839ef", "#6c6f85",
                "#9ca0b0",
            ],
        ),
    ]
}

pub(crate) fn plugin_theme_scene(state: &mut State) {
    connected_hosts_scene(state);
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "catppuccin".into(),
        themes: Some(sample_themes().into()),
        ..Default::default()
    }];
    crate::plugin_themes::select(state, "catppuccin/theme/mocha");
    select_settings_section(state, SettingsSection::Appearance);
}

fn remote_settings_scene(state: &mut State, section: SettingsSection) {
    connected_hosts_scene(state);
    state.managed_host = state.connected_hosts[0].server_id.0.clone();
    select_settings_section(state, section);
    state.remote_settings = crate::state::RemoteSettings {
        plugins_enabled: Some(true),
        data: crate::state::host_remote_data::HostRemoteData {
            projects: Some(Ok(vec![crate::state::host_remote_data::RemoteProject {
                id: "remote-web".into(),
                name: "Web dashboard".into(),
                root_path: "/srv/projects/dashboard".into(),
                workspace_count: Some(3),
            }])),
            workspaces: Some(Ok(3)),
            agents: Some(Ok(5)),
            plugins: Some(Ok(vec![crate::state::PluginInstallation {
                id: "remote-dashboard".into(),
                title: "Dashboard tools".into(),
                version: "1.2.0".into(),
                ..state.plugins[0].clone()
            }])),
            usage: Some(Ok(Vec::new())),
        },
        info: Some(crate::state::ServerInfoView {
            server_id: state.managed_host.clone().unwrap(),
            version: Some("0.20.3".into()),
            features: ["daemonSelfUpdate".into()].into(),
            ..Default::default()
        }),
        ..Default::default()
    };
}

fn settings_agent_profiles_scene(state: &mut State) {
    remote_settings_scene(state, SettingsSection::AgentProfiles);
    state.remote_settings.apply_config(serde_json::json!({
        "agentProfiles": [
            {"id":"build","name":"Build","provider":"claude","model":"sonnet","icon":"rocket","color":"violet"},
            {"id":"debug","name":"Debug","provider":"codex","icon":"bug","color":"red"},
            {"id":"review","name":"Review","provider":"claude"}
        ]
    }));
}

fn settings_devices_scene(state: &mut State) {
    use serde_json::json;
    remote_settings_scene(state, SettingsSection::Devices);
    state
        .remote_settings
        .apply_config(json!({"relay":{"enabled":true}}));
    state
        .remote_settings
        .info
        .as_mut()
        .unwrap()
        .features
        .insert("daemonPasswordManagement".into());
    state.remote_settings.password_configured = Some(false);
    let devices = &mut state.remote_settings.devices;
    devices.tailscale = Some(
        serde_json::from_value(json!({
            "state":"on", "ip":"100.64.0.8", "address":"100.64.0.8:6767"
        }))
        .unwrap(),
    );
    devices.pairing = Some(
        serde_json::from_value(json!({
            "requestId":"scene", "url":"https://example.com/pair#demo", "relayEnabled":true
        }))
        .unwrap(),
    );
    for (name, platform, kind, transport, ip) in [
        ("Studio", "macOS", "browser", "tailscale", "100.64.0.9"),
        ("Phone", "iOS", "mobile", "relay", "192.0.2.7"),
        ("Laptop", "Linux", "cli", "direct", "192.0.2.9"),
    ] {
        devices.clients.push(
            serde_json::from_value(json!({
                "sessionId":name, "principalId":name, "isCurrentSession":name == "Studio",
                "name":name, "platform":platform, "clientType":kind, "appVersion":"0.20.3",
                "transport":transport, "remoteIp":ip, "permissions":[],
                "connectedAt":"2026-05-03T10:20:00Z", "socketCount":1
            }))
            .unwrap(),
        );
    }
}

fn settings_mcp_server_scene(state: &mut State) {
    use crate::state::McpServerPart;
    use serde_json::json;
    remote_settings_scene(state, SettingsSection::McpServer);
    let info = state.remote_settings.info.as_mut().unwrap();
    info.features.insert("mcpServer".into());
    let status = json!({
        "enabled": true, "publicUrl": null,
        "tunnel": {"providerId": "cloudflare", "state": "ready", "stability": "ephemeral",
            "url": "https://demo.trycloudflare.example", "detail": null, "error": null},
        "mcpUrls": ["https://demo.trycloudflare.example/mcp", "http://192.0.2.10:6767/mcp",
            "http://127.0.0.1:6767/mcp"],
        "auth": {"bearerTokens": true, "oauth": true, "defaultPermissions": []}
    });
    let access = json!({
        "credentials": [
            {"id": "a", "label": "Codex", "authKind": "token",
                "permissions": ["daemon.read", "workspace.read"],
                "createdAt": "2026-05-01T09:00:00Z", "expiresAt": null, "lastUsedAt": null},
            {"id": "b", "label": "Claude", "authKind": "oauth", "redirectHost": "claude.example",
                "permissions": ["daemon.read", "workspace.read", "workspace.write"],
                "createdAt": "2026-05-01T09:00:00Z", "expiresAt": null, "lastUsedAt": null}
        ],
        "approvals": [{"id": "waiting", "clientName": "Example app",
            "redirectHost": "app.example.com", "verificationCode": "K7QX-29MD",
            "createdAt": "2026-05-03T10:20:00Z", "expiresAt": "2026-05-03T10:23:00Z"}]
    });
    let host = state.managed_host.clone().unwrap();
    state.watch_mcp_for_tests(&host);
    for part in [
        McpServerPart::Found {
            signs_in: true,
            manages: true,
        },
        McpServerPart::Status(Ok(serde_json::from_value(status).unwrap())),
        McpServerPart::Access(Ok(serde_json::from_value(access).unwrap())),
    ] {
        state.apply_mcp_part(host.clone(), part);
    }
    state.dismiss_mcp_prompt();
}

fn settings_devices_access_scene(state: &mut State) {
    use paseo_protocol::DaemonPermission as Permission;
    use serde_json::json;
    settings_devices_scene(state);
    let info = state.remote_settings.info.as_mut().unwrap();
    info.features.insert("daemonAccounts".into());
    let devices = &mut state.remote_settings.devices;
    devices.clients_known = true;
    for (session, credential) in devices.clients.iter_mut().zip(["studio", "phone"]) {
        session.credential_id = paseo_protocol::OptionalNullable::Value(credential.into());
    }
    let credential = |id: &str, account: &str, label: &str, kind: &str, used: &str| {
        json!({"id":id,"accountId":account,"alg":"ed25519","publicKeyB64":format!("key-{id}"),
            "label":label,"clientType":kind,"createdAt":used,"lastUsedAt":used,"revokedAt":null})
    };
    devices.access.snapshot = Some(crate::state::AccessSnapshot {
        permissions: Some(Permission::ALL.to_vec()),
        policy: serde_json::from_value(json!({
            "mode":"protected", "relayRequiresAuth":true, "updatedAt":"2026-12-01T09:00:00Z"
        }))
        .unwrap(),
        current_account: serde_json::from_value(json!({
            "id":"owner","service":false,"label":"Taylor","avatarRevision":null,
            "permissions":Permission::ALL
        }))
        .unwrap(),
        accounts: serde_json::from_value(json!([
            {"id":"owner","service":false,"label":"Taylor","avatarRevision":null,
                "permissions":Permission::ALL,"credentials":[
                    credential("studio", "owner", "Studio", "browser", "2026-12-15T11:58:00Z"),
                    credential("tablet", "owner", "Tablet", "mobile", "2026-12-13T08:00:00Z"),
                ]},
            {"id":"acc_1","service":false,"label":"Morgan","avatarRevision":null,
                "permissions":["daemon.read"],"credentials":[
                    credential("phone", "acc_1", "Phone", "mobile", "2026-12-15T11:40:00Z"),
                ]},
        ]))
        .unwrap(),
        invitations: serde_json::from_value(json!([
            {"id":"inv_1","targetKind":"new_account","targetAccountId":null,"targetLabel":"Riley",
                "targetPermissions":["daemon.read"],"expiresAt":"2026-12-15T12:45:00Z",
                "createdByAccountId":"owner","createdAt":"2026-12-15T11:45:00Z"},
        ]))
        .unwrap(),
        device_key: Some("key-studio".into()),
    });
}

fn settings_devices_invite_scene(state: &mut State) {
    settings_devices_access_scene(state);
    let form = crate::state::host_access::InviteForm {
        for_other: true,
        name: rune::TextEdit::new("Riley"),
        ..Default::default()
    };
    state.remote_settings.devices.access.invite = Some(form);
}

fn settings_devices_invite_link_scene(state: &mut State) {
    settings_devices_invite_scene(state);
    let expires_at_ms = state.sidebar_now_ms + 60 * 60_000;
    let form = state.remote_settings.devices.access.invite.as_mut();
    form.unwrap().share = Some(crate::state::host_access::InviteShare {
        link: "https://example.com/pair#demo".into(),
        opens: true,
        expires_at_ms,
    });
}

fn host_refusal_scene(state: &mut State) {
    default_scene(state);
    state.refusal = Some(crate::state::Refusal::new(crate::bridge::HostRefusal {
        reason: "auth_required".into(),
        message: "This host only accepts invited accounts".into(),
        action: None,
        password: true,
        invite: true,
    }));
}

fn add_host_scene(state: &mut State) {
    connected_hosts_scene(state);
    crate::state::open_add_host(state);
}

fn add_host_direct_scene(state: &mut State) {
    connected_hosts_scene(state);
    crate::state::choose_add_host_step(state, crate::state::AddHostStep::Direct);
}

fn add_host_link_scene(state: &mut State) {
    connected_hosts_scene(state);
    crate::state::choose_add_host_step(state, crate::state::AddHostStep::Link);
}

fn host_picker_scene(state: &mut State) {
    connected_hosts_scene(state);
    state.host_management.picker_open = true;
}

pub(crate) fn provider_detail_scene(state: &mut State) {
    settings_scene(state);
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "demo".into(),
        features: ["providerRemoval".into(), "providerShownModels".into()].into(),
        ..Default::default()
    });
    select_settings_section(state, SettingsSection::Providers);
    crate::state::request_host_providers(state);
    let provider = &mut state.host_providers.as_mut().unwrap().as_mut().unwrap()[0];
    provider.id = "studio".into();
    provider.label = "Studio".into();
    provider.source = Some("custom".into());
    provider.description = Some("Studio development assistant".into());
    provider.models = vec![("fast".into(), "Fast".into()), ("pro".into(), "Pro".into())];
    provider.model_count = provider.models.len();
    state.provider_settings.config = Some(serde_json::json!({"studio":{
        "extends":"acp", "shownModels":["fast"],
        "additionalModels":[{"id":"studio/preview","label":"Preview"}]
    }}));
    state.provider_settings.select(Some("studio".into()));
}

/// A provider whose account signs in with a device code.
fn provider_account_scene(state: &mut State) {
    provider_detail_scene(state);
    let link = paseo_protocol::AuthenticationLink {
        source_id: "studio".into(),
        credential_type: None,
    };
    if let Some(info) = &mut state.server_info {
        info.features.insert("pluginAuthentication".into());
    }
    if let Some(Ok(providers)) = &mut state.host_providers {
        providers[0].authentication = Some(link.clone());
    }
    let source = json!({
        "id": "studio", "label": "Studio account", "supportsRevoke": true,
        "methods": [{"id": "device", "label": "Device code"}],
        "status": {"status": "sign_in_required", "reason": "missing"},
    });
    let attempt = json!({
        "id": "attempt", "sourceId": "studio", "methodId": "device", "state": "waiting",
        "deadline": "2026-05-03T10:30:00Z",
        "step": {"message": "Confirm the code on the sign-in page", "actions": [
            {"type": "open_url", "url": "https://studio.example/device", "label": "Open Studio"},
            {"type": "show_code", "code": "WDJB-MJHT", "instruction": "Enter this code"},
        ]},
        "prompt": {"id": "prompt", "label": "Recovery key", "secret": true},
    });
    state.account = Some(crate::state::Account::sample(
        "demo",
        link,
        serde_json::from_value(source).expect("a source"),
        serde_json::from_value(attempt).expect("a sign-in"),
    ));
}

fn setup_counter_approval(state: &mut State) {
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "headless-plugin-server".to_owned(),
        ..Default::default()
    });
    state
        .client_plugins
        .insert(MOCK_COUNTER_PLUGIN_ID.to_owned());
}

/// Settings → プラグイン with a second plugin that failed to load, and a log tail for the
/// selected plugin.
pub(crate) fn settings_plugins_scene(state: &mut State) {
    default_scene(state);
    setup_counter_approval(state);
    state.plugins.push(PluginInstallation {
        id: "scratch-notes".to_owned(),
        registry_id: None,
        title: "Scratch notes".to_owned(),
        version: "1.0.0".to_owned(),
        source: "plugins/scratch-notes".to_owned(),
        enabled: true,
        required: false,
        status: PluginStatus::Failed,
        directory: "plugins/scratch-notes".to_owned(),
        error: Some("server entry failed to load: SyntaxError: Unexpected token (3:14)".to_owned()),
        description: Some("Markdown notes for the workspace".to_owned()),
        icon: None,
        media: Vec::new(),
    });
    state.plugin_logs.insert(
        MOCK_COUNTER_PLUGIN_ID.to_owned(),
        vec![
            PluginLogEntry {
                sequence: 0,
                timestamp: "2026-12-12T09:30:01Z".to_owned(),
                stream: PluginLogStream::Stdout,
                message: "local-example server started".to_owned(),
            },
            PluginLogEntry {
                sequence: 1,
                timestamp: "2026-12-12T09:31:12Z".to_owned(),
                stream: PluginLogStream::Stdout,
                message: "increment handled: 0 -> 1".to_owned(),
            },
            PluginLogEntry {
                sequence: 2,
                timestamp: "2026-12-12T09:31:40Z".to_owned(),
                stream: PluginLogStream::Stderr,
                message: "slow RPC: increment took 212 ms".to_owned(),
            },
        ],
    );
    open_settings(state);
    select_settings_section(state, SettingsSection::Plugins);
}

pub(crate) fn disconnected_scene(state: &mut State) {
    default_scene(state);
    state.connection = ConnectionStatus::Disconnected {
        reason: "daemon socket unavailable (mock)".to_owned(),
    };
    state.visible_error = Some(VisibleError {
        title: "Connection unavailable".to_owned(),
        message: "The shell is showing deterministic disconnected state. No reconnect loop or daemon probe is running.".to_owned(),
    });
}

pub(crate) fn visible_error_scene(state: &mut State) {
    default_scene(state);
    state.visible_error = Some(VisibleError {
        title: "Plugin action unavailable".to_owned(),
        message: "The mock UI recorded a recoverable plugin settings error without contacting a plugin host.".to_owned(),
    });
}

fn neutral_text_element(
    component: HostComponentKind,
    key: &str,
    text: &str,
    style: BTreeMap<String, Value>,
) -> NeutralNode {
    NeutralNode::Element {
        component,
        key: Some(key.to_owned()),
        props: BTreeMap::new(),
        style,
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children: vec![NeutralNode::Text {
            text: text.to_owned(),
        }],
    }
}

/// The neutral tree the `local-plugin` counter panel renders at `revision`, showing `value` and
/// binding its button to the runtime-owned `handler_id`. The `live-plugin-panel` scene uses the
/// first render; scripted-input tests feed later renders through the bridge event channel.
pub(crate) fn live_counter_tree(revision: u64, value: u32, handler_id: u64) -> NeutralUiTree {
    let status_text = if value == 0 {
        "RPC counter: 0\nThe RPC has not run yet.".to_owned()
    } else {
        // Upstream renders `data?.handledBy`, which the fixture server sets to
        // "plugin subprocess" (plugin-examples/local-plugin/server/increment.ts:7).
        format!("RPC counter: {value}\nplugin subprocess")
    };
    let heading = neutral_text_element(
        HostComponentKind::Markdown,
        "heading",
        "## Workspace plugin panel",
        BTreeMap::new(),
    );
    let status = neutral_text_element(
        HostComponentKind::Text,
        "status",
        &status_text,
        BTreeMap::from([("color".to_owned(), json!("#d8dee9"))]),
    );
    let increment = NeutralNode::Element {
        component: HostComponentKind::Pressable,
        key: Some("increment".to_owned()),
        props: BTreeMap::new(),
        style: BTreeMap::from([
            ("paddingHorizontal".to_owned(), json!(12.0)),
            ("paddingVertical".to_owned(), json!(8.0)),
            ("backgroundColor".to_owned(), json!("#5e81ac")),
            ("borderRadius".to_owned(), json!(8.0)),
        ]),
        accessibility_role: Some("button".to_owned()),
        accessibility_label: Some(format!("Increment plugin counter, currently {value}")),
        events: BTreeMap::from([("onPress".to_owned(), handler_id)]),
        children: vec![NeutralNode::Text {
            text: "Increment".to_owned(),
        }],
    };
    NeutralUiTree {
        panel_id: "counter".to_owned(),
        instance_id: 1,
        revision,
        root: NeutralNode::Element {
            component: HostComponentKind::View,
            key: Some("panel".to_owned()),
            props: BTreeMap::new(),
            // The fixture panel's `screen` style (local-plugin/client/main.tsx): it fills the tab.
            style: BTreeMap::from([
                ("flex".to_owned(), json!(1.0)),
                ("padding".to_owned(), json!(24.0)),
                ("gap".to_owned(), json!(8.0)),
            ]),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: vec![heading, status, increment],
        },
        shortcuts: Default::default(),
    }
}

pub(crate) fn live_plugin_panel_scene(state: &mut State) {
    default_scene(state);
    state.live_mode = true;
    state.connection = ConnectionStatus::Disconnected {
        reason: "headless neutral-tree fixture; no daemon is running".to_owned(),
    };
    setup_counter_approval(state);
    state.set_plugin_approval(MOCK_COUNTER_PLUGIN_ID, true);
    let workspace_id = state.selected_workspace.clone();
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "local-example".to_owned(),
        panels: vec![PluginWorkspacePanelSnapshot {
            modified: false,
            min_width: None,
            agent_id: None,
            locations: vec!["workspace".into()],
            location: "workspace".into(),
            plugin_id: "local-example".to_owned(),
            panel_id: "counter".to_owned(),
            workspace_id,
            title: "Plugin counter".to_owned(),
            icon: None,
            tree: Some(live_counter_tree(1, 0, 1)),
            error: None,
        }],
        ..Default::default()
    }];
    open_plugin_panel_tab(state, "local-example", "counter");
}

/// The popover of a plugin's footer row.
pub(crate) fn plugin_sidebar_popover_scene(state: &mut State) {
    plugin_footer_scene(state);
    let mut popover = state.plugin_surfaces[0].clone();
    let location = std::mem::replace(
        &mut popover.location,
        crate::plugin_panel::SIDEBAR_POPOVER.into(),
    );
    popover.panel_id = crate::plugin_panel::popover_id(&location, &popover.panel_id);
    popover.tree = Some(NeutralUiTree {
        panel_id: popover.panel_id.clone(),
        ..live_counter_tree(9, 3, 9)
    });
    state.plugin_surfaces.push(popover);
}

/// A plugin's view in place of the workspace list.
pub(crate) fn plugin_sidebar_view_scene(state: &mut State) {
    default_scene(state);
    state.live_mode = true;
    let colors = state.plugin_theme.get().panel_theme().colors;
    let line = |key: &str, text: &str, color: &str| {
        let style = BTreeMap::from([("color".into(), json!(colors[color]))]);
        neutral_text_element(HostComponentKind::Text, key, text, style)
    };
    let element = |component, props, style, children| NeutralNode::Element {
        component,
        key: None,
        props,
        style,
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children,
    };
    let rows = ["Fix the parser", "Write the release notes"].map(|label| {
        let props = BTreeMap::from([
            ("label".into(), json!(label)),
            (
                "icon".into(),
                json!(paseo_plugin_ui::PluginIcon::Named("CircleDot".into())),
            ),
        ]);
        element(
            HostComponentKind::SidebarRow,
            props,
            BTreeMap::new(),
            vec![],
        )
    });
    let mut children = vec![line("title", "In progress", "foregroundMuted")];
    children.extend(rows);
    children.push(line("count", "2 agents working", "foreground"));
    let root = element(
        HostComponentKind::View,
        BTreeMap::new(),
        BTreeMap::from([("padding".into(), json!(12)), ("gap".into(), json!(8))]),
        children,
    );
    let panel_id = crate::plugin_sidebar_view::panel_id("board");
    state.settings.sidebar_view = Some("board-example/board".into());
    state.plugin_surfaces = vec![PluginWorkspacePanelSnapshot {
        modified: false,
        min_width: None,
        agent_id: None,
        locations: vec![crate::plugin_panel::SIDEBAR_VIEW.into()],
        location: crate::plugin_panel::SIDEBAR_VIEW.into(),
        plugin_id: "board-example".into(),
        panel_id: panel_id.clone(),
        workspace_id: String::new(),
        title: "Board".into(),
        icon: None,
        tree: Some(NeutralUiTree {
            panel_id,
            instance_id: 1,
            revision: 1,
            root,
            shortcuts: Default::default(),
        }),
        error: None,
    }];
}

/// A plugin's row and icons in the sidebar footer.
pub(crate) fn plugin_footer_scene(state: &mut State) {
    default_scene(state);
    state.live_mode = true;
    let icon = |name: &str| json!(paseo_plugin_ui::PluginIcon::Named(name.into()));
    let panel = |id: &str, title: &str, component, mut props: BTreeMap<String, Value>| {
        props.insert("label".into(), json!(title));
        let row = component == HostComponentKind::SidebarRow;
        let location = if row {
            "sidebarFooter"
        } else {
            "sidebarFooterIcon"
        };
        PluginWorkspacePanelSnapshot {
            modified: false,
            min_width: None,
            agent_id: None,
            locations: vec![location.into()],
            location: location.into(),
            plugin_id: "footer-example".into(),
            panel_id: id.into(),
            workspace_id: String::new(),
            title: title.into(),
            icon: None,
            tree: Some(NeutralUiTree {
                panel_id: id.into(),
                instance_id: 1,
                revision: 1,
                root: NeutralNode::Element {
                    component,
                    key: None,
                    props,
                    style: BTreeMap::new(),
                    accessibility_role: None,
                    accessibility_label: Some(title.into()),
                    events: BTreeMap::from([("onPress".into(), 1)]),
                    children: vec![],
                },
                shortcuts: Default::default(),
            }),
            error: None,
        }
    };
    let row = HostComponentKind::SidebarRow;
    let button = HostComponentKind::SidebarFooterIcon;
    state.plugin_surfaces = vec![
        panel(
            "limits",
            "Usage limits",
            row,
            BTreeMap::from([("icon".into(), icon("Gauge"))]),
        ),
        panel(
            "alerts",
            "Alerts",
            button,
            BTreeMap::from([
                ("icon".into(), icon("Bell")),
                ("badge".into(), json!("3")),
                ("badgeTone".into(), json!("danger")),
            ]),
        ),
        panel(
            "inbox",
            "Inbox",
            button,
            BTreeMap::from([("icon".into(), icon("Inbox"))]),
        ),
        panel(
            "notes",
            "Notes",
            button,
            BTreeMap::from([("icon".into(), icon("StickyNote"))]),
        ),
    ];
}

/// The CLI scaffold's neutral trees after its greeting mutation succeeds.
pub(crate) fn plugin_greeting_screen_scene(state: &mut State) {
    default_scene(state);
    state.live_mode = true;
    let plugin_id = "greeting-example";
    state.page = crate::state::Page::PluginScreen(crate::state::PluginScreenRoute {
        plugin_id: plugin_id.into(),
        screen_id: "greeting".into(),
        sidebar_item: None,
        params: BTreeMap::new(),
    });
    let sidebar = NeutralNode::Element {
        component: HostComponentKind::SidebarRow,
        key: None,
        props: BTreeMap::from([
            ("label".into(), json!("Greeting")),
            ("active".into(), json!(true)),
            (
                "icon".into(),
                json!(paseo_plugin_ui::PluginIcon::Named("MessageCircle".into())),
            ),
        ]),
        style: BTreeMap::new(),
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::from([("onPress".into(), 1)]),
        children: vec![],
    };
    let colors = state.plugin_theme.get().panel_theme().colors;
    let label = |key: &str, text: &str, color: &str| {
        neutral_text_element(
            HostComponentKind::Text,
            key,
            text,
            BTreeMap::from([("color".into(), json!(colors[color]))]),
        )
    };
    let button = |role: &str, name: &str, text, handler| NeutralNode::Element {
        component: HostComponentKind::Pressable,
        key: None,
        props: BTreeMap::new(),
        style: BTreeMap::from([
            ("padding".into(), json!(12)),
            ("backgroundColor".into(), json!(colors["accent"])),
        ]),
        accessibility_role: Some(role.into()),
        accessibility_label: Some(name.into()),
        events: BTreeMap::from([("onPress".into(), handler)]),
        children: vec![label(role, text, "accentForeground")],
    };
    let screen = NeutralNode::Element {
        component: HostComponentKind::View,
        key: None,
        props: BTreeMap::new(),
        style: BTreeMap::from([
            ("flex".into(), json!(1)),
            ("padding".into(), json!(24)),
            ("backgroundColor".into(), json!(colors["surface0"])),
        ]),
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children: vec![
            label("message", "Hello, Paseo!", "foreground"),
            button("button", "Create greeting", "Create greeting", 2),
            button("link", "Open the Paseo website", "Open paseo.sh", 3),
        ],
    };
    let panel = |location: &str, instance_id, root| PluginWorkspacePanelSnapshot {
        modified: false,
        min_width: None,
        agent_id: None,
        locations: vec![location.into()],
        location: location.into(),
        plugin_id: plugin_id.into(),
        panel_id: "greeting".into(),
        workspace_id: String::new(),
        title: "Greeting".into(),
        icon: None,
        tree: Some(NeutralUiTree {
            panel_id: "greeting".into(),
            instance_id,
            revision: instance_id,
            root,
            shortcuts: Default::default(),
        }),
        error: None,
    };
    state.plugin_surfaces = vec![panel("sidebar", 1, sidebar), panel("screen", 2, screen)];
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: plugin_id.into(),
        ..Default::default()
    }];
}

fn plugin_provider_icons_scene(state: &mut State) {
    live_plugin_panel_scene(state);
    let panel = &mut state.plugin_runtime_snapshots[0].panels[0];
    panel.title = "Provider icons".into();
    let tree = panel.tree.as_mut().unwrap();
    let NeutralNode::Element {
        style, children, ..
    } = &mut tree.root
    else {
        unreachable!()
    };
    style.insert("flexDirection".into(), json!("row"));
    style.insert("gap".into(), json!(14));
    let providers = [
        "antigravity",
        "claude",
        "codex",
        "kiro",
        "minimax",
        "copilot",
        "omp",
        "opencode",
        "pi",
        "cursor",
        "gemini",
        "goose",
        "unknown",
    ];
    crate::plugin_icons::prepare_scene_icons(
        &state.plugin_icons,
        &state.compose.image_cache,
        &providers,
    );
    *children = providers
        .into_iter()
        .map(|provider| NeutralNode::Element {
            component: HostComponentKind::ProviderIcon,
            key: Some(provider.into()),
            props: BTreeMap::from([
                ("provider".into(), json!(provider)),
                ("size".into(), json!(32)),
            ]),
            style: BTreeMap::new(),
            accessibility_role: None,
            accessibility_label: Some(provider.into()),
            events: BTreeMap::new(),
            children: Vec::new(),
        })
        .collect();
}

fn schedules_empty(state: &mut State) {
    default_scene(state);
    state.page = crate::state::Page::Schedules;
    state.schedules.scene_now_ms = crate::sidebar_model::iso_millis("2026-12-15T12:00:00Z");
    let host = state.schedules.hosts.entry(String::new()).or_default();
    host.name = "MacBook Pro".into();
    host.list = ScheduleList::Loaded(vec![]);
}

pub(crate) fn schedules_list(state: &mut State) {
    schedules_empty(state);
    let cwd = state.selected_workspace().unwrap().path.clone();
    let rows = [
        ("review", "Review open pull requests", "active", "0 * * * *"),
        ("tests", "Summarize flaky tests", "paused", "0 9 * * 1-5"),
        ("audit", "Check dependencies", "completed", "0 9 * * 1"),
        ("pulse", "Release heartbeat", "active", "* * * * *"),
    ].into_iter().map(|(id,name,status,expression)| {
        let target = if id == "pulse" { json!({"type":"agent","agentId":"agent-claude"}) }
        else { json!({"type":"new-agent","config":{"provider":"claude","cwd":cwd,"archiveOnFinish":true,"isolation":"local"}}) };
        serde_json::from_value(json!({
            "id":id,"name":name,"prompt":name,"target":target,"status":status,
            "cadence":{"type":"cron","expression":expression,"timezone":"UTC"},
            "createdAt":"2026-12-10T12:00:00Z","updatedAt":"2026-12-15T11:00:00Z",
            "lastRunAt":"2026-12-15T11:00:00Z","nextRunAt":(id=="review").then_some("2026-12-15T13:00:00Z"),
            "pausedAt":(status=="paused").then_some("2026-12-15T11:30:00Z"),
            "expiresAt":(id=="pulse").then_some("2026-12-15T11:59:00Z"),"maxRuns":null
        })).expect("schedule scene")
    }).collect();
    let host = state.schedules.hosts.get_mut("").unwrap();
    host.list = ScheduleList::Loaded(rows);
    host.agents = Some(BTreeMap::from([(
        "agent-claude".into(),
        ("Bookmarks author.acct filter".into(), "claude".into()),
    )]));
}

fn schedules_mixed(state: &mut State) {
    schedules_list(state);
    // Both ids also exist on the primary host, with different targets and providers.
    let mut heartbeat = state
        .schedules
        .get(&ScheduleKey {
            server_id: String::new(),
            id: "review".into(),
        })
        .unwrap()
        .clone();
    heartbeat.name.0 = Some("Monitor release builds".into());
    heartbeat.prompt = "Check the latest release build and report failures.".into();
    heartbeat.created_at = "2026-12-12T12:00:00Z".into();
    heartbeat.target = paseo_protocol::ScheduleTarget::Agent {
        agent_id: "agent-claude".into(),
    };
    let host = state.schedules.hosts.entry("build".into()).or_default();
    host.name = "Build server".into();
    host.list = ScheduleList::Loaded(vec![heartbeat]);
    host.agents = Some(BTreeMap::from([(
        "agent-claude".into(),
        ("Release pipeline".into(), "codex".into()),
    )]));
}

fn schedules_ended(state: &mut State) {
    schedules_list(state);
    state.schedules.segment = crate::schedules::Segment::Ended;
    let host = state.schedules.hosts.get_mut("").unwrap();
    if let ScheduleList::Loaded(rows) = &mut host.list {
        let mut missing = rows.iter().find(|row| row.id == "pulse").unwrap().clone();
        missing.id = "missing".into();
        missing.name.0 = Some("Deployment heartbeat".into());
        missing.target = paseo_protocol::ScheduleTarget::Agent {
            agent_id: "deployment-agent".into(),
        };
        missing.expires_at.0 = None;
        rows.push(missing);
    }
}

fn schedules_details(state: &mut State) {
    schedules_list(state);
    let key = ScheduleKey {
        server_id: String::new(),
        id: "review".into(),
    };
    let mut record = json!(state.schedules.get(&key).unwrap());
    record["runs"] = json!([{
        "id": "review-1", "status": "succeeded", "agentId": "a3f79cd123",
        "scheduledFor": "2026-12-15T11:00:00Z", "startedAt": "2026-12-15T11:00:00Z",
        "endedAt": "2026-12-15T11:01:00Z", "output": "Reviewed three pull requests.",
        "error": null
    }]);
    state.schedules.details = Some(crate::schedules::Details {
        key,
        tab: crate::schedules::DetailsTab::Inspect,
        expanded_run: None,
        record: Some(Ok(serde_json::from_value(record).unwrap())),
    });
}

fn schedules_logs(state: &mut State) {
    schedules_details(state);
    let details = state.schedules.details.as_mut().unwrap();
    details.tab = crate::schedules::DetailsTab::Logs;
    details.toggle_run("review-0");
    let record = details.record.as_mut().unwrap().as_mut().unwrap();
    record.runs.push(serde_json::from_value(json!({
        "id": "review-0", "status": "failed", "agentId": "b507ac8123",
        "scheduledFor": "2026-12-15T10:00:00Z", "startedAt": "2026-12-15T10:00:00Z",
        "endedAt": "2026-12-15T10:01:00Z", "output": "Started\nreview of all open pull requests.",
        "error": "Connection timed out while fetching pull requests."
    })).unwrap());
}

fn schedules_form(state: &mut State) {
    schedules_empty(state);
    state.schedules_open_create();
    state.schedules_set_name("Daily review".into());
    state.schedules_set_prompt("Review open pull requests and summarize changes.".into());
    state.schedules_set_cadence_preset(crate::schedules::CadencePreset::Weekdays9);
}

/// 履歴 beside the sidebar, read from the mock agents.
pub(crate) fn history_scene(state: &mut State) {
    default_scene(state);
    crate::sidebar_actions::open_history(state);
    state.history_controls.scene_now_ms = crate::sidebar_model::iso_millis("2026-12-15T12:00:00Z");
    state.history_controls.offset_minutes = 0;
    state.history_controls.next = Some("more".into());
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["workspaceRecovery".into(), "workspaceArchiveList".into()].into(),
        ..Default::default()
    });
    state
        .history_controls
        .recovery
        .rows
        .push(paseo_protocol::ArchivedWorkspacePayload {
            workspace_id: "bookmarks".into(),
            project_id: "awayuki".into(),
            project_name: "awayuki-desktop".into(),
            name: "fix/bookmarks".into(),
            branch: paseo_protocol::RequiredNullable(Some("fix/bookmarks".into())),
            archived_at: "2026-12-10T10:24:00Z".into(),
            agents: vec![],
        });
    if let crate::state::HistoryState::Loaded(entries) = &mut state.history {
        entries.sort_by_key(|entry| entry.archived);
        let mut archived = entries.pop().expect("archived mock agent");
        archived.workspace_id = Some("bookmarks".into());
        archived.has_workspace_placement = true;
        entries.truncate(3);
        entries.push(archived);
        for (entry, day) in entries.iter_mut().zip([15, 15, 14, 10]) {
            entry.updated = format!("2026-12-{day}T09:00:00Z");
        }
    }
}

/// The 検索 overlay (⌘K) over the default shell.
pub(crate) fn command_center_scene(state: &mut State) {
    default_scene(state);
    crate::sidebar_actions::toggle_command_center(state);
}

/// The palette's アーカイブ済み tab: more agents than its preview lists, then workspaces.
fn command_center_archived(state: &mut State) {
    command_center_scene(state);
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["workspaceRecovery".into(), "workspaceArchiveList".into()].into(),
        ..Default::default()
    });
    let agents = [
        "ブックマーク同期の不具合を調査",
        "スクロール位置の復元を修正",
        "通知設定の文言を見直し",
        "依存ライブラリを更新",
        "リリースノートの下書き",
        "起動時間を計測",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, title)| crate::state::HistoryEntry {
        archive: None,
        has_workspace_placement: true,
        agent_id: format!("archived-{index}"),
        workspace_id: Some(state.selected_workspace.clone()),
        title: title.into(),
        provider: "Claude Code".into(),
        status_label: String::new(),
        archived: true,
        cwd: String::new(),
        updated: format!("2026-12-{}T09:30:00Z", 15 - index),
    })
    .collect();
    let workspaces = [
        ("bookmarks", "awayuki-desktop", "fix/bookmarks"),
        ("notifications", "paseo", "feat/notifications"),
    ]
    .into_iter()
    .enumerate()
    .map(
        |(index, (id, project, name))| paseo_protocol::ArchivedWorkspacePayload {
            workspace_id: id.into(),
            project_id: project.into(),
            project_name: project.into(),
            name: name.into(),
            branch: paseo_protocol::RequiredNullable(Some(name.into())),
            archived_at: format!("2026-12-{}T10:24:00Z", 14 - index),
            agents: vec![],
        },
    )
    .collect();
    let center = state.command_center.as_mut().unwrap();
    center.tab = crate::command_center::CommandTab::Archived;
    crate::command_center::archived::scene(state, agents, workspaces);
}

fn command_center_plugins(state: &mut State) {
    command_center_scene(state);
    state.command_center.as_mut().unwrap().query.text = "新しい".into();
    state.plugins[0].title = "Scratch Notes".into();
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: state.plugins[0].id.clone(),
        command_center_items: vec![paseo_plugin_ui::CommandCenterItemContribution {
            id: "new-note".into(),
            title: "新しいノート".into(),
            icon: None,
            context: "workspace".into(),
            action: None,
            keywords: Vec::new(),
        }],
        ..Default::default()
    }];
}

/// The top of the default turn: its prompt, the tool-call summary rows with the edits' summary
/// expanded into its calls and the first edit's diff open (the reply after them is left out,
/// so the rows are on screen).
pub(crate) fn timeline_tools_scene(state: &mut State) {
    default_scene(state);
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseToolCalls;
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    if let Some(agent) = state.agent_mut(&workspace_id, &agent_id) {
        agent.timeline.retain(|entry| entry.id != "entry-2");
    }
    crate::state::toggle_timeline_row(state, "work-entry-1-edit-a");
    crate::state::toggle_timeline_row(state, "entry-1-edit-a");
}

fn timeline_cards_scene(state: &mut State) {
    default_scene(state);
    let workspace = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    if let Some(agent) = state.agent_mut(&workspace, &agent_id) {
        agent.timeline.retain(|entry| entry.id == "entry-1");
        agent.timeline.push(TimelineEntry{
            id:"tasks".into(),kind:TimelineKind::Todo,title:"3件のタスクを作成".into(),
            todos:serde_json::from_value(json!([
                {"text":"検索条件を確認する","completed":true},
                {"text":"フィルターを修正する","completed":false,"status":"in_progress","activeForm":"フィルターを修正中"},
                {"text":"テストを実行する","completed":false}
            ])).expect("scene tasks"),..Default::default()
        });
        agent.timeline.push(
            TimelineEntry {
                id: "plugin".into(),
                ..Default::default()
            }
            .with_plugin(crate::timeline::PluginItem {
                id: "item".into(),
                plugin_id: "review".into(),
                kind: "report".into(),
                version: 1.into(),
                data: json!({}),
            }),
        );
    }
    crate::state::toggle_timeline_row(state, "tasks");
}

/// A collapsed thought inside the open read group and a standalone thought
/// expanded far enough to show plain text wrapping across lines.
pub(crate) fn timeline_thinking_scene(state: &mut State) {
    default_scene(state);
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseToolCalls;
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    if let Some(agent) = state.agent_mut(&workspace_id, &agent_id) {
        agent.timeline.retain(|entry| {
            matches!(
                entry.id.as_str(),
                "entry-1" | "entry-1-thought" | "entry-1-read" | "entry-1-found"
            )
        });
        agent.timeline.push(TimelineEntry {
            id: "thought-check".to_owned(),
            kind: TimelineKind::Reasoning,
            body: "ローカルとリモートに同じユーザー名がある場合、名前だけで比較すると両方のブックマークが返る。\
                   ドメインを含めた author.acct で絞り込む必要がある。\n\
                   一致する投稿がない場合に空の一覧を返すこともテストしよう。"
                .to_owned(),
            ..TimelineEntry::default()
        });
        agent.timeline.push(TimelineEntry {
            id: "reply-check".to_owned(),
            kind: TimelineKind::Assistant,
            body: "同じユーザー名を持つ別のドメインの投稿が混ざらないこともテストします。"
                .to_owned(),
            timestamp: Some("2026-12-11T09:15:12Z".to_owned()),
            ..TimelineEntry::default()
        });
    }
    crate::state::toggle_timeline_row(state, "work-entry-1-thought");
    crate::state::toggle_timeline_row(state, "thought-check");
}

/// A short final answer keeps the entire folded turn and its footer in view.
fn timeline_collapsed_turn_scene(state: &mut State) {
    default_scene(state);
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseTurns;
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    let rows = &mut state.agent_mut(&workspace, &agent).unwrap().timeline;
    for row in rows.iter_mut() {
        row.turn_id = Some("bookmarks-fix".into());
    }
    rows.last_mut().unwrap().body =
        "ドメインを含めて `author.acct` を比較するよう修正しました。テストは全6件通過しました。"
            .into();
}

fn timeline_long_prompt_scene(state: &mut State) {
    default_scene(state);
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    let rows = &mut state.agent_mut(&workspace, &agent).unwrap().timeline;
    rows.truncate(1);
    rows[0].body = "ブックマーク検索の回帰テストを追加してください。
次のケースをそれぞれ確認したいです。

アカウント指定
・ローカルのユーザー名
・リモートのユーザー名とドメイン
・先頭に @ を付けた場合
・同名のユーザーが複数のドメインにいる場合

日付指定
・開始日だけを指定
・終了日だけを指定
・開始日と終了日が同じ
・日付とアカウントを同時に指定

最後にテスト結果をまとめてください。"
        .into();
}

/// The other agent in this workspace has a newer live title than the one sent.
fn timeline_peer_message_scene(state: &mut State) {
    default_scene(state);
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    let rows = &mut state.agent_mut(&workspace, &agent).unwrap().timeline;
    rows.retain(|row| matches!(row.id.as_str(), "entry-1" | "entry-2"));
    rows[0].sender = Some(
        serde_json::from_value(json!({"id": "agent-review", "title": "Review"}))
            .expect("valid mock peer sender"),
    );
    rows[0].body = "別ドメインの同名ユーザーが混ざらないことも確認してください。".into();
    rows[1].body =
        "同名ユーザーのテストを追加しました。指定したドメインの投稿だけが返ります。".into();
}

/// The default turn with its provider-reported metrics and the stats card open.
pub(crate) fn turn_stats_scene(state: &mut State) {
    default_scene(state);
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    if let Some(reply) = state
        .agent_mut(&workspace_id, &agent_id)
        .and_then(|agent| agent.timeline.last_mut())
    {
        reply.message_id = Some("msg-2".to_owned());
        reply.turn_metrics = [
            ("Model", "claude-opus-5-5", None),
            ("Elapsed", "29m 37s", None),
            ("Model time", "3m 12s", None),
            ("TTFT", "0.8s", None),
            ("Steps", "7", None),
            ("Tokens", "1.2K ↑ · 856 ↓", None),
            ("Cache", "60%", Some(AgentMetricTone::Ok)),
            ("Cost", "$0.050", None),
        ]
        .into_iter()
        .map(|(label, value, tone)| AgentMetric {
            label: label.to_owned(),
            value: value.to_owned(),
            tone,
        })
        .collect();
    }
    state.turn_overlay.open_stats("turn-footer-entry-2");
}

/// The context ring's details: the window, provider metrics and two plugin usage cards. No
/// report has a reset time, whose countdown would follow the clock.
pub(crate) fn context_details_scene(state: &mut State) {
    default_scene(state);
    let agent_id = state.selected_agent.clone();
    let agent = state.agent_by_id_mut(&agent_id).expect("selected agent");
    agent.config.usage = Some(composer::ContextUsage {
        used_tokens: 750_000,
        max_tokens: 1_000_000,
    });
    agent.config.session = serde_json::from_value::<Vec<AgentMetric>>(json!([
        {"label": "Cache", "value": "60%", "tone": "ok"},
        {"label": "Steps", "value": "7"}
    ]))
    .map(|metrics| {
        Box::new(composer::SessionReport {
            cost_micros: Some(1_234_000),
            metrics,
            usage_scope_key: None,
        })
    })
    .expect("valid metrics");
    let reports = json!([
        {
            "id": "acme:work", "sourceId": "acme", "sourceLabel": "Acme",
            "account": {"label": "work@example.com"}, "fetchedAt": "2026-07-01T00:00:00.000Z",
            "report": {
                "status": "available", "planLabel": "Team",
                "windows": [
                    {"id": "session", "label": "Session", "usedPct": 42.0},
                    {"id": "weekly", "label": "Weekly", "usedPct": 91.0, "tone": "danger"}
                ],
                "balances": [
                    {"id": "extra", "label": "Extra", "used": 12.5, "limit": 50.0, "unit": "usd"}
                ],
                "details": [{"id": "seat", "label": "Seat", "value": "Premium"}]
            }
        },
        {
            "id": "quota:me", "sourceId": "quota", "sourceLabel": "Quota", "account": {},
            "fetchedAt": "2026-07-01T00:00:00.000Z", "refresh": "manual",
            "report": {"status": "not_fetched"}
        }
    ]);
    state.agent_usage.seed(
        crate::agent_usage::AgentRef {
            server_id: None,
            agent_id,
        },
        serde_json::from_value(reports).expect("valid mock reports"),
    );
    state.turn_overlay.open_stats("composer-context");
}

fn sidebar_row_menu(state: &mut State) {
    default_scene(state);
    crate::sidebar_actions::open_row_menu(state, "ws-paseo", None);
    crate::sidebar_labels::scene(state, "ws-paseo", false);
}

/// The display menu on 表示項目, over rows that show every meta item.
fn sidebar_display_menu(state: &mut State) {
    use crate::sidebar_layout::{DisplayMenu, DisplayPage};
    default_scene(state);
    crate::sidebar_labels::scene(state, "ws-paseo", false);
    state.settings.sidebar_row_items.branch = true;
    if let Some(row) = state.workspaces.iter_mut().find(|row| row.id == "ws-paseo") {
        row.waiting_on = 2;
        row.heartbeat_count = 1;
    }
    crate::state::set_open_menu(state, Some(ShellMenu::SidebarDisplay));
    state.sidebar_menu = DisplayMenu {
        page: Some(DisplayPage::Show),
        checks: false,
    };
}

/// Coloured hosts, a waiting workspace and a plugin's row badge.
fn sidebar_badges(state: &mut State) {
    default_scene(state);
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "manager".into(),
        hostname: Some("studio".into()),
        machine_kind: Some("desktop".into()),
        ..Default::default()
    });
    for workspace in &mut state.workspaces {
        workspace.server_id = "manager".into();
        if workspace.id == "ws-paseo" {
            workspace.server_status = crate::sidebar_model::StatusBucket::Waiting;
            workspace.waiting_on = 1;
        }
    }
    let mut remote = state.workspaces[0].clone();
    remote.id = "ws-remote".into();
    remote.name = "nightly-build".into();
    remote.server_id = "build".into();
    remote.pinned_at = None;
    remote.agents.clear();
    remote.waiting_on = 0;
    state.host_directories.insert(
        "build".into(),
        crate::state::HostWorkspaceDirectory {
            entities: Default::default(),
            icon_revisions: Default::default(),
            machine_kind: Some("cloud".into()),
            workspaces: vec![remote],
            projects: Vec::new(),
            loaded: true,
        },
    );
    for (host, field, value) in [
        ("manager", "badgeDisplay", "name"),
        ("manager", "color", "emerald"),
        ("build", "color", "sky"),
    ] {
        crate::host_appearance::set_host_appearance(state, host, field, Some(value));
    }
    let tree = NeutralUiTree {
        panel_id: "inbox".into(),
        instance_id: 1,
        revision: 0,
        root: NeutralNode::Element {
            component: HostComponentKind::WorkspaceRowBadge,
            key: None,
            props: [
                (
                    "icon".to_owned(),
                    json!(paseo_plugin_ui::PluginIcon::Named("inbox".into())),
                ),
                ("label".to_owned(), json!("3 open")),
                ("tone".to_owned(), json!("warning")),
            ]
            .into(),
            style: BTreeMap::new(),
            accessibility_role: None,
            accessibility_label: Some("3 open".into()),
            events: BTreeMap::new(),
            children: Vec::new(),
        },
        shortcuts: Default::default(),
    };
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        row_badges: vec![crate::state::PluginRowBadgeSnapshot {
            item: paseo_plugin_ui::PluginWorkspaceRowBadgeItem {
                id: "inbox".into(),
                title: "Inbox".into(),
                icon: Some(paseo_plugin_ui::PluginIcon::Named("inbox".into())),
            },
            trees: [("ws-paseo".to_owned(), tree.into())].into(),
        }],
        plugin_id: "local-example".to_owned(),
        ..Default::default()
    }];
}

fn sidebar_label_create(state: &mut State) {
    default_scene(state);
    crate::sidebar_actions::open_row_menu(state, "ws-paseo", None);
    crate::sidebar_labels::scene(state, "ws-paseo", true);
}

fn sidebar_archived(state: &mut State) {
    default_scene(state);
    // Leave enough space for the entire group in the snapshot viewport.
    state
        .workspaces
        .retain(|ws| ws.id == state.selected_workspace);
    state.sidebar_archived = [
        ("bookmarks", "awayuki-desktop", "fix/bookmarks"),
        ("notifications", "paseo", "feat/notifications"),
        ("keybindings", "dotfiles", "update-keybindings"),
    ]
    .into_iter()
    .enumerate()
    .map(
        |(index, (id, project, name))| paseo_protocol::ArchivedWorkspacePayload {
            workspace_id: id.into(),
            project_id: project.into(),
            project_name: project.into(),
            name: name.into(),
            branch: paseo_protocol::RequiredNullable(Some(name.into())),
            archived_at: format!("2026-12-{}T10:24:00Z", 14 - index),
            agents: vec![],
        },
    )
    .collect();
}

fn sidebar_selection(state: &mut State) {
    default_scene(state);
    crate::sidebar_labels::scene(state, "ws-paseo", false);
    crate::sidebar_archive::press(state, "ws-paseo", true);
    crate::sidebar_archive::press(state, "ws-plugins", false);
}

fn archive_confirm(state: &mut State) {
    default_scene(state);
    crate::sidebar_archive::scene(state);
}

fn sunset() -> Vec<u8> {
    // A small sunset landscape with an asymmetric aspect ratio to exercise fitting.
    let mut pixels = Vec::new();
    for y in 0i32..36 {
        for x in 0i32..64 {
            let color: [u8; 4] = if y >= 32 - (x - 46).abs() / 3 {
                [26, 34, 67, 255]
            } else if y >= 19 + (x - 19).abs() / 2 {
                [78, 61, 104, 255]
            } else if (x - 43).pow(2) + (y - 17).pow(2) <= 36 {
                [255, 232, 166, 255]
            } else {
                [u8::try_from(62 + y * 5).unwrap_or(255), 105, 170, 255]
            };
            pixels.extend_from_slice(&color);
        }
    }
    pixels
}

fn timeline_lightbox(state: &mut State) {
    *state = State::default();
    state.compose.lightbox = Some(composer::Lightbox::Ready(state.compose.image_cache.rgba(
        64,
        36,
        sunset(),
    )));
}

fn timeline_image(state: &mut State) {
    default_scene(state);
    let landscape = sunset();
    let mut rgba = Vec::new();
    for y in 0..180 {
        for x in 0..320 {
            let offset = (y / 5 * 64 + x / 5) * 4;
            rgba.extend_from_slice(&landscape[offset..offset + 4]);
        }
    }
    let png = rune::FramePixels {
        width: 320,
        height: 180,
        scale: 1.0,
        rgba: rgba.into(),
    }
    .to_png()
    .expect("valid sunset pixels");
    let src = state
        .compose
        .markdown_images
        .preload_scene_png(&state.compose.image_cache, png);
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    let agent = state.agent_mut(&workspace, &agent).unwrap();
    agent.timeline = vec![
        TimelineEntry {
            id: "sunset-prompt".into(),
            kind: TimelineKind::User,
            title: "You".into(),
            body: "ブラウザで夕焼けのプレビューを撮ってください。".into(),
            ..Default::default()
        },
        TimelineEntry {
            id: "sunset-reply".into(),
            kind: TimelineKind::Assistant,
            title: "Assistant".into(),
            body: format!("プレビューのスクリーンショットです。\n\n![Image]({src})\n\n"),
            ..Default::default()
        },
    ];
}

#[cfg(test)]
pub(crate) fn markdown_reply_scene(state: &mut State) {
    default_scene(state);
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    if let Some(agent) = state.agent_mut(&workspace, &agent) {
        agent.timeline = vec![TimelineEntry {
            id: "markdown-reply".into(),
            kind: TimelineKind::Assistant,
            title: "Assistant".into(),
            body: r"# 集計レポート
## 処理の流れ
### 入力
#### 集計
##### 出力
###### 補足

- データ
  - 日別
    - 件数

| 日 | 件数 |
| --- | ---: |
| 月 | 2 |
| 火 | 4 |
| 水 | 6 |

> `count` の平均は [`mean`](https://example.org/mean) で求めます。

```mermaid
flowchart LR
    A[Input] --> B[Mean] --> C[Output]
```

$$
\frac{2+4+6}{3}=4
$$"
            .into(),
            ..TimelineEntry::default()
        }];
    }
}

fn history_error_scene(state: &mut State) {
    default_scene(state);
    state
        .timeline_pages
        .entry(state.selected_agent.clone())
        .or_default()
        .load = crate::state::TimelineLoad::Failed;
}

fn history_loading_scene(state: &mut State) {
    default_scene(state);
    let id = state.selected_agent.clone();
    if let Some(agent) = state.agent_mut(&state.selected_workspace.clone(), &id) {
        agent.timeline.clear();
    }
    state.timeline_pages.entry(id).or_default().load = crate::state::TimelineLoad::Loading;
}

fn scroll_to_bottom_scene(state: &mut State) {
    default_scene(state);
    state
        .timeline_pages
        .entry(state.selected_agent.clone())
        .or_default()
        .away = true;
}

fn timeline_find_scene(state: &mut State) {
    default_scene(state);
    let id = state.selected_agent.clone();
    let agent = state
        .agent_mut(&state.selected_workspace.clone(), &id)
        .unwrap();
    agent.timeline.last_mut().unwrap().body = "ブックマークの **アカウント条件** を修正しました。\n\n- フィルタに指定されたアカウントだけを返します。\n- アカウントが未指定の場合は全件を返します。".into();
    state.find_scene("アカウント");
}

fn timeline_outline_scene(state: &mut State) {
    default_scene(state);
    let id = state.selected_agent.clone();
    let page = state.timeline_pages.entry(id).or_default();
    page.prompts = (1..=12)
        .map(|seq| paseo_protocol::AgentTimelinePrompt {
            seq,
            timestamp: String::new(),
            turn_id: None,
            preview: if seq == 2 {
                "ブックマークの検索条件にアカウントと日付のフィルタを追加してください。".into()
            } else {
                format!("検索条件の確認 {seq}")
            },
        })
        .collect();
    page.outline.size = [960.0, 580.0];
    page.outline.hovered = Some(2);
}

fn new_workspace_form(state: &mut State) {
    *state = State::default();
    crate::sidebar_actions::new_workspace(state);
    let key = state.selected_composer_key().expect("workspace draft");
    composer::choose_workspace_isolation(state, &key, composer::WorkspaceIsolation::Worktree);
}

/// Plugins' items as fields of the screen and on the toolbar, with the list of one open.
fn new_workspace_form_plugin_items(state: &mut State) {
    use paseo_plugin_ui::ComposerSurface;
    new_workspace_form(state);
    let control = |props: serde_json::Value| NeutralNode::Element {
        component: HostComponentKind::ComposerControl,
        key: None,
        props: serde_json::from_value(props).expect("scene props"),
        style: Default::default(),
        accessibility_role: None,
        accessibility_label: None,
        events: Default::default(),
        children: vec![],
    };
    let icon = |name: &str| json!(paseo_plugin_ui::PluginIcon::Named(name.into()));
    let toggle = json!({"control": "toggle", "title": "Draft PR", "icon": icon("GitPullRequest"), "on": true});
    let issue = json!({
        "control": "combobox", "title": "Issue", "icon": icon("Bug"), "value": "2",
        "valueLabel": "PAS-2 Bookmarks", "options": [
            {"value": "1", "label": "PAS-1 Search", "description": "In progress"},
            {"value": "2", "label": "PAS-2 Bookmarks", "description": "Todo"},
        ],
    });
    let action = json!({"control": "action", "title": "Insert template", "icon": icon("FileText")});
    let shown = crate::plugin_composers::shown(state).expect("the draft's composer");
    let (_, target) = crate::plugin_composers::new_workspace(state).expect("the screen");
    let mut composer = crate::plugin_composer::ComposerSnapshot::default();
    let mut add = |surface: ComposerSurface, root: NeutralNode| {
        let tree = NeutralUiTree {
            panel_id: "item".into(),
            instance_id: 1,
            revision: 1,
            root,
            shortcuts: Default::default(),
        };
        composer.surfaces.insert(surface, Ok(tree.into()));
    };
    for (id, props) in [("draft", &toggle), ("issue", &issue)] {
        let (id, target) = (id.to_owned(), target.clone());
        let surface = ComposerSurface::NewWorkspace { id, target };
        add(surface, control(props.clone()));
    }
    for (id, props) in [("draft", toggle), ("issue", issue), ("template", action)] {
        let (id, composer) = (id.to_owned(), crate::plugin_composers::composer_id(&shown));
        add(ComposerSurface::Toolbar { id, composer }, control(props));
    }
    composer.new_workspace_items = ["draft", "issue"].map(str::to_owned).to_vec();
    composer.toolbar_items = ["draft", "issue", "template"].map(str::to_owned).to_vec();
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "issues".into(),
        composer,
        ..Default::default()
    }];
    state.open_menu = Some(ShellMenu::PluginControl);
    state.plugin_controls.open = Some(crate::plugin_composer::OpenControl {
        plugin_id: "issues".into(),
        surface: ComposerSurface::NewWorkspace {
            id: "issue".into(),
            target,
        },
        index: 0,
    });
}

fn new_workspace_form_ref_picker(state: &mut State) {
    new_workspace_form(state);
    let key = state.selected_composer_key().expect("workspace draft");
    let name = "feature/bookmarks";
    let form = composer::workspace_form_mut(state, &key).expect("workspace form");
    form.worktree.branch_name = name.into();
    let inputs = state
        .compose
        .branches
        .get_mut(&key)
        .expect("worktree inputs");
    inputs.name.text = name.into();
    inputs
        .validation
        .set(Err(format!("Branch '{name}' already exists")))
        .unwrap();
    inputs
        .suggestions
        .set(Ok(vec![
            "refs/remotes/origin/main".into(),
            "refs/heads/main".into(),
            name.into(),
            "release".into(),
        ]))
        .unwrap();
    state.open_menu = Some(ShellMenu::WorkspaceRef);
}

fn setup_scene(state: &mut State, failed: bool) {
    use paseo_protocol::{
        RequiredNullable, SetupCommandStatus, WorkspaceSetupSnapshot, WorkspaceSetupStatus,
        WorktreeSetupCommandSnapshot, WorktreeSetupDetail, WorktreeSetupKind,
    };

    *state = State::default();
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["workspaceSetupRun".to_owned()].into(),
        ..Default::default()
    });
    let workspace = state.selected_workspace().expect("mock workspace");
    let install = "Installed 146 packages.\n";
    let build = if failed {
        "Compiling application...\nsrc/main.ts:8: Cannot find module './config'.\n"
    } else {
        "Compiling application...\nBuild complete.\n"
    };
    let snapshot = WorkspaceSetupSnapshot {
        status: if failed {
            WorkspaceSetupStatus::Failed
        } else {
            WorkspaceSetupStatus::Completed
        },
        detail: WorktreeSetupDetail {
            kind: WorktreeSetupKind,
            worktree_path: workspace.path.clone(),
            branch_name: workspace.name.clone(),
            log: format!("{install}{build}"),
            commands: vec![
                WorktreeSetupCommandSnapshot {
                    index: 1,
                    command: "npm ci".into(),
                    cwd: workspace.path.clone(),
                    log: install.into(),
                    status: SetupCommandStatus::Completed,
                    exit_code: RequiredNullable::value(0.0),
                    duration_ms: Some(2450.0),
                },
                WorktreeSetupCommandSnapshot {
                    index: 2,
                    command: "npm run build".into(),
                    cwd: workspace.path.clone(),
                    log: build.into(),
                    status: if failed {
                        SetupCommandStatus::Failed
                    } else {
                        SetupCommandStatus::Completed
                    },
                    exit_code: RequiredNullable::value(if failed { 1.0 } else { 0.0 }),
                    duration_ms: Some(870.0),
                },
            ],
            truncated: None,
        },
        error: RequiredNullable(failed.then(|| "npm run build exited with code 1".into())),
        blocked_source: None,
    };
    state
        .setup
        .snapshots
        .insert(state.selected_workspace.clone(), snapshot);
    crate::state::open_setup_tab(state);
}

fn workspace_scripts_scene(state: &mut State) {
    use paseo_protocol::{
        RequiredNullable, WorkspaceScript, WorkspaceScriptHealth::*, WorkspaceScriptLifecycle::*,
        WorkspaceScriptType::*,
    };

    *state = State::default();
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["workspaceScriptManagement".to_owned()].into(),
        ..Default::default()
    });
    let script = |name: &str, kind, lifecycle, port, health| WorkspaceScript {
        script_name: name.into(),
        kind,
        hostname: "localhost".into(),
        port: RequiredNullable(port),
        local_proxy_url: Default::default(),
        public_proxy_url: Default::default(),
        proxy_url: None,
        tunnel: Default::default(),
        lifecycle,
        health: RequiredNullable(health),
        exit_code: None,
        terminal_id: None,
    };
    state.setup.scripts.insert(
        state.selected_workspace.clone(),
        vec![
            script("dev", Service, Running, Some(3000), Some(Healthy)),
            script("api", Service, Running, Some(8080), Some(Unhealthy)),
            script("preview", Service, Running, Some(4173), None),
            script("test", Script, Stopped, None, None),
        ],
    );
    state.open_menu = Some(ShellMenu::Scripts);
}

/// The daemon's answer to reading an open file.
pub(crate) fn load_file<'a>(
    state: &'a mut State,
    path: &str,
    content: &str,
) -> &'a mut crate::state::file_tab::Model {
    let key = (state.selected_workspace.clone(), path.to_owned());
    let cache = state.compose.image_cache.clone();
    let file = state.files.get_mut(&key).expect("open file");
    let content = paseo_protocol::FileExplorerFile {
        path: key.1,
        kind: "text".into(),
        encoding: "utf-8".into(),
        content: Some(content.to_owned()),
        mime_type: None,
        size: content.len() as _,
        modified_at: "2026-01-01T00:00:00Z".into(),
        revision: Some("1".into()),
    };
    let reply = crate::bridge::FileReply::Content(content);
    file.reply(Ok(reply), Some(&cache));
    file
}

const FILE_MARKDOWN: &str = "\
---
title: リリース計画
tags: [desktop, docs]
owner:
  name: Paseo
---
# リリース計画

`src/main.rs` を直してから、[手順](./steps.md) のとおりに進めます。

- [x] プレビューを追加
- [ ] リリースノートを書く

| 項目 | 状態 |
| --- | --- |
| 実装 | 完了 |

```rust
fn main() {
    println!(\"Hello, Paseo!\");
}
```
";

pub(crate) fn explorer_files(s: &mut State) {
    use crate::explorer::{Entry, Kind, Listing, ROOT};
    default_scene(s);
    s.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    s.server_info = Some(crate::state::ServerInfoView {
        features: ["fsEntryOps".into(), "fsEntryDuplicate".into()].into(),
        ..Default::default()
    });
    s.explorer_open = true;
    let m = s.explorer_model_mut();
    let entry = |path: &str, kind| Entry {
        name: path.rsplit('/').next().unwrap().into(),
        path: path.into(),
        kind,
        size: 0,
        modified_at: String::new(),
    };
    m.listings.insert(
        ROOT.into(),
        Listing::Loaded(vec![
            entry("docs", Kind::Directory),
            entry("src", Kind::Directory),
            entry("tests", Kind::Directory),
            entry(".gitignore", Kind::File),
            entry("Cargo.toml", Kind::File),
            entry("README.md", Kind::File),
        ]),
    );
    m.listings.insert(
        "src".into(),
        Listing::Loaded(vec![
            entry("src/lib.rs", Kind::File),
            entry("src/main.rs", Kind::File),
        ]),
    );
    m.expanded.insert("src".into());
    m.selected = Some("src/main.rs".into());
}

pub(crate) fn working_diff_scene(s: &mut State) {
    use paseo_protocol::checkout::{
        DiffFileStatus, DiffHunk, DiffLine,
        DiffLineType::{self, Add, Context, Header, Remove},
        ParsedDiffFile,
    };

    let hunk = |old_start, new_start, body: &[(DiffLineType, &str)]| {
        let old_count = body.iter().filter(|(kind, _)| *kind != Add).count() as f64;
        let new_count = body.iter().filter(|(kind, _)| *kind != Remove).count() as f64;
        let mut lines = vec![DiffLine {
            r#type: Header,
            content: format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"),
            tokens: None,
        }];
        lines.extend(body.iter().map(|&(kind, content)| DiffLine {
            r#type: kind,
            content: content.into(),
            tokens: None,
        }));
        DiffHunk {
            old_start,
            old_count,
            new_start,
            new_count,
            lines,
        }
    };
    let binary = ParsedDiffFile {
        path: "assets/icon.png".into(),
        old_path: None,
        is_new: false,
        is_deleted: false,
        additions: 0.,
        deletions: 0.,
        hunks: vec![],
        status: Some(DiffFileStatus::Binary),
    };
    explorer_files(s);
    s.select_explorer_tab(crate::explorer::ExplorerTab::Changes);
    s.explorer_model_mut().changes = Some(Ok(vec![
        ParsedDiffFile {
            path: "src/lib.rs".into(),
            is_new: true,
            additions: 1.,
            hunks: vec![hunk(0., 1., &[(Add, "pub const PORT: u16 = 8080;")])],
            status: None,
            ..binary.clone()
        },
        ParsedDiffFile {
            path: "src/main.rs".into(),
            additions: 2.,
            deletions: 2.,
            hunks: vec![
                hunk(
                    1.,
                    1.,
                    &[
                        (Remove, "const PORT: u16 = 3000;"),
                        (Add, "use paseo::PORT;"),
                    ],
                ),
                hunk(
                    24.,
                    24.,
                    &[
                        (Context, "fn main() {"),
                        (Remove, "    serve(3000);"),
                        (Add, "    serve(PORT);"),
                        (Context, "}"),
                    ],
                ),
            ],
            status: None,
            ..binary.clone()
        },
        ParsedDiffFile {
            path: "config/dev.env".into(),
            is_deleted: true,
            deletions: 1.,
            hunks: vec![hunk(1., 0., &[(Remove, "PORT=3000")])],
            status: None,
            ..binary.clone()
        },
        binary,
    ]));
    s.open_working_diff("src/lib.rs");
}

fn pull_request_scene(s: &mut State) {
    let check = |name: &str, status: &str| serde_json::json!({"name": name, "status": status, "url": "https://example.org/check"});
    let status = serde_json::from_value(serde_json::json!({
        "url": "https://github.com/example/app/pull/12", "title": "Filter bookmarks by account",
        "state": "open", "headRefName": "feature", "baseRefName": "main", "isMerged": false,
        "isDraft": false, "repoOwner": "example", "repoName": "app",
        "checks": [
            check("lint", "failure"),
            check("build", "pending"),
            check("test", "success"),
            check("docs", "success"),
            check("release", "skipped"),
        ]
    }))
    .unwrap();
    let id = s.selected_workspace.clone();
    let workspace = s.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
    workspace.pull_request = crate::bridge_sidebar::checkout_pr_hint(&status);
    s.explorer_open = true;
    s.select_explorer_tab(crate::explorer::ExplorerTab::PullRequest);
}

pub(crate) static SCENES: SceneTable = &[
    ("default", default_scene),
    ("external-link-prompt", |state| {
        crate::external_links::open(state, "vscode://file/Users/me/project/src/main.rs:12");
    }),
    ("split-panes", split_panes_scene),
    ("explorer-files", explorer_files),
    ("explorer-pull-request", pull_request_scene),
    ("explorer-changes", |s| {
        explorer_files(s);
        s.select_explorer_tab(crate::explorer::ExplorerTab::Changes);
        let modified = paseo_protocol::checkout::ParsedDiffFile {
            path: "src/main.rs".into(),
            old_path: None,
            is_new: false,
            is_deleted: false,
            additions: 12.,
            deletions: 3.,
            hunks: vec![],
            status: None,
        };
        s.explorer_model_mut().changes = Some(Ok(vec![
            modified.clone(),
            paseo_protocol::checkout::ParsedDiffFile {
                path: "tests/startup.rs".into(),
                is_new: true,
                additions: 28.,
                deletions: 0.,
                ..modified.clone()
            },
            paseo_protocol::checkout::ParsedDiffFile {
                path: "docs/setup.md".into(),
                is_deleted: true,
                additions: 0.,
                deletions: 17.,
                ..modified.clone()
            },
            paseo_protocol::checkout::ParsedDiffFile {
                path: "src/lib.rs".into(),
                old_path: Some("src/core.rs".into()),
                additions: 0.,
                deletions: 0.,
                ..modified
            },
        ]));
    }),
    ("working-diff", working_diff_scene),
    ("explorer-search", |s| {
        explorer_files(s);
        let m = s.explorer_model_mut();
        m.search = rune::TextEdit::new("src");
        m.matches = ["src", "src/lib.rs", "src/main.rs"]
            .into_iter()
            .map(|path| m.entry(path).unwrap().clone())
            .collect();
    }),
    ("file-tab", |s| {
        explorer_files(s);
        s.explorer_press_row("src/main.rs");
        let file = load_file(
            s,
            "src/main.rs",
            "fn main() {\n    println!(\"Hello!\");\n}\n",
        );
        file.edit = rune::TextEdit::new("fn main() {\n    println!(\"Hello, Paseo!\");\n}\n");
    }),
    ("file-markdown", |s| {
        explorer_files(s);
        let path = "docs/plan.md";
        s.open_file_tab(path);
        load_file(s, path, FILE_MARKDOWN);
    }),
    ("explorer-rename", |s| {
        explorer_files(s);
        s.explorer_begin_rename("src/main.rs");
    }),
    ("session-streaming", session_streaming_scene),
    ("timeline-lightbox", timeline_lightbox),
    ("timeline-image", timeline_image),
    ("timeline-history-error", history_error_scene),
    ("timeline-initial-loading", history_loading_scene),
    ("timeline-scroll-to-bottom", scroll_to_bottom_scene),
    ("timeline-find", timeline_find_scene),
    ("timeline-outline", timeline_outline_scene),
    ("timeline-tools", timeline_tools_scene),
    ("timeline-cards", timeline_cards_scene),
    ("timeline-thinking", timeline_thinking_scene),
    ("timeline-collapsed-turn", timeline_collapsed_turn_scene),
    ("timeline-long-prompt", timeline_long_prompt_scene),
    ("timeline-peer-message", timeline_peer_message_scene),
    ("turn-stats", turn_stats_scene),
    ("context-details", context_details_scene),
    ("pending-permission", pending_permission_scene),
    ("plugin-counter", plugin_counter_scene),
    ("live-plugin-panel", live_plugin_panel_scene),
    ("plugin-provider-icons", plugin_provider_icons_scene),
    ("plugin-greeting-screen", plugin_greeting_screen_scene),
    ("plugin-footer", plugin_footer_scene),
    ("plugin-sidebar-popover", plugin_sidebar_popover_scene),
    ("plugin-sidebar-view", plugin_sidebar_view_scene),
    ("browser", |state| {
        default_scene(state);
        state.open_browser_tab(Some("https://example.org/docs".to_owned()));
    }),
    ("disconnected", disconnected_scene),
    ("visible-error", visible_error_scene),
    ("onboarding", |state| {
        default_scene(state);
        state.projects.clear();
        state.onboarding = crate::state::Onboarding::Appearance;
    }),
    ("settings", settings_scene),
    ("settings-plugin-theme", plugin_theme_scene),
    ("settings-host-picker", host_picker_scene),
    ("settings-connected-hosts", connected_hosts_scene),
    ("settings-add-host", add_host_scene),
    ("settings-add-host-direct", add_host_direct_scene),
    ("settings-add-host-link", add_host_link_scene),
    ("settings-devices", settings_devices_scene),
    ("settings-devices-access", settings_devices_access_scene),
    ("settings-devices-invite", settings_devices_invite_scene),
    (
        "settings-devices-invite-link",
        settings_devices_invite_link_scene,
    ),
    ("settings-mcp-server", settings_mcp_server_scene),
    ("settings-mcp-server-connect", |state| {
        settings_mcp_server_scene(state);
        let app = crate::mcp_apps::ConnectApp::Codex;
        state.open_mcp_sheet(crate::state::McpSheet::Connect(Some(app)));
    }),
    ("mcp-server-approval", |state| {
        settings_mcp_server_scene(state);
        state.review_mcp_sign_in("waiting".into());
        state.page = crate::state::Page::default();
    }),
    ("host-refusal", host_refusal_scene),
    ("settings-agent-profiles", settings_agent_profiles_scene),
    ("settings-remote-daemon", |s| {
        remote_settings_scene(s, SettingsSection::Daemon);
    }),
    ("settings-remote-projects", |s| {
        remote_settings_scene(s, SettingsSection::Projects);
    }),
    ("settings-remote-plugins", |s| {
        remote_settings_scene(s, SettingsSection::Plugins);
    }),
    ("provider-detail", provider_detail_scene),
    ("provider-account", provider_account_scene),
    ("settings-plugins", settings_plugins_scene),
    ("history", history_scene),
    ("schedules-empty", schedules_empty),
    ("schedules-list", schedules_list),
    ("schedules-mixed", schedules_mixed),
    ("schedules-form", schedules_form),
    ("schedules-ended", schedules_ended),
    ("schedules-details", schedules_details),
    ("schedules-logs", schedules_logs),
    ("command-center", command_center_scene),
    ("command-center-plugins", command_center_plugins),
    ("command-center-archived", command_center_archived),
    ("import-session", crate::import_session_view::scene),
    ("composer-attachments", composer_attachments_scene),
    ("composer-workspace-file", |state| {
        default_scene(state);
        state.explorer_add_to_chat("src/main.rs");
    }),
    ("quit-unsaved", |state| {
        default_scene(state);
        crate::state::file_tab::open_dirty_file(state, "src/main.rs");
        crate::tab_menu::request_quit(state);
    }),
    ("update-ready", |state| {
        default_scene(state);
        crate::updates::flow::ready_scene(state);
    }),
    ("composer-forge-picker", composer_forge_picker_scene),
    ("composer-autocomplete", composer_autocomplete_scene),
    ("composer-tracks", composer_tracks_scene),
    ("composer-plugin-popover", composer_plugin_popover_scene),
    ("header-plugin-buttons", header_plugin_buttons_scene),
    ("composer-plugin-tooltip", composer_plugin_tooltip_scene),
    ("file-panel-picker", crate::file_panels::scene),
    ("composer-subagents", composer_subagents_scene),
    ("composer-queue", composer_queue_scene),
    ("composer-provider-switch", |state| {
        default_scene(state);
        composer::provider_switch::scene(state);
    }),
    ("composer-cancelling", composer_cancelling_scene),
    ("provider-toast", provider_toast_scene),
    ("model-menu", model_menu_scene),
    ("mode-menu", mode_menu_scene),
    ("git-menu", |state| {
        *state = State::default();
        state.open_menu = Some(ShellMenu::Git);
    }),
    ("sidebar-row-menu", sidebar_row_menu),
    ("sidebar-display-menu", sidebar_display_menu),
    ("sidebar-badges", sidebar_badges),
    ("sidebar-label-create", sidebar_label_create),
    ("sidebar-selection", sidebar_selection),
    ("sidebar-archived", sidebar_archived),
    ("archive-confirm", archive_confirm),
    ("add-project", crate::view::add_project::scene),
    ("new-workspace-form", new_workspace_form),
    (
        "new-workspace-form-plugin-items",
        new_workspace_form_plugin_items,
    ),
    (
        "new-workspace-form-ref-picker",
        new_workspace_form_ref_picker,
    ),
    ("setup-completed", |state| setup_scene(state, false)),
    ("setup-failed", |state| setup_scene(state, true)),
    ("workspace-scripts", workspace_scripts_scene),
];

fn composer_forge_picker_scene(state: &mut State) {
    use composer::search::{self, Items, Source};
    *state = State::default();
    state.forge_search = true;
    let cwd = state.selected_workspace().unwrap().path.clone();
    search::open(state, Source::Forge(cwd));
    let items = serde_json::from_value(json!([
        {"kind":"issue","number":150,"title":"メッセージにイシューを添付する","state":"OPEN","url":"https://example.org/issues/150","body":null,"labels":[]},
        {"kind":"change_request","number":147,"title":"再接続時にアップロードを再試行","state":"MERGED","url":"https://example.org/pull/147","body":null,"labels":[]},
        {"kind":"issue","number":136,"title":"検索結果のキーボード操作","state":"CLOSED","url":"https://example.org/issues/136","body":null,"labels":[]}
    ])).unwrap();
    state.compose.picker.resources.as_mut().unwrap().results = Some(Ok(Items::Forge(items)));
}
