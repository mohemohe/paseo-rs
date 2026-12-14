//! Composer model tests: draft config, control changes, the attachment lifecycle, the
//! composer's keys, paste and pills, and the toolbar's density.

use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::ComposerPillContribution;
use rune::{ClipboardContent, ClipboardImage, Env, Key, KeyEvent, Mods, Runtime};

use super::*;
use crate::state::{
    ConnectionStatus, PluginRuntimeSnapshot, close_workspace_tab, open_new_agent_tab,
    select_workspace_tab,
};
use crate::view;

fn runtime(state: State) -> Runtime<State> {
    Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0))
}

/// The mock state switched to live mode with a connected bridge whose commands `received`
/// collects.
fn live_state() -> (State, Receiver<BridgeCommand>) {
    let mut state = State::default();
    let (commands, received) = channel();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    state.connection = ConnectionStatus::Connected {
        endpoint: "127.0.0.1:0".to_owned(),
    };
    (state, received)
}

fn drain(received: &Receiver<BridgeCommand>) -> Vec<BridgeCommand> {
    received.try_iter().collect()
}

fn view_of(state: &State) -> ControlsView {
    controls_view(state).expect("the selected composer has controls")
}

#[test]
fn draft_holds_its_controls_and_creates_the_agent_with_them() {
    let mut rt = runtime(State::default());
    rt.update(|state, _| open_new_agent_tab(state));
    let key = rt.state.selected_composer_key().expect("draft key");
    assert!(key.is_draft());
    assert!(matches!(view_of(&rt.state).target, ControlTarget::Draft(_)));

    rt.update(|state, _| {
        apply_change(
            state,
            ConfigChange::Model(Some("claude-sonnet-5-5".to_owned())),
        );
        apply_change(state, ConfigChange::Thinking(Some("high".to_owned())));
        apply_change(state, ConfigChange::Mode("plan".to_owned()));
        toggle_option(state, "ultracode");
    });
    let view = view_of(&rt.state);
    assert_eq!(view.model_id.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(view.model_label, "Sonnet 5.5");
    assert_eq!(view.thinking_id.as_deref(), Some("high"));
    assert_eq!(view.mode_id.as_deref(), Some("plan"));
    // Sonnet has no Fast mode; Ultracode is on.
    assert!(!view.toggles.iter().any(|toggle| toggle.key == "fast_mode"));
    assert!(
        view.toggles
            .iter()
            .any(|toggle| toggle.key == "ultracode" && toggle.value)
    );
    // A draft's change never reaches the daemon.
    assert!(
        !rt.state
            .outgoing_actions
            .iter()
            .any(|action| matches!(action, MockOutgoingAction::AgentConfigChanged { .. }))
    );

    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("draft prompt".to_owned());
    });
    rt.update(submit);

    let created = rt
        .state
        .outgoing_actions
        .iter()
        .find_map(|action| match action {
            MockOutgoingAction::AgentCreateRequested {
                workspace_id,
                prompt,
                model,
                mode_id,
                thinking_option_id,
                options,
            } => Some((
                workspace_id.clone(),
                prompt.clone(),
                model.clone(),
                mode_id.clone(),
                thinking_option_id.clone(),
                options.clone(),
            )),
            _ => None,
        });
    let (workspace_id, prompt, model, mode_id, thinking, options) =
        created.expect("an agent create request");
    assert_eq!(workspace_id, key.workspace_id);
    assert_eq!(prompt, "draft prompt");
    assert_eq!(model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(mode_id.as_deref(), Some("plan"));
    assert_eq!(thinking.as_deref(), Some("high"));
    assert_eq!(options, BTreeMap::from([("ultracode".to_owned(), true)]));

    // The new agent is selected, the draft tab closed and the draft forgotten.
    assert_eq!(rt.state.selected_agent, "agent-new-1");
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);
    assert!(!rt.state.compose.drafts.contains_key(&key));
    let agent = rt.state.selected_agent().expect("created agent");
    assert_eq!(agent.config.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(rt.state.composer.text, "");
}

#[test]
fn draft_model_change_drops_an_effort_the_new_model_lacks() {
    let mut rt = runtime(State::default());
    rt.update(|state, _| {
        open_new_agent_tab(state);
        apply_change(
            state,
            ConfigChange::Model(Some("claude-haiku-5-5".to_owned())),
        );
        apply_change(state, ConfigChange::Thinking(Some("off".to_owned())));
    });
    assert_eq!(view_of(&rt.state).thinking_id.as_deref(), Some("off"));
    rt.update(|state, _| {
        apply_change(
            state,
            ConfigChange::Model(Some("claude-opus-5-5".to_owned())),
        );
    });
    // Opus offers no "off": the draft falls back to the model's default effort.
    assert_eq!(view_of(&rt.state).thinking_id.as_deref(), Some("medium"));
}

#[test]
fn mock_control_change_records_the_action_and_commits_it() {
    let mut state = State::default();
    apply_change(&mut state, ConfigChange::Mode("plan".to_owned()));
    toggle_option(&mut state, "fast_mode");
    assert!(state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::AgentConfigChanged { agent_id, change: ConfigChange::Mode(mode) }
            if agent_id == "agent-claude" && mode == "plan"
    )));
    let agent = state.selected_agent().expect("selected agent");
    assert_eq!(agent.config.mode_id.as_deref(), Some("plan"));
    assert!(
        agent
            .config
            .toggles
            .iter()
            .any(|toggle| toggle.key == "fast_mode" && toggle.value)
    );
}

#[test]
fn live_control_change_is_optimistic_and_reverts_on_a_refusal() {
    let (mut state, received) = live_state();
    assert_eq!(view_of(&state).mode_id.as_deref(), Some("auto"));

    apply_change(&mut state, ConfigChange::Mode("plan".to_owned()));
    let seq = match drain(&received).as_slice() {
        [
            BridgeCommand::SetAgentConfig {
                agent_id,
                provider,
                seq,
                change: ConfigChange::Mode(mode),
            },
        ] => {
            assert_eq!(agent_id, "agent-claude");
            assert_eq!(provider, PROVIDER_CLAUDE);
            assert_eq!(mode, "plan");
            *seq
        }
        other => panic!("expected one SetAgentConfig, got {other:?}"),
    };
    // Shown at once, not yet committed to the agent.
    assert_eq!(view_of(&state).mode_id.as_deref(), Some("plan"));
    assert_eq!(
        state
            .selected_agent()
            .expect("agent")
            .config
            .mode_id
            .as_deref(),
        Some("auto")
    );

    finish_config_change(
        &mut state,
        "agent-claude",
        seq,
        Some("Mode not supported".to_owned()),
        None,
    );
    assert_eq!(view_of(&state).mode_id.as_deref(), Some("auto"));
    let error = state.visible_error.take().expect("a visible error");
    assert_eq!(error.title, "設定を変更できませんでした");
    assert_eq!(error.message, "Mode not supported");

    // An accepted change is committed, and its notice shown.
    apply_change(&mut state, ConfigChange::Thinking(Some("max".to_owned())));
    let seq = match drain(&received).as_slice() {
        [BridgeCommand::SetAgentConfig { seq, .. }] => *seq,
        other => panic!("expected one SetAgentConfig, got {other:?}"),
    };
    finish_config_change(
        &mut state,
        "agent-claude",
        seq,
        None,
        Some(ProviderNotice {
            level: crate::timeline::NoticeLevel::Warning,
            message: "Thinking level applies next turn".to_owned(),
        }),
    );
    assert!(state.visible_error.is_none());
    assert!(state.compose.overlays.is_empty());
    assert_eq!(
        state
            .selected_agent()
            .expect("agent")
            .config
            .thinking_option_id
            .as_deref(),
        Some("max")
    );
    assert_eq!(
        selected_notice(&state),
        Some("Thinking level applies next turn")
    );
}

/// Upstream shows a provider notice as a toast: only for its agent, and only for a while (a
/// warning five seconds).
#[test]
fn a_provider_notice_shows_on_its_agents_composer_for_a_while() {
    let (state, _received) = live_state();
    let mut rt = runtime(state);
    let agent_id = rt.state.selected_agent.clone();
    rt.update(move |state, _| {
        finish_config_change(
            state,
            &agent_id,
            999,
            None,
            Some(ProviderNotice {
                level: crate::timeline::NoticeLevel::Warning,
                message: "Thinking level applies next turn".to_owned(),
            }),
        );
    });
    assert_eq!(
        selected_notice(&rt.state),
        Some("Thinking level applies next turn")
    );
    rt.frame(0.0);
    assert!(rt.find("composer-notice").is_some());

    // Another composer does not show it.
    rt.update(|state, _| open_new_agent_tab(state));
    assert_eq!(selected_notice(&rt.state), None);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("composer-notice").is_none());
    rt.update(|state, _| {
        let tab = state.active_tab.clone();
        if let crate::state::ActiveTab::Other(tab) = tab {
            crate::state::close_workspace_tab(state, &tab);
        }
    });
    assert!(selected_notice(&rt.state).is_some());

    // It goes five seconds after it is first seen.
    rt.update(|state, tx| {
        expire_notice(state, 100.0, tx);
    });
    rt.update(|state, tx| {
        expire_notice(state, 104.9, tx);
    });
    assert!(selected_notice(&rt.state).is_some());
    rt.update(|state, tx| {
        expire_notice(state, 105.0, tx);
    });
    assert!(rt.state.compose.notices.is_empty());
    rt.frame(2.0 / 60.0);
    assert!(rt.find("composer-notice").is_none());
}

#[test]
fn disconnect_reverts_pending_changes_and_fails_uploads() {
    let (mut state, received) = live_state();
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, b"notes").expect("write file");

    toggle_option(&mut state, "ultracode");
    add_paths(&mut state, std::slice::from_ref(&file));
    assert_eq!(drain(&received).len(), 2);
    assert!(
        view_of(&state)
            .toggles
            .iter()
            .any(|toggle| toggle.key == "ultracode" && toggle.value)
    );

    fail_in_flight(&mut state, "socket closed");
    assert!(
        view_of(&state)
            .toggles
            .iter()
            .any(|toggle| toggle.key == "ultracode" && !toggle.value)
    );
    let key = state.selected_composer_key().expect("key");
    let attachment = &state.compose.attachments[&key][0];
    assert!(
        attachment
            .failed()
            .is_some_and(|message| message.contains("socket closed"))
    );
    assert!(state.visible_error.is_some());
    assert!(!can_send(&state));
}

#[test]
fn attachment_lifecycle_upload_send_and_clear() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let dir = tempfile::tempdir().expect("temp dir");
    let log = dir.path().join("daemon.log");
    std::fs::write(&log, b"line 1\nline 2\n").expect("write log");
    let png = dir.path().join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n").expect("write png");

    let (log_path, png_path) = (log.clone(), png.clone());
    rt.update(move |state, _| add_paths(state, &[log_path, png_path]));
    let key = rt.state.selected_composer_key().expect("key");
    let attachments = rt.state.compose.attachments[&key].clone();
    assert_eq!(attachments.len(), 2);
    assert_eq!(attachments[0].name, "daemon.log");
    assert_eq!(attachments[0].mime_type, "text/plain");
    assert!(attachments[0].is_uploading());
    assert!(matches!(attachments[1].kind, AttachmentKind::Image(_)));
    assert_eq!(attachments[1].mime_type, "image/png");
    let upload_id = match drain(&received).as_slice() {
        [
            BridgeCommand::UploadFile {
                attachment_id,
                path,
                file_name,
                mime_type,
            },
        ] => {
            assert_eq!(path, &log);
            assert_eq!(file_name, "daemon.log");
            assert_eq!(mime_type, "text/plain");
            *attachment_id
        }
        other => panic!("expected one UploadFile (images are not uploaded), got {other:?}"),
    };
    // Nothing can be sent while a file uploads.
    assert!(!can_send(&rt.state));

    let uploaded = UploadedFile {
        id: "upload_1".to_owned(),
        file_name: "daemon.log".to_owned(),
        mime_type: "text/plain".to_owned(),
        size: 14,
        path: "/home/uploads/upload_1/daemon.log".to_owned(),
    };
    let result = uploaded.clone();
    rt.update(move |state, _| upload_finished(state, upload_id, Ok(result)));
    assert!(can_send(&rt.state), "attachments alone can be sent");

    rt.update(submit);
    let (send_id, message_id) = match drain(&received).as_slice() {
        [BridgeCommand::SendMessage(message)] => {
            assert_eq!(message.agent_id, "agent-claude");
            assert_eq!(message.text, "");
            assert_eq!(message.attachments, vec![uploaded.clone()]);
            assert_eq!(message.images.len(), 1);
            assert_eq!(message.images[0].mime_type, "image/png");
            assert!(matches!(&message.images[0].source, ImageSource::Path(path) if path == &png));
            (
                message.send_id.expect("a composer send"),
                message.message_id.clone(),
            )
        }
        other => panic!("expected one SendMessage, got {other:?}"),
    };
    assert!(!rt.state.compose.attachments.contains_key(&key));
    // The sent message shows as a pending row with its attachments until the timeline has it.
    let row_key = format!("pending-message-{message_id}");
    rt.frame(0.0);
    assert!(rt.find(&row_key).is_some());
    assert_eq!(rt.state.compose.thumbnails.len(), 1);
    rt.update(move |state, _| message_send_finished(state, send_id, true));
    rt.frame(1.0 / 60.0);
    assert!(rt.find(&row_key).is_some(), "accepted, not yet recorded");

    let recorded = message_id.clone();
    rt.update(move |state, _| {
        let agent = state
            .agent_by_id_mut("agent-claude")
            .expect("the selected agent");
        agent.timeline.push(crate::state::TimelineEntry {
            id: "agent-claude-recorded".to_owned(),
            kind: TimelineKind::User,
            title: "You".to_owned(),
            client_message_id: Some(recorded),
            ..crate::state::TimelineEntry::default()
        });
        forget_recorded_sends(state);
    });
    rt.frame(2.0 / 60.0);
    assert!(rt.find(&row_key).is_none());
    assert!(rt.find("timeline-entry-agent-claude-recorded").is_some());
    assert!(rt.state.compose.thumbnails.is_empty());
}

#[test]
fn failed_upload_blocks_sending_until_removed() {
    let (mut state, received) = live_state();
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("big.bin");
    std::fs::write(&file, b"data").expect("write file");
    add_paths(&mut state, std::slice::from_ref(&file));
    let id = match drain(&received).as_slice() {
        [BridgeCommand::UploadFile { attachment_id, .. }] => *attachment_id,
        other => panic!("expected one UploadFile, got {other:?}"),
    };
    state
        .selected_composer_mut()
        .replace_text("look at this".to_owned());

    upload_finished(&mut state, id, Err("Upload too large".to_owned()));
    let error = state.visible_error.take().expect("a visible error");
    assert_eq!(error.message, "big.bin: Upload too large");
    assert!(!can_send(&state));

    remove_attachment(&mut state, id);
    assert!(state.compose.attachments.is_empty());
    assert!(can_send(&state));
}

#[test]
fn missing_files_and_non_images_are_refused_visibly() {
    let mut state = State::default();
    add_paths(
        &mut state,
        &[PathBuf::from("/nonexistent/paseo-composer-test")],
    );
    assert!(state.visible_error.take().is_some());
    assert!(state.compose.attachments.is_empty());

    // Mock mode stores a file at once, as if uploaded.
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("a.txt");
    std::fs::write(&file, b"x").expect("write file");
    add_paths(&mut state, std::slice::from_ref(&file));
    let key = state.selected_composer_key().expect("key");
    assert!(matches!(
        &state.compose.attachments[&key][0].kind,
        AttachmentKind::File { status: UploadStatus::Uploaded(file), .. } if file.file_name == "a.txt"
    ));
}

#[test]
fn live_draft_send_creates_the_agent_and_selects_it_once_listed() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| {
        open_new_agent_tab(state);
        apply_change(
            state,
            ConfigChange::Model(Some("claude-fable-5-2".to_owned())),
        );
    });
    let key = rt.state.selected_composer_key().expect("draft key");
    // The draft asks the daemon for the model's toggles (provider.controls.list).
    let query = drain(&received)
        .into_iter()
        .filter_map(|command| match command {
            BridgeCommand::FetchDraftControls(query) => Some(query),
            _ => None,
        })
        .next_back()
        .expect("a draft controls query");
    assert_eq!(query.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(query.draft_id, key.agent_id);
    assert!(
        view_of(&rt.state).toggles.is_empty(),
        "no toggles until listed"
    );
    rt.update(move |state, _| {
        draft_controls_loaded(
            state,
            &query.workspace_id,
            &query.draft_id,
            query.model.clone(),
            mock_controls(query.model.as_deref()),
        );
        toggle_option(state, "fast_mode");
        state
            .selected_composer_mut()
            .replace_text("build the feature".to_owned());
    });
    drain(&received);

    rt.update(submit);
    let request = match drain(&received).as_slice() {
        [BridgeCommand::CreateAgent(request)] => request.clone(),
        other => panic!("expected one CreateAgent, got {other:?}"),
    };
    assert_eq!(request.workspace_id, key.workspace_id);
    assert_eq!(request.draft_id, key.agent_id);
    assert_eq!(request.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(request.mode_id.as_deref(), Some("auto"));
    assert_eq!(request.prompt, "build the feature");
    assert_eq!(
        request.options,
        BTreeMap::from([("fast_mode".to_owned(), true)])
    );
    assert!(rt.state.compose.creating.contains_key(&key));
    assert!(!can_send(&rt.state), "a draft is sent once");

    let workspace_id = key.workspace_id.clone();
    let draft_id = key.agent_id.clone();
    rt.update(move |state, _| agent_created(state, &workspace_id, &draft_id, "agent-live-new"));
    assert!(rt.state.compose.creating.is_empty());
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);
    assert!(rt.state.compose.pending_selection.is_some());

    // The directory lists the agent: it is selected.
    let workspace_id = key.workspace_id.clone();
    rt.update(move |state, _| {
        if let Some(workspace) = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
        {
            workspace.agents.push(AgentSession {
                id: "agent-live-new".to_owned(),
                ..AgentSession::default()
            });
        }
        select_pending_agent(state);
    });
    assert_eq!(rt.state.selected_agent, "agent-live-new");
    assert!(rt.state.compose.pending_selection.is_none());
}

#[test]
fn failed_creation_keeps_the_draft() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().expect("draft key");
    state
        .compose
        .creating
        .insert(key.clone(), Creation::default());
    drain(&received);
    agent_create_failed(
        &mut state,
        &key.workspace_id,
        &key.agent_id,
        "no such workspace".to_owned(),
        false,
    );
    assert!(state.compose.creating.is_empty());
    assert_eq!(
        state
            .visible_error
            .as_ref()
            .map(|error| error.title.as_str()),
        Some(FAILED_TO_CREATE_AGENT)
    );
    assert_eq!(state.selected_composer_key(), Some(key));
}

#[test]
fn a_draft_closed_while_creating_reopens_when_the_creation_fails() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().expect("draft key");
    let id = key.draft_tab_id().expect("draft tab");
    // The creation took the prompt out of the composer.
    state.compose.creating.insert(
        key.clone(),
        Creation {
            prompt: "a long prompt".to_owned(),
            ..Creation::default()
        },
    );
    drain(&received);
    close_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id });
    assert!(
        !state
            .selected_workspace_tabs()
            .contains(&WorkspaceTab::NewAgent { id })
    );
    assert!(state.compose.creating[&key].tab_closed);

    agent_create_failed(
        &mut state,
        &key.workspace_id,
        &key.agent_id,
        "Claude did not start".to_owned(),
        false,
    );
    // The tab is back (in the background) with its prompt.
    assert!(
        state
            .selected_workspace_tabs()
            .contains(&WorkspaceTab::NewAgent { id })
    );
    assert_eq!(state.active_tab, ActiveTab::Agent);
    select_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id });
    assert_eq!(state.composer.text, "a long prompt");
}

#[test]
fn a_draft_closed_while_creating_reopens_when_the_connection_drops() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().expect("draft key");
    let id = key.draft_tab_id().expect("draft tab");
    state.compose.creating.insert(
        key.clone(),
        Creation {
            prompt: "keep me".to_owned(),
            ..Creation::default()
        },
    );
    drain(&received);
    close_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id });
    fail_in_flight(&mut state, "socket closed");
    assert!(state.compose.creating.is_empty());
    assert!(
        state
            .selected_workspace_tabs()
            .contains(&WorkspaceTab::NewAgent { id })
    );
    select_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id });
    assert_eq!(state.composer.text, "keep me");
}

#[test]
fn an_agent_created_from_a_closed_or_left_draft_is_not_selected() {
    let (mut state, received) = live_state();
    let selected = state.selected_agent.clone();
    open_new_agent_tab(&mut state);
    let closed = state.selected_composer_key().expect("draft key");
    let closed_id = closed.draft_tab_id().expect("draft tab");
    state
        .compose
        .creating
        .insert(closed.clone(), Creation::default());
    close_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id: closed_id });
    drain(&received);
    agent_created(
        &mut state,
        &closed.workspace_id,
        &closed.agent_id,
        "agent-closed",
    );
    assert!(state.compose.pending_selection.is_none());
    assert!(state.composer_is_empty(&closed));
    assert_eq!(state.selected_agent, selected);

    // A draft left for another tab: its tab closes, the user stays where they are.
    open_new_agent_tab(&mut state);
    let left = state.selected_composer_key().expect("draft key");
    state
        .compose
        .creating
        .insert(left.clone(), Creation::default());
    open_new_agent_tab(&mut state);
    let other = state.active_tab.clone();
    agent_created(&mut state, &left.workspace_id, &left.agent_id, "agent-left");
    assert!(state.compose.pending_selection.is_none());
    assert_eq!(state.active_tab, other);
    let left_id = left.draft_tab_id().expect("draft tab");
    assert!(
        !state
            .selected_workspace_tabs()
            .contains(&WorkspaceTab::NewAgent { id: left_id })
    );
}

/// The live state with a workspace without agents selected, showing its draft composer.
fn empty_workspace_state() -> (State, Receiver<BridgeCommand>) {
    let (mut state, received) = live_state();
    state.workspaces.push(crate::state::Workspace {
        id: "ws-empty".to_owned(),
        name: "empty workspace".to_owned(),
        path: "/workspaces/empty".to_owned(),
        ..crate::state::Workspace::default()
    });
    crate::state::select_workspace(&mut state, "ws-empty");
    (state, received)
}

/// The empty workspace's draft created agent `agent_id`, which the directory lists.
fn empty_workspace_agent_created(state: &mut State, agent_id: &str) {
    let key = ComposerDraftKey::empty_workspace("ws-empty");
    state
        .compose
        .creating
        .insert(key.clone(), Creation::default());
    state
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.id == "ws-empty")
        .expect("workspace")
        .agents
        .push(AgentSession {
            id: agent_id.to_owned(),
            ..AgentSession::default()
        });
    agent_created(state, &key.workspace_id, &key.agent_id, agent_id);
}

#[test]
fn an_agent_created_from_an_empty_workspace_is_selected_only_if_its_draft_still_shows() {
    let (mut state, _received) = empty_workspace_state();
    assert_eq!(
        state.selected_composer_key(),
        Some(ComposerDraftKey::empty_workspace("ws-empty"))
    );
    empty_workspace_agent_created(&mut state, "agent-first");
    assert_eq!(state.selected_agent, "agent-first");
    assert_eq!(state.active_tab, ActiveTab::Agent);

    // The user opened another tab while the agent was being created: they stay there.
    let (mut state, _received) = empty_workspace_state();
    open_new_agent_tab(&mut state);
    let other = state.active_tab.clone();
    empty_workspace_agent_created(&mut state, "agent-second");
    assert!(state.compose.pending_selection.is_none());
    assert_eq!(state.active_tab, other);
    assert_eq!(state.selected_agent, "");
}

#[test]
fn a_lost_send_the_timeline_already_shows_is_not_put_back() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let key = rt.state.selected_composer_key().expect("key");
    let first = send_with_file(&mut rt, &received, "first");
    send_with_file(&mut rt, &received, "second");
    rt.update(move |state, _| {
        // The first prompt's row arrived on the event connection, its answer never did.
        let pending = &state.compose.pending_sends[&first];
        let (agent_id, sent_id) = (pending.agent_id.clone(), pending.sent_id.clone());
        state
            .agent_by_id_mut(&agent_id)
            .expect("the agent")
            .timeline
            .push(crate::state::TimelineEntry {
                id: "recorded-first".to_owned(),
                kind: TimelineKind::User,
                title: "You".to_owned(),
                body: "first".to_owned(),
                client_message_id: Some(sent_id),
                ..crate::state::TimelineEntry::default()
            });
        fail_in_flight(state, "socket closed");
    });
    // Only the unrecorded send comes back, on its own, so its resend keeps its id; the
    // recorded one is never sent again.
    assert_eq!(rt.state.composer.text, "second");
    assert_eq!(rt.state.compose.attachments[&key].len(), 1);
    assert!(rt.state.compose.pending_sends.is_empty());
    assert!(rt.state.compose.resends.contains_key(&key));
}

#[test]
fn base64_matches_the_standard_alphabet() {
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"\xff\xfe\xfd\x00"), "//79AA==");
}

#[test]
fn a_loading_catalogue_is_asked_for_again_until_ready() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let fetches = |received: &Receiver<BridgeCommand>| {
        drain(received)
            .into_iter()
            .filter(|command| matches!(command, BridgeCommand::FetchProviders { .. }))
            .count()
    };
    let loading = ProviderCatalog {
        provider: "claude".to_owned(),
        loading: true,
        ..ProviderCatalog::default()
    };
    rt.update(move |state, _| catalog_loaded(state, loading));
    drain(&received);

    rt.update(|state, tx| retry_failed_requests(state, 10.0, tx));
    rt.update(|state, tx| retry_failed_requests(state, 10.5, tx));
    assert_eq!(fetches(&received), 0, "the first retry waits a second");
    rt.update(|state, tx| retry_failed_requests(state, 11.0, tx));
    assert_eq!(fetches(&received), 1);
    rt.update(|state, tx| retry_failed_requests(state, 30.0, tx));
    assert_eq!(
        fetches(&received),
        0,
        "nothing is asked while a request is out"
    );

    rt.update(|state, _| catalog_loaded(state, ProviderCatalog::mock_claude()));
    rt.update(|state, tx| retry_failed_requests(state, 100.0, tx));
    rt.update(|state, tx| retry_failed_requests(state, 200.0, tx));
    assert_eq!(fetches(&received), 0, "a ready catalogue is kept");
    assert!(
        rt.state
            .compose
            .catalog
            .as_ref()
            .is_some_and(|catalog| !catalog.models.is_empty())
    );
}

#[test]
fn a_file_attached_while_disconnected_fails_instead_of_uploading_forever() {
    let (mut state, received) = live_state();
    state.connection = ConnectionStatus::Disconnected {
        reason: "daemon restarting".to_owned(),
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("report.pdf");
    std::fs::write(&file, b"%PDF").expect("write file");
    add_paths(&mut state, std::slice::from_ref(&file));
    assert!(drain(&received).is_empty(), "nothing is sent to the bridge");
    let key = state.selected_composer_key().expect("key");
    let attachment = &state.compose.attachments[&key][0];
    assert!(!attachment.is_uploading());
    assert_eq!(
        attachment.failed(),
        Some("The desktop is not connected to the daemon")
    );
}

/// Sends `text` with one uploaded file from the selected agent's composer; returns the send id.
fn send_with_file(rt: &mut Runtime<State>, received: &Receiver<BridgeCommand>, text: &str) -> u64 {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, b"notes").expect("write file");
    rt.update(move |state, _| add_paths(state, std::slice::from_ref(&file)));
    let upload_id = match drain(received).as_slice() {
        [BridgeCommand::UploadFile { attachment_id, .. }] => *attachment_id,
        other => panic!("expected one UploadFile, got {other:?}"),
    };
    let text = text.to_owned();
    rt.update(move |state, _| {
        upload_finished(
            state,
            upload_id,
            Ok(UploadedFile {
                id: "upload_1".to_owned(),
                file_name: "notes.txt".to_owned(),
                mime_type: "text/plain".to_owned(),
                size: 5,
                path: "/home/uploads/upload_1/notes.txt".to_owned(),
            }),
        );
        state.selected_composer_mut().replace_text(text);
    });
    rt.update(submit);
    match drain(received).as_slice() {
        [BridgeCommand::SendMessage(message)] => {
            assert_eq!(message.behavior, SendBehavior::Steer);
            message.send_id.expect("a composer send has an id")
        }
        other => panic!("expected one SendMessage, got {other:?}"),
    }
}

#[test]
fn a_failed_send_puts_the_text_and_attachments_back() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let key = rt.state.selected_composer_key().expect("key");
    let send_id = send_with_file(&mut rt, &received, "please read this");
    // Cleared at once, as upstream does.
    assert_eq!(rt.state.composer.text, "");
    assert!(!rt.state.compose.attachments.contains_key(&key));

    rt.update(move |state, _| message_send_finished(state, send_id, false));
    assert_eq!(rt.state.composer.text, "please read this");
    let attachments = &rt.state.compose.attachments[&key];
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].name, "notes.txt");
    assert!(can_send(&rt.state));
}

#[test]
fn an_accepted_send_is_forgotten_and_a_newer_draft_is_kept() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let send_id = send_with_file(&mut rt, &received, "first");
    rt.update(move |state, _| message_send_finished(state, send_id, true));
    rt.update(move |state, _| message_send_finished(state, send_id, false));
    assert_eq!(rt.state.composer.text, "", "an accepted send never returns");

    let send_id = send_with_file(&mut rt, &received, "second");
    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("typed since".to_owned());
    });
    rt.update(move |state, _| message_send_finished(state, send_id, false));
    assert_eq!(
        rt.state.composer.text, "typed since",
        "a draft the user wrote since is not overwritten"
    );
}

#[test]
fn a_disconnect_puts_an_unanswered_send_back() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    send_with_file(&mut rt, &received, "lost in transit");
    rt.update(|state, _| fail_in_flight(state, "socket closed"));
    assert_eq!(rt.state.composer.text, "lost in transit");
}

#[test]
fn several_sends_lost_together_all_come_back_in_order() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let key = rt.state.selected_composer_key().expect("key");
    send_with_file(&mut rt, &received, "first");
    send_with_file(&mut rt, &received, "second");
    rt.frame(0.0);
    assert_eq!(
        rt.elements()
            .iter()
            .filter(|element| !element.exiting
                && element
                    .key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("pending-message-")))
            .count(),
        2,
        "both sends show as pending rows"
    );

    rt.update(|state, _| fail_in_flight(state, "socket closed"));
    assert_eq!(rt.state.composer.text, "first\n\nsecond");
    assert_eq!(rt.state.compose.attachments[&key].len(), 2);
    rt.frame(1.0 / 60.0);
    assert!(
        !rt.elements().iter().any(|element| !element.exiting
            && element
                .key
                .as_deref()
                .is_some_and(|key| key.starts_with("pending-message-"))),
        "the rows went back into the composer"
    );

    // Sent again, the joined message is a new one: it gets a fresh id.
    rt.update(submit);
    match drain(&received).as_slice() {
        [BridgeCommand::SendMessage(message)] => {
            assert_eq!(message.text, "first\n\nsecond");
            assert_eq!(message.attachments.len(), 2);
        }
        other => panic!("expected one SendMessage, got {other:?}"),
    }
}

#[test]
fn a_send_that_fails_after_the_user_edited_a_restored_one_is_dropped() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let first = send_with_file(&mut rt, &received, "first");
    let second = send_with_file(&mut rt, &received, "second");
    rt.update(move |state, _| message_send_finished(state, first, false));
    assert_eq!(rt.state.composer.text, "first");
    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("first, edited".to_owned());
    });
    rt.update(move |state, _| message_send_finished(state, second, false));
    assert_eq!(rt.state.composer.text, "first, edited");
}

#[test]
fn a_draft_sent_clears_its_composer_and_a_failure_puts_the_draft_back() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| {
        open_new_agent_tab(state);
        state
            .selected_composer_mut()
            .replace_text("first task".to_owned());
        add_image_bytes(state, Arc::from(tiny_png()));
    });
    let key = rt.state.selected_composer_key().expect("draft key");
    drain(&received);

    rt.update(submit);
    let first = match drain(&received).as_slice() {
        [BridgeCommand::CreateAgent(request)] => request.clone(),
        other => panic!("expected one CreateAgent, got {other:?}"),
    };
    assert_eq!(first.prompt, "first task");
    assert_eq!(first.images.len(), 1);
    // Upstream's draft tab clears on submit: the prompt shows once, as the pending message.
    assert_eq!(rt.state.composer.text, "");
    assert!(!rt.state.compose.attachments.contains_key(&key));
    assert_eq!(rt.state.compose.creating[&key].attachments.len(), 1);
    rt.frame(0.0);
    assert!(rt.find("draft-pending-prompt").is_some());
    assert!(rt.find("composer-attachments").is_none());

    let (workspace_id, draft_id) = (key.workspace_id.clone(), key.agent_id.clone());
    rt.update(move |state, _| {
        agent_create_failed(
            state,
            &workspace_id,
            &draft_id,
            "Claude is not logged in".to_owned(),
            false,
        );
    });
    assert_eq!(rt.state.composer.text, "first task");
    assert_eq!(rt.state.compose.attachments[&key].len(), 1);
    assert_eq!(rt.state.compose.thumbnails.len(), 1);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("draft-pending-prompt").is_none());

    // Sent again unchanged, it is the same creation.
    rt.update(submit);
    match drain(&received).as_slice() {
        [BridgeCommand::CreateAgent(request)] => {
            assert_eq!(request.agent_id, first.agent_id);
            assert_eq!(request.prompt, "first task");
        }
        other => panic!("expected one CreateAgent, got {other:?}"),
    }
    // A lost connection puts it back too.
    rt.update(|state, _| fail_in_flight(state, "socket closed"));
    assert_eq!(rt.state.composer.text, "first task");
    assert_eq!(rt.state.compose.attachments[&key].len(), 1);
}

#[test]
fn a_prompt_row_shows_its_images_and_never_an_empty_bubble() {
    let (mut state, _received) = live_state();
    let agent = state
        .agent_by_id_mut("agent-claude")
        .expect("the selected agent");
    agent.timeline.push(crate::state::TimelineEntry {
        id: "image-only".to_owned(),
        kind: TimelineKind::User,
        title: "You".to_owned(),
        images: vec![crate::timeline::MessageImage {
            id: "upload_1".to_owned(),
            file_name: "shot.png".to_owned(),
            path: "/nonexistent/uploads/upload_1/shot.png".to_owned(),
        }],
        ..crate::state::TimelineEntry::default()
    });
    agent.timeline.push(crate::state::TimelineEntry {
        id: "files-only".to_owned(),
        kind: TimelineKind::User,
        title: "You".to_owned(),
        ..crate::state::TimelineEntry::default()
    });
    let entries = agent.timeline.clone();
    load_message_thumbnails(&mut state, &entries);
    assert!(
        state
            .compose
            .message_thumbnails
            .contains_key("/nonexistent/uploads/upload_1/shot.png")
    );
    let mut rt = runtime(state);
    rt.frame(0.0);
    let inside = |row: &str| {
        let key = format!("timeline-entry-{row}");
        let elements = rt.elements();
        let [x, y, w, h] = elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key.as_str()))
            .expect("the row")
            .rect;
        elements
            .into_iter()
            .filter(move |element| {
                let [ex, ey, _, _] = element.rect;
                ex >= x && ey >= y && ex < x + w && ey < y + h
            })
            .collect::<Vec<_>>()
    };
    assert!(
        inside("image-only")
            .iter()
            .any(|element| element.label.as_deref() == Some("shot.png")),
        "the image's thumbnail"
    );
    assert!(
        inside("files-only")
            .iter()
            .any(|element| element.text.as_deref() == Some("添付ファイル")),
        "a prompt with nothing listed still says what it held"
    );
}

#[test]
fn a_failed_catalogue_request_is_asked_again_on_a_backoff() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let fetches = |received: &Receiver<BridgeCommand>| {
        drain(received)
            .into_iter()
            .filter(|command| matches!(command, BridgeCommand::FetchProviders { .. }))
            .count()
    };
    rt.update(|state, _| {
        state.compose.catalog = None;
        ensure_catalog(state);
    });
    assert_eq!(fetches(&received), 1);
    rt.update(|state, _| catalog_failed(state));
    rt.update(|state, _| ensure_catalog(state));
    assert_eq!(fetches(&received), 0, "a failure waits for the backoff");

    rt.update(|state, tx| retry_failed_requests(state, 10.0, tx));
    assert_eq!(fetches(&received), 0, "the first retry waits a second");
    rt.update(|state, tx| retry_failed_requests(state, 11.0, tx));
    assert_eq!(fetches(&received), 1);

    rt.update(|state, _| catalog_loaded(state, ProviderCatalog::mock_claude()));
    rt.update(|state, tx| retry_failed_requests(state, 100.0, tx));
    rt.update(|state, tx| retry_failed_requests(state, 200.0, tx));
    assert_eq!(fetches(&received), 0, "a loaded catalogue is kept");
}

#[test]
fn a_failed_draft_controls_request_is_asked_again() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| open_new_agent_tab(state));
    let queries = |received: &Receiver<BridgeCommand>| {
        drain(received)
            .into_iter()
            .filter_map(|command| match command {
                BridgeCommand::FetchDraftControls(query) => Some(query),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let query = queries(&received).pop().expect("a draft controls query");
    rt.update(move |state, _| {
        draft_controls_failed(state, &query.workspace_id, &query.draft_id, query.model);
        ensure_draft_controls(state);
    });
    assert!(
        queries(&received).is_empty(),
        "a failure waits for the backoff"
    );
    rt.update(|state, tx| retry_failed_requests(state, 10.0, tx));
    rt.update(|state, tx| retry_failed_requests(state, 11.0, tx));
    assert_eq!(queries(&received).len(), 1, "the draft asks again");
}

#[test]
fn attachments_are_locked_while_the_draft_creates_its_agent() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().expect("draft key");
    add_image_bytes(&mut state, Arc::from(&b"\x89PNG\r\n\x1a\n"[..]));
    let id = state.compose.attachments[&key][0].id;
    state
        .compose
        .creating
        .insert(key.clone(), Creation::default());
    drain(&received);

    add_image_bytes(&mut state, Arc::from(&b"\x89PNG\r\n\x1a\n"[..]));
    remove_attachment(&mut state, id);
    assert_eq!(state.compose.attachments[&key].len(), 1);
    assert!(state.compose.thumbnails.contains_key(&id));
}

#[test]
fn a_resend_of_an_unchanged_failed_message_keeps_its_message_id() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let key = rt.state.selected_composer_key().expect("key");
    let send_id = send_with_file(&mut rt, &received, "slow but delivered");
    rt.update(move |state, _| message_send_finished(state, send_id, false));
    let original = rt.state.compose.resends[&key].message_id.clone();
    let resend = |rt: &mut Runtime<State>| {
        rt.update(submit);
        match drain(&received).as_slice() {
            [BridgeCommand::SendMessage(message)] => message.as_ref().clone(),
            other => panic!("expected one SendMessage, got {other:?}"),
        }
    };
    let second = resend(&mut rt);
    assert_eq!(
        second.message_id, original,
        "an unchanged resend reuses the message id, so the daemon dedupes it"
    );

    // Only once: should that fail too, the next send is a new message (a refusal the daemon
    // remembered under the old id would otherwise come back forever).
    let second_id = second.send_id.expect("send id");
    rt.update(move |state, _| message_send_finished(state, second_id, false));
    let third = resend(&mut rt);
    assert_ne!(third.message_id, original);

    // An edited message is a new message.
    let third_id = third.send_id.expect("send id");
    rt.update(move |state, _| {
        message_send_finished(state, third_id, false);
        state
            .selected_composer_mut()
            .replace_text("edited".to_owned());
    });
    let edited = resend(&mut rt);
    assert_ne!(edited.message_id, third.message_id);
}

/// Makes the selected agent run a turn.
fn stream_selected(state: &mut State) {
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Streaming);
}

/// The focused element's path (a text area focuses its inner input, under the composer's key).
fn focused_path(rt: &Runtime<State>) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|element| element.focused)
        .map(|element| element.path)
}

fn composer_focused(rt: &Runtime<State>) -> bool {
    let composer = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some(view::COMPOSER_INPUT_KEY))
        .expect("the composer")
        .path;
    focused_path(rt).is_some_and(|path| path.starts_with(&composer))
}

fn interrupts(received: &Receiver<BridgeCommand>) -> usize {
    drain(received)
        .into_iter()
        .filter(|command| matches!(command, BridgeCommand::InterruptAgent { .. }))
        .count()
}

#[test]
fn command_l_focuses_the_composer() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    assert!(!composer_focused(&rt));
    rt.update(|state, tx| {
        assert!(crate::on_key(
            state,
            &KeyEvent {
                key: Key::Command('l'),
                mods: Mods {
                    cmd: true,
                    ..Mods::default()
                },
            },
            tx,
        ));
    });
    rt.frame(1.0 / 60.0);
    assert!(composer_focused(&rt), "focused: {:?}", focused_path(&rt));
}

#[test]
fn escape_interrupts_a_running_agent_unless_a_menu_or_search_is_open() {
    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let escape = KeyEvent::from(Key::Escape);

    let event = escape.clone();
    rt.update(move |state, tx| assert!(crate::on_key(state, &event, tx)));
    assert_eq!(interrupts(&received), 1, "Escape interrupts the turn");

    let event = escape.clone();
    rt.update(move |state, tx| {
        crate::state::set_open_menu(state, Some(crate::state::ShellMenu::ComposerModel));
        assert!(!crate::on_key(state, &event, tx), "a menu takes Escape");
        crate::state::set_open_menu(state, None);
        crate::sidebar_actions::toggle_command_center(state);
        assert!(state.command_center.is_some());
        assert!(!crate::on_key(state, &event, tx), "検索 takes Escape");
        crate::sidebar_actions::toggle_command_center(state);
        assert!(state.command_center.is_none());
    });
    assert_eq!(interrupts(&received), 0);

    // Escape typed in the composer interrupts too.
    rt.click(view::COMPOSER_INPUT_KEY);
    rt.key(escape);
    rt.frame(1.0 / 60.0);
    assert_eq!(interrupts(&received), 1, "the composer's Escape interrupts");

    // An idle agent has nothing to interrupt.
    rt.update(|state, _| {
        let workspace_id = state.selected_workspace.clone();
        let agent_id = state.selected_agent.clone();
        state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Idle);
    });
    rt.update(|state, tx| assert!(!crate::on_key(state, &KeyEvent::from(Key::Escape), tx)));
    assert_eq!(interrupts(&received), 0);
}

#[test]
fn command_enter_in_the_composer_sends() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click(view::COMPOSER_INPUT_KEY);
    for ch in "hello".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
    }
    rt.frame(1.0 / 60.0);
    drain(&received);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.frame(1.0 / 60.0);
    match drain(&received).as_slice() {
        [BridgeCommand::SendMessage(message)] => assert_eq!(message.text, "hello"),
        other => panic!("expected one SendMessage, got {other:?}"),
    }
}

/// A 1×1 PNG's signature and header: what Rune's clipboard image accepts.
fn tiny_png() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89]);
    png
}

#[test]
fn pasting_an_image_or_files_into_the_composer_attaches_them() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.frame(0.0);
    let key = rt.state.selected_composer_key().expect("key");
    rt.click(view::COMPOSER_INPUT_KEY);
    let image = ClipboardImage::from_png(tiny_png()).expect("a valid PNG header");
    rt.paste_content(ClipboardContent::new("").with_image(image));
    rt.frame(1.0 / 60.0);
    let attachments = &rt.state.compose.attachments[&key];
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].name, "image.png");
    assert_eq!(
        rt.state.composer.text, "",
        "the image is not pasted as text"
    );

    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, b"notes").expect("write file");
    drain(&received);
    rt.paste_content(ClipboardContent::new("").with_files([file]));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.compose.attachments[&key].len(), 2);
    assert!(
        drain(&received)
            .iter()
            .any(|command| matches!(command, BridgeCommand::UploadFile { .. })),
        "a pasted file is uploaded"
    );
}

#[test]
fn the_diff_pill_opens_the_git_menu_and_a_plugin_pill_presses_its_handler() {
    let (mut state, received) = live_state();
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "local-example".to_owned(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        panels: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        composer_pills: vec![ComposerPillContribution {
            key: "pill-1".to_owned(),
            id: "counter-pill".to_owned(),
            workspace_id: state.selected_workspace.clone(),
            agent_id: String::new(),
            title: "Counter pill".to_owned(),
            icon: None,
            label: Some("Count".to_owned()),
        }],
    }];
    let mut rt = runtime(state);
    rt.frame(0.0);

    rt.click("composer-diff-pill");
    assert_eq!(rt.state.open_menu, Some(crate::state::ShellMenu::Git));
    rt.update(|state, _| crate::state::set_open_menu(state, None));
    rt.frame(1.0 / 60.0);

    drain(&received);
    rt.click("composer-plugin-pill-local-example-counter-pill");
    match drain(&received).as_slice() {
        [
            BridgeCommand::PressPluginComposerPill {
                plugin_id,
                pill_key,
            },
        ] => {
            assert_eq!(plugin_id, "local-example");
            assert_eq!(pill_key, "pill-1");
        }
        other => panic!("expected one PressPluginComposerPill, got {other:?}"),
    }
}

#[test]
fn a_narrow_toolbar_folds_its_controls_and_keeps_the_stop_disc() {
    let mut state = State::default();
    stream_selected(&mut state);
    let mut rt = Runtime::new(state, view, (760.0, 600.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    assert!(
        rt.find("composer-features").is_some(),
        "the toggles fold into one 機能 button"
    );
    assert!(rt.find("composer-toggle-fast_mode").is_none());
    let rect = |key: &str| {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing {key}"))
            .rect
    };
    let boxed = rect("composer-box");
    let disc = rect("interrupt");
    assert!(
        disc[0] + disc[2] <= boxed[0] + boxed[2],
        "the stop disc {disc:?} stays inside the box {boxed:?}"
    );

    // Pressing a folded toggle's row flips it.
    rt.click("composer-features");
    assert_eq!(
        rt.state.open_menu,
        Some(crate::state::ShellMenu::ComposerFeatures)
    );
    let before = view_of(&rt.state)
        .toggles
        .iter()
        .find(|toggle| toggle.key == "fast_mode")
        .map(|toggle| toggle.value);
    rt.click("composer-feature-fast_mode");
    let after = view_of(&rt.state)
        .toggles
        .iter()
        .find(|toggle| toggle.key == "fast_mode")
        .map(|toggle| toggle.value);
    assert_eq!(after, before.map(|value| !value));
}

#[test]
fn mode_labels_are_sentence_cased_like_upstream() {
    let mode = |id: &str, label: &str| ModeChoice {
        id: id.to_owned(),
        label: label.to_owned(),
        description: None,
    };
    assert_eq!(mode_label(&mode("plan", "Plan Mode")), "Plan mode");
    assert_eq!(mode_label(&mode("default", "Always Ask")), "Always ask");
    assert_eq!(
        mode_label(&mode("acceptEdits", "Accept File Edits")),
        "Accept file edits"
    );
    assert_eq!(mode_label(&mode("acceptEdits", "")), "Accept edits");
    assert_eq!(
        mode_label(&mode("bypass_permissions", "")),
        "Bypass permissions"
    );
    assert_eq!(thinking_label("xhigh", "Extra High"), "非常に高い");
    assert_eq!(thinking_label("high", "High"), "High");
    assert_eq!(thinking_label("max", ""), "Max");
}

/// A clean, pushed feature branch still differs from its base: its diff pill shows, but the
/// header has no git menu to open, so the pill is a plain status.
#[test]
fn the_diff_pill_of_a_pushed_branch_opens_nothing() {
    let (mut state, _received) = live_state();
    let workspace_id = state.selected_workspace.clone();
    let workspace = state
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.id == workspace_id)
        .expect("selected workspace");
    workspace.diff_stat = Some(crate::sidebar_model::DiffStat {
        additions: 12,
        deletions: 3,
    });
    workspace.git = Some(crate::state::GitSummary {
        is_dirty: false,
        ahead: Some(0),
        behind: Some(0),
        ahead_of_base: 4,
        has_remote: true,
        is_paseo_owned_worktree: false,
    });
    assert!(crate::sidebar_actions::primary_git_action(workspace).is_none());
    let mut rt = runtime(state);
    rt.frame(0.0);

    assert!(rt.find("composer-diff-pill").is_some(), "the diff shows");
    rt.click("composer-diff-pill");
    assert_eq!(rt.state.open_menu, None, "no menu is left open");
}

/// While a draft's agent is being created, its controls keep what it was sent with.
#[test]
fn a_creating_draft_ignores_control_changes() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| {
        open_new_agent_tab(state);
        state
            .selected_composer_mut()
            .replace_text("build it".to_owned());
    });
    let key = rt.state.selected_composer_key().expect("draft key");
    rt.update(submit);
    assert!(rt.state.compose.creating.contains_key(&key));
    drain(&received);
    let before = view_of(&rt.state);

    rt.update(|state, _| {
        apply_change(state, ConfigChange::Mode("plan".to_owned()));
        apply_change(
            state,
            ConfigChange::Model(Some("claude-sonnet-5-5".to_owned())),
        );
        toggle_option(state, "ultracode");
    });
    let after = view_of(&rt.state);
    assert_eq!(after.mode_id, before.mode_id);
    assert_eq!(after.model_id, before.model_id);
    assert_eq!(after.toggles, before.toggles);
    assert!(drain(&received).is_empty(), "nothing is sent");

    rt.frame(0.0);
    rt.click("composer-mode");
    assert_eq!(rt.state.open_menu, None, "the mode menu stays closed");
}

/// A draft sent again unchanged after an unknown outcome asks for the same agent id; an edited
/// draft, or one whose id was spent, asks for a new one; and a draft whose agent the directory
/// already lists becomes that agent without asking again.
#[test]
fn a_resent_draft_asks_for_the_same_agent() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| {
        open_new_agent_tab(state);
        state
            .selected_composer_mut()
            .replace_text("build it".to_owned());
    });
    let key = rt.state.selected_composer_key().expect("draft key");
    let created = |received: &Receiver<BridgeCommand>| -> NewAgentRequest {
        match drain(received)
            .into_iter()
            .filter(|command| matches!(command, BridgeCommand::CreateAgent(_)))
            .collect::<Vec<_>>()
            .as_slice()
        {
            [BridgeCommand::CreateAgent(request)] => (**request).clone(),
            other => panic!("expected one CreateAgent, got {other:?}"),
        }
    };
    let fail = |rt: &mut Runtime<State>, key: &ComposerDraftKey, spent: bool| {
        let (workspace_id, draft_id) = (key.workspace_id.clone(), key.agent_id.clone());
        rt.update(move |state, _| {
            agent_create_failed(
                state,
                &workspace_id,
                &draft_id,
                "timed out".to_owned(),
                spent,
            );
        });
    };

    rt.update(submit);
    let first = created(&received);
    assert!(paseo_protocol::UuidString::new(first.agent_id.clone()).is_ok());
    fail(&mut rt, &key, false);
    rt.update(submit);
    assert_eq!(
        created(&received).agent_id,
        first.agent_id,
        "same draft, same id"
    );

    fail(&mut rt, &key, true);
    rt.update(submit);
    let fresh = created(&received);
    assert_ne!(
        fresh.agent_id, first.agent_id,
        "a spent id is not asked for again"
    );

    fail(&mut rt, &key, false);
    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("build it differently".to_owned());
    });
    rt.update(submit);
    let edited = created(&received);
    assert_ne!(
        edited.agent_id, fresh.agent_id,
        "an edited draft is a new creation"
    );

    // The edited creation's answer was lost, but the directory lists its agent.
    fail(&mut rt, &key, false);
    let workspace_id = key.workspace_id.clone();
    let agent_id = edited.agent_id.clone();
    rt.update(move |state, _| {
        if let Some(workspace) = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
        {
            workspace.agents.push(AgentSession {
                id: agent_id,
                ..AgentSession::default()
            });
        }
    });
    rt.update(submit);
    assert!(
        drain(&received)
            .iter()
            .all(|command| !matches!(command, BridgeCommand::CreateAgent(_))),
        "the listed agent is not created again"
    );
    assert_eq!(rt.state.selected_agent, edited.agent_id);
    assert!(!rt.state.compose.drafts.contains_key(&key));
}

/// An agent snapshot whose `lastUsage` is `usage` (none when `null`).
fn snapshot_with_usage(usage: serde_json::Value) -> paseo_protocol::AgentSnapshot {
    let mut snapshot = serde_json::json!({
        "id": "agt_1", "provider": "claude", "cwd": "/repo", "model": "claude-opus-5-5",
        "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-02T00:00:00.000Z",
        "lastUserMessageAt": null, "status": "idle",
        "capabilities": {
            "supportsStreaming": true, "supportsSessionPersistence": true,
            "supportsDynamicModes": true, "supportsMcpServers": true,
            "supportsReasoningStream": true, "supportsToolInvocations": true
        },
        "currentModeId": null, "availableModes": [], "pendingPermissions": [],
        "persistence": null, "title": null
    });
    if !usage.is_null() {
        snapshot["lastUsage"] = usage;
    }
    serde_json::from_value(snapshot).expect("agent snapshot")
}

/// The context ring's label, help and colour for the selected agent with `snapshot`'s usage.
fn context_ring(snapshot: &paseo_protocol::AgentSnapshot) -> (String, String, rune::Color) {
    let config = crate::bridge_composer::agent_config(snapshot);
    let mut state = State::default();
    let agent_id = state.selected_agent.clone();
    state
        .agent_by_id_mut(&agent_id)
        .expect("selected agent")
        .config = config;
    let mut rt = runtime(state);
    rt.frame(0.0);
    let elements = rt.elements();
    let ring = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("composer-context"))
        .expect("context ring");
    let arc = elements
        .iter()
        .filter(|element| element.path.starts_with(&ring.path) && element.path != ring.path)
        .filter_map(|element| element.text_color)
        .next_back()
        .unwrap_or(rune::Color::TRANSPARENT);
    (
        ring.label.clone().unwrap_or_default(),
        ring.help.clone().unwrap_or_default(),
        arc,
    )
}

#[test]
fn the_context_ring_reads_the_agents_last_usage() {
    let t = crate::theme::theme(true);
    let (label, help, warning) = context_ring(&snapshot_with_usage(serde_json::json!({
        "contextWindowMaxTokens": 1_000_000,
        "contextWindowUsedTokens": 750_000,
        "totalCostUsd": 1.234
    })));
    assert_eq!(label, "コンテキストウィンドウ75%使用");
    assert_eq!(
        help,
        "コンテキストウィンドウ · 75%使用 · 750k / 1mトークン · セッションコスト: $1.23"
    );

    let (label, help, danger) = context_ring(&snapshot_with_usage(serde_json::json!({
        "contextWindowMaxTokens": 200_000,
        "contextWindowUsedTokens": 190_000
    })));
    assert_eq!(label, "コンテキストウィンドウ95%使用");
    assert_eq!(
        help,
        "コンテキストウィンドウ · 95%使用 · 190k / 200kトークン"
    );
    assert_eq!(danger, t.destructive, "above 90% the ring is destructive");
    assert_ne!(warning, danger, "from 70% the ring is amber");
    assert_ne!(warning, t.foreground_muted);

    // No usage, or usage without a context window: the ring has no data.
    for usage in [
        serde_json::Value::Null,
        serde_json::json!({ "inputTokens": 10, "outputTokens": 2 }),
    ] {
        let (label, help, _) = context_ring(&snapshot_with_usage(usage));
        assert_eq!(
            label,
            "コンテキストウィンドウ：コンテキストデータがありません"
        );
        assert_eq!(help, label);
    }
}

#[test]
fn a_creating_draft_shows_its_prompt_and_a_running_tab() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().expect("draft key");
    let id = key.draft_tab_id().expect("draft tab");
    state.compose.creating.insert(
        key.clone(),
        Creation {
            prompt: "  fix the flaky test  ".to_owned(),
            ..Creation::default()
        },
    );
    drain(&received);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let tab_key = WorkspaceTab::NewAgent { id }.key();
    let tab = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some(tab_key.as_str()))
        .expect("draft tab");
    assert_eq!(tab.label.as_deref(), Some("fix the flaky test, 実行中"));
    assert_eq!(
        tab.help.as_deref(),
        Some("fix the flaky test · エージェントを作成中")
    );
    assert!(rt.find(&format!("{tab_key}-status")).is_some());
    assert!(rt.find("draft-pending-prompt").is_some());

    // Once created, the tab and the pending prompt go.
    let workspace_id = key.workspace_id.clone();
    let draft_id = key.agent_id.clone();
    rt.update(move |state, _| agent_created(state, &workspace_id, &draft_id, "agent-new"));
    rt.frame(1.0 / 60.0);
    assert!(rt.find(&tab_key).is_none());
    assert!(rt.find("draft-pending-prompt").is_none());
}
