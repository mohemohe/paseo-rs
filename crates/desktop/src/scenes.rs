//! Deterministic scenes exposed to Rune's headless tooling.
//!
//! Scene functions mutate only the mock UI model. They never start services, wait on
//! clocks, spawn child processes, or construct daemon/plugin runtime objects.

use std::collections::BTreeMap;

use paseo_plugin_ui::{ComposerPillContribution, HostComponentKind, NeutralNode, NeutralUiTree};
use paseo_protocol::{AgentMetric, AgentMetricTone};
use serde_json::{Value, json};

use crate::composer::{self, AttachmentKind, ComposerAttachment, UploadStatus, UploadedFile};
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
    *state = State::default();
}

pub(crate) fn session_streaming_scene(state: &mut State) {
    *state = State::default();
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
    *state = State::default();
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
        error: None,
        last_shutdown_cleanup_invoked: false,
        panels: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        attachment_sources: Vec::new(),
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
            })
            .collect(),
    }];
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
    *state = State::default();
    state.open_menu = Some(ShellMenu::ComposerModel);
}

/// The permission mode selector with an empty search field.
fn mode_menu_scene(state: &mut State) {
    *state = State::default();
    state.open_menu = Some(ShellMenu::ComposerMode);
}

pub(crate) fn pending_permission_scene(state: &mut State) {
    *state = State::default();
    let request = sample_permission(state);
    let workspace_id = request.workspace_id.clone();
    let agent_id = request.agent_id.clone();
    state.append_permission_tool_entry(&request);
    state.pending_permission = Some(request);
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::WaitingForPermission);
}

pub(crate) fn plugin_counter_scene(state: &mut State) {
    *state = State::default();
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
    *state = State::default();
    open_settings(state);
}

/// Settings → プラグイン with a second plugin that failed to load, and a log tail for the
/// selected plugin.
pub(crate) fn settings_plugins_scene(state: &mut State) {
    *state = State::default();
    state.plugins.push(PluginInstallation {
        id: "scratch-notes".to_owned(),
        title: "Scratch notes".to_owned(),
        version: "1.0.0".to_owned(),
        source: "plugins/scratch-notes".to_owned(),
        enabled: true,
        status: PluginStatus::Failed,
        directory: "plugins/scratch-notes".to_owned(),
        error: Some("server entry failed to load: SyntaxError: Unexpected token (3:14)".to_owned()),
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
    *state = State::default();
    state.connection = ConnectionStatus::Disconnected {
        reason: "daemon socket unavailable (mock)".to_owned(),
    };
    state.visible_error = Some(VisibleError {
        title: "Connection unavailable".to_owned(),
        message: "The shell is showing deterministic disconnected state. No reconnect loop or daemon probe is running.".to_owned(),
    });
}

pub(crate) fn visible_error_scene(state: &mut State) {
    *state = State::default();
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
    }
}

pub(crate) fn live_plugin_panel_scene(state: &mut State) {
    *state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Disconnected {
        reason: "headless neutral-tree fixture; no daemon is running".to_owned(),
    };
    let workspace_id = state.selected_workspace.clone();
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "local-example".to_owned(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        panels: vec![PluginWorkspacePanelSnapshot {
            plugin_id: "local-example".to_owned(),
            panel_id: "counter".to_owned(),
            workspace_id,
            title: "Plugin counter".to_owned(),
            tree: Some(live_counter_tree(1, 0, 1)),
            error: None,
        }],
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        attachment_sources: Vec::new(),
        composer_pills: Vec::new(),
    }];
    open_plugin_panel_tab(state, "local-example", "counter");
}

/// 履歴 beside the sidebar, read from the mock agents.
pub(crate) fn history_scene(state: &mut State) {
    *state = State::default();
    crate::sidebar_actions::open_history(state);
    state.history_controls.scene_now_ms = crate::sidebar_model::iso_millis("2026-12-15T12:00:00Z");
    state.history_controls.offset_minutes = 0;
    state.history_controls.next = Some("more".into());
    if let crate::state::HistoryState::Loaded(entries) = &mut state.history {
        entries.sort_by_key(|entry| entry.archived);
        let archived = entries.pop().expect("archived mock agent");
        entries.truncate(3);
        entries.push(archived);
        for (entry, day) in entries.iter_mut().zip([15, 15, 14, 10]) {
            entry.updated = format!("2026-12-{day}T09:00:00Z");
        }
    }
}

/// The 検索 overlay (⌘K) over the default shell.
pub(crate) fn command_center_scene(state: &mut State) {
    *state = State::default();
    crate::sidebar_actions::toggle_command_center(state);
}

/// The top of the default turn: its prompt, the tool-call summary rows with the edits' summary
/// expanded into its calls and the first edit's diff open (the reply after them is left out,
/// so the rows are on screen).
pub(crate) fn timeline_tools_scene(state: &mut State) {
    *state = State::default();
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    if let Some(agent) = state.agent_mut(&workspace_id, &agent_id) {
        agent.timeline.retain(|entry| entry.id != "entry-2");
    }
    crate::state::toggle_timeline_row(state, "work-entry-1-edit-a");
    crate::state::toggle_timeline_row(state, "entry-1-edit-a");
}

/// A collapsed thought inside the open read group and a standalone thought
/// expanded far enough to show plain text wrapping across lines.
pub(crate) fn timeline_thinking_scene(state: &mut State) {
    *state = State::default();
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

/// The default turn with its provider-reported metrics and the stats card open.
pub(crate) fn turn_stats_scene(state: &mut State) {
    *state = State::default();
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

fn sidebar_row_menu(state: &mut State) {
    *state = State::default();
    crate::sidebar_actions::open_row_menu(state, "ws-paseo", None);
    crate::sidebar_labels::scene(state, "ws-paseo", false);
}

fn sidebar_label_create(state: &mut State) {
    *state = State::default();
    crate::sidebar_actions::open_row_menu(state, "ws-paseo", None);
    crate::sidebar_labels::scene(state, "ws-paseo", true);
}

fn sidebar_selection(state: &mut State) {
    *state = State::default();
    crate::sidebar_labels::scene(state, "ws-paseo", false);
    crate::sidebar_archive::press(state, "ws-paseo", true);
    crate::sidebar_archive::press(state, "ws-plugins", false);
}

fn archive_confirm(state: &mut State) {
    *state = State::default();
    crate::sidebar_archive::scene(state);
}

fn timeline_lightbox(state: &mut State) {
    *state = State::default();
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
    state.compose.lightbox = Some(composer::Lightbox::Ready(
        state.compose.image_cache.rgba(64, 36, pixels),
    ));
}

fn commit_dialog(state: &mut State) {
    *state = State::default();
    if let Some(workspace) = state
        .workspaces
        .iter_mut()
        .find(|ws| ws.id == state.selected_workspace)
    {
        workspace.git.get_or_insert_default().is_dirty = true;
    }
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["checkoutCommitPaths".to_owned()].into(),
        ..Default::default()
    });
    crate::sidebar_actions::run_git_action(state, crate::state::GitAction::Commit);
    let Some(MockOutgoingAction::CommitDiffRequested { request_id, .. }) =
        state.outgoing_actions.last()
    else {
        return;
    };
    let request_id = request_id.clone();
    let files = [
        ("src/bookmarks/filter.rs", 'M', 12, 4, true),
        ("tests/bookmarks.rs", 'A', 36, 0, true),
        ("src/bookmarks/query.rs", 'R', 3, 1, true),
        ("docs/legacy.md", 'D', 0, 18, false),
    ]
    .into_iter()
    .map(
        |(path, marker, additions, deletions, selected)| crate::commit::File {
            old_path: None,
            path: path.into(),
            marker,
            additions,
            deletions,
            selected,
        },
    )
    .collect();
    crate::commit::receive(state, &request_id, Ok(files));
}

pub(crate) static SCENES: SceneTable = &[
    ("default", default_scene),
    ("session-streaming", session_streaming_scene),
    ("timeline-lightbox", timeline_lightbox),
    ("timeline-tools", timeline_tools_scene),
    ("timeline-thinking", timeline_thinking_scene),
    ("turn-stats", turn_stats_scene),
    ("pending-permission", pending_permission_scene),
    ("plugin-counter", plugin_counter_scene),
    ("live-plugin-panel", live_plugin_panel_scene),
    ("disconnected", disconnected_scene),
    ("visible-error", visible_error_scene),
    ("onboarding", |state| {
        *state = State::default();
        state.projects.clear();
        state.onboarding = crate::state::Onboarding::Appearance;
    }),
    ("settings", settings_scene),
    ("settings-plugins", settings_plugins_scene),
    ("history", history_scene),
    ("command-center", command_center_scene),
    ("composer-attachments", composer_attachments_scene),
    ("composer-forge-picker", composer_forge_picker_scene),
    ("composer-autocomplete", composer_autocomplete_scene),
    ("composer-tracks", composer_tracks_scene),
    ("composer-queue", composer_queue_scene),
    ("composer-cancelling", composer_cancelling_scene),
    ("model-menu", model_menu_scene),
    ("mode-menu", mode_menu_scene),
    ("sidebar-row-menu", sidebar_row_menu),
    ("sidebar-label-create", sidebar_label_create),
    ("sidebar-selection", sidebar_selection),
    ("archive-confirm", archive_confirm),
    ("commit-dialog", commit_dialog),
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
