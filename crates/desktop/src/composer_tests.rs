//! Composer model tests: draft config, control changes, the attachment lifecycle, the
//! composer's keys, paste and pills, and the toolbar's density.

use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::ComposerPillContribution;
use rune::{ClipboardContent, ClipboardImage, Env, Key, KeyEvent, Mods, Runtime};

use super::*;
use crate::state::{
    ConnectionStatus, PluginRuntimeSnapshot, close_workspace_tab, open_new_agent_tab,
    open_plugin_panel_tab, select_workspace_tab,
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
    state.compose.catalog_key = Some(selected_catalog(&state));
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

fn fork_history() -> TextAttachment {
    serde_json::from_value(serde_json::json!({
        "type": "text", "mimeType": "text/plain", "contextKind": "chat_history",
        "title": "Chat history", "text": "<chat-history-summary>private</chat-history-summary>"
    }))
    .expect("fork attachment")
}

#[test]
fn fork_tab_seeds_before_controls_and_keeps_its_history_on_retry() {
    let (mut state, received) = live_state();
    let source = state.selected_workspace.clone();
    let before = state.selected_workspace_tabs().to_vec();
    let mut config = mock_agent_config("high", true, false);
    config.cwd = "/repo/subdirectory".to_owned();
    config.mode_id = Some("plan".to_owned());
    config.runtime_model = Some("runtime-override".to_owned());
    config
        .options
        .insert("opaque".to_owned(), serde_json::json!({"key": "value"}));
    open_fork_draft(&mut state, &source, config.clone(), fork_history(), false);
    let key = state.selected_composer_key().unwrap();
    let tabs = state.selected_workspace_tabs();
    assert_eq!(&tabs[..before.len()], before);
    assert_eq!(
        tabs.last(),
        Some(&WorkspaceTabSlot::Other(WorkspaceTab::NewAgent {
            id: key.draft_tab_id().unwrap()
        }))
    );
    assert!(
        matches!(drain(&received).as_slice(), [BridgeCommand::FetchDraftControls(query)]
        if query.cwd == config.cwd && query.model == config.model && query.mode_id == config.mode_id
            && query.thinking_option_id == config.thinking_option_id)
    );
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.elements().iter().any(|element| element.key.as_deref()
        == Some("composer-chat-history-attachment-pill")
        && element.label.as_deref() == Some("Chat history")));
    assert!(can_send(&rt.state));
    rt.update(|state, _| {
        toggle_option(state, "fast_mode");
        state
            .selected_composer_mut()
            .replace_text("continue".to_owned());
    });
    // Changing an option re-asks for the model's controls with the new options.
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchDraftControls(query)] if query.options["fast_mode"] == false
    ));
    let mut sent_id = None;
    for attempt in 0..2 {
        rt.update(submit);
        let commands = drain(&received);
        let [BridgeCommand::CreateForkAgent(request, setup)] = commands.as_slice() else {
            panic!("expected fork command, got {commands:?}");
        };
        assert!(setup.new_workspace.is_none());
        assert_eq!(setup.history, Some(fork_history()));
        assert_eq!(setup.options["opaque"], config.options["opaque"]);
        assert_eq!(request.options["fast_mode"], false);
        assert_eq!(request.prompt, "continue");
        assert!(!format!("{commands:?}").contains("private"));
        if let Some(ref id) = sent_id {
            assert_eq!(&request.agent_id, id);
        } else {
            sent_id = Some(request.agent_id.clone());
        }
        if attempt == 0 {
            rt.update(|state, _| {
                agent_create_failed(
                    state,
                    &key.workspace_id,
                    &key.agent_id,
                    "offline".to_owned(),
                    false,
                )
            });
        }
    }
}

#[test]
fn a_fork_starts_without_an_option_a_plugin_took_back() {
    let (mut state, received) = live_state();
    let source = state.selected_workspace.clone();
    let mut config = mock_agent_config("high", true, true);
    config.options.insert("region".into(), "eu".into());
    open_fork_draft(&mut state, &source, config, fork_history(), false);
    let key = state.selected_composer_key().unwrap();
    let reply = paseo_plugin_ui::HostCompletion::new(|_| {});
    let patch = BTreeMap::from([("region".to_owned(), serde_json::Value::Null)]);
    plugin::set_options(&mut state, &key, patch, reply);
    state.selected_composer_mut().replace_text("continue");
    let mut rt = runtime(state);
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::CreateForkAgent(request, setup)] = commands.as_slice() else {
        panic!("expected fork command, got {commands:?}");
    };
    assert_eq!(setup.options["region"], "eu");
    let options = merge_creation_options(setup.options.clone(), request.options.clone());
    assert!(!options.contains_key("region"), "{options:?}");
}

#[test]
fn fork_uses_runtime_fallbacks_without_a_catalogue() {
    let (mut state, _received) = live_state();
    state.compose.catalogs.clear();
    let source = state.selected_workspace.clone();
    let mut snapshot = snapshot_with_usage(serde_json::Value::Null);
    snapshot.model = paseo_protocol::RequiredNullable::null();
    snapshot.runtime_info = Some(
        serde_json::from_value(serde_json::json!({
            "provider":"claude", "sessionId":null, "model":"runtime-model", "modeId":"plan",
            "thinkingOptionId":"high"
        }))
        .unwrap(),
    );
    let config = crate::bridge_composer::agent_config(&snapshot);
    open_fork_draft(&mut state, &source, config, fork_history(), false);
    let view = view_of(&state);
    assert_eq!(view.mode_id.as_deref(), Some("plan"));
    assert_eq!(view.model_id.as_deref(), Some("runtime-model"));
    assert_eq!(view.thinking_id.as_deref(), Some("high"));
    snapshot.current_mode_id =
        paseo_protocol::RequiredNullable::value("bypassPermissions".to_owned());
    let config = crate::bridge_composer::agent_config(&snapshot);
    open_fork_draft(&mut state, &source, config, fork_history(), false);
    assert_eq!(
        view_of(&state).mode_id.as_deref(),
        Some("bypassPermissions")
    );
}

#[test]
fn fork_workspace_submits_source_checkout_and_selects_destination_in_either_order() {
    for listed_first in [false, true] {
        let (mut state, received) = live_state();
        let source = state.selected_workspace.clone();
        let before = state.selected_workspace_tabs().to_vec();
        let config = AgentConfig {
            provider: "codex".to_owned(),
            cwd: "/checkout/nested".to_owned(),
            project: Some(ForkProject {
                id: "project".to_owned(),
                name: "Project".to_owned(),
                checkout: "/checkout".to_owned(),
                is_git: true,
                branch: Some("topic".to_owned()),
            }),
            runtime_model: Some("runtime".to_owned()),
            runtime_thinking_option_id: Some("high".to_owned()),
            ..AgentConfig::default()
        };
        open_fork_draft(&mut state, &source, config.clone(), fork_history(), true);
        assert!(drain(&received).is_empty());
        let key = state.selected_composer_key().unwrap();
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("fork-workspace-source").is_some());
        assert!(rt.find("new-workspace-form").is_some());
        assert!(rt.find("workspace-tabs").is_none());
        assert!(rt.find("composer-chat-history-attachment-pill").is_some());
        if listed_first {
            rt.click("new-workspace-worktree");
        }
        rt.update(|state, _| {
            state
                .selected_composer_mut()
                .replace_text("new workspace".to_owned())
        });
        rt.update(submit);
        let commands = drain(&received);
        let [BridgeCommand::CreateForkAgent(request, setup)] = commands.as_slice() else {
            panic!("expected one workspace submission, got {commands:?}");
        };
        assert_eq!(request.prompt, "new workspace");
        assert_eq!(request.cwd, config.cwd);
        assert_eq!(request.model, config.runtime_model);
        assert_eq!(
            request.thinking_option_id,
            config.runtime_thinking_option_id
        );
        assert_eq!(setup.provider, config.provider);
        assert_eq!(setup.history, Some(fork_history()));
        let form = setup.new_workspace.as_ref().unwrap();
        assert_eq!(Some(&form.project), config.project.as_ref());
        assert_eq!(
            form.isolation,
            if listed_first {
                WorkspaceIsolation::Worktree
            } else {
                WorkspaceIsolation::Directory
            }
        );
        let list = |state: &mut State, _: &mut Tx| {
            let mut directory = state.workspaces.clone();
            directory.push(crate::state::Workspace {
                id: "new-workspace".to_owned(),
                agents: vec![AgentSession {
                    id: "new-agent".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            });
            state.replace_live_workspaces(directory);
            select_pending_agent(state);
        };
        if listed_first {
            rt.update(list);
        }
        rt.update(|state, _| {
            fork_workspace_created(state, &source, &key.agent_id, "new-workspace", "new-agent")
        });
        if !listed_first {
            rt.update(list);
        }
        assert_eq!(rt.state.workspace_tabs[&source].focused().slots, before);
        assert_eq!(rt.state.selected_workspace, "new-workspace");
        assert_eq!(rt.state.selected_agent, "new-agent");
        assert!(!rt.state.compose.drafts.contains_key(&key));
    }
}

/// The first project of a host has no workspace whose tab strip could hold the form.
#[test]
fn an_added_project_opens_the_form_without_a_workspace() {
    let (mut state, received) = live_state();
    let listed = state.workspaces[0].clone();
    state.replace_live_workspaces(Vec::new());
    state.projects.clear();
    state.compose.catalog_key = Some(selected_catalog(&state));
    state.server_info = Some(crate::state::ServerInfoView {
        features: std::collections::BTreeSet::from(["projectAdd".to_owned()]),
        ..Default::default()
    });
    let mut rt = runtime(state);
    rt.update(|state, _| crate::view::add_project::open(state));
    rt.update(|state, _| crate::view::add_project::submit_path(state, "/repo"));
    let reply = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::AddProject { reply, .. } => Some(reply),
            _ => None,
        })
        .expect("the project is added");
    let project = crate::sidebar_model::ProjectInfo {
        id: "proj-new".to_owned(),
        name: "repo".to_owned(),
        root_path: "/repo".to_owned(),
        view_key: String::new(),
        non_git: true,
    };
    reply.send(Ok(crate::bridge::AddProjectResult::Added(project)));
    rt.update(|state, tx| assert!(crate::view::add_project::poll(state, tx)));
    rt.frame(0.0);
    assert!(rt.state.add_project_dialog.is_none());
    assert!(rt.state.selected_workspace().is_none());
    assert!(rt.find("new-workspace-form").is_some());
    assert!(rt.find(view::COMPOSER_INPUT_KEY).is_some());
    // A plain directory has no worktrees to offer.
    assert!(rt.find("new-workspace-worktree").is_none());

    // The next directory update leaves the form and its text alone.
    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("first task".to_owned())
    });
    rt.update(|state, _| {
        state.replace_live_workspaces(vec![listed.clone()]);
    });
    rt.frame(0.0);
    assert!(rt.find("new-workspace-form").is_some());
    assert_eq!(rt.state.composer.text, "first task");

    drain(&received);
    let key = rt.state.selected_composer_key().unwrap();
    let attempt = |rt: &mut Runtime<State>| {
        rt.update(submit);
        let commands = drain(&received);
        let [BridgeCommand::CreateForkAgent(request, setup)] = commands.as_slice() else {
            panic!("expected one workspace submission, got {commands:?}");
        };
        assert_eq!(request.prompt, "first task");
        assert_eq!(request.cwd, "/repo");
        assert_eq!(setup.new_workspace.as_ref().unwrap().project.id, "proj-new");
    };
    attempt(&mut rt);
    // A failed creation gives the prompt back to the form.
    rt.update(|state, _| {
        agent_create_failed(state, "", &key.agent_id, "retry".to_owned(), false);
    });
    rt.frame(0.0);
    assert!(rt.find("new-workspace-form").is_some());
    attempt(&mut rt);

    rt.update(|state, _| {
        fork_workspace_created(state, "", &key.agent_id, "new-workspace", "new-agent")
    });
    // An update that does not list the new workspace yet selects nothing else.
    rt.update(|state, _| {
        state.replace_live_workspaces(vec![listed.clone()]);
        select_pending_agent(state);
    });
    assert!(rt.state.selected_workspace.is_empty());
    rt.update(|state, _| {
        let created = crate::state::Workspace {
            id: "new-workspace".to_owned(),
            agents: vec![AgentSession {
                id: "new-agent".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        state.replace_live_workspaces(vec![listed.clone(), created]);
        select_pending_agent(state);
    });
    rt.frame(0.0);
    assert_eq!(rt.state.selected_workspace, "new-workspace");
    assert_eq!(rt.state.selected_agent, "new-agent");
    assert!(!rt.state.workspace_tabs.contains_key(""));
}

#[test]
fn fork_workspace_retry_tracks_the_source_settings_and_history() {
    let (mut state, received) = live_state();
    let source = state.selected_workspace.clone();
    let mut config = mock_agent_config("high", true, false);
    config
        .options
        .insert("opaque".to_owned(), serde_json::json!({"mode":"one"}));
    open_fork_draft(&mut state, &source, config, fork_history(), true);
    let key = state.selected_composer_key().unwrap();
    state
        .selected_composer_mut()
        .replace_text("continue".to_owned());
    drain(&received);
    let mut rt = runtime(state);
    let attempt = |rt: &mut Runtime<State>| {
        rt.update(submit);
        let commands = drain(&received);
        let [BridgeCommand::CreateForkAgent(request, setup)] = commands.as_slice() else {
            panic!("expected one workspace submission, got {commands:?}");
        };
        assert_eq!(request.prompt, "continue");
        assert!(setup.new_workspace.is_some());
        rt.update(|state, _| {
            agent_create_failed(state, &source, &key.agent_id, "retry".to_owned(), false);
        });
        rt.frame(0.0);
        request.agent_id.clone()
    };
    let initial = attempt(&mut rt);
    assert_eq!(initial, attempt(&mut rt));
    rt.click("new-workspace-worktree");
    let worktree = attempt(&mut rt);
    assert_ne!(worktree, initial);
    assert_eq!(worktree, attempt(&mut rt));
    rt.update(|state, _| {
        let setup = state
            .compose
            .drafts
            .get_mut(&key)
            .unwrap()
            .fork
            .as_mut()
            .unwrap();
        setup
            .options
            .insert("opaque".to_owned(), serde_json::json!({"mode":"two"}));
    });
    let changed_options = attempt(&mut rt);
    assert_ne!(changed_options, worktree);
    rt.update(|state, _| {
        let setup = state
            .compose
            .drafts
            .get_mut(&key)
            .unwrap()
            .fork
            .as_mut()
            .unwrap();
        setup.history.as_mut().unwrap().text.push('!');
    });
    let changed_history = attempt(&mut rt);
    assert_ne!(changed_history, changed_options);
    rt.click("composer-chat-history-remove");
    let removed = attempt(&mut rt);
    assert_ne!(removed, changed_history);
    assert_eq!(removed, attempt(&mut rt));
    let setup = rt.state.compose.drafts[&key].fork.as_ref().unwrap();
    assert!(setup.history.is_none());
    assert_eq!(
        setup.new_workspace.as_ref().unwrap().isolation,
        WorkspaceIsolation::Worktree
    );
}

#[test]
fn workspace_base_label_check_and_source_share_the_checkout_default() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/protocol/checkout_status_response_git.json"
    ))
    .unwrap();
    let main = "refs/remotes/origin/main";
    let tracked = "refs/remotes/team/topic/ui";
    let local = "refs/heads/topic/ui";
    let explicit = "refs/heads/main";
    for (selected, base, branch, upstream, expected, label) in [
        (
            Some(explicit),
            Some(main),
            Some("topic/ui"),
            Some(tracked),
            Some(explicit),
            Some("main"),
        ),
        (
            None,
            Some(main),
            Some("topic/ui"),
            Some(tracked),
            Some(main),
            Some("main"),
        ),
        (
            None,
            None,
            Some("topic/ui"),
            Some(tracked),
            Some(tracked),
            Some("topic/ui"),
        ),
        (
            None,
            None,
            Some("topic/ui"),
            None,
            Some(local),
            Some("topic/ui"),
        ),
        (None, None, None, Some(tracked), None, None),
    ] {
        let (mut state, received) = live_state();
        crate::sidebar_actions::new_workspace(&mut state);
        let key = state.selected_composer_key().unwrap();
        choose_workspace_isolation(&mut state, &key, WorkspaceIsolation::Worktree);
        let (cwd, reply) = received
            .try_iter()
            .find_map(|cmd| match cmd {
                BridgeCommand::Branch(BranchQuery::DefaultBase { cwd, reply }) => {
                    Some((cwd, reply))
                }
                _ => None,
            })
            .unwrap();
        let form = workspace_form_mut(&mut state, &key).unwrap();
        assert_eq!(cwd, form.project.checkout);
        form.worktree.selected_ref = selected.map(str::to_owned);
        let mut payload = fixture["message"]["payload"].clone();
        payload["defaultBaseRef"] = base.into();
        payload["currentBranch"] = branch.into();
        payload["upstreamRef"] = upstream.into();
        reply
            .set(Ok(default_base_ref(
                &serde_json::from_value(payload).unwrap(),
            )))
            .unwrap();
        assert!(drain_picked_files(&mut state));
        let form = workspace_form_mut(&mut state, &key).unwrap();
        assert_eq!(form.resolved_ref().as_deref().map(branch_label), label);
        for candidate in [explicit, main, tracked, local] {
            assert_eq!(form.ref_checked(candidate), expected == Some(candidate));
        }
        let source = serde_json::to_value(form.clone().into_source()).unwrap();
        assert_eq!(source["refName"].as_str(), expected);
    }
}

#[test]
fn workspace_picker_pr_source_and_attachment_follow_selection() {
    let (mut state, _) = live_state();
    crate::sidebar_actions::new_workspace(&mut state);
    let key = state.selected_composer_key().unwrap();
    choose_workspace_isolation(&mut state, &key, WorkspaceIsolation::Worktree);
    for checkout in [true, false] {
        let item = serde_json::from_value(serde_json::json!({
            "kind":"change_request","number":7,"title":"Widgets","state":"OPEN","url":"https://example.invalid/7",
            "body":null,"labels":[],"projectPath":"Acme/widgets","headRefName":"feature"
        })).unwrap();
        choose_workspace_pr(&mut state, &key, item, checkout);
        assert_eq!(state.compose.attachments[&key].len(), 1);
        let form = workspace_form_mut(&mut state, &key).unwrap();
        form.worktree.branch_name = "review".into();
        let source = serde_json::to_value(form.clone().into_source()).unwrap();
        assert_eq!(
            source["action"],
            if checkout { "checkout" } else { "branch-off" }
        );
        assert_eq!(source["refName"], "feature");
        assert_eq!(source["githubPrNumber"], 7);
        assert_eq!(
            source["checkoutSource"],
            serde_json::json!({"kind":"change_request","forge":"github","number":7,"projectPath":"Acme/widgets"})
        );
        assert_eq!(
            source.get("branchName").and_then(|v| v.as_str()),
            (!checkout).then_some("review")
        );
    }
    choose_workspace_isolation(&mut state, &key, WorkspaceIsolation::Directory);
    assert!(state.compose.attachments[&key].is_empty());
}

#[test]
fn workspace_picker_search_and_checkout_use_the_new_project() {
    let (mut state, received) = live_state();
    state.projects.push(crate::sidebar_model::ProjectInfo {
        id: "empty".into(),
        name: "Empty".into(),
        root_path: "/empty".into(),
        view_key: String::new(),
        non_git: false,
    });
    crate::sidebar_actions::new_workspace(&mut state);
    let key = state.selected_composer_key().unwrap();
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("new-workspace-project");
    rt.click("new-workspace-project-empty");
    rt.click("new-workspace-worktree");
    drain(&received);
    rt.click("new-workspace-ref");
    let suggestions = |expected: &str| {
        let BridgeCommand::Branch(BranchQuery::Suggestions { cwd, query, reply }) =
            received.try_recv().unwrap()
        else {
            panic!("expected branch suggestions")
        };
        assert_eq!(cwd, "/empty");
        assert_eq!(query, expected);
        reply
    };
    let stale = suggestions("");
    rt.click("new-workspace-ref-search");
    rt.key(KeyEvent::from(Key::Text("rel".into())));
    rt.frame(0.016);
    suggestions("rel")
        .set(Ok(vec!["refs/remotes/origin/release".into()]))
        .unwrap();
    stale.set(Ok(vec!["main".into()])).unwrap();
    rt.update_if(|state, _| drain_picked_files(state));
    rt.frame(0.016);
    assert!(rt.find("new-workspace-ref-main").is_none());
    rt.click("new-workspace-checkout-true");
    rt.click("new-workspace-ref-release");
    assert!(rt.find("new-workspace-branch-name").is_none());
    let form = rt.state.compose.drafts[&key]
        .fork
        .as_ref()
        .unwrap()
        .new_workspace
        .as_ref()
        .unwrap();
    assert_eq!(
        serde_json::to_value(form.clone().into_source()).unwrap(),
        serde_json::json!({
            "kind":"worktree","cwd":"/empty","projectId":"empty","action":"checkout","refName":"release"
        })
    );
}

#[test]
fn workspace_form_starts_without_a_project() {
    let (mut state, received) = live_state();
    crate::sidebar_actions::new_workspace(&mut state);
    let key = state.selected_composer_key().unwrap();
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("new-workspace-project");
    // A host that cannot make one does not offer it.
    assert!(rt.find("new-workspace-no-project").is_none());
    rt.update(|state, _| {
        state
            .server_info
            .get_or_insert_default()
            .features
            .insert(paseo_protocol::PROJECTLESS_WORKSPACES_FEATURE.into());
    });
    rt.frame(0.016);
    rt.click("new-workspace-no-project");
    assert!(rt.find("new-workspace-worktree").is_none());
    drain(&received);
    rt.update(|state, tx| {
        state.selected_composer_mut().replace_text("start");
        submit(state, tx);
    });
    let (request, setup) = received
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::CreateForkAgent(request, setup) => Some((request, setup)),
            _ => None,
        })
        .unwrap();
    // The host fills in the directory it makes.
    assert_eq!(request.cwd, "");
    assert_eq!(
        serde_json::to_value(setup.new_workspace.unwrap().into_source()).unwrap(),
        serde_json::json!({"kind":"managed_directory"})
    );
    assert!(rt.state.compose.creating.contains_key(&key));
}

#[test]
fn a_fork_without_a_project_gets_its_own_directory() {
    let (mut state, _received) = live_state();
    state
        .server_info
        .get_or_insert_default()
        .features
        .insert(paseo_protocol::PROJECTLESS_WORKSPACES_FEATURE.into());
    let source = state.selected_workspace.clone();
    let workspace = state
        .workspaces
        .iter_mut()
        .find(|w| w.id == source)
        .unwrap();
    workspace.project_id.clear();
    workspace.project_root_path.clear();
    let mut config = mock_agent_config("high", false, false);
    config.cwd = "/home/workspaces/wks_source".to_owned();
    config.project = None;
    open_fork_draft(&mut state, &source, config, fork_history(), true);
    let key = state.selected_composer_key().unwrap();
    let setup = state.compose.drafts[&key].fork.as_deref().unwrap();
    assert_eq!(setup.cwd, "");
    assert_eq!(
        serde_json::to_value(setup.new_workspace.clone().unwrap().into_source()).unwrap(),
        serde_json::json!({"kind":"managed_directory"})
    );
}

#[test]
fn workspace_form_sources_and_branch_validation() {
    let (mut state, received) = live_state();
    crate::sidebar_actions::new_workspace(&mut state);
    let key = state.selected_composer_key().unwrap();
    state.selected_composer_mut().replace_text("start");
    state.projects.push(crate::sidebar_model::ProjectInfo {
        id: "empty".into(),
        name: "Empty".into(),
        root_path: "/empty".into(),
        view_key: String::new(),
        non_git: false,
    });
    choose_project(&mut state, &key, "empty");
    choose_workspace_isolation(&mut state, &key, WorkspaceIsolation::Worktree);
    let source = |s: &mut State| {
        serde_json::to_value(workspace_form_mut(s, &key).unwrap().clone().into_source()).unwrap()
    };
    let mut expected = serde_json::json!({"kind":"worktree","cwd":"/empty","projectId":"empty"});
    assert_eq!(source(&mut state), expected);
    assert_eq!(
        state.compose.drafts[&key].fork.as_ref().unwrap().cwd,
        "/empty"
    );
    workspace_form_mut(&mut state, &key)
        .unwrap()
        .worktree
        .selected_ref = Some("release".into());
    expected["action"] = "branch-off".into();
    expected["refName"] = "release".into();
    assert_eq!(source(&mut state), expected);
    drain(&received);
    for name in ["BAD", "main", "feature/ui"] {
        state
            .compose
            .branches
            .get_mut(&key)
            .unwrap()
            .name
            .replace_text(name);
        query_branches(&mut state, &key, true);
        assert!(!can_send(&state));
        if name == "BAD" {
            assert!(received.try_recv().is_err());
            assert!(matches!(
                state.compose.branches[&key].validation.get(),
                Some(Err(_))
            ));
            continue;
        }
        let BridgeCommand::Branch(BranchQuery::Validate { cwd, reply, .. }) =
            received.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(cwd, "/empty");
        reply
            .set(if name == "main" {
                Err("already exists".into())
            } else {
                Ok(())
            })
            .unwrap();
        assert_eq!(can_send(&state), name != "main");
    }
    expected["branchName"] = "feature/ui".into();
    assert_eq!(source(&mut state), expected);
    workspace_form_mut(&mut state, &key)
        .unwrap()
        .worktree
        .checkout = true;
    expected.as_object_mut().unwrap().remove("branchName");
    expected["action"] = "checkout".into();
    assert_eq!(source(&mut state), expected);
}

#[test]
fn fork_workspace_form_is_shared_with_sidebar_and_limits_non_git_sources() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("sidebar-new-workspace");
    assert!(rt.find("new-workspace-form").is_some());
    assert!(rt.find("new-workspace-worktree").is_some());
    assert!(rt.find("composer-chat-history-attachment-pill").is_none());
    assert!(
        !drain(&received)
            .iter()
            .any(|command| matches!(command, BridgeCommand::CreateWorkspace { .. }))
    );
    rt.click("new-workspace-close");
    assert!(rt.find("workspace-tabs").is_some());
    rt.update(|state, _| {
        let source = state.selected_workspace.clone();
        let mut config = mock_agent_config("high", false, false);
        config.cwd = "/plain".to_owned();
        config.project = Some(ForkProject {
            id: "local".to_owned(),
            name: "Plain".to_owned(),
            checkout: String::new(),
            is_git: false,
            branch: None,
        });
        open_fork_draft(state, &source, config, fork_history(), true);
    });
    rt.frame(0.0);
    assert!(rt.find("new-workspace-form").is_some());
    assert!(rt.find("new-workspace-worktree").is_none());
    let key = rt.state.selected_composer_key().unwrap();
    let setup = rt.state.compose.drafts[&key].fork.as_ref().unwrap();
    assert_eq!(
        setup.new_workspace.as_ref().unwrap().project.checkout,
        "/plain"
    );
}

#[test]
fn fork_workspace_and_sidebar_worktree_drafts_leave_the_source_untouched() {
    for fork in [false, true] {
        let mut state = State::default();
        let source = state.selected_workspace.clone();
        let workspace = state
            .workspaces
            .iter_mut()
            .find(|ws| ws.id == source)
            .unwrap();
        workspace.kind = crate::state::WorkspaceKind::Worktree;
        workspace.path = "/worktrees/source".to_owned();
        let before = workspace.clone();
        if fork {
            open_fork_draft(
                &mut state,
                &source,
                mock_agent_config("high", false, false),
                fork_history(),
                true,
            );
        }
        let mut rt = runtime(state);
        rt.frame(0.0);
        if !fork {
            rt.click("sidebar-new-workspace");
        }
        let key = rt.state.selected_composer_key().unwrap();
        let form = rt.state.compose.drafts[&key]
            .fork
            .as_ref()
            .unwrap()
            .new_workspace
            .as_ref()
            .unwrap();
        assert_eq!(
            form.project.checkout,
            if fork {
                &before.path
            } else {
                &before.project_root_path
            }
            .as_str()
        );
        rt.click("new-workspace-worktree");
        rt.update(|state, _| {
            state
                .selected_composer_mut()
                .replace_text("start".to_owned())
        });
        rt.update(submit);
        let created = rt.state.selected_workspace().unwrap();
        assert_eq!(created.kind, crate::state::WorkspaceKind::Worktree);
        assert_ne!(created.path, before.path);
        assert_eq!(created.agents.len(), 1);
        assert!(rt.state.workspaces.contains(&before));
        assert!(!rt.state.compose.drafts.contains_key(&key));
    }
}

#[test]
fn fork_history_can_be_removed_without_losing_the_workspace_destination() {
    let (mut state, received) = live_state();
    let source = state.selected_workspace.clone();
    open_fork_draft(
        &mut state,
        &source,
        mock_agent_config("high", false, false),
        fork_history(),
        true,
    );
    drain(&received);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("composer-chat-history-remove");
    assert!(!can_send(&rt.state));
    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("fresh".to_owned())
    });
    rt.update(submit);
    assert!(
        matches!(drain(&received).as_slice(), [BridgeCommand::CreateForkAgent(_, setup)]
        if setup.new_workspace.is_some() && setup.history.is_none())
    );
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
        apply_change(state, ConfigChange::Mode("bypassPermissions".to_owned()));
        toggle_option(state, "ultracode");
    });
    let view = view_of(&rt.state);
    assert_eq!(view.model_id.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(view.model_label, "Sonnet 5.5");
    assert_eq!(view.thinking_id.as_deref(), Some("high"));
    assert_eq!(view.mode_id.as_deref(), Some("bypassPermissions"));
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
    assert_eq!(mode_id.as_deref(), Some("bypassPermissions"));
    assert_eq!(thinking.as_deref(), Some("high"));
    assert_eq!(
        options,
        BTreeMap::from([("ultracode".to_owned(), true.into())])
    );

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
fn bypass_menu_selection_sends_the_offered_mode() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    drain(&received);
    rt.click("composer-mode");
    rt.click("composer-mode-bypassPermissions");
    assert!(rt.state.open_menu.is_none());
    assert_eq!(view_of(&rt.state).mode_label().as_deref(), Some("Bypass"));
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::SetAgentConfig {
            change: ConfigChange::Mode(mode),
            ..
        }] if mode == "bypassPermissions"
    ));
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
        state
            .compose
            .provider_toast
            .as_ref()
            .map(|toast| toast.notice.message.as_str()),
        Some("Thinking level applies next turn")
    );
}

#[test]
fn provider_toast_durations_and_expiry() {
    use crate::timeline::NoticeLevel::*;
    for (level, seconds) in [(Info, 2.2), (Warning, 5.0), (Error, 3.2)] {
        let mut rt = runtime(State::default());
        rt.update(|state, tx| {
            finish_config_change(
                state,
                "agent",
                1,
                None,
                Some(ProviderNotice {
                    level,
                    message: "notice".into(),
                }),
            );
            assert!(!expire_notice(state, 100.0, tx));
            assert!(!expire_notice(state, 100.0 + seconds - 0.001, tx));
            assert!(expire_notice(state, 100.0 + seconds, tx));
            assert!(state.compose.provider_toast.is_none());
        });
    }
}

#[test]
fn provider_toast_replaces_across_agents_and_ignores_empty_responses() {
    use crate::timeline::NoticeLevel::*;
    let mut rt = fullscreen_runtime();
    rt.update(|state, tx| {
        finish_config_change(
            state,
            "first",
            1,
            None,
            Some(ProviderNotice {
                level: Info,
                message: "first".into(),
            }),
        );
        expire_notice(state, 0.0, tx);
        finish_config_change(
            state,
            "second",
            2,
            None,
            Some(ProviderNotice {
                level: Warning,
                message: "second".into(),
            }),
        );
        expire_notice(state, 1.0, tx);
        finish_config_change(state, "second", 3, None, None);
        finish_config_change(
            state,
            "second",
            4,
            None,
            Some(ProviderNotice {
                level: Error,
                message: "  \n ".into(),
            }),
        );
        assert!(!expire_notice(state, 2.2, tx));
        let toast = state.compose.provider_toast.as_ref().unwrap();
        assert_eq!(toast.seq, 2);
        assert_eq!(toast.notice.level, Warning);
        assert_eq!(toast.notice.message, "second");
        assert_eq!(toast.shown_until, Some(6.0));
        assert!(state.compose.notices.is_empty());
    });
    rt.frame(0.016);
    assert!(rt.find("provider-toast").is_some());
    assert!(rt.find("composer-notice").is_none());
    rt.update(|state, tx| assert!(expire_notice(state, 6.0, tx)));
    rt.frame(0.032);
    assert!(rt.find("provider-toast").is_none());
}

#[test]
fn disconnect_reverts_pending_changes_and_retries_uploads_once() {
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
    let original = attachment.id;
    assert!(matches!(
        attachment.kind,
        AttachmentKind::File {
            status: UploadStatus::Waiting,
            ..
        }
    ));
    assert!(state.visible_error.take().is_some());
    assert!(!can_send(&state));

    upload_finished(&mut state, original, Err("socket closed".to_owned()));
    retry_uploads(&mut state);
    retry_uploads(&mut state);
    let retry = match drain(&received).as_slice() {
        [
            BridgeCommand::UploadFile {
                attachment_id,
                path,
                file_name,
                mime_type,
            },
        ] => {
            assert_eq!(path, &file);
            assert_eq!(file_name, "notes.txt");
            assert_eq!(mime_type, "text/plain");
            *attachment_id
        }
        other => panic!("expected one retry, got {other:?}"),
    };
    assert_ne!(retry, original);
    let uploaded = UploadedFile {
        id: "upload_retry".to_owned(),
        file_name: "notes.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        size: 5,
        path: "/uploads/notes.txt".to_owned(),
    };
    upload_finished(&mut state, original, Ok(uploaded.clone()));
    assert!(!can_send(&state));
    assert!(state.visible_error.is_none());
    upload_finished(&mut state, retry, Ok(uploaded));
    assert_eq!(state.compose.attachments[&key][0].id, original);
    assert!(can_send(&state));
    fail_in_flight(&mut state, "offline again");
    retry_uploads(&mut state);
    assert!(drain(&received).is_empty(), "already uploaded");
}

#[test]
fn bmp_and_tiff_use_image_uploads_or_ordinary_files_on_inline_hosts() {
    let (mut state, received) = live_state();
    let key = state.selected_composer_key().expect("key");
    let dir = tempfile::tempdir().unwrap();
    for ext in ["bmp", "tif", "tiff"] {
        assert!(IMAGE_EXTENSIONS.contains(&ext));
        let path = dir
            .path()
            .join(format!("shot.{}", ext.to_ascii_uppercase()));
        std::fs::write(&path, b"fixture").unwrap();
        add_paths_to(&mut state, key.clone(), &[path], ext != "tif");
    }
    for header in [b"BM00", b"II*\0", b"MM\0*"] {
        add_image_bytes(&mut state, Arc::from(header.as_slice()));
    }
    assert!(state.visible_error.is_none());
    let mut rt = runtime(state);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::SendMessage(message)] = commands.as_slice() else {
        panic!("expected one send without eager uploads");
    };
    assert_eq!(message.images.len(), 6);
    for (image, mime) in message.images.iter().zip(
        ["image/bmp", "image/tiff", "image/tiff"]
            .into_iter()
            .cycle(),
    ) {
        assert_eq!(image.mime_type, mime);
        assert!(matches!(
            image_delivery(mime, true),
            ImageDelivery::Upload(Some(paseo_protocol::UploadedFileRole::Image))
        ));
        assert!(matches!(
            image_delivery(mime, false),
            ImageDelivery::Upload(None)
        ));
    }
    for mime in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
        assert!(matches!(image_delivery(mime, false), ImageDelivery::Inline));
    }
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
    // The image is sent as it was attached, wherever its file went.
    std::fs::remove_file(&png).expect("remove png");
    let attached = ImageSource::File {
        name: "shot.png".to_owned(),
        bytes: b"\x89PNG\r\n\x1a\n".to_vec().into(),
    };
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
            assert_eq!(
                message.attachments,
                vec![AgentAttachment::from(uploaded.clone())]
            );
            assert_eq!(message.images.len(), 1);
            assert_eq!(message.images[0].mime_type, "image/png");
            assert_eq!(message.images[0].source, attached);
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
            &query.provider,
            query.model.clone(),
            query.options.clone(),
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
        BTreeMap::from([("fast_mode".to_owned(), true.into())])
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
            .contains(&WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { id }))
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
            .contains(&WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { id }))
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
            .contains(&WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { id }))
    );
    select_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id });
    assert_eq!(state.composer.text, "keep me");
}

#[test]
fn an_agent_created_from_a_closed_or_left_draft_is_not_selected() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let closed = state.selected_composer_key().expect("draft key");
    let closed_id = closed.draft_tab_id().expect("draft tab");
    state
        .compose
        .creating
        .insert(closed.clone(), Creation::default());
    close_workspace_tab(&mut state, &WorkspaceTab::NewAgent { id: closed_id });
    let selected = state.selected_agent.clone();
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
            .contains(&WorkspaceTabSlot::Other(WorkspaceTab::NewAgent {
                id: left_id
            }))
    );
}

#[test]
fn workspace_tabs_seed_by_creation_time_then_id_and_ignore_completion_and_title() {
    let mut first = snapshot_with_usage(serde_json::Value::Null);
    first.id = "z".to_owned();
    first.created_at = "2026-01-01T08:59:59+09:00".to_owned();
    let mut second = snapshot_with_usage(serde_json::Value::Null);
    second.id = "a".to_owned();
    let mut third = second.clone();
    third.id = "b".to_owned();
    let mut workspace = crate::state::Workspace {
        id: "ws".to_owned(),
        agents: crate::bridge::workspace_agents("ws", vec![&third, &first, &second]),
        ..Default::default()
    };
    workspace.agents[2].status = AgentStatus::Streaming;
    workspace.agents[2].turn_open = true;
    let (mut state, _received) = live_state();
    state.replace_live_workspaces(vec![workspace.clone()]);
    let expected = ["z", "a", "b"].map(|id| WorkspaceTabSlot::Agent(id.to_owned()));
    assert_eq!(state.selected_workspace_tabs(), expected);
    select_agent(&mut state, "ws", "b");

    workspace.agents[2].title = "A generated title".to_owned();
    workspace.agents[2].status = AgentStatus::Idle;
    workspace.agents[2].turn_open = false;
    workspace.agents.rotate_right(1);
    state.replace_live_workspaces(vec![workspace]);
    assert_eq!(state.selected_workspace_tabs(), expected);
    assert_eq!(state.selected_agent().unwrap().title, "A generated title");
}

#[test]
fn workspace_tabs_append_after_panels_and_prune_only_departed_agents() {
    let (mut state, _received) = live_state();
    open_new_agent_tab(&mut state);
    open_plugin_panel_tab(&mut state, "local-example", "counter");
    let active = state.active_tab.clone();
    let mut expected = state.selected_workspace_tabs().to_vec();
    let mut directory = state.workspaces.clone();
    directory[0].agents.insert(
        0,
        AgentSession {
            id: "earlier".to_owned(),
            ..Default::default()
        },
    );
    state.replace_live_workspaces(directory.clone());
    expected.push(WorkspaceTabSlot::Agent("earlier".to_owned()));
    assert_eq!(state.selected_workspace_tabs(), expected);
    assert_eq!(state.active_tab, active);
    directory[0]
        .agents
        .retain(|agent| agent.id != "agent-review");
    state.replace_live_workspaces(directory);
    expected.remove(1);
    assert_eq!(state.selected_workspace_tabs(), expected);
    assert_eq!(state.active_tab, active);
    assert_eq!(state.selected_agent, "agent-claude");
}

#[test]
fn workspace_tabs_replace_a_draft_in_place_in_either_event_order() {
    use crate::bridge::BridgeEvent;

    for upsert_first in [true, false] {
        let (mut state, _received) = live_state();
        let (feed, events) = channel();
        state.bridge_events = Some(events);
        open_plugin_panel_tab(&mut state, "local-example", "counter");
        open_new_agent_tab(&mut state);
        let key = state.selected_composer_key().unwrap();
        let draft = WorkspaceTab::NewAgent {
            id: key.draft_tab_id().unwrap(),
        };
        open_new_agent_tab(&mut state);
        select_workspace_tab(&mut state, &draft);
        state
            .compose
            .creating
            .insert(key.clone(), Creation::default());
        let mut expected = state.selected_workspace_tabs().to_vec();
        let mut directory = state.workspaces.clone();
        directory[0].agents.insert(
            0,
            AgentSession {
                id: "created".to_owned(),
                title: "A".to_owned(),
                ..Default::default()
            },
        );
        let upsert = BridgeEvent::Directory {
            workspaces: directory.clone(),
        };
        let response = BridgeEvent::AgentCreated {
            workspace_id: key.workspace_id,
            draft_id: key.agent_id,
            agent_id: "created".to_owned(),
        };
        let mut rt = runtime(state);
        let poll = |rt: &mut Runtime<State>, event| {
            feed.send(event).unwrap();
            rt.update(|state, tx| {
                crate::live::poll(state, 0.0, tx);
            });
        };
        if upsert_first {
            poll(&mut rt, upsert);
            assert_eq!(
                rt.state.selected_workspace_tabs(),
                expected,
                "no duplicate while creating"
            );
            poll(&mut rt, response);
        } else {
            poll(&mut rt, response);
            let workspaces = rt.state.workspaces.clone();
            poll(&mut rt, BridgeEvent::Directory { workspaces });
            assert_eq!(
                rt.state.selected_workspace_tabs()[3],
                WorkspaceTabSlot::PendingAgent("created".to_owned())
            );
            rt.frame(0.0);
            assert!(rt.find("tab-created").is_some());
            assert!(rt.find("pending-agent").is_some());
            assert!(rt.state.selected_composer_key().is_none());
            poll(&mut rt, upsert);
        }
        poll(
            &mut rt,
            BridgeEvent::Directory {
                workspaces: directory,
            },
        );
        expected[3] = WorkspaceTabSlot::Agent("created".to_owned());
        assert_eq!(rt.state.selected_workspace_tabs(), expected);
        assert_eq!(rt.state.selected_agent, "created");
        assert_eq!(rt.state.active_tab, ActiveTab::Agent);
        rt.frame(0.0);
        let x = |key| rt.presented(key).unwrap().0[0];
        assert!(x("tab-plugin-local-example-counter") < x("tab-created"));
        assert!(x("tab-created") < x("tab-new-agent-2"));
    }
}

#[test]
fn workspace_tabs_a_late_create_response_reuses_the_draft_without_stealing_focus() {
    let (mut state, _received) = live_state();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().unwrap();
    open_plugin_panel_tab(&mut state, "local-example", "counter");
    let active = state.active_tab.clone();
    let mut expected = state.selected_workspace_tabs().to_vec();
    // A lost response can leave the newly listed agent open after the request times out.
    let mut directory = state.workspaces.clone();
    directory[0].agents.push(AgentSession {
        id: "retry".to_owned(),
        ..Default::default()
    });
    state.replace_live_workspaces(directory);
    assert_eq!(state.selected_workspace_tabs().len(), expected.len() + 1);
    agent_created(&mut state, &key.workspace_id, &key.agent_id, "retry");
    expected[2] = WorkspaceTabSlot::Agent("retry".to_owned());
    assert_eq!(state.selected_workspace_tabs(), expected);
    assert_eq!(state.active_tab, active);
    assert_eq!(state.selected_agent, "agent-claude");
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
fn reconnect_without_a_cached_catalogue_shows_loading_and_keeps_draft_choices() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let model = "claude-sonnet-5-5";
    apply_change(&mut state, ConfigChange::Model(Some(model.to_owned())));
    apply_change(&mut state, ConfigChange::Thinking(Some("high".to_owned())));
    let key = state.selected_composer_key().unwrap();
    assert_eq!(view_of(&state).model_label, "Sonnet 5.5");
    state.compose.clear_test_catalogs();
    drain(&received);

    for menu in [ShellMenu::ComposerModel, ShellMenu::ComposerThinking] {
        state.open_menu = Some(menu);
        state.connection = ConnectionStatus::Disconnected {
            reason: "closed".to_owned(),
        };
        fail_in_flight(&mut state, "closed");
        assert!(state.open_menu.is_none());
        assert!(state.compose.catalogs.is_empty());
        let stale = state.compose.catalog_generation;
        catalog_loaded(
            &mut state,
            stale,
            None,
            vec![ProviderCatalog::mock_claude()],
            false,
        );
        catalog_failed(&mut state, stale);
        assert!(state.compose.catalogs.is_empty());
        assert!(view_of(&state).models.is_empty());

        state.connection = ConnectionStatus::Connected {
            endpoint: "127.0.0.1:0".to_owned(),
        };
        ensure_draft_controls(&mut state);
        assert!(matches!(
            drain(&received).as_slice(),
            [BridgeCommand::FetchProviders { .. }]
        ));
    }
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(view_of(&rt.state).models.is_empty());
    assert!(rt.elements().iter().any(|element| {
        element.key.as_deref() == Some("composer-model")
            && element.label.as_deref() == Some("モデルを変更: claude-sonnet-5-5 · 読み込み中")
    }));
    assert!(rt.elements().iter().any(|element| {
        element.key.as_deref() == Some("composer-thinking")
            && element.label.as_deref() == Some("思考モード: 読み込み中")
    }));
    for trigger in ["composer-model", "composer-thinking"] {
        rt.click(trigger);
        assert!(rt.state.open_menu.is_none());
    }
    let draft = &rt.state.compose.drafts[&key];
    assert_eq!(draft.model.as_deref(), Some(model));
    assert_eq!(draft.thinking_option_id.as_deref(), Some("high"));

    let mut next = ProviderCatalog::mock_claude();
    next.models[0].id = "new-model".to_owned();
    next.models.truncate(1);
    rt.update(move |state, _| {
        catalog_loaded(
            state,
            state.compose.catalog_pending.unwrap(),
            None,
            vec![next],
            false,
        )
    });
    let view = view_of(&rt.state);
    assert!(!view.model_loading);
    assert_eq!(view.models.len(), 1);
    assert_eq!(view.models[0].id, "new-model");
    assert_eq!(view.model_id.as_deref(), Some(model));
    assert_eq!(view.thinking_id.as_deref(), Some("high"));
}

#[test]
fn reconnect_keeps_the_catalogue_and_draft_choices_and_revalidates() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    let model = "claude-sonnet-5-5";
    apply_change(&mut state, ConfigChange::Model(Some(model.to_owned())));
    apply_change(&mut state, ConfigChange::Thinking(Some("high".to_owned())));
    let key = state.selected_composer_key().unwrap();
    let target = selected_catalog(&state);
    install_catalog(
        &mut state,
        target,
        Some("first".into()),
        vec![ProviderCatalog::mock_claude()],
        false,
    );
    drain(&received);

    for menu in [ShellMenu::ComposerModel, ShellMenu::ComposerThinking] {
        state.open_menu = Some(menu);
        state.connection = ConnectionStatus::Disconnected {
            reason: "closed".to_owned(),
        };
        fail_in_flight(&mut state, "closed");
        assert!(state.open_menu.is_none());
        assert!(!view_of(&state).models.is_empty());
        state.connection = ConnectionStatus::Connected {
            endpoint: "127.0.0.1:0".to_owned(),
        };
        ensure_draft_controls(&mut state);
        assert!(drain(&received).iter().any(|cmd| matches!(cmd,
            BridgeCommand::FetchProviders { if_none_match: Some(hash), .. } if hash == "first"
        )));
        assert!(!view_of(&state).model_loading);
        assert_eq!(view_of(&state).model_label, "Sonnet 5.5");
    }
    let mut rt = runtime(state);
    rt.frame(0.0);
    let draft = &rt.state.compose.drafts[&key];
    assert_eq!(draft.model.as_deref(), Some(model));
    assert_eq!(draft.thinking_option_id.as_deref(), Some("high"));
    let generation = rt.state.compose.catalog_pending.unwrap();
    catalog_not_modified(&mut rt.state, generation, "first".into());
    assert!(rt.state.compose.catalog_pending.is_none());
    assert_eq!(view_of(&rt.state).model_label, "Sonnet 5.5");
    request_catalog(&mut rt.state);
    let generation = rt.state.compose.catalog_pending.unwrap();
    let mut next = ProviderCatalog::mock_claude();
    next.models[0].id = "new-model".to_owned();
    next.models.truncate(1);
    rt.update(move |state, _| {
        catalog_loaded(state, generation, Some("second".into()), vec![next], false)
    });
    let view = view_of(&rt.state);
    assert!(!view.model_loading);
    assert_eq!(view.models.len(), 1);
    assert_eq!(view.models[0].id, "new-model");
    assert_eq!(view.model_id.as_deref(), Some(model));
    assert_eq!(view.thinking_id.as_deref(), Some("high"));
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
    rt.update(move |state, _| {
        state.compose.catalogs.clear();
        ensure_catalog(state);
        catalog_loaded(
            state,
            state.compose.catalog_pending.unwrap(),
            None,
            vec![loading],
            false,
        );
    });
    let view = view_of(&rt.state);
    assert!(view.model_loading);
    assert!(view.model_label.contains("読み込み中"));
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

    rt.update(|state, _| {
        catalog_loaded(
            state,
            state.compose.catalog_pending.unwrap(),
            None,
            vec![ProviderCatalog::mock_claude()],
            false,
        )
    });
    rt.update(|state, tx| retry_failed_requests(state, 100.0, tx));
    rt.update(|state, tx| retry_failed_requests(state, 200.0, tx));
    assert_eq!(fetches(&received), 0, "a ready catalogue is kept");
    assert!(
        rt.state
            .compose
            .catalogue("claude")
            .is_some_and(|catalog| !catalog.models.is_empty())
    );
}

#[test]
fn a_file_attached_while_disconnected_waits_for_reconnect() {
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
    assert!(matches!(
        attachment.kind,
        AttachmentKind::File {
            status: UploadStatus::Waiting,
            ..
        }
    ));
    assert!(attachment.failed().is_none());
    state.connection = ConnectionStatus::Connected {
        endpoint: "127.0.0.1:0".to_owned(),
    };
    assert!(!can_send(&state));
    retry_uploads(&mut state);
    let attempt = match drain(&received).as_slice() {
        [
            BridgeCommand::UploadFile {
                attachment_id,
                path,
                ..
            },
        ] if *path == file => *attachment_id,
        other => panic!("expected the waiting file, got {other:?}"),
    };
    upload_finished(&mut state, attempt, Err("not a file".to_owned()));
    fail_in_flight(&mut state, "offline");
    retry_uploads(&mut state);
    assert!(drain(&received).is_empty());
    assert_eq!(
        state.compose.attachments[&key][0].failed(),
        Some("not a file")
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
fn thumbnail_glyph_only_appears_for_failed_decodes() {
    let mut valid = tiny_png();
    // Complete the fixture's PNG header with a one-pixel IDAT and IEND.
    valid.extend_from_slice(&[
        0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0, 5, 0, 1, 255, 137,
        153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ]);
    for (bytes, failed) in [(valid, false), (b"garbage".to_vec(), true)] {
        let (mut state, _) = live_state();
        add_image_bytes(&mut state, Arc::from(bytes));
        let thumbnail = state.compose.thumbnails.values().next().expect("thumbnail");
        let image = thumbnail.image.as_ref().expect("decode handle");
        assert_eq!(image.wait().is_err(), failed);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert_eq!(
            rt.elements()
                .iter()
                .any(|el| el.label.as_deref() == Some("画像を読み込めません")),
            failed
        );
    }
}

#[test]
fn message_images_deduplicate_and_retry_after_disconnect() {
    let (mut state, received) = live_state();
    let path = "/remote/shot.png".to_owned();
    let entries = [crate::state::TimelineEntry {
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "shot.png".into(),
        }],
        ..Default::default()
    }];
    load_message_thumbnails(&mut state, None, &entries);
    load_message_thumbnails(&mut state, None, &entries);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    fail_in_flight(&mut state, "offline");
    finish_message_image(&mut state, None, path.clone(), None);
    assert!(state.compose.message_thumbnails.is_empty());
    retry_message_images(&mut state);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    finish_message_image(&mut state, None, path.clone(), None);
    let thumbnail = &state.compose.message_thumbnails[&message_image_key(None, &path)];
    assert!(thumbnail.image.as_ref().expect("fallback").wait().is_err());
    assert!(thumbnail.failed());
    fail_in_flight(&mut state, "offline again");
    retry_message_images(&mut state);
    assert!(drain(&received).is_empty(), "completed errors stay local");
}

#[test]
fn successful_image_fetch_replaces_a_failed_thumbnail() {
    let (mut state, received) = live_state();
    let path = "/shared/shot.png".to_owned();
    let key = message_image_key(Some("peer"), &path);
    let entries = [crate::state::TimelineEntry {
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "shot.png".into(),
        }],
        ..Default::default()
    }];
    // The prefetch fails while the peer is offline and leaves a failed thumbnail.
    load_message_thumbnails(&mut state, Some("peer"), &entries);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    finish_message_image(&mut state, Some("peer"), path.clone(), None);
    let thumbnail = &state.compose.message_thumbnails[&key];
    assert!(thumbnail.image.as_ref().expect("fallback").wait().is_err());
    assert!(thumbnail.failed());

    // A fresh failure waits before it is requested again.
    load_message_thumbnails(&mut state, Some("peer"), &entries);
    assert!(drain(&received).is_empty());
    // Once the peer is back and the delay has passed, showing the image requests the failed key
    // again, and opening it replaces the failed thumbnail.
    let failed_at = state.compose.message_thumbnails[&key]
        .failed_at
        .expect("failure time");
    load_message_thumbnails_at(
        &mut state,
        Some("peer"),
        &entries,
        failed_at + FAILED_THUMBNAIL_RETRY + Duration::from_secs(1),
    );
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { server_id: Some(server), path: requested }]
            if server == "peer" && requested == &path
    ));
    open_message_image(&mut state, Some("peer"), path.clone());
    finish_message_image(
        &mut state,
        Some("peer"),
        path.clone(),
        Some(include_bytes!("../tests/golden/default.png").to_vec()),
    );
    let thumbnail = &state.compose.message_thumbnails[&key];
    assert!(thumbnail.image.as_ref().expect("image").wait().is_ok());
    assert!(!thumbnail.failed());
}

#[test]
fn successful_read_replaces_a_fallback_thumbnail_still_decoding() {
    let (mut state, received) = live_state();
    let path = "/shared/shot.png".to_owned();
    let key = message_image_key(Some("peer"), &path);
    let entries = [crate::state::TimelineEntry {
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "shot.png".into(),
        }],
        ..Default::default()
    }];
    load_message_thumbnails(&mut state, Some("peer"), &entries);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    finish_message_image(&mut state, Some("peer"), path.clone(), None);
    // The fallback is decoding: it does not report failure yet, but is still a fallback.
    let thumbnail = state.compose.message_thumbnails.get_mut(&key).unwrap();
    assert!(thumbnail.fallback);
    let pending = thumbnail.image.take();
    assert!(!thumbnail.failed());

    open_message_image(&mut state, Some("peer"), path.clone());
    drain(&received);
    finish_message_image(
        &mut state,
        Some("peer"),
        path.clone(),
        Some(include_bytes!("../tests/golden/default.png").to_vec()),
    );
    let thumbnail = &state.compose.message_thumbnails[&key];
    assert!(thumbnail.image.as_ref().expect("image").wait().is_ok());
    assert!(!thumbnail.failed());
    assert!(!thumbnail.fallback);
    drop(pending);
}

#[test]
fn a_fallback_thumbnail_is_replaceable_until_its_decode_finishes_successfully() {
    let (state, _received) = live_state();
    let cache = &state.compose.image_cache;
    let failed = cache.load_scaled(
        Arc::<[u8]>::from(&b"garbage"[..]),
        THUMBNAIL_POINTS,
        THUMBNAIL_SCALE,
    );
    assert!(failed.wait().is_err());
    let ok = cache.load_scaled(
        Arc::<[u8]>::from(&include_bytes!("../tests/golden/default.png")[..]),
        THUMBNAIL_POINTS,
        THUMBNAIL_SCALE,
    );
    assert!(ok.wait().is_ok());
    for (image, decoded_ok, replaceable) in [(failed, false, true), (ok, true, false)] {
        let thumbnail = Thumbnail {
            pixels: image.pixels().clone(),
            failure_reported: false,
            fallback: true,
            failed_at: None,
            image: Some(image),
        };
        assert_eq!(thumbnail.decoded_ok(), decoded_ok);
        assert_eq!(thumbnail.replaceable_by_read(), replaceable);
    }
}

#[test]
fn a_decode_failure_without_a_recorded_time_is_not_retried_at_once() {
    let (mut state, received) = live_state();
    let path = "/remote/corrupt.png".to_owned();
    let key = message_image_key(None, &path);
    let entries = [crate::state::TimelineEntry {
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "corrupt.png".into(),
        }],
        ..Default::default()
    }];
    load_message_thumbnails(&mut state, None, &entries);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    finish_message_image(&mut state, None, path.clone(), Some(b"garbage".to_vec()));
    let thumbnail = &state.compose.message_thumbnails[&key];
    assert!(thumbnail.image.as_ref().expect("decode").wait().is_err());
    assert!(thumbnail.failed());
    assert!(
        thumbnail.failed_at.is_none(),
        "the poll has not recorded the failure time yet"
    );

    // Showing the message again before the poll records the failure must not request the
    // corrupt bytes again right away.
    load_message_thumbnails(&mut state, None, &entries);
    assert!(drain(&received).is_empty());
    poll_thumbnail_errors(&mut state.compose);
    let failed_at = state.compose.message_thumbnails[&key]
        .failed_at
        .expect("failure time");
    load_message_thumbnails_at(
        &mut state,
        None,
        &entries,
        failed_at + FAILED_THUMBNAIL_RETRY - Duration::from_secs(1),
    );
    assert!(drain(&received).is_empty());
    load_message_thumbnails_at(
        &mut state,
        None,
        &entries,
        failed_at + FAILED_THUMBNAIL_RETRY + Duration::from_secs(1),
    );
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { path: requested, .. }] if requested == &path
    ));
}

#[test]
fn restored_queue_image_retries_a_failed_thumbnail() {
    let (mut state, received) = live_state();
    let path = "/remote/photo.png";
    let key = message_image_key(crate::state::host_id(&state), path);
    let image = state.compose.image_cache.load_scaled(
        Arc::<[u8]>::from(&b"garbage"[..]),
        THUMBNAIL_POINTS,
        THUMBNAIL_SCALE,
    );
    assert!(image.wait().is_err());
    state.compose.message_thumbnails.insert(
        key,
        Thumbnail {
            pixels: image.pixels().clone(),
            failure_reported: true,
            fallback: true,
            failed_at: Some(Instant::now() - FAILED_THUMBNAIL_RETRY - Duration::from_secs(1)),
            image: Some(image),
        },
    );
    restore_queue_image(&mut state);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { path: requested, .. }] if requested == path
    ));
}

#[test]
fn failed_message_thumbnail_waits_before_retrying() {
    let (mut state, received) = live_state();
    let path = "/remote/shot.png".to_owned();
    let key = message_image_key(None, &path);
    let entries = [crate::state::TimelineEntry {
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "shot.png".into(),
        }],
        ..Default::default()
    }];
    load_message_thumbnails(&mut state, None, &entries);
    drain(&received);
    finish_message_image(&mut state, None, path.clone(), None);
    let thumbnail = &state.compose.message_thumbnails[&key];
    assert!(thumbnail.image.as_ref().expect("fallback").wait().is_err());
    assert!(thumbnail.failed());
    let failed_at = thumbnail.failed_at.expect("failure time");

    // Showing the message again within the retry delay leaves the failed image alone.
    load_message_thumbnails(&mut state, None, &entries);
    assert!(drain(&received).is_empty());
    load_message_thumbnails_at(
        &mut state,
        None,
        &entries,
        failed_at + FAILED_THUMBNAIL_RETRY - Duration::from_secs(1),
    );
    assert!(drain(&received).is_empty());
    // Once the delay has passed, the thumbnail is requested again.
    load_message_thumbnails_at(
        &mut state,
        None,
        &entries,
        failed_at + FAILED_THUMBNAIL_RETRY + Duration::from_secs(1),
    );
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { path: requested, .. }] if requested == &path
    ));
}

#[test]
fn message_image_cache_keys_include_the_server_id() {
    let (mut state, received) = live_state();
    let path = "/shared/shot.png".to_owned();
    let entries = [crate::state::TimelineEntry {
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "shot.png".into(),
        }],
        ..Default::default()
    }];
    load_message_thumbnails(&mut state, Some("alpha"), &entries);
    load_message_thumbnails(&mut state, Some("beta"), &entries);
    let commands = drain(&received);
    assert!(matches!(
        commands.as_slice(),
        [
            BridgeCommand::FetchMessageImage { server_id: Some(alpha), path: first },
            BridgeCommand::FetchMessageImage { server_id: Some(beta), path: second },
        ] if alpha == "alpha" && beta == "beta" && first == &path && second == &path
    ));
    finish_message_image(&mut state, Some("alpha"), path.clone(), None);
    assert!(
        state
            .compose
            .message_thumbnails
            .contains_key(&message_image_key(Some("alpha"), &path))
    );
    assert!(
        !state
            .compose
            .message_thumbnails
            .contains_key(&message_image_key(Some("beta"), &path))
    );
    finish_message_image(&mut state, Some("beta"), path.clone(), None);
    assert!(
        state
            .compose
            .message_thumbnails
            .contains_key(&message_image_key(Some("beta"), &path))
    );
}

#[test]
fn remote_user_image_requests_the_displayed_server_and_reads_its_thumbnail() {
    let (mut state, received) = live_state();
    let path = "/shared/shot.png".to_owned();
    let entry = crate::state::TimelineEntry {
        id: "remote-photo".into(),
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            path: path.clone(),
            id: "id".into(),
            file_name: "shot.png".into(),
        }],
        ..Default::default()
    };
    load_message_thumbnails(&mut state, Some("peer"), std::slice::from_ref(&entry));
    let commands = drain(&received);
    assert!(matches!(
        commands.as_slice(),
        [BridgeCommand::FetchMessageImage { server_id: Some(server), path: requested }]
            if server == "peer" && requested == &path
    ));
    finish_message_image(
        &mut state,
        Some("peer"),
        path.clone(),
        Some(include_bytes!("../tests/golden/default.png").to_vec()),
    );
    let session = crate::state::AgentSession {
        timeline: vec![entry],
        ..Default::default()
    };
    state.remote_agent = Some(crate::state::RemoteAgentView {
        server_id: "peer".into(),
        agent_id: "agent-remote".into(),
        workspace_id: None,
        host_label: "Peer".into(),
        request_id: 1,
        loading: false,
        pending_before: None,
        error: None,
        session,
        start_cursor: None,
        has_older: false,
        loaded_older: false,
        retention: Default::default(),
        epoch: None,
        retirements: Default::default(),
        active_segment_start_seq: None,
        live: false,
        pending_permissions: Default::default(),
        supports_rewind: false,
        rewind_applies_live: false,
        pending_rewind: None,
        controls_provider: None,
        controls_model: None,
        controls_loaded: None,
        sending: false,
        send_request_id: 0,
        send_error: None,
    });
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(
        rt.elements()
            .iter()
            .any(|el| el.key.as_deref() == Some("timeline-entry-remote-photo-image-0")),
        "remote message image"
    );
    assert!(
        rt.state
            .compose
            .message_thumbnails
            .contains_key(&message_image_key(Some("peer"), &path))
    );
    rt.click("timeline-entry-remote-photo-image-0");
    let commands = drain(&received);
    assert!(matches!(
        commands.as_slice(),
        [BridgeCommand::FetchMessageImage { server_id: Some(server), path: requested }]
            if server == "peer" && requested == &path
    ));
}

#[test]
fn remote_markdown_image_resolves_against_the_displayed_server() {
    let (mut state, received) = live_state();
    let mut session = crate::state::AgentSession::default();
    session.config.cwd = "/repo".into();
    session.timeline = vec![crate::state::TimelineEntry {
        id: "remote-reply".into(),
        kind: TimelineKind::Assistant,
        body: "![shot](shot.png)".into(),
        ..Default::default()
    }];
    state.remote_agent = Some(crate::state::RemoteAgentView {
        server_id: "peer".into(),
        agent_id: "agent-remote".into(),
        workspace_id: None,
        host_label: "Peer".into(),
        request_id: 1,
        loading: false,
        pending_before: None,
        error: None,
        session,
        start_cursor: None,
        has_older: false,
        loaded_older: false,
        retention: Default::default(),
        epoch: None,
        retirements: Default::default(),
        active_segment_start_seq: None,
        live: false,
        pending_permissions: Default::default(),
        supports_rewind: false,
        rewind_applies_live: false,
        pending_rewind: None,
        controls_provider: None,
        controls_model: None,
        controls_loaded: None,
        sending: false,
        send_request_id: 0,
        send_error: None,
    });
    let mut rt = runtime(state);
    rt.frame(0.0);
    let commands = drain(&received);
    let request = commands
        .iter()
        .find_map(|command| match command {
            BridgeCommand::FetchMarkdownImage(request) => Some(request),
            _ => None,
        })
        .expect("markdown image request");
    assert_eq!(request.server_id, "peer");
    assert_eq!(request.cwd, "/repo");
    assert_eq!(request.path, "shot.png");
}

#[test]
fn poll_rebuilds_a_rendered_thumbnail_on_decode_failure_once() {
    let (mut state, _received) = live_state();
    add_image_bytes(&mut state, Arc::from(&b"invalid png"[..]));
    let key = state.selected_composer_key().unwrap();
    let id = state.compose.attachments[&key][0].id;
    // Hold the decode result back until the first frame, independent of worker speed.
    let image = state
        .compose
        .thumbnails
        .get_mut(&id)
        .unwrap()
        .image
        .take()
        .unwrap();
    let mut rt = runtime(state);
    let glyph = |rt: &Runtime<State>| {
        rt.elements()
            .iter()
            .any(|e| e.label.as_deref() == Some("画像を読み込めません"))
    };
    rt.frame(0.0);
    assert!(!glyph(&rt));
    assert!(image.wait().is_err());
    rt.update(move |state, tx| {
        state.compose.thumbnails.get_mut(&id).unwrap().image = Some(image);
        assert!(crate::live::poll(state, 0.0, tx));
        assert!(!poll_thumbnail_errors(&mut state.compose));
    });
    rt.frame(1.0 / 60.0);
    assert!(glyph(&rt));
}

#[test]
fn file_only_pending_row_names_files_without_changing_retry_text() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    let id = send_with_file(&mut rt, &received, "");
    rt.frame(0.0);
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref() == Some("notes.txt"))
    );
    let pending = &rt.state.compose.pending_sends[&id];
    assert!(pending.text.is_empty());
    let mut files = pending.attachments.clone();
    let mut second = files[0].clone();
    second.name = "data.csv".into();
    files.push(second);
    assert_eq!(prompt_display("", &files).0, "notes.txt, data.csv");
}

#[test]
fn sent_lightbox_escape_precedes_interrupt_and_late_download_stays_closed() {
    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let path = "/remote/shot.png";
    let entry = crate::state::TimelineEntry {
        id: "photo".into(),
        kind: TimelineKind::User,
        images: vec![crate::timeline::MessageImage {
            file_name: "shot.png".into(),
            path: path.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    load_message_thumbnails(&mut state, None, std::slice::from_ref(&entry));
    state.agent_by_id_mut("agent-claude").unwrap().timeline = vec![entry];
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("timeline-entry-photo-image-0");
    assert!(rt.find("lightbox-spinner").is_some());
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert!(rt.state.compose.lightbox.is_none());
    assert_eq!(interrupts(&received), 0);
    rt.update(move |state, _| finish_message_image(state, None, path.into(), None));
    assert!(rt.state.compose.lightbox.is_none());
    rt.click("timeline-entry-photo-image-0");
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    rt.click("lightbox-close");
    assert!(rt.state.compose.lightbox.is_none());
}

#[test]
fn lightbox_keeps_original_resolution_and_dismisses_only_outside() {
    let (mut state, received) = live_state();
    let path = "/remote/full.png";
    open_message_image(&mut state, None, path.into());
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchMessageImage { .. }]
    ));
    finish_message_image(
        &mut state,
        None,
        path.into(),
        Some(include_bytes!("../tests/golden/default.png").to_vec()),
    );
    let Some(Lightbox::Decoding(image) | Lightbox::Ready(image)) = &state.compose.lightbox else {
        panic!("missing original")
    };
    let [w, h] = image.wait().unwrap();
    let [tw, th] = state.compose.message_thumbnails[&message_image_key(None, path)]
        .image
        .as_ref()
        .unwrap()
        .wait()
        .unwrap();
    assert!(w > tw && h > th);
    poll_lightbox(&mut state.compose);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.pointer_down(640.0, 400.0);
    rt.pointer_up(640.0, 400.0);
    rt.frame(0.0);
    assert!(rt.state.compose.lightbox.is_some());
    rt.pointer_down(20.0, 400.0);
    rt.pointer_up(20.0, 400.0);
    rt.frame(0.0);
    assert!(rt.state.compose.lightbox.is_none());
}

fn restore_queue_image(state: &mut State) -> AgentAttachment {
    let image = AgentAttachment::UploadedFile {
        id: "upload_photo".into(),
        file_name: "photo.png".into(),
        mime_type: "image/png".into(),
        size: 42,
        path: "/remote/photo.png".into(),
        role: Some(paseo_protocol::UploadedFileRole::Image),
    };
    let mut item = queue_item(1);
    item.text.clear();
    item.attachments = Some(vec![image.clone()]);
    let agent = state.selected_agent.clone();
    state.restore_queued(&agent, item);
    image
}

#[test]
fn restored_queue_image_opens_from_daemon() {
    let (mut state, received) = live_state();
    restore_queue_image(&mut state);
    let key = state.selected_composer_key().unwrap();
    let id = state.compose.attachments[&key][0].id;
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click(&format!("attachment-image-{id}"));
    assert!(
        matches!(drain(&received).as_slice(), [BridgeCommand::FetchMessageImage { path, .. }] if path == "/remote/photo.png")
    );
    assert!(
        matches!(&rt.state.compose.lightbox, Some(Lightbox::Fetching { path, .. }) if path == "/remote/photo.png")
    );
    rt.update(|state, _| {
        finish_message_image(state, None, "/remote/photo.png".into(), Some(vec![1, 2, 3]))
    });
    assert!(matches!(
        rt.state.compose.lightbox,
        Some(Lightbox::Decoding(_) | Lightbox::Ready(_))
    ));
}

#[test]
fn restored_queue_image_only_preserves_media_and_upload() {
    let (mut state, _received) = live_state();
    let image = restore_queue_image(&mut state);
    let key = state.selected_composer_key().unwrap();
    let attachments = &state.compose.attachments[&key];
    let (body, media) = prompt_display("", attachments);
    assert!(body.is_empty());
    assert_eq!(media.len(), 1);
    let (images, ready) = outgoing_attachments(attachments);
    assert!(images.is_empty());
    assert_eq!(ready, vec![image]);
}

#[test]
fn composer_image_opens_without_removing_attachment() {
    let (mut state, _) = live_state();
    add_image_bytes(&mut state, Arc::from(&b"invalid png"[..]));
    let key = state.selected_composer_key().unwrap();
    let id = state.compose.attachments[&key][0].id;
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click(&format!("attachment-image-{id}"));
    assert!(rt.state.compose.lightbox.is_some());
    rt.click("lightbox-close");
    assert!(rt.state.compose.lightbox.is_none());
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
    load_message_thumbnails(&mut state, None, &entries);
    let path = "/nonexistent/uploads/upload_1/shot.png";
    assert!(
        !state
            .compose
            .message_thumbnails
            .contains_key(&message_image_key(None, path))
    );
    finish_message_image(&mut state, None, path.into(), None);
    let thumbnail = &state.compose.message_thumbnails[&message_image_key(None, path)];
    assert!(thumbnail.image.as_ref().expect("fallback").wait().is_err());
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
        inside("image-only")
            .iter()
            .any(|element| element.label.as_deref() == Some("画像を読み込めません"))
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
        state.compose.catalogs.clear();
        ensure_catalog(state);
    });
    assert_eq!(fetches(&received), 1);
    rt.update(|state, _| catalog_failed(state, state.compose.catalog_pending.unwrap()));
    rt.update(|state, _| ensure_catalog(state));
    assert_eq!(fetches(&received), 0, "a failure waits for the backoff");

    rt.update(|state, tx| retry_failed_requests(state, 10.0, tx));
    assert_eq!(fetches(&received), 0, "the first retry waits a second");
    rt.update(|state, tx| retry_failed_requests(state, 11.0, tx));
    assert_eq!(fetches(&received), 1);

    rt.update(|state, _| {
        catalog_loaded(
            state,
            state.compose.catalog_pending.unwrap(),
            None,
            vec![ProviderCatalog::mock_claude()],
            false,
        )
    });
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
        draft_controls_failed(
            state,
            &query.workspace_id,
            &query.draft_id,
            &query.provider,
            query.model,
            query.options,
        );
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
fn draft_controls_are_asked_again_when_listing_changes_the_creation_options() {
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
    let first = queries(&received).pop().expect("the draft's first query");
    rt.update(move |state, _| {
        draft_controls_loaded(
            state,
            &first.workspace_id,
            &first.draft_id,
            &first.provider,
            first.model.clone(),
            first.options.clone(),
            mock_controls(first.model.as_deref()),
        );
        toggle_option(state, "fast_mode");
    });
    let toggled = queries(&received)
        .pop()
        .expect("a query with the toggled option");
    assert_eq!(toggled.options.get("fast_mode"), Some(&true.into()));

    // The new model's first query cannot include fast_mode yet: its controls are not listed.
    rt.update(|state, _| {
        apply_change(
            state,
            ConfigChange::Model(Some("claude-fable-5-2".to_owned())),
        );
    });
    let switched = queries(&received).pop().expect("the new model's query");
    assert_eq!(switched.model.as_deref(), Some("claude-fable-5-2"));
    assert!(
        switched.options.is_empty(),
        "the new model's toggles are not known yet"
    );

    // Listing them brings fast_mode back into the creation options, so the draft asks again with
    // the effective options.
    rt.update({
        let switched = switched.clone();
        move |state, _| {
            draft_controls_loaded(
                state,
                &switched.workspace_id,
                &switched.draft_id,
                &switched.provider,
                switched.model.clone(),
                switched.options.clone(),
                mock_controls(switched.model.as_deref()),
            );
        }
    });
    let refetched = queries(&received)
        .pop()
        .expect("a refetch with the effective options");
    assert_eq!(refetched.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(refetched.options.get("fast_mode"), Some(&true.into()));
}

#[test]
fn stale_draft_controls_responses_leave_the_retry_state_alone() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| open_new_agent_tab(state));
    let key = rt.state.selected_composer_key().expect("draft key");
    let queries = |received: &Receiver<BridgeCommand>| {
        drain(received)
            .into_iter()
            .filter_map(|command| match command {
                BridgeCommand::FetchDraftControls(query) => Some(query),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let first = queries(&received).pop().expect("the first query");
    rt.update(|state, _| {
        apply_change(
            state,
            ConfigChange::Model(Some("claude-fable-5-2".to_owned())),
        );
    });
    let second = queries(&received).pop().expect("the second query");
    assert_eq!(second.model.as_deref(), Some("claude-fable-5-2"));

    // A failure for the superseded query leaves the draft and the shared failure flag alone,
    // so changing to another model asks at once.
    rt.update({
        let first = first.clone();
        move |state, _| {
            draft_controls_failed(
                state,
                &first.workspace_id,
                &first.draft_id,
                &first.provider,
                first.model.clone(),
                first.options.clone(),
            );
        }
    });
    assert!(!rt.state.compose.draft_controls_failed);
    assert_eq!(
        rt.state.compose.drafts[&key].controls_model,
        Some(Some("claude-fable-5-2".to_owned()))
    );
    rt.update(|state, _| {
        apply_change(
            state,
            ConfigChange::Model(Some("claude-sonnet-5-5".to_owned())),
        );
    });
    let third = queries(&received)
        .pop()
        .expect("a query right after the model changed");
    assert_eq!(third.model.as_deref(), Some("claude-sonnet-5-5"));

    // The current query fails and starts its backoff; a late success for the first query must
    // not reset it.
    rt.update({
        let third = third.clone();
        move |state, tx| {
            draft_controls_failed(
                state,
                &third.workspace_id,
                &third.draft_id,
                &third.provider,
                third.model.clone(),
                third.options.clone(),
            );
            retry_failed_requests(state, 10.0, tx);
        }
    });
    assert!(rt.state.compose.draft_controls_failed);
    rt.update(move |state, _| {
        draft_controls_loaded(
            state,
            &first.workspace_id,
            &first.draft_id,
            &first.provider,
            first.model.clone(),
            first.options.clone(),
            mock_controls(first.model.as_deref()),
        );
    });
    assert_eq!(rt.state.compose.draft_controls_retry.at, Some(11.0));
    rt.update(|state, tx| retry_failed_requests(state, 11.0, tx));
    let retried = queries(&received).pop().expect("the backoff retries");
    assert_eq!(retried.model.as_deref(), Some("claude-sonnet-5-5"));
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

#[test]
fn escape_restores_only_undispatched_sends_in_order_once() {
    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let mut rt = runtime(state);
    let key = rt.state.selected_composer_key().unwrap();
    let active = send_with_file(&mut rt, &received, "already dispatched");
    let dispatched = rt.state.compose.pending_sends[&active].dispatch.clone();
    assert!(dispatched.try_dispatch());
    let first = send_with_file(&mut rt, &received, "first");
    let second = send_with_file(&mut rt, &received, "second");

    rt.update(|state, tx| assert!(crate::on_key(state, &KeyEvent::from(Key::Escape), tx)));
    assert_eq!(interrupts(&received), 1);
    assert!(!dispatched.withdrawn());
    for id in [first, second] {
        let pending = &rt.state.compose.pending_sends[&id];
        assert!(pending.dispatch.withdrawn());
        assert!(!pending.dispatch.try_dispatch());
    }
    rt.update(move |state, _| {
        message_send_finished(state, active, true);
        message_send_finished(state, first, false);
        message_send_finished(state, second, false);
        // Late completions cannot put either message back again.
        message_send_finished(state, first, false);
        message_send_finished(state, second, true);
    });
    assert_eq!(rt.state.composer.text, "first\n\nsecond");
    assert_eq!(rt.state.compose.attachments[&key].len(), 2);
    let rows = pending_rows(&rt.state, &key.agent_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "already dispatched");
    assert!(rt.state.visible_error.is_none());
}

#[test]
fn app_escape_withdraws_an_idle_upload_without_composer_focus() {
    let (mut state, received) = live_state();
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    state.set_agent_status(&workspace, &agent, AgentStatus::Idle);
    let mut rt = runtime(state);
    let id = send_with_file(&mut rt, &received, "pending");
    rt.update(|state, tx| assert!(crate::on_key(state, &KeyEvent::from(Key::Escape), tx)));
    assert!(rt.state.compose.pending_sends[&id].dispatch.withdrawn());
    assert_eq!(interrupts(&received), 0);
}

#[test]
fn idle_escape_withdraws_before_new_input_without_interrupting() {
    let (mut state, received) = live_state();
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    state.set_agent_status(&workspace, &agent, AgentStatus::Idle);
    let mut rt = runtime(state);
    let key = rt.state.selected_composer_key().unwrap();
    let first = send_with_file(&mut rt, &received, "first");
    let second = send_with_file(&mut rt, &received, "second");
    rt.frame(0.0);
    rt.click(view::COMPOSER_INPUT_KEY);
    assert!(can_withdraw(&rt.state));
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(1.0 / 60.0);
    assert_eq!(interrupts(&received), 0);
    let a = rt.state.compose.pending_sends[&first].attachments[0].clone();
    let b = rt.state.compose.pending_sends[&second].attachments[0].id;
    let first_id = a.id;
    rt.update(move |state, _| {
        assert!(state.compose.pending_sends[&first].dispatch.withdrawn());
        assert!(state.compose.pending_sends[&second].dispatch.withdrawn());
        state
            .selected_composer_mut()
            .replace_text("newer".to_owned());
        add_image_bytes(state, Arc::from(&b"png"[..]));
        let key = state.selected_composer_key().unwrap();
        state.compose.attachments.get_mut(&key).unwrap().push(a);
        for id in [first, second, first] {
            message_send_finished(state, id, false);
        }
    });
    assert_eq!(
        rt.state.composer.text,
        "first

second

newer"
    );
    assert_eq!(rt.state.composer.anchor, rt.state.composer.text.len());
    assert_eq!(rt.state.composer.focus, rt.state.composer.anchor);
    let list = &rt.state.compose.attachments[&key];
    assert_eq!(list.len(), 3);
    assert_eq!((list[0].id, list[1].id), (first_id, b));
    assert_ne!(list[2].id, first_id);
}

#[test]
fn interrupt_preserves_other_agents_and_merges_newer_input() {
    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let mut rt = runtime(state);
    let first = send_with_file(&mut rt, &received, "other agent");
    rt.update(|state, _| {
        select_agent(state, "ws-paseo", "agent-review");
        stream_selected(state);
    });
    drain(&received);
    let second = send_with_file(&mut rt, &received, "withdraw me");
    rt.update(|state, _| {
        state
            .selected_composer_mut()
            .replace_text("newer".to_owned());
        crate::state::interrupt_selected_agent(state);
    });
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::InterruptAgent { agent_id }] if agent_id == "agent-review"
    ));
    let other = &rt.state.compose.pending_sends[&first];
    assert!(other.dispatch.try_dispatch());
    assert!(rt.state.compose.pending_sends[&second].dispatch.withdrawn());
    rt.update(move |state, _| message_send_finished(state, second, false));
    assert_eq!(rt.state.composer.text, "withdraw me\n\nnewer");
    assert!(pending_rows(&rt.state, "agent-review").is_empty());
    assert_eq!(pending_rows(&rt.state, "agent-claude").len(), 1);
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
fn escape_withdraws_follow_up_while_stop_is_pending() {
    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("interrupt");
    assert_eq!(interrupts(&received), 1);

    let id = send_with_file(&mut rt, &received, "follow-up");
    rt.update(|state, tx| assert!(crate::on_key(state, &Key::Escape.into(), tx)));
    assert!(rt.state.compose.pending_sends[&id].dispatch.withdrawn());
    rt.update(move |state, _| message_send_finished(state, id, false));
    assert_eq!(rt.state.composer.text, "follow-up");
    assert_eq!(interrupts(&received), 0);
}

#[test]
fn stop_and_escape_share_pending_interrupts_per_agent() {
    use crate::bridge::BridgeEvent;
    use crate::state::interrupt_selected_agent;

    let (mut state, received) = live_state();
    let (feed, events) = channel();
    state.bridge_events = Some(events);
    stream_selected(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("interrupt");
    rt.frame(1.0 / 60.0);
    assert!(rt.elements().iter().any(|el| {
        el.key.as_deref() == Some("interrupt")
            && !el.focusable
            && el.label.as_deref() == Some("エージェントをキャンセル中")
    }));
    rt.update(|state, tx| assert!(crate::on_key(state, &Key::Escape.into(), tx)));
    assert_eq!(interrupts(&received), 1);

    rt.update(|state, _| {
        select_agent(state, "ws-paseo", "agent-review");
        stream_selected(state);
        interrupt_selected_agent(state);
        state.replace_live_workspaces(state.workspaces.clone());
    });
    assert_eq!(interrupts(&received), 1);
    assert_eq!(rt.state.compose.cancelling.len(), 2);

    feed.send(BridgeEvent::InterruptFailed {
        agent_id: "agent-review".to_owned(),
    })
    .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
        assert!(state.compose.cancelling.contains("agent-claude"));
        assert!(!state.compose.cancelling.contains("agent-review"));
        interrupt_selected_agent(state);
    });
    assert_eq!(interrupts(&received), 1, "a failed request can be retried");

    let mut workspaces = rt.state.workspaces.clone();
    workspaces[0].agents[0].status = AgentStatus::Idle;
    feed.send(BridgeEvent::Directory { workspaces }).unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
        assert!(!state.compose.cancelling.contains("agent-claude"));
        assert!(state.compose.cancelling.contains("agent-review"));
    });
    feed.send(BridgeEvent::ConnectionChanged(
        ConnectionStatus::Disconnected {
            reason: "connection lost".to_owned(),
        },
    ))
    .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
        assert!(state.compose.cancelling.is_empty());
        interrupt_selected_agent(state);
    });
    assert_eq!(interrupts(&received), 0);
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

    // Start a fresh turn so the previous interrupt is no longer pending.
    rt.update(|state, _| {
        state.set_agent_status("ws-paseo", "agent-claude", AgentStatus::Idle);
        stream_selected(state);
    });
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
fn mod_enter_inserts_a_newline_and_command_enter_sends_after_ime_commit() {
    let (mut state, received) = live_state();
    state.settings.send_shortcut = crate::preferences::SendShortcut::ModEnter;
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click(view::COMPOSER_INPUT_KEY);
    rt.key(KeyEvent::from(Key::Text("a".into())));
    rt.frame(0.0);
    drain(&received);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);
    assert_eq!(rt.state.composer.text, "a\n");
    let send = KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    };
    rt.ime(rune::Ime::Preedit("ni".into(), Some((0, 2)), Vec::new()));
    rt.frame(0.0);
    assert!(rt.state.composer.preedit().is_some());
    rt.key(send.clone());
    rt.frame(0.0);
    assert!(drain(&received).is_empty());
    rt.ime(rune::Ime::Commit("に".into()));
    rt.frame(0.0);
    rt.key(send);
    rt.frame(0.0);
    match drain(&received).as_slice() {
        [BridgeCommand::SendMessage(message)] => assert_eq!(message.text, "a\nに"),
        other => panic!("expected one SendMessage, got {other:?}"),
    }
}

#[test]
fn running_turn_uses_the_selected_wire_behavior_with_queue_falling_back_to_steer() {
    use crate::preferences::SendBehavior as Preference;
    for (setting, expected) in [
        (Preference::Interrupt, "interrupt"),
        (Preference::Queue, "steer"),
    ] {
        let (mut state, received) = live_state();
        stream_selected(&mut state);
        state.settings.send_behavior = setting;
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.click(view::COMPOSER_INPUT_KEY);
        rt.key(KeyEvent::from(Key::Text("x".into())));
        rt.frame(0.0);
        drain(&received);
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.0);
        match drain(&received).as_slice() {
            [BridgeCommand::SendMessage(message)] => {
                assert_eq!(serde_json::to_value(message.behavior).unwrap(), expected);
            }
            other => panic!("expected one SendMessage, got {other:?}"),
        }
    }
}

#[test]
fn queue_shortcuts_choose_the_default_or_alternate_only_during_a_turn() {
    use crate::preferences::{
        SendBehavior as Pref,
        SendShortcut::{Enter, ModEnter},
    };
    use SendBehavior::{Interrupt, Queue, Steer};

    for (preference, shortcut, modified, running, expected) in [
        (Pref::Steer, Enter, false, true, Steer),
        (Pref::Steer, Enter, true, true, Queue),
        (Pref::Interrupt, Enter, true, true, Queue),
        (Pref::Queue, Enter, false, true, Queue),
        (Pref::Queue, Enter, true, true, Interrupt),
        (Pref::Steer, ModEnter, true, true, Steer),
        (Pref::Queue, ModEnter, true, true, Queue),
        (Pref::Steer, Enter, true, false, Steer),
        (Pref::Queue, Enter, false, false, Interrupt),
        (Pref::Queue, Enter, true, false, Interrupt),
    ] {
        let (mut state, received) = live_state();
        state.queue_supported = true;
        if running {
            stream_selected(&mut state);
        } else {
            state.set_agent_status("ws-paseo", "agent-claude", AgentStatus::Idle);
        }
        state.settings.send_shortcut = shortcut;
        state.settings.send_behavior = preference;
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.click(view::COMPOSER_INPUT_KEY);
        rt.key(KeyEvent::from(Key::Text("next".into())));
        rt.frame(0.0);
        drain(&received);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods {
                cmd: modified,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        let commands = drain(&received);
        let [BridgeCommand::SendMessage(message)] = commands.as_slice() else {
            panic!("expected one SendMessage, got {commands:?}");
        };
        assert_eq!(
            message.behavior, expected,
            "{preference:?} {shortcut:?} modified={modified} running={running}"
        );
        assert!(rt.state.composer.text.is_empty());
        assert_eq!(
            pending_rows(&rt.state, &message.agent_id).is_empty(),
            expected == Queue
        );
        if expected == Queue {
            let id = message.send_id.unwrap();
            assert!(can_withdraw(&rt.state));
            rt.update(|state, _| message_send_finished(state, id, true));
            assert!(rt.state.compose.pending_sends.is_empty());
            assert!(!can_withdraw(&rt.state));
        }
    }
}

#[test]
fn legacy_queue_default_interrupts_before_falling_back_to_steer() {
    let (mut state, _) = live_state();
    state.queue_supported = false;
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    let request = crate::state::sample_permission(&state);
    state.upsert_live_permission(&request.agent_id, &request);
    assert_eq!(
        send_behavior(&state, state.selected_agent().unwrap(), false),
        SendBehavior::Interrupt
    );
}

#[test]
fn queue_default_interrupts_a_pending_permission_prompt() {
    let (mut state, _) = live_state();
    state.queue_supported = true;
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    let request = crate::state::sample_permission(&state);
    state.upsert_live_permission(&request.agent_id, &request);
    let agent = state.selected_agent().unwrap();
    assert_eq!(send_behavior(&state, agent, false), SendBehavior::Interrupt);
    assert_eq!(send_behavior(&state, agent, true), SendBehavior::Queue);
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
fn linked_paste_only_converts_when_a_destination_is_missing() {
    let html = r#"<p>See <a href="https://a.test/?x=1&amp;y=2"><b>日本語</b></a><br>next</p><p><a href='/b'>[B]</a></p>"#;
    assert_eq!(linked_paste_markdown("text", "<p>text</p>"), None);
    assert_eq!(
        linked_paste_markdown("[A](https://a.test/?x=1&y=2) /b", html),
        None
    );
    assert_eq!(
        linked_paste_markdown("https://a.test/?x=1&y=2 B", html).as_deref(),
        Some("See [日本語](https://a.test/?x=1&y=2)\nnext\n\n[\\[B\\]](/b)")
    );
}

#[test]
fn linked_paste_replaces_the_selection_as_one_undo_step() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click(view::COMPOSER_INPUT_KEY);
    rt.paste("before old after");
    rt.frame(0.02);
    rt.state.composer.anchor = 7;
    rt.state.composer.focus = 10;
    rt.paste_content(ClipboardContent::new("new").with_html("<a href='/new'>new</a>"));
    rt.frame(0.02);
    assert_eq!(rt.state.composer.text, "before [new](/new) after");
    rt.state.composer.undo();
    assert_eq!(rt.state.composer.text, "before old after");
}

#[test]
fn live_picker_routes_pending_images_to_the_originating_draft_and_accepts_cancel() {
    let (mut state, _received) = live_state();
    open_new_agent_tab(&mut state);
    let origin = state.selected_composer_key().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("picked.png");
    std::fs::write(&path, tiny_png()).unwrap();
    let (wake, woke) = channel();
    state.compose.waker = Some(Arc::new(move || wake.send(()).unwrap()));
    state.compose.picker_override = Some(Arc::new(move |images_only| {
        assert!(images_only);
        Some(vec![path.clone()])
    }));
    open_file_picker(&mut state, true);
    let timeout = std::time::Duration::from_secs(5);
    woke.recv_timeout(timeout).expect("picker did not wake");
    open_new_agent_tab(&mut state);
    let current = state.selected_composer_key().unwrap();
    assert_ne!(origin, current);
    assert!(drain_picked_files(&mut state));
    assert_eq!(state.compose.attachments[&origin].len(), 1);
    assert_eq!(state.compose.attachments[&origin][0].name, "picked.png");
    let (cancel, cancelled) = channel();
    state.compose.picker_override = Some(Arc::new(move |_| {
        cancel.send(()).unwrap();
        None
    }));
    open_file_picker(&mut state, false);
    cancelled.recv_timeout(timeout).expect("cancel picker");
    drain_picked_files(&mut state);
    assert!(
        state
            .compose
            .attachments
            .get(&current)
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(state.compose.attachments[&origin].len(), 1);
}

#[test]
fn pasting_an_image_or_files_into_the_composer_attaches_them() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.frame(0.0);
    let key = rt.state.selected_composer_key().expect("key");
    rt.click(view::COMPOSER_INPUT_KEY);
    let image = ClipboardImage::from_png(tiny_png()).expect("a valid PNG header");
    rt.paste_content(
        ClipboardContent::new("image")
            .with_html("<a href='/image'>image</a>")
            .with_image(image),
    );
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
        sidebar_items: Vec::new(),
        row_badges: Vec::new(),
        plugin_id: "local-example".to_owned(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        timeline_transformers: Vec::new(),
        timeline_renderers: Vec::new(),
        panels: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        shortcuts: Default::default(),
        attachment_sources: Vec::new(),
        timeline: Default::default(),
        composer: Default::default(),
        file_panels: Default::default(),
        composer_pills: vec![ComposerPillContribution {
            key: "pill-1".to_owned(),
            id: "counter-pill".to_owned(),
            workspace_id: state.selected_workspace.clone(),
            agent_id: state.selected_agent.clone(),
            title: "Counter pill".to_owned(),
            icon: Some(paseo_plugin_ui::PluginIcon::Named("Blocks".into())),
            label: Some("Count".to_owned()),
            ..Default::default()
        }],
    }];
    let mut rt = runtime(state);
    rt.frame(0.0);

    assert_eq!(
        rt.state.plugin_runtime_snapshots[0].composer_pills[0].icon,
        Some(paseo_plugin_ui::PluginIcon::Named("Blocks".into()))
    );
    assert!(
        rt.find("composer-plugin-icon-local-example-counter-pill")
            .is_some()
    );
    rt.click("composer-diff-pill");
    assert!(rt.state.explorer_open);
    assert_eq!(
        rt.state.explorer_tab(),
        crate::explorer::ExplorerTab::Changes
    );
    rt.update(|state, _| state.toggle_explorer());
    rt.frame(1.0 / 60.0);

    drain(&received);
    rt.click("composer-plugin-pill-local-example-counter-pill");
    match drain(&received).as_slice() {
        [
            BridgeCommand::PressPluginComposerPill {
                plugin_id,
                pill_key,
                path,
            },
        ] => {
            assert!(path.is_empty());
            assert_eq!(plugin_id, "local-example");
            assert_eq!(pill_key, "pill-1");
        }
        other => panic!("expected one PressPluginComposerPill, got {other:?}"),
    }
}

#[test]
fn compact_model_label_requires_spare_width() {
    let view = view_of(&State::default());
    let combined = format!("{} {}", view.model_label, view.thinking_label().unwrap());
    let measure = |s: &str| s.chars().count() as f32;
    let full = measure(&combined);
    assert_eq!(view.compact_model_label(full + 1., measure), combined);
    for available in [full, full - 1., 1.] {
        assert_eq!(
            view.compact_model_label(available, measure),
            view.model_label
        );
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
fn toolbar_hysteresis_keeps_the_current_density_for_twelve_points() {
    let mut state = State::default();
    stream_selected(&mut state);
    state.sidebar_open = false;
    let viewport = |width: f32| (width + 32.0, 900.0);
    // Tight fits at 308 pt: 20 box inset, 68 actions, 32 attach, 92 model and 3 × 32.
    let mut rt = Runtime::new(state, view, viewport(308.0), Env::new(true, 1.0));
    rt.frame(0.0);
    for (width, expected) in [
        (308.0, Density::Tight),
        (296.0, Density::Tight),
        (295.0, Density::Compact),
        (319.0, Density::Compact),
        (320.0, Density::Tight),
    ] {
        rt.set_viewport(viewport(width), 1.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.compose.toolbar_density, Some(expected), "{width}");
        assert_eq!(
            rt.find("composer-mode").is_some(),
            expected == Density::Tight
        );
    }
}

#[test]
fn folding_an_open_toolbar_menu_dismisses_it() {
    for trigger in ["composer-thinking", "composer-mode", "composer-features"] {
        let mut state = State::default();
        stream_selected(&mut state);
        state.sidebar_open = false;
        let mut rt = Runtime::new(state, view, (440.0, 600.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt.click(trigger);
        assert!(rt.state.open_menu.is_some(), "{trigger}");
        rt.set_viewport((300.0, 600.0), 1.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.find(trigger).is_none(), "{trigger}");
        assert!(rt.state.open_menu.is_none(), "{trigger}");
    }
}

#[test]
fn the_context_ring_keeps_its_place_without_usage() {
    let toolbar = |usage: bool| {
        let mut state = State::default();
        stream_selected(&mut state);
        let agent_id = state.selected_agent.clone();
        if !usage {
            state.agent_by_id_mut(&agent_id).unwrap().config.usage = None;
        }
        state.sidebar_open = false;
        let mut rt = Runtime::new(state, view, (332.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        ["composer-context", "composer-thinking", "composer-model"].map(|key| rt.find(key))
    };
    assert!(toolbar(false)[0].is_some());
    assert_eq!(toolbar(false), toolbar(true));
}

#[test]
fn folded_model_menu_keeps_agent_settings_reachable() {
    for width in [
        360.0, 310.0, 300.0, 214.0, 180.0, 150.0, 148.0, 147.0, 116.0, 68.0,
    ] {
        let mut state = State::default();
        stream_selected(&mut state);
        // Isolate toolbar breakpoints from the sidebar's adaptive width.
        state.sidebar_open = false;
        let window = width + 32.0;
        let mut rt = Runtime::new(state, view, (window, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let rect = |key: &str| {
            rt.elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing {key}"))
                .rect
        };
        let row = rect("composer-toolbar");
        assert_eq!(rect("composer-box")[2], width, "{row:?}");
        assert_eq!(rt.find("composer-context").is_some(), row[2] >= 128.0);
        if width == 68.0 {
            // This synthetic width leaves less space than three buttons occupy.
            assert_eq!(row[2], 48.0);
            continue;
        }
        if width < 214.0 {
            let controls = rect("composer-controls");
            let model = rect("composer-model");
            assert!(model[0] + model[2] <= controls[0] + controls[2]);
        }
        for key in [
            "composer-attach",
            "composer-model",
            "interrupt",
            "composer-context",
        ] {
            if key == "composer-context" && row[2] < 128.0 {
                continue;
            }
            let [x, y, w, h] = rect(key);
            assert!(
                x >= row[0] && x + w <= row[0] + row[2],
                "{key} {:?} {row:?}",
                rect(key)
            );
            assert!(y >= row[1] && y + h <= row[1] + row[3]);
        }
        if width >= 310.0 {
            for key in ["composer-thinking", "composer-mode", "composer-features"] {
                let [x, _, w, _] = rect(key);
                assert!(x >= row[0] && x + w <= row[0] + row[2], "{key}");
            }
            continue;
        }
        assert_eq!(rect("composer-model")[2] == 28.0, width < 214.0);
        for key in [
            "composer-thinking",
            "composer-mode",
            "composer-features",
            "composer-toggle-fast_mode",
        ] {
            assert!(rt.find(key).is_none(), "{key}");
        }
        let fast = |state: &State| {
            view_of(state)
                .toggles
                .iter()
                .find(|toggle| toggle.key == "fast_mode")
                .unwrap()
                .value
        };
        let before = fast(&rt.state);
        for key in [
            "composer-thinking-low",
            "composer-mode-plan",
            "composer-feature-fast_mode",
        ] {
            rt.click("composer-model");
            assert!(rt.find("composer-model-claude-opus-5-5").is_some());
            // The settings follow the models in a list that scrolls.
            rt.update(|_, tx| tx.scroll_into_view(key));
            rt.settle_all();
            rt.frame(1.0 / 60.0);
            rt.click(key);
            assert!(rt.state.open_menu.is_none(), "{key}");
        }
        let controls = view_of(&rt.state);
        assert_eq!(controls.thinking_id.as_deref(), Some("low"));
        assert_eq!(controls.mode_id.as_deref(), Some("plan"));
        assert_ne!(fast(&rt.state), before);
    }
}

#[test]
fn folded_effort_is_disabled_while_loading() {
    let (mut state, _received) = live_state();
    state.compose.catalogs.clear();
    state.sidebar_open = false;
    let mut rt = Runtime::new(state, view, (212.0, 900.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt.click("composer-model");
    assert!(rt.find("composer-thinking-loading").is_some());
    rt.click("composer-thinking-loading");
    assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerModel));
}

#[test]
fn folded_settings_without_a_model_catalogue_still_offer_mode_and_features() {
    let mut state = State::default();
    let workspace = state.selected_workspace.clone();
    let agent = state.selected_agent.clone();
    state.agent_mut(&workspace, &agent).unwrap().config.provider = "other".to_owned();
    state.sidebar_open = false;
    let mut rt = Runtime::new(state, view, (212.0, 900.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt.click("composer-model");
    assert!(rt.find("composer-thinking-low").is_none());
    assert!(rt.find("composer-feature-fast_mode").is_some());
    rt.click("composer-mode-plan");
    assert_eq!(view_of(&rt.state).mode_id.as_deref(), Some("plan"));
}

#[test]
fn mode_labels_are_sentence_cased_like_upstream() {
    let mode = |id: &str, label: &str| ModeChoice {
        id: id.to_owned(),
        label: label.to_owned(),
        description: None,
        color_tier: None,
        is_unattended: None,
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

/// The hovered context ring for the selected agent with `snapshot`'s usage: its label, its
/// colour and the texts it opens.
fn context_ring(snapshot: &paseo_protocol::AgentSnapshot) -> (String, rune::Color, Vec<String>) {
    let mut state = State::default();
    let agent_id = state.selected_agent.clone();
    state
        .agent_by_id_mut(&agent_id)
        .expect("selected agent")
        .config = crate::bridge_composer::agent_config(snapshot);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let (x, y) = rt.find("composer-context").expect("context ring");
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
    let label = ring.label.clone().unwrap_or_default();
    rt.pointer_move(x, y);
    rt.frame(0.0);
    (label, arc, context_details(&rt))
}

/// The texts of the open context details, in order.
fn context_details(rt: &Runtime<State>) -> Vec<String> {
    let elements = rt.elements();
    let Some(details) = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("composer-context-details"))
    else {
        return Vec::new();
    };
    elements
        .iter()
        .filter(|element| element.path.starts_with(&details.path))
        .filter_map(|element| element.text.clone())
        .collect()
}

#[test]
fn the_context_ring_reads_the_agents_last_usage() {
    let t = crate::theme::theme(true);
    let (label, warning, details) = context_ring(&snapshot_with_usage(serde_json::json!({
        "contextWindowMaxTokens": 1_000_000,
        "contextWindowUsedTokens": 750_000,
        "totalCostUsd": 1.234
    })));
    assert_eq!(label, "コンテキストウィンドウ75%使用");
    assert_eq!(
        details,
        [
            "コンテキストウィンドウ",
            "75%使用",
            "750k / 1mトークン",
            "セッションコスト: $1.23"
        ]
    );

    let mut closed = snapshot_with_usage(serde_json::json!({
        "contextWindowMaxTokens": 200_000,
        "contextWindowUsedTokens": 190_000
    }));
    closed.status = paseo_protocol::AgentStatus::Closed;
    let (label, danger, details) = context_ring(&closed);
    assert_eq!(label, "コンテキストウィンドウ95%使用");
    assert_eq!(
        details,
        ["コンテキストウィンドウ", "95%使用", "190k / 200kトークン"]
    );
    assert_eq!(danger, t.destructive, "above 90% the ring is destructive");
    assert_ne!(warning, danger, "from 70% the ring is amber");
    assert_ne!(warning, t.foreground_muted);

    for usage in [
        serde_json::Value::Null,
        serde_json::json!({ "inputTokens": 10, "outputTokens": 2 }),
    ] {
        let (label, _, details) = context_ring(&snapshot_with_usage(usage));
        assert_eq!(
            label,
            "コンテキストウィンドウ：コンテキストデータがありません"
        );
        assert_eq!(
            details,
            ["コンテキストウィンドウ", "コンテキストデータがありません"]
        );
    }
}

#[test]
fn a_reported_cost_metric_replaces_the_session_cost() {
    let mut snapshot = snapshot_with_usage(serde_json::json!({"totalCostUsd": 1.234}));
    let metric = |label: &str| -> paseo_protocol::AgentMetric {
        serde_json::from_value(serde_json::json!({"label": label, "value": "$2"})).unwrap()
    };
    snapshot.session_metrics = Some(vec![metric("Tokens")]);
    let (_, _, details) = context_ring(&snapshot);
    assert_eq!(
        details[2..],
        ["セッションコスト: $1.23", "Tokens", "$2"],
        "{details:?}"
    );
    snapshot.session_metrics = Some(vec![metric("COST")]);
    let (_, _, details) = context_ring(&snapshot);
    assert_eq!(details[2..], ["COST", "$2"], "{details:?}");
}

#[test]
fn context_details_open_on_hover_or_focus_and_close_on_escape() {
    let mut state = State::default();
    crate::scenes::context_details_scene(&mut state);
    state.turn_overlay.dismiss();
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(context_details(&rt).is_empty());
    let (x, y) = rt.find("composer-context").unwrap();
    rt.pointer_move(x, y);
    rt.frame(0.0);
    let details = context_details(&rt);
    for expected in [
        "75%使用",
        "Cache",
        "Acme",
        "Team",
        "セッション",
        "週間",
        "Extra",
        "Premium",
        "work@example.com",
        "Quota",
    ] {
        assert!(
            details.iter().any(|text| text == expected),
            "{expected}: {details:?}"
        );
    }
    rt.key(rune::KeyEvent::from(rune::Key::Escape));
    rt.frame(0.0);
    assert!(context_details(&rt).is_empty());
    rt.pointer_move(0.0, 0.0);
    rt.update(|_, tx| tx.focus("composer-context", true));
    rt.frame(0.0);
    assert!(!context_details(&rt).is_empty());
}

#[test]
fn opening_the_context_details_reads_the_agents_usage_and_cards_refresh() {
    let (state, received) = live_state();
    let agent = crate::agent_usage::AgentRef {
        server_id: None,
        agent_id: state.selected_agent.clone(),
    };
    let mut rt = runtime(state);
    rt.frame(0.0);
    let requests = || {
        drain(&received)
            .into_iter()
            .filter_map(|command| match command {
                BridgeCommand::RefreshAgentUsage {
                    agent,
                    request_id,
                    force,
                } => Some((agent, request_id, force)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(requests().is_empty());
    let (x, y) = rt.find("composer-context").unwrap();
    rt.pointer_move(x, y);
    rt.frame(0.0);
    let sent = requests();
    let [(asked, request_id, false)] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    assert_eq!(*asked, agent);
    assert!(
        context_details(&rt)
            .iter()
            .any(|text| text == "使用状況を読み込み中...")
    );
    let entry: paseo_protocol::UsageReportEntry = serde_json::from_value(serde_json::json!({
        "id": "acme:work", "sourceId": "acme", "sourceLabel": "Acme", "account": {},
        "fetchedAt": "2026-12-22T00:00:00.000Z",
        "report": {"status": "available", "windows": [
            {"id": "weekly", "label": "Weekly", "usedPct": 10.0}
        ]}
    }))
    .unwrap();
    let request_id = *request_id;
    rt.update(|state, _| {
        state.agent_usage.report(&agent, request_id, entry);
        state.agent_usage.finish(&agent, request_id, None);
    });
    rt.frame(0.0);
    assert!(context_details(&rt).iter().any(|text| text == "週間"));
    rt.click("composer-context-usage-acme:work-refresh");
    let sent = requests();
    assert!(
        matches!(sent.as_slice(), [(asked, _, true)] if *asked == agent),
        "{sent:?}"
    );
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

fn provider_push(
    cwd: Option<&str>,
    hash: &str,
    body: bool,
) -> paseo_protocol::ProvidersSnapshotUpdatePayload {
    let mut snapshot: paseo_protocol::ProvidersSnapshotUpdatePayload =
        serde_json::from_value(serde_json::json!({
            "entries": [], "snapshotHash": hash, "generatedAt": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
    snapshot.cwd = cwd.map(str::to_owned);
    if body {
        snapshot.entries.push(
            serde_json::from_value(serde_json::json!({
                "provider":"claude","status":"ready","modes":[],
                "models":[{"provider":"claude","id":hash,"label":hash}]
            }))
            .unwrap(),
        );
    }
    snapshot
}

#[test]
fn provider_hash_push_refetches_only_on_change_and_content_supersedes_pending() {
    let (mut state, received) = live_state();
    let cwd = selected_catalog(&state).cwd;
    let push = |state: &mut State, hash, body| {
        catalog_update(state, "", provider_push(cwd.as_deref(), hash, body))
    };
    push(&mut state, "a", true);
    drain(&received);
    push(&mut state, "a", false);
    assert!(drain(&received).is_empty());
    push(&mut state, "b", false);
    assert!(
        matches!(drain(&received).as_slice(), [BridgeCommand::FetchProviders {if_none_match:Some(hash), ..}] if hash=="a")
    );
    let pending = state.compose.catalog_pending.unwrap();
    catalog_failed(&mut state, pending);
    assert_eq!(view_of(&state).models[0].id, "a");
    push(&mut state, "b", false);
    let pending = state.compose.catalog_pending.unwrap();
    push(&mut state, "b", true);
    catalog_loaded(
        &mut state,
        pending,
        None,
        vec![ProviderCatalog::mock_claude()],
        false,
    );
    assert_eq!(view_of(&state).models[0].id, "b");
}

#[test]
fn provider_cache_is_scoped_persistent_and_ignores_stale_cwd_responses() {
    let (mut state, received) = live_state();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("storage.json");
    state.provider_cache = crate::preferences::PreferenceStore::load(path.clone());
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "host".into(),
        ..Default::default()
    });
    ensure_catalog(&mut state);
    assert!(view_of(&state).model_loading);
    let stale = state.compose.catalog_pending.unwrap();
    let original = state.selected_workspace.clone();
    catalog_update(&mut state, "host", provider_push(None, "global", true));
    assert!(view_of(&state).model_loading);
    state.provider_cache = crate::preferences::PreferenceStore::load(path);
    state.selected_workspace.clear();
    drain(&received);
    ensure_catalog(&mut state);
    assert!(
        matches!(drain(&received).as_slice(), [BridgeCommand::FetchProviders {cwd:None, if_none_match:Some(hash), ..}] if hash=="global")
    );
    let pending = state.compose.catalog_pending;
    catalog_loaded(
        &mut state,
        stale,
        None,
        vec![ProviderCatalog::mock_claude()],
        false,
    );
    assert_eq!(state.compose.catalog_pending, pending);
    assert_eq!(
        state.compose.catalogue("claude").unwrap().models[0].id,
        "global"
    );
    state.selected_workspace = original;
    ensure_catalog(&mut state);
    assert!(view_of(&state).model_loading);
    catalog_update(&mut state, "host", provider_push(None, "new", false));
    drain(&received);
    state.selected_workspace.clear();
    ensure_catalog(&mut state);
    assert_eq!(
        state.compose.catalogue("claude").unwrap().models[0].id,
        "global"
    );
    assert!(
        matches!(drain(&received).as_slice(), [BridgeCommand::FetchProviders {cwd:None, if_none_match:Some(hash), ..}] if hash=="global")
    );
    assert_eq!(
        CatalogKey::new("host", Some("/repo/")),
        CatalogKey::new("host", Some("/repo"))
    );
    assert_ne!(
        CatalogKey::new("host", None),
        CatalogKey::new("other", None)
    );
}

#[test]
fn prompt_recall_walks_sent_rows_only_at_line_boundaries() {
    let mut state = State::default();
    let id = state.selected_agent().unwrap().id.clone();
    let rows = &mut state.agent_by_id_mut(&id).unwrap().timeline;
    let template = rows[0].clone();
    *rows = ["old", "new\n続き", "answer", "  ", "new\n続き"]
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            let mut row = template.clone();
            row.id = i.to_string();
            row.kind = if i == 2 {
                TimelineKind::Assistant
            } else {
                TimelineKind::User
            };
            row.body = body.into();
            row
        })
        .collect();
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|_, tx| tx.focus(crate::view::COMPOSER_INPUT_KEY, false));
    rt.frame(0.01);
    rt.key(KeyEvent {
        key: Key::Up,
        mods: Mods {
            shift: true,
            ..Default::default()
        },
    });
    rt.frame(0.02);
    assert!(rt.state.composer.text.is_empty());
    rt.key(KeyEvent::from(Key::Up));
    rt.frame(0.03);
    assert_eq!(rt.state.composer.text, "new\n続き");
    rt.update(|s, tx| {
        assert!(!recall_prompt(s, &Key::Up.into(), tx));
        s.composer.set_selection(0, 1);
        assert!(!recall_prompt(s, &Key::Up.into(), tx));
        s.composer.set_selection(0, 0);
        assert!(!recall_prompt(s, &Key::Down.into(), tx));
        assert!(recall_prompt(s, &Key::Up.into(), tx));
        assert_eq!(s.composer.text, "old");
        assert!(!recall_prompt(s, &Key::Up.into(), tx));
        assert!(recall_prompt(s, &Key::Down.into(), tx));
        assert_eq!(s.composer.text, "new\n続き");
        assert!(recall_prompt(s, &Key::Down.into(), tx));
        assert!(s.composer.text.is_empty());
    });
    rt.key(KeyEvent::from(Key::Up));
    rt.frame(0.03);
    rt.key(KeyEvent::from(Key::Text("!".into())));
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(0.04);
    assert_eq!(rt.state.composer.text, "new\n続き!");
    assert!(rt.state.recalled_prompt.is_none());
}

#[test]
fn agent_draft_round_trip_switch_clear_and_failed_send_restore() {
    let mut state = State::default();
    state.connect_drafts("server", "endpoint");
    state.sync_composer_owner();
    let key = state.selected_composer_key().unwrap();
    let name = format!("agent:server:{}", key.agent_id);
    state.prefs.set("paseo-drafts", serde_json::Value::String(serde_json::json!({
        "version":5,"state":{"drafts":{"other":{"opaque":42}},"createModalDraft":{"keep":true}}
    }).to_string()));
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|_, tx| tx.focus(crate::view::COMPOSER_INPUT_KEY, false));
    rt.frame(0.01);
    rt.key(KeyEvent::from(Key::Text("未送信".into())));
    rt.frame(0.02);
    assert_eq!(rt.state.prefs.agent_draft(&name), None);
    rt.update(|s, _| {
        open_new_agent_tab(s);
        let draft = s.selected_composer_key().unwrap();
        assert!(draft.is_draft());
        s.set_composer_text(&draft, "temporary".into());
    });
    let mut restored = State::default();
    restored.prefs = std::mem::take(&mut rt.state.prefs);
    let doc: serde_json::Value = serde_json::from_str(
        restored
            .prefs
            .get("paseo-drafts")
            .unwrap()
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let drafts = &doc["state"]["drafts"];
    assert_eq!(drafts.as_object().unwrap().len(), 2);
    assert_eq!(drafts["other"]["opaque"], 42);
    assert_eq!(doc["state"]["createModalDraft"]["keep"], true);
    assert_eq!(drafts[&name]["input"]["attachments"], serde_json::json!([]));
    assert!(drafts[&name]["updatedAt"].as_u64().unwrap() > 0);
    restored.connect_drafts("server", "changed-endpoint");
    restored.sync_composer_owner();
    assert_eq!(restored.composer.text, "未送信");
    restored.clear_composer_draft(&key);
    assert_eq!(restored.prefs.agent_draft(&name), None);
    restored.set_composer_text(&key, "retry".into());
    assert_eq!(restored.prefs.agent_draft(&name).as_deref(), Some("retry"));
    restored.connect_drafts("", "endpoint");
    restored.sync_composer_owner();
    assert!(restored.composer.text.is_empty());
    restored.set_composer_text(&key, "fallback".into());
    assert_eq!(
        restored
            .prefs
            .agent_draft(&format!("agent:endpoint:{}", key.agent_id))
            .as_deref(),
        Some("fallback")
    );
}

#[test]
fn malformed_drafts_are_never_replaced() {
    let mut prefs = crate::preferences::PreferenceStore::in_memory();
    for raw in ["broken", r#"{"version":6,"state":{"drafts":{}}}"#] {
        prefs.set("paseo-drafts", raw.into());
        prefs.save_agent_draft("agent:s:a", "edit");
        assert_eq!(prefs.get("paseo-drafts").unwrap(), raw);
    }
}

#[test]
fn autocomplete_tokens_are_caret_scoped_and_respect_trigger_boundaries() {
    use crate::autocomplete::{Kind, token};

    for invalid in [
        "mail@example",
        "+@src",
        "_@src",
        "@src>",
        "@src'",
        "@src\"",
        "@src dir",
        "x/cmd",
        "/tmp/file",
        "/cmd arg",
        "/cmd'",
        "/cmd\"",
    ] {
        assert_eq!(token(invalid, invalid.len()), None, "{invalid}");
    }
    for (text, kind, query) in [
        ("@", Kind::File, ""),
        ("日本語@src/lib", Kind::File, "src/lib"),
        ("(@org@version", Kind::File, "org@version"),
        ("/@path", Kind::File, "path"),
        ("/", Kind::Command, ""),
        ("a\n/cmd", Kind::Command, "cmd"),
        ("a\t/skill", Kind::Command, "skill"),
    ] {
        let active = token(&format!("{text}suffix"), text.len()).unwrap();
        assert_eq!(active.kind, kind);
        assert_eq!(active.query, query);
        assert_eq!(&text[active.start + 1..active.end], query);
    }
}

#[test]
fn autocomplete_replaces_only_the_active_range_and_quotes_even_directories() {
    use crate::autocomplete::{replace, token};

    for (prefix, value, suffix, expected) in [
        ("参照 @sr", "src", "", "参照 \"src\""),
        ("@src", "a \"file\"", " here", "\"a \\\"file\\\"\""),
        ("/hel", "help", "", "/help "),
        ("use /he", "help", " now", "use /help"),
    ] {
        let text = format!("{prefix}{suffix}");
        let active = token(&text, prefix.len()).unwrap();
        assert_eq!(
            replace(&text, &active, value),
            (format!("{expected}{suffix}"), expected.len())
        );
    }
}

#[test]
fn autocomplete_ranks_provider_commands_and_limits_inline_matches_to_skills() {
    use crate::autocomplete::{ranked_commands, token};
    use paseo_protocol::{AgentSlashCommand, SlashCommandKind};

    let commands: Vec<_> = [
        "xgo",
        "galo",
        "game over",
        "z-go",
        "go",
        "g-o",
        "going",
        "z-going",
        "gone",
    ]
    .into_iter()
    .map(|name| AgentSlashCommand {
        name: name.to_owned(),
        description: "go".to_owned(),
        argument_hint: String::new(),
        kind: (name == "gone").then_some(SlashCommandKind::Skill),
    })
    .collect();
    let names = |input: &str| {
        ranked_commands(&commands, &token(input, input.len()).unwrap())
            .into_iter()
            .map(|cmd| cmd.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names("/")[0], "xgo");
    assert_eq!(
        names("/GO"),
        [
            "go", "z-go", "going", "gone", "z-going", "xgo", "g-o", "galo"
        ]
    );
    assert_eq!(names("use /go"), ["gone"]);
}

#[test]
fn autocomplete_files_debounce_and_discard_stale_queries_and_cwds() {
    use crate::completion::{files_loaded, popup, tick};
    use std::time::{Duration, Instant};

    let (mut state, received) = live_state();
    let mut tx = Tx::default();
    let mut request = |state: &mut State, text: &str| {
        state.composer.replace_text(text);
        state.composer_changed(&mut tx);
        assert!(popup(state).unwrap().loading);
        assert!(received.try_recv().is_err());
        tick(state, &mut tx, Instant::now() + Duration::from_secs(1));
        let BridgeCommand::DirectorySuggestions(q) = received.try_recv().unwrap() else {
            panic!("expected directory suggestions");
        };
        assert_eq!(q.limit, Some(50));
        assert_eq!(q.include_files, Some(true));
        assert_eq!(q.include_directories, Some(true));
        assert_eq!(q.query, &text[1..]);
        q.request_id
    };
    let first = request(&mut state, "@s");
    let second = request(&mut state, "@src");
    files_loaded(&mut state, &first, vec![]);
    assert!(popup(&state).unwrap().loading);
    let id = state.selected_agent().unwrap().id.clone();
    state.agent_by_id_mut(&id).unwrap().config.cwd = "/changed".into();
    files_loaded(&mut state, &second, vec![]);
    assert!(popup(&state).is_none());
    let third = request(&mut state, "@src");
    files_loaded(&mut state, &third, vec![]);
    assert!(!popup(&state).unwrap().loading);
}

#[test]
fn autocomplete_commands_filter_in_flight_and_cache_per_composer() {
    use crate::completion::{commands_loaded, popup};

    let (mut state, received) = live_state();
    let mut tx = Tx::default();
    state.composer.replace_text("/");
    state.composer_changed(&mut tx);
    let BridgeCommand::ListCommands(q) = received.try_recv().unwrap() else {
        panic!("expected live command query");
    };
    assert_eq!(q.agent_id, state.selected_agent().unwrap().id);
    assert!(q.draft_config.is_none());
    state.composer.replace_text("/rew");
    state.composer_changed(&mut tx);
    let command = paseo_protocol::AgentSlashCommand {
        name: "rewind".into(),
        description: String::new(),
        argument_hint: String::new(),
        kind: None,
    };
    commands_loaded(&mut state, &q.request_id, Some(vec![command]));
    assert_eq!(popup(&state).unwrap().rows.len(), 1);
    state.composer.replace_text("/xyz");
    state.composer_changed(&mut tx);
    assert!(popup(&state).unwrap().rows.is_empty());
    assert!(received.try_recv().is_err());
    open_new_agent_tab(&mut state);
    state.composer.replace_text("/");
    state.composer_changed(&mut tx);
    let draft = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::ListCommands(q) => Some(q),
            _ => None,
        })
        .unwrap();
    let draft_id = draft.request_id;
    let draft = draft.draft_config.unwrap();
    assert_eq!(draft.cwd, state.selected_workspace().unwrap().path);
    assert_eq!(draft.provider, PROVIDER_CLAUDE);
    assert_eq!(draft.model, view_of(&state).model_id);
    commands_loaded(&mut state, &q.request_id, Some(vec![]));
    assert!(popup(&state).is_none());
    commands_loaded(&mut state, &draft_id, Some(vec![]));
    assert!(popup(&state).unwrap().rows.is_empty());
}

#[test]
fn autocomplete_keys_precede_submit_and_interrupt() {
    use crate::completion::{mock_files, popup};

    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|state, tx| {
        tx.focus(view::COMPOSER_INPUT_KEY, false);
        state.live_mode = false;
        mock_files(state);
        state.live_mode = true;
    });
    rt.frame(0.01);
    let selected = popup(&rt.state).unwrap().selected;
    rt.key(Key::Up.into());
    rt.frame(0.02);
    assert_eq!(popup(&rt.state).unwrap().selected, selected - 1);
    rt.key(Key::Down.into());
    rt.frame(0.03);
    assert_eq!(popup(&rt.state).unwrap().selected, selected);
    rt.key(Key::Escape.into());
    rt.frame(0.04);
    assert!(popup(&rt.state).is_none());
    assert_eq!(rt.state.composer.text, "@src");
    assert_eq!(interrupts(&received), 0);
    rt.key(Key::Escape.into());
    rt.frame(0.04);
    assert_eq!(interrupts(&received), 1);
    for (key, time) in [(Key::Tab, 0.06), (Key::Enter, 0.08)] {
        rt.update(|state, tx| {
            state.live_mode = false;
            state.composer.replace_text("/com");
            state.composer_changed(tx);
        });
        rt.frame(time);
        rt.key(key.into());
        rt.frame(time + 0.01);
        assert_eq!(rt.state.composer.text, "/compact ");
        assert!(popup(&rt.state).is_none());
    }
}

fn codex_catalog() -> ProviderCatalog {
    let mut c = ProviderCatalog::mock_claude();
    c.provider = "codex".into();
    c.label = Some("Codex".into());
    c.models.truncate(2);
    c.models[0].id = "gpt-a".into();
    c.models[1].id = "gpt-b".into();
    c.modes.truncate(1);
    c.modes[0].id = "sandbox".into();
    c.default_mode = Some("sandbox".into());
    c
}

fn saved_profiles() -> Vec<paseo_core::config::AgentProfile> {
    serde_json::from_value(serde_json::json!([
        {"id":"review","name":"Review code","provider":" codex ","model":" gpt-b ",
         "modeId":" sandbox ","thinkingOptionId":" high ","systemPrompt":" Review carefully.  ",
         "featureValues":{"legacy":1,"tier":"old","removed":true},
         "options":{"tier":"fast","removed":null,"opaque":{"keys":[1,2]}}},
        {"id":"fast","name":"Fast edits","provider":"claude","model":"claude-opus-5-5",
         "modeId":"plan","systemPrompt":" Edit files ","options":{"fast_mode":true}},
        {"id":"empty","name":"Use defaults","provider":"claude","model":"gone",
         "modeId":"gone","thinkingOptionId":"gone","systemPrompt":"   ",
         "options":{"removed":null}}
    ]))
    .unwrap()
}

#[test]
fn composer_profiles_follow_manager_config_while_settings_show_a_remote() {
    use crate::bridge::BridgeEvent;
    use serde_json::json;
    let (mut state, _commands) = live_state();
    let (events, incoming) = channel();
    state.bridge_events = Some(incoming);
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "manager".into(),
        ..Default::default()
    });
    state.managed_host = Some("worker".into());
    let mut rt = runtime(state);
    let manager = |config| BridgeEvent::ManagerConfigChanged {
        server_id: "manager".into(),
        config,
        read_at: None,
    };
    events
        .send(manager(json!({"agentProfiles":saved_profiles()})))
        .unwrap();
    events
        .send(BridgeEvent::RemoteSettings {
            server_id: "worker".into(),
            info: None,
            config: Ok(json!({"agentProfiles":[]})),
        })
        .unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0., tx);
    });
    assert_eq!(rt.state.compose.profiles, saved_profiles());
    assert_eq!(
        rt.state.remote_settings.daemon_config,
        Some(json!({"agentProfiles":[]}))
    );
    events.send(manager(json!({}))).unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0., tx);
    });
    assert!(rt.state.compose.profiles.is_empty());
}

#[test]
fn a_config_read_from_before_a_save_is_ignored() {
    use crate::bridge::BridgeEvent;
    use serde_json::json;
    let (mut state, _commands) = live_state();
    let (events, incoming) = channel();
    state.bridge_events = Some(incoming);
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "manager".into(),
        ..Default::default()
    });
    let mut rt = runtime(state);
    let read = |read_at| BridgeEvent::ManagerConfigChanged {
        server_id: "manager".into(),
        config: json!({"resumePrompt":"old"}),
        read_at: Some(read_at),
    };
    let before = std::time::Instant::now();
    events
        .send(BridgeEvent::HostDaemonConfig {
            server_id: "manager".into(),
            result: Ok(json!({"resumePrompt":"saved","agentProfiles":saved_profiles()})),
        })
        .unwrap();
    events.send(read(before)).unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0., tx);
    });
    let shown = |rt: &Runtime<State>| {
        rt.state.remote_settings.daemon_config.as_ref().unwrap()["resumePrompt"].clone()
    };
    assert_eq!(shown(&rt), "saved");
    assert_eq!(rt.state.compose.profiles, saved_profiles());

    events.send(read(std::time::Instant::now())).unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0., tx);
    });
    assert_eq!(shown(&rt), "old");
}

#[test]
fn profiles_keep_the_first_applicable_id_in_saved_order() {
    let mut state = State::default();
    state.compose.profiles = saved_profiles();
    let mut duplicate = state.compose.profiles[1].clone();
    duplicate.name = "Ignored".into();
    state.compose.profiles.push(duplicate);
    let mut unavailable = codex_catalog();
    unavailable.error = Some("offline".into());
    state.compose.catalogs.push(unavailable);
    let names = state
        .compose
        .applicable_profiles()
        .map(|(p, _)| p.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Fast edits", "Use defaults"]);
    state.compose.catalogs.pop();
    assert_eq!(state.compose.applicable_profiles().count(), 2);
}

#[test]
fn profile_picker_searches_names_and_stays_hidden_on_forks() {
    let mut state = State::default();
    state.compose.profiles = saved_profiles();
    state.compose.catalogs.push(codex_catalog());
    // An agent that cannot change its provider is offered the profiles of its own.
    let rows = crate::model_browser::profile_rows(&state, &view_of(&state), "");
    let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["fast", "empty"]);
    state.compose.catalogs.pop();
    let source = state.selected_workspace.clone();
    open_fork_draft(
        &mut state,
        &source,
        mock_agent_config("high", false, false),
        fork_history(),
        true,
    );
    let key = state.selected_composer_key().unwrap();
    remove_chat_history(&mut state, &key);
    assert!(!crate::model_browser::has_profiles(
        &state,
        &view_of(&state)
    ));
    apply_profile(&mut state, "fast");
    assert!(state.compose.drafts[&key].profile_system_prompt.is_none());
    open_new_agent_tab(&mut state);
    for query in ["Plan", "edits OPUS"] {
        let rows = crate::model_browser::profile_rows(&state, &view_of(&state), query);
        assert!(rows.iter().any(|row| row.id == "fast"));
    }
    let rows = crate::model_browser::profile_rows(&state, &view_of(&state), "FAST edits");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Fast edits");
    assert_eq!(rows[0].id, "fast");
    assert_eq!(rows[0].summary, "Claude · Opus 5.5 · Plan mode");
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-model");
    assert!(rt.find("composer-profile-fast").is_some());
    rt.paste("FAST edits");
    rt.frame(0.);
    assert!(rt.find("composer-profile-empty").is_none());
    rt.key(Key::Enter.into());
    rt.frame(0.);
    assert!(rt.state.open_menu.is_none());
    assert_eq!(view_of(&rt.state).mode_id.as_deref(), Some("plan"));
}

#[test]
fn profile_model_reaches_create_without_catalog_models() {
    let (mut state, received) = live_state();
    let mut catalog = codex_catalog();
    catalog.models.clear();
    state.compose.catalogs.push(catalog);
    state.compose.profiles = saved_profiles();
    open_new_agent_tab(&mut state);
    apply_profile(&mut state, "review");
    state.selected_composer_mut().replace_text("start");
    let mut rt = runtime(state);
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::CreateAgent(request)] = commands.as_slice() else {
        panic!("{commands:?}");
    };
    assert_eq!(request.model.as_deref(), Some("gpt-b"));
}

#[test]
fn applying_a_profile_copies_choices_and_options_to_both_creation_requests() {
    use serde_json::json;
    for workspace in [false, true] {
        let (mut state, received) = live_state();
        state.compose.catalogs.push(codex_catalog());
        state.compose.profiles = saved_profiles();
        if workspace {
            crate::sidebar_actions::new_workspace(&mut state);
        } else {
            open_new_agent_tab(&mut state);
        }
        apply_profile(&mut state, "review");
        let view = view_of(&state);
        assert_eq!(view.provider, "codex");
        assert_eq!(view.model_id.as_deref(), Some("gpt-b"));
        assert_eq!(view.mode_id.as_deref(), Some("sandbox"));
        assert_eq!(view.thinking_id.as_deref(), Some("high"));
        let saved = state.prefs.create_agent_preferences();
        assert_eq!(
            saved["providerPreferences"]["codex"]["thinkingByModel"]["gpt-b"],
            "high"
        );
        assert!(saved.get("systemPrompt").is_none());
        state.compose.profiles.clear();
        state.selected_composer_mut().replace_text("start");
        let mut rt = runtime(state);
        drain(&received);
        rt.update(submit);
        let commands = drain(&received);
        let request = match commands.as_slice() {
            [BridgeCommand::CreateAgent(request)] if !workspace => request,
            [BridgeCommand::CreateForkAgent(request, setup)] if workspace => {
                assert!(setup.new_workspace.is_some());
                assert_eq!(setup.provider, "codex");
                request
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(request.system_prompt.as_deref(), Some("Review carefully."));
        assert_eq!(
            json!(request.options),
            json!({"legacy":1,"tier":"fast","opaque":{"keys":[1,2]}})
        );
        let fingerprint = creation_fingerprint(request, &[], None);
        let mut changed = request.clone();
        changed.system_prompt = None;
        assert_ne!(creation_fingerprint(&changed, &[], None), fingerprint);
        let mut changed = request.clone();
        changed.options.insert("tier".into(), json!("default"));
        assert_ne!(creation_fingerprint(&changed, &[], None), fingerprint);
    }
}

#[test]
fn draft_controls_query_carries_the_drafts_selected_options() {
    let (mut state, received) = live_state();
    state.compose.catalogs.push(codex_catalog());
    state.compose.profiles = saved_profiles();
    open_new_agent_tab(&mut state);
    drain(&received);
    apply_profile(&mut state, "review");
    let query = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::FetchDraftControls(query) => Some(query),
            _ => None,
        })
        .expect("a draft controls query");
    assert_eq!(
        serde_json::json!(query.options),
        serde_json::json!({"legacy":1,"tier":"fast","opaque":{"keys":[1,2]}})
    );
}

#[test]
fn changing_only_the_draft_options_asks_for_controls_again() {
    let (mut state, received) = live_state();
    state.compose.catalogs.push(codex_catalog());
    state.compose.profiles = saved_profiles();
    let extra: paseo_core::config::AgentProfile = serde_json::from_value(
        serde_json::json!({"id":"review-default","name":"Review default","provider":"codex",
             "model":"gpt-b","modeId":"sandbox","options":{"tier":"default"}}),
    )
    .unwrap();
    state.compose.profiles.push(extra);
    open_new_agent_tab(&mut state);
    drain(&received);
    apply_profile(&mut state, "review");
    let first = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::FetchDraftControls(query) => Some(query),
            _ => None,
        })
        .expect("a draft controls query");
    assert_eq!(
        serde_json::json!(first.options),
        serde_json::json!({"legacy":1,"tier":"fast","opaque":{"keys":[1,2]}})
    );

    apply_profile(&mut state, "review-default");
    let second = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::FetchDraftControls(query) => Some(query),
            _ => None,
        })
        .expect("a controls query for the new options");
    assert_eq!(second.provider, "codex");
    assert_eq!(second.model.as_deref(), Some("gpt-b"));
    assert_eq!(
        serde_json::json!(second.options),
        serde_json::json!({"tier":"default"})
    );
}

#[test]
fn draft_controls_query_includes_the_forks_seed_options() {
    let (mut state, received) = live_state();
    let source = state.selected_workspace.clone();
    let mut config = mock_agent_config("high", true, false);
    config
        .options
        .insert("service_tier".into(), serde_json::json!("priority"));
    config
        .options
        .insert("opaque".into(), serde_json::json!({"keys":[1,2]}));
    open_fork_draft(&mut state, &source, config.clone(), fork_history(), false);
    let query = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::FetchDraftControls(query) => Some(query),
            _ => None,
        })
        .expect("a draft controls query");
    assert_eq!(query.options, config.options);
    assert_eq!(query.options["service_tier"], "priority");
    assert_eq!(query.options["opaque"], serde_json::json!({"keys":[1,2]}));
}

#[test]
fn profile_edits_override_seed_and_manual_model_or_provider_picks_clear_it() {
    let mut state = State::default();
    state.compose.catalogs.push(codex_catalog());
    state.compose.profiles = saved_profiles();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().unwrap();
    toggle_option(&mut state, "ultracode");
    apply_profile(&mut state, "fast");
    assert!(state.compose.drafts[&key].options.is_empty());
    let fast = |s: &State| {
        view_of(s)
            .toggles
            .iter()
            .find(|t| t.key == "fast_mode")
            .unwrap()
            .value
    };
    assert!(fast(&state));
    toggle_option(&mut state, "fast_mode");
    assert!(!fast(&state));
    apply_change(&mut state, ConfigChange::Mode("default".into()));
    let draft = &state.compose.drafts[&key];
    assert_eq!(draft.profile_system_prompt.as_deref(), Some("Edit files"));
    assert_eq!(draft.profile_options["fast_mode"], true);
    assert_eq!(
        draft.creation_options(&view_of(&state).toggles)["fast_mode"],
        false
    );
    select_draft_model(&mut state, "claude", "claude-sonnet-5-5");
    let draft = &state.compose.drafts[&key];
    assert!(draft.profile_system_prompt.is_none());
    assert!(draft.profile_options.is_empty());
    // Only what was last chosen by hand is left.
    let options = draft.creation_options(&view_of(&state).toggles);
    assert_eq!(
        serde_json::json!(options),
        serde_json::json!({"ultracode":true})
    );
    apply_profile(&mut state, "review");
    select_draft_model(&mut state, "claude", "claude-fable-5-2");
    let draft = &state.compose.drafts[&key];
    assert!(draft.profile_system_prompt.is_none());
    assert!(draft.profile_options.is_empty());
}

#[test]
fn a_plugins_option_follows_its_control() {
    let mut state = State::default();
    state.compose.catalogs.push(codex_catalog());
    state.compose.profiles = saved_profiles();
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().unwrap();
    let set = |state: &mut State, value: serde_json::Value| {
        let patch = BTreeMap::from([("fast_mode".to_owned(), value)]);
        plugin::set_options(
            state,
            &key,
            patch,
            paseo_plugin_ui::HostCompletion::new(|_| {}),
        );
    };
    let sent = |state: &State| {
        let options = state.compose.drafts[&key].draft_creation_options(&view_of(state).toggles);
        options.get("fast_mode").cloned()
    };
    let shown = |state: &State| {
        let mut toggles = view_of(state).toggles.into_iter();
        toggles
            .find(|toggle| toggle.key == "fast_mode")
            .unwrap()
            .value
    };
    apply_profile(&mut state, "fast");
    let draft = state.compose.drafts.get_mut(&key).unwrap();
    let mut controls = draft.controls.clone();
    for control in &mut controls {
        control.value = false;
    }
    draft.list_controls(controls.clone().into());
    assert!(shown(&state));
    // Taken back, neither the profile nor the toggle turns it on.
    set(&mut state, serde_json::Value::Null);
    state
        .compose
        .drafts
        .get_mut(&key)
        .unwrap()
        .list_controls(controls.clone().into());
    assert!(!shown(&state));
    assert_eq!(sent(&state), None);
    // It waits while the model has no such control, and comes back with one.
    set(&mut state, true.into());
    assert_eq!(sent(&state), Some(true.into()));
    state
        .compose
        .drafts
        .get_mut(&key)
        .unwrap()
        .profile_options
        .clear();
    state
        .compose
        .drafts
        .get_mut(&key)
        .unwrap()
        .list_controls(ListedControls::default());
    assert_eq!(sent(&state), None);
    state
        .compose
        .drafts
        .get_mut(&key)
        .unwrap()
        .list_controls(controls.into());
    assert_eq!(sent(&state), Some(true.into()));
}

#[test]
fn a_plugin_sets_the_options_of_a_select_and_starts_a_provider_on_its_default_model() {
    let mut state = State::default();
    state.compose.catalogs.push(codex_catalog());
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().unwrap();
    select_draft_model(&mut state, "codex", "gpt-b");
    plugin::set_provider(&mut state, &key, "claude").unwrap();
    plugin::set_provider(&mut state, &key, "codex").unwrap();
    let default = codex_catalog().default_model().unwrap().id.clone();
    assert_ne!(default, "gpt-b");
    assert_eq!(view_of(&state).model_id, Some(default));

    let patch = BTreeMap::from([("service_tier".to_owned(), "fast".into())]);
    plugin::set_options(
        &mut state,
        &key,
        patch,
        paseo_plugin_ui::HostCompletion::new(|_| {}),
    );
    let draft = state.compose.drafts.get_mut(&key).unwrap();
    let speed = ListedControls {
        selects: vec!["service_tier".into()],
        ..ListedControls::default()
    };
    draft.list_controls(speed);
    assert_eq!(draft.creation_options(&[])["service_tier"], "fast");
    // A default the host resolved shows until the plugin changes it.
    let asked = draft.draft_creation_options(&[]);
    let resolved = ProviderOptions::from([
        ("service_tier".to_owned(), "fast".into()),
        ("web_search".to_owned(), "live".into()),
    ]);
    draft.resolved_options = Some((resolved, asked));
    let shown = |state: &State| plugin::settings(state, &key).unwrap().options;
    assert_eq!(shown(&state)["web_search"], "live");
    let patch = BTreeMap::from([("web_search".to_owned(), "off".into())]);
    plugin::set_options(
        &mut state,
        &key,
        patch,
        paseo_plugin_ui::HostCompletion::new(|_| {}),
    );
    assert_eq!(shown(&state)["web_search"], "off");
    let draft = state.compose.drafts.get_mut(&key).unwrap();
    draft.plugin_options.remove("web_search");
    // The next model has no such control.
    draft.list_controls(ListedControls::default());
    assert!(draft.creation_options(&[]).is_empty());
}

#[test]
fn blank_profile_replaces_seed_and_invalid_choices_fall_back_to_preferences() {
    let mut state = State::default();
    state.compose.profiles = saved_profiles();
    open_new_agent_tab(&mut state);
    apply_profile(&mut state, "fast");
    apply_change(&mut state, ConfigChange::Thinking(Some("low".into())));
    apply_profile(&mut state, "empty");
    let key = state.selected_composer_key().unwrap();
    let draft = &state.compose.drafts[&key];
    assert_eq!(draft.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(draft.mode_id.as_deref(), Some("plan"));
    assert_eq!(draft.thinking_option_id.as_deref(), Some("low"));
    assert!(draft.profile_system_prompt.is_none());
    assert!(draft.creation_options(&view_of(&state).toggles).is_empty());
}

#[test]
fn codex_agent_menus_send_changes_for_its_provider() {
    let (mut state, received) = live_state();
    state.compose.catalogs.push(codex_catalog());
    let agent = state.agent_by_id_mut("agent-claude").unwrap();
    agent.config = AgentConfig {
        provider: "codex".into(),
        model: Some("gpt-a".into()),
        ..Default::default()
    };
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert_eq!(view_of(&rt.state).modes[0].id, "sandbox");
    for (trigger, row, expected) in [
        (
            "composer-model",
            "composer-model-gpt-b",
            ConfigChange::Model(Some("gpt-b".into())),
        ),
        (
            "composer-thinking",
            "composer-thinking-high",
            ConfigChange::Thinking(Some("high".into())),
        ),
    ] {
        rt.click(trigger);
        assert!(rt.find(row).is_some());
        rt.click(row);
        let seq = match drain(&received).as_slice() {
            [
                BridgeCommand::SetAgentConfig {
                    provider,
                    change,
                    seq,
                    ..
                },
            ] => {
                assert_eq!(provider, "codex");
                assert_eq!(change, &expected);
                *seq
            }
            other => panic!("{other:?}"),
        };
        rt.update(move |s, _| finish_config_change(s, "agent-claude", seq, None, None));
    }
    open_new_agent_tab(&mut rt.state);
    let v = view_of(&rt.state);
    assert_eq!(v.provider, "codex");
    assert_eq!(v.model_id.as_deref(), Some("gpt-b"));
    assert_eq!(v.thinking_id.as_deref(), Some("high"));
}

#[test]
fn draft_preferences_are_scoped_validated_and_preserve_favorites() {
    let mut state = State::default();
    let key = crate::preferences::CREATE_AGENT_PREFERENCES_KEY;
    let original = serde_json::json!({"provider":"codex","favoriteModels":[{"provider":"codex","modelId":"gpt-b"}],"future":42,
        "providerPreferences":{"codex":{"model":"gone","mode":"gone","thinkingByModel":{"gpt-a":"gone"}}}});
    state.prefs.set(key, original.clone());
    open_new_agent_tab(&mut state);
    assert_eq!(view_of(&state).provider, "claude");
    state.compose.catalogs.push(codex_catalog());
    open_new_agent_tab(&mut state);
    let v = view_of(&state);
    assert_eq!(v.model_id.as_deref(), Some("gpt-a"));
    assert_eq!(v.mode_id.as_deref(), Some("sandbox"));
    assert_eq!(v.thinking_id.as_deref(), Some("medium"));
    select_draft_model(&mut state, "codex", "gpt-b");
    apply_change(&mut state, ConfigChange::Thinking(Some("high".into())));
    apply_change(&mut state, ConfigChange::Mode("sandbox".into()));
    open_new_agent_tab(&mut state);
    let v = view_of(&state);
    assert_eq!(v.model_id.as_deref(), Some("gpt-b"));
    assert_eq!(v.thinking_id.as_deref(), Some("high"));
    assert_eq!(v.mode_id.as_deref(), Some("sandbox"));
    select_draft_model(&mut state, "claude", "claude-sonnet-5-5");
    assert_eq!(view_of(&state).provider, "claude");
    let saved = state.prefs.create_agent_preferences();
    assert_eq!(saved["favoriteModels"], original["favoriteModels"]);
    assert_eq!(saved["future"], 42);
    assert_eq!(
        saved["providerPreferences"]["codex"]["thinkingByModel"]["gpt-b"],
        "high"
    );
}

#[test]
fn provider_cache_restores_picker_order_and_keeps_ready_choices_during_updates() {
    let (mut state, received) = live_state();
    let key = selected_catalog(&state);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.json");
    state.provider_cache = crate::preferences::PreferenceStore::load(path.clone());
    let catalogs = vec![codex_catalog(), ProviderCatalog::mock_claude()];
    install_catalog(
        &mut state,
        key.clone(),
        Some("both".into()),
        catalogs.clone(),
        false,
    );

    state.compose.reset_for_live();
    state.provider_cache = crate::preferences::PreferenceStore::load(path);
    ensure_catalog(&mut state);
    assert_eq!(state.compose.provider_catalogues(), catalogs);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchProviders { if_none_match: Some(hash), .. }] if hash == "both"
    ));

    let mut push = provider_push(key.cwd.as_deref(), "partial", false);
    push.entries = serde_json::from_value(serde_json::json!([
        {"provider":"claude","status":"unavailable"},
        {"provider":"codex","status":"ready","modes":[],
         "models":[{"provider":"codex","id":"gpt-new","label":"New"}]}
    ]))
    .unwrap();
    catalog_update(&mut state, "", push.clone());
    assert_eq!(state.compose.catalogue("claude"), Some(&catalogs[1]));
    assert_eq!(
        state.compose.catalogue("codex").unwrap().models[0].id,
        "gpt-new"
    );
    assert!(state.compose.catalog_failed);
    assert!(state.compose.catalog_hash.is_none());

    push.entries[0].enabled = Some(false);
    push.snapshot_hash = Some("codex-only".into());
    catalog_update(&mut state, "", push);
    assert!(state.compose.catalogue("claude").is_none());
    assert_eq!(state.compose.catalog_hash.as_deref(), Some("codex-only"));
    let cached = key.read(&state.provider_cache).unwrap();
    assert_eq!(
        cached.catalog.into_catalogs(),
        state.compose.provider_catalogues()
    );
}

#[test]
fn provider_disable_clears_memory_and_disk_while_failure_preserves_both() {
    let (mut state, received) = live_state();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("storage.json");
    state.provider_cache = crate::preferences::PreferenceStore::load(path.clone());
    let key = selected_catalog(&state);
    catalog_update(
        &mut state,
        "",
        provider_push(key.cwd.as_deref(), "ready", true),
    );
    request_catalog(&mut state);
    let generation = state.compose.catalog_pending.unwrap();
    catalog_failed(&mut state, generation);
    assert_eq!(view_of(&state).models[0].id, "ready");
    assert!(
        key.read(&crate::preferences::PreferenceStore::load(path.clone()))
            .is_some()
    );

    request_catalog(&mut state);
    let generation = state.compose.catalog_pending.unwrap();
    catalog_loaded(&mut state, generation, None, vec![], true);
    assert!(state.compose.catalogs.is_empty());
    assert!(state.compose.catalog_hash.is_none());
    assert!(view_of(&state).models.is_empty());
    assert!(!view_of(&state).model_loading);
    assert!(key.read(&state.provider_cache).is_none());
    assert!(
        key.read(&crate::preferences::PreferenceStore::load(path))
            .is_none()
    );
    drain(&received);
    ensure_catalog(&mut state);
    assert!(drain(&received).is_empty());
}

#[test]
fn model_picker_searches_descriptions_after_names() {
    use crate::model_browser::{Item, Pane, PickerInput, project};
    let mut state = State::default();
    let entry = serde_json::from_value(serde_json::json!({
        "provider":"claude", "status":"ready", "enabled":true,
        "models":[
            {"provider":"claude","id":"a","label":"Alpha","description":"Speed and precision"},
            {"provider":"claude","id":"b","label":"High Speed"}
        ]
    }))
    .unwrap();
    state.compose.catalogs = vec![crate::bridge_composer::provider_catalog(entry, None)];
    let view = view_of(&state);
    let folds = Default::default();
    let ids = |query| {
        let input = PickerInput {
            query,
            rail: None,
            rail_focus: false,
            folds: &folds,
        };
        match project(&state, &view, &input).pane {
            Pane::Search { models, .. } => models
                .into_iter()
                .filter_map(|item| match item {
                    Item::Model { id, .. } => Some(id),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        }
    };
    assert_eq!(ids("PRECISION"), ["a"]);
    assert_eq!(ids("alpha precision"), ["a"]);
    assert_eq!(ids("speed"), ["b", "a"]);
    assert!(ids("high precision").is_empty());
}

#[test]
fn model_picker_filters_legacy_and_restricts_provider_switching() {
    let mut state = State::default();
    state.compose.catalogs.push(codex_catalog());
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-model");
    assert!(rt.find("composer-model-codex-gpt-b").is_none());
    assert!(rt.find("composer-model-claude-opus-5").is_none());
    rt.click("composer-legacy-claude");
    assert!(rt.find("composer-model-claude-opus-5").is_some());
    rt.click("composer-legacy-claude");
    assert!(rt.find("composer-model-claude-opus-5").is_none());
    rt.paste("OPUS 5");
    rt.frame(0.);
    assert!(
        rt.find("composer-model-claude-opus-5").is_some(),
        "{:?}",
        focused_path(&rt)
    );
    assert!(rt.find("composer-model-claude-haiku-5-5").is_none());
    rt.key(Key::Escape.into());
    rt.frame(0.);
    assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerModel));
    assert!(rt.state.compose.picker.query.text.is_empty());
    rt.key(Key::Escape.into());
    rt.frame(0.);
    assert!(rt.state.open_menu.is_none());
    rt.update(|s, _| open_new_agent_tab(s));
    rt.frame(0.);
    rt.click("composer-model");
    assert!(rt.find("composer-model-rail-claude").is_some());
    assert!(rt.find("composer-model-codex-gpt-b").is_none());
    rt.click("composer-model-rail-codex");
    assert!(rt.find("composer-model-codex-gpt-b").is_some());
    assert!(rt.find("composer-model-claude-haiku-5-5").is_none());
    rt.paste("GPT-B");
    rt.frame(0.);
    rt.key(Key::Enter.into());
    rt.frame(0.);
    let picked = view_of(&rt.state);
    assert_eq!(picked.provider, "codex");
    assert_eq!(picked.model_id.as_deref(), Some("gpt-b"));
}

#[test]
fn model_picker_rail_switches_panes_by_keyboard_and_searches_every_provider() {
    let mut state = State::default();
    state.compose.catalogs.push(codex_catalog());
    open_new_agent_tab(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-model");
    // The list opens on the current provider with its selected model highlighted.
    assert!(rt.find("composer-model-rail-profiles").is_some());
    assert!(rt.find("composer-model-codex-gpt-b").is_none());
    let fill = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.fill)
    };
    assert_ne!(
        fill(&rt, "composer-model-claude-opus-5-5"),
        fill(&rt, "composer-model-claude-haiku-5-5")
    );
    rt.key(Key::Left.into());
    rt.frame(0.);
    assert!(rt.state.compose.picker.rail_focus);
    rt.key(Key::Down.into());
    rt.frame(0.);
    assert_eq!(rt.state.compose.picker.rail.as_deref(), Some("codex"));
    assert!(rt.find("composer-model-codex-gpt-a").is_some());
    for key in [Key::Right, Key::Down, Key::Enter] {
        rt.key(key.into());
        rt.frame(0.);
    }
    let picked = view_of(&rt.state);
    assert_eq!(picked.provider, "codex");
    assert_eq!(picked.model_id.as_deref(), Some("gpt-b"));
    // A query lists matches from every provider in one pane without the rail.
    rt.click("composer-model");
    rt.paste("fable");
    rt.frame(0.);
    assert!(rt.find("composer-model-rail-claude").is_none());
    assert!(rt.find("composer-model-gpt-b").is_some());
    assert!(rt.find("composer-model-claude-claude-fable-5-2").is_some());
    assert!(rt.find("composer-model-gpt-a").is_none());
}

#[test]
fn mode_picker_filters_labels_resets_and_navigates() {
    let mut rt = runtime(State::default());
    rt.frame(0.);
    rt.click("composer-mode");
    rt.paste(" PLAn ");
    rt.frame(0.);
    assert!(rt.find("composer-mode-plan").is_some());
    assert!(
        rt.find("composer-mode-default").is_none(),
        "{:?}",
        focused_path(&rt)
    );
    rt.key(Key::Escape.into());
    rt.frame(0.);
    assert!(rt.state.open_menu.is_none());
    rt.click("composer-mode");
    assert!(rt.find("composer-mode-default").is_some());
    for key in [Key::Down, Key::Up, Key::Down, Key::Enter] {
        rt.key(key.into());
        rt.frame(0.);
    }
    assert_eq!(view_of(&rt.state).mode_id.as_deref(), Some("default"));
}

#[test]
fn recalled_command_stays_closed_until_edited() {
    let mut state = State::default();
    let id = state.selected_agent().unwrap().id.clone();
    let rows = &mut state.agent_by_id_mut(&id).unwrap().timeline;
    rows.truncate(1);
    rows[0].kind = TimelineKind::User;
    rows[0].body = "/compact".into();
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click(view::COMPOSER_INPUT_KEY);
    for key in [Key::Up, Key::Down, Key::Up] {
        let down = key == Key::Down;
        rt.key(key.into());
        rt.frame(0.01);
        assert_eq!(rt.state.composer.text, if down { "" } else { "/compact" });
        assert!(crate::completion::popup(&rt.state).is_none());
    }
    rt.key(Key::Backspace.into());
    rt.frame(0.01);
    assert!(rt.state.recalled_prompt.is_none());
    assert!(crate::completion::popup(&rt.state).is_some());
}

#[test]
fn mixed_snapshot_retries_unavailable_provider_until_ready() {
    let (mut state, received) = live_state();
    let mut tx = Tx::default();
    let entry = serde_json::from_value(serde_json::json!({
        "provider":"codex", "status":"unavailable", "enabled":true
    }))
    .unwrap();
    request_catalog(&mut state);
    drain(&received);
    let generation = state.compose.catalog_pending.unwrap();
    catalog_loaded(
        &mut state,
        generation,
        None,
        vec![
            ProviderCatalog::mock_claude(),
            crate::bridge_composer::provider_catalog(entry, None),
        ],
        false,
    );
    assert!(!view_of(&state).models.is_empty());
    retry_failed_requests(&mut state, 0., &mut tx);
    assert!(drain(&received).is_empty());
    retry_failed_requests(&mut state, 1., &mut tx);
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::FetchProviders { .. }]
    ));
    let generation = state.compose.catalog_pending.unwrap();
    catalog_loaded(
        &mut state,
        generation,
        None,
        vec![ProviderCatalog::mock_claude(), codex_catalog()],
        false,
    );
    assert!(
        state
            .compose
            .catalogue("codex")
            .unwrap()
            .model("gpt-b")
            .is_some()
    );
    retry_failed_requests(&mut state, 2., &mut tx);
    retry_failed_requests(&mut state, 60., &mut tx);
    assert!(drain(&received).is_empty());
}

#[test]
fn pasted_destinations_round_trip_through_rune_markdown() {
    for href in [
        "https://a.test/a)b",
        "https://a.test/(b",
        "https://a.test/a b",
    ] {
        let html = format!("<a href='{href}'>link</a>");
        let markdown = linked_paste_markdown("link", &html).unwrap();
        let blocks = rune_kit::markdown::parse(&markdown);
        let [rune_kit::markdown::Block::Para(line)] = blocks.as_slice() else {
            panic!("{markdown}")
        };
        assert_eq!(line.text, "link");
        assert_eq!(line.links, vec![(0, 4, href.to_owned())]);
    }
}

#[test]
fn codex_only_picker_sends_selected_provider_and_model_on_creation() {
    let (mut state, received) = live_state();
    state.compose.catalogs = vec![codex_catalog()];
    open_new_agent_tab(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-model");
    rt.click("composer-model-codex-gpt-b");
    rt.update(|s, _| s.selected_composer_mut().replace_text("task"));
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::CreateAgent(request)] = commands.as_slice() else {
        panic!("{commands:?}")
    };
    assert_eq!(request.provider, "codex");
    assert_eq!(request.model.as_deref(), Some("gpt-b"));
}

fn fullscreen_runtime() -> Runtime<State> {
    let mut state = State::default();
    state.sidebar_open = false;
    state.compose.fullscreen = true;
    let mut rt = Runtime::new(state, view, (599., 720.), Env::new(true, 1.));
    rt.frame(0.);
    rt.click(view::COMPOSER_INPUT_KEY);
    rt
}

#[test]
fn fullscreen_ignores_model_shortcut_until_inline() {
    let mut rt = fullscreen_runtime();
    let shortcut = || KeyEvent {
        key: Key::Command('/'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    };
    rt.key(shortcut());
    rt.frame(0.);
    assert!(rt.state.open_menu.is_none());
    rt.key(Key::Escape.into());
    rt.frame(0.);
    assert!(!rt.state.compose.fullscreen);
    rt.key(shortcut());
    rt.frame(0.);
    assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerModel));
}

#[test]
fn fullscreen_tokens_leave_escape_to_the_editor() {
    for token in ["@file", "/compact"] {
        let mut rt = fullscreen_runtime();
        rt.paste(token);
        rt.frame(0.);
        assert!(crate::completion::popup(&rt.state).is_none());
        assert!(rt.find("composer-autocomplete").is_none());
        rt.key(Key::Escape.into());
        rt.frame(0.);
        assert!(!rt.state.compose.fullscreen);
        assert_eq!(rt.state.composer.text, token);
    }
}

#[test]
fn fullscreen_requires_compact_editable_unobstructed_multiline_input() {
    assert!(can_expand(599.0, false, false, 3));
    assert!(!can_expand(600.0, false, false, 3));
    assert!(!can_expand(599.0, true, false, 3));
    assert!(!can_expand(599.0, false, true, 3));
    assert!(!can_expand(599.0, false, false, 2));
}

#[test]
fn fullscreen_preserves_wrapped_draft_selection_and_exits_on_escape_and_send() {
    let (mut state, received) = live_state();
    state.sidebar_open = false;
    stream_selected(&mut state);
    let draft = "words that wrap ".repeat(22);
    state.composer.replace_text(draft.clone());
    let mut rt = Runtime::new(state, view, (599.0, 720.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.1);
    rt.click(view::COMPOSER_INPUT_KEY);
    rt.state.composer.anchor = 2;
    rt.state.composer.focus = 7;
    for (index, action) in ["composer-collapse", "escape", "send"].iter().enumerate() {
        let time = index as f64 + 1.0;
        rt.frame(time);
        assert!(rt.find("composer-expand").is_some());
        rt.click("composer-expand");
        rt.frame(time + 0.1);
        rt.frame(time + 0.2);
        assert!(rt.find("composer-collapse").is_some());
        assert!(rt.find("composer-toolbar").is_none());
        let height = |key: &str| {
            rt.elements()
                .into_iter()
                .find(|el| el.key.as_deref() == Some(key))
                .unwrap()
                .rect[3]
        };
        assert!(height("composer-box") >= height("session-pane") - 1.0);
        assert!(height(view::COMPOSER_INPUT_KEY) > 400.0);
        assert_eq!(rt.state.composer.text, draft);
        assert_eq!((rt.state.composer.anchor, rt.state.composer.focus), (2, 7));
        if *action == "escape" {
            rt.key(Key::Escape.into());
        } else {
            rt.click(action);
        }
        rt.frame(time + 0.3);
        assert!(!rt.state.compose.fullscreen);
    }
    assert!(rt.state.composer.text.is_empty());
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::SendMessage(_)]
    ));
}

#[test]
fn mode_failure_keeps_agent_models_selectable_during_retry() {
    let (mut state, received) = live_state();
    let entry = serde_json::from_value(serde_json::json!({
        "provider":"claude", "status":"ready", "enabled":true,
        "models":[{"provider":"claude", "id":"alternative", "label":"Alternative"}]
    }))
    .unwrap();
    let catalog = crate::bridge_composer::provider_catalog(entry, Some("timeout".into()));
    request_catalog(&mut state);
    drain(&received);
    let generation = state.compose.catalog_pending.unwrap();
    catalog_loaded(&mut state, generation, None, vec![catalog], false);
    let mut rt = runtime(state);
    rt.frame(0.);
    drain(&received);
    rt.update(|s, tx| retry_failed_requests(s, 10., tx));
    rt.update(|s, tx| retry_failed_requests(s, 11., tx));
    assert!(
        drain(&received)
            .iter()
            .any(|c| matches!(c, BridgeCommand::FetchProviders { .. }))
    );
    rt.click("composer-model");
    rt.click("composer-model-alternative");
    assert!(drain(&received).iter().any(|c| matches!(c, BridgeCommand::SetAgentConfig { change: ConfigChange::Model(Some(id)), .. } if id == "alternative")));
}

#[test]
fn folded_picker_search_selects_matching_mode() {
    let mut state = State::default();
    state.sidebar_open = false;
    let mut rt = Runtime::new(state, view, (212., 900.), Env::new(true, 1.));
    rt.frame(0.);
    rt.frame(1. / 60.);
    assert!(rt.find("composer-mode").is_none());
    rt.click("composer-model");
    rt.paste(" PLAn ");
    rt.frame(0.);
    assert!(rt.find("composer-mode-plan").is_some());
    assert!(rt.find("composer-mode-default").is_none());
    rt.key(Key::Enter.into());
    rt.frame(0.);
    assert_eq!(view_of(&rt.state).mode_id.as_deref(), Some("plan"));
}

#[test]
fn escape_dismisses_picker_from_settings_pencil() {
    let mut rt = runtime(State::default());
    rt.frame(0.);
    rt.click("composer-model");
    rt.frame(0.);
    let star_focused = |rt: &Runtime<State>| {
        rt.elements().iter().any(|e| {
            e.focused
                && e.key
                    .as_deref()
                    .is_some_and(|key| key.contains("composer-model-settings-"))
        })
    };
    for _ in 0..3 {
        rt.key(Key::Tab.into());
        rt.frame(0.);
        if star_focused(&rt) {
            break;
        }
    }
    assert!(star_focused(&rt), "{:?}", focused_path(&rt));
    rt.key(Key::Escape.into());
    rt.frame(0.);
    assert!(rt.state.open_menu.is_none());
}

fn queue_item(seq: u64) -> paseo_protocol::QueuedItem {
    serde_json::from_value(serde_json::json!({
        "id": format!("q{seq}"), "seq": seq, "text": "queued",
        "enqueuedAt": "2026-12-15T00:00:00Z", "sender": {"kind":"user"},
        "held": false, "state":"queued"
    }))
    .unwrap()
}

#[test]
fn queue_deltas_sort_by_delivery_order_and_resync_once_on_gap_or_epoch_change() {
    use paseo_protocol::{
        AgentQueueSnapshot, AgentQueueUpdatePayload, SyncCursor, VersionedQueuedItem,
    };
    for (epoch, prev) in [("new", 6), ("current", 7)] {
        let (mut state, received) = live_state();
        let agent = state.selected_agent.clone();
        let version = |seq| VersionedQueuedItem {
            seq: 4,
            value: queue_item(seq),
        };
        state.queue_snapshot(
            agent.clone(),
            AgentQueueSnapshot {
                items: vec![version(3), version(1)],
                ..Default::default()
            },
            SyncCursor {
                epoch: "current".into(),
                after_seq: 4,
            },
        );
        assert_eq!(state.queued_items(&agent)[0].seq, 1);
        let mut update = AgentQueueUpdatePayload {
            subscription_id: None,
            epoch: "current".into(),
            prev_seq: 4,
            seq: 6,
            event: Default::default(),
        };
        update
            .event
            .removals
            .push(paseo_protocol::VersionedRemoval {
                id: "q1".into(),
                seq: 5,
            });
        update.event.upserts.push(VersionedQueuedItem {
            seq: 6,
            value: queue_item(2),
        });
        state.queue_update(agent.clone(), update.clone());
        assert_eq!(state.queued_items(&agent), [queue_item(2), queue_item(3)]);
        update.epoch = epoch.into();
        update.prev_seq = prev;
        update.seq = 8;
        update.event.upserts[0].value = queue_item(4);
        state.queue_update(agent.clone(), update.clone());
        state.queue_update(agent.clone(), update);
        assert_eq!(state.queued_items(&agent), [queue_item(2), queue_item(3)]);
        assert!(
            matches!(drain(&received).as_slice(),[BridgeCommand::SyncQueue{agent_id, ..}] if agent_id==&agent)
        );
    }
}

#[test]
fn provider_switch_queue_row_only_allows_send_and_cancel() {
    let (mut state, received) = live_state();
    let mut item = queue_item(1);
    item.provider_switch = Some(
        serde_json::from_value(serde_json::json!({
            "provider":"claude","model":null,"modeId":"plan","thinkingOptionId":null
        }))
        .unwrap(),
    );
    state.mock_queue(state.selected_agent.clone(), vec![item]);
    let mut rt = runtime(state);
    rt.frame(0.);
    drain(&received);
    assert!(rt.find("queue-edit-q1").is_none());
    rt.click("queue-send-q1");
    rt.click("queue-cancel-q1");
    assert!(matches!(
        drain(&received).as_slice(),
        [
            BridgeCommand::PromoteQueued { .. },
            BridgeCommand::WithdrawQueued { edit: false, .. }
        ]
    ));
}

fn apply_profile(state: &mut State, id: &str) {
    let target = view_of(state).target;
    super::apply_profile(state, &target, id);
}

/// The live state on a host whose agents can move to another provider, with Codex offered.
fn switching_state() -> (State, Receiver<BridgeCommand>, ComposerDraftKey) {
    let (mut state, received) = live_state();
    state
        .server_info
        .get_or_insert_default()
        .features
        .insert(paseo_protocol::PROVIDER_SWITCHING_FEATURE.into());
    state.queue_supported = true;
    state.compose.catalogs.push(codex_catalog());
    let key = state.selected_composer_key().unwrap();
    (state, received, key)
}

fn sent_switch(received: &Receiver<BridgeCommand>) -> OutgoingMessage {
    drain(received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::SendMessage(message) => Some(*message),
            _ => None,
        })
        .expect("a sent message")
}

#[test]
fn picking_another_provider_moves_the_agent_with_the_next_message() {
    let (state, received, key) = switching_state();
    let live = view_of(&state);
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-model");
    rt.click("composer-model-rail-codex");
    rt.click("composer-model-codex-gpt-b");
    rt.frame(0.);
    let staged = view_of(&rt.state);
    assert_eq!(staged.provider, "codex");
    assert_eq!(staged.model_id.as_deref(), Some("gpt-b"));
    assert_eq!(staged.mode_id.as_deref(), Some("sandbox"));
    assert_eq!(staged.usage, live.usage);
    assert!(rt.find("composer-provider-switch").is_some());
    let commands = drain(&received);
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, BridgeCommand::SetAgentConfig { .. })),
        "{commands:?}"
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        BridgeCommand::FetchDraftControls(query)
            if query.provider == "codex" && query.draft_id == key.agent_id
    )));

    // Its controls change the staged choice, not the agent.
    rt.update(|state, _| apply_change(state, ConfigChange::Thinking(Some("high".into()))));
    assert!(drain(&received).is_empty());

    rt.click("composer-provider-switch-cancel");
    rt.frame(0.);
    assert_eq!(view_of(&rt.state).provider, live.provider);
    assert!(rt.find("composer-provider-switch").is_none());
}

#[test]
fn a_sent_switch_is_kept_until_the_host_takes_it() {
    let (mut state, received, key) = switching_state();
    state.set_agent_status(&key.workspace_id, &key.agent_id, AgentStatus::Idle);
    let target = view_of(&state).target;
    provider_switch::select_model(&mut state, &target, "codex", "gpt-b");
    let mut rt = runtime(state);
    rt.update(|state, _| {
        state.set_composer_text(&state.selected_composer_key().unwrap(), "go".into())
    });
    rt.frame(0.);
    drain(&received);
    rt.update(submit);
    let first = sent_switch(&received);
    let switch = first.switch.as_deref().expect("a switch");
    assert_eq!(switch.provider, "codex");
    assert_eq!(switch.model.as_value().map(String::as_str), Some("gpt-b"));
    assert_eq!(
        switch.mode_id.as_value().map(String::as_str),
        Some("sandbox")
    );
    assert_ne!(first.behavior, SendBehavior::Queue);
    // The host has the choice: nothing offers to cancel it.
    assert!(provider_switch::in_flight(&rt.state, &key));
    assert!(provider_switch::banner(&rt.state, &key).is_none());

    // What is sent meanwhile follows the switch instead of asking for it again.
    rt.update(|state, _| {
        let key = state.selected_composer_key().unwrap();
        state.set_composer_text(&key, "and this".into());
    });
    rt.update(submit);
    let follow_up = sent_switch(&received);
    assert_eq!(follow_up.switch, None);
    assert_eq!(follow_up.behavior, SendBehavior::Queue);
    let send_id = follow_up.send_id.unwrap();
    rt.update(move |state, _| message_send_finished(state, send_id, true));
    assert!(provider_switch::staged(&rt.state, &key).is_some());

    // A refusal gives back both the text and the choice, and the retry is the same message.
    let send_id = first.send_id.unwrap();
    rt.update(move |state, _| message_send_finished(state, send_id, false));
    assert_eq!(rt.state.composer_text(&key), "go");
    assert!(provider_switch::banner(&rt.state, &key).is_some());
    rt.update(submit);
    let second = sent_switch(&received);
    assert_eq!(second.message_id, first.message_id);
    assert_eq!(second.switch, first.switch);
    // A host with a held queue lines the switch up behind it: no pending row stays behind.
    let send_id = second.send_id.unwrap();
    assert_eq!(pending_rows(&rt.state, &key.agent_id).len(), 1);
    rt.update(move |state, _| {
        message_queued(state, send_id);
        message_send_finished(state, send_id, true);
    });
    assert!(pending_rows(&rt.state, &key.agent_id).is_empty());
    assert!(!rt.state.compose.drafts.contains_key(&key));
}

fn sent_config(received: &Receiver<BridgeCommand>) -> Option<(String, serde_json::Value)> {
    drain(received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::SetAgentConfig {
                provider,
                change: ConfigChange::Apply(config),
                ..
            } => Some((provider, serde_json::to_value(config).unwrap())),
            _ => None,
        })
}

#[test]
fn a_profile_configures_a_running_agent_or_stages_its_provider() {
    let (mut state, received, key) = switching_state();
    state.compose.profiles = saved_profiles();
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-model");
    rt.click("composer-model-rail-profiles");
    rt.click("composer-profile-review");
    rt.frame(0.);
    let staged = view_of(&rt.state);
    assert_eq!(staged.provider, "codex");
    assert_eq!(staged.model_id.as_deref(), Some("gpt-b"));
    assert_eq!(staged.thinking_id.as_deref(), Some("high"));
    let switch = provider_switch::outgoing(&rt.state, &key).unwrap();
    assert_eq!(
        serde_json::json!(switch.provider_options),
        serde_json::json!({"legacy":1,"tier":"fast","opaque":{"keys":[1,2]}})
    );
    assert_eq!(sent_config(&received), None);

    // A profile of the running provider takes the staged one away and changes the agent.
    rt.update(|state, _| apply_profile(state, "fast"));
    assert!(provider_switch::staged(&rt.state, &key).is_none());
    let (provider, config) = sent_config(&received).expect("a bundle");
    assert_eq!(provider, "claude");
    assert_eq!(
        config,
        serde_json::json!({"modelId":"claude-opus-5-5","modeId":"plan",
            "options":{"fast_mode":true}})
    );
    let view = view_of(&rt.state);
    assert_eq!(view.model_id.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(view.mode_id.as_deref(), Some("plan"));
    let (agent, seq) = (key.agent_id.clone(), rt.state.compose.next_seq - 1);
    rt.update(move |state, _| finish_config_change(state, &agent, seq, None, None));
    assert!(rt.state.compose.overlays.is_empty());
    let view = view_of(&rt.state);
    assert_eq!(view.model_id.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(view.mode_id.as_deref(), Some("plan"));
}

#[test]
fn changes_made_while_a_switch_is_sent_reach_the_agent_after_it() {
    for (choose, expected) in [
        (
            Box::new(|state: &mut State| {
                apply_change(state, ConfigChange::Thinking(Some("high".into())));
            }) as Box<dyn Fn(&mut State)>,
            Some(serde_json::json!({"thinkingOptionId":"high"})),
        ),
        (
            Box::new(|state: &mut State| {
                apply_change(state, ConfigChange::Model(Some("gpt-a".into())));
            }),
            Some(serde_json::json!({"modelId":"gpt-a"})),
        ),
        (Box::new(|_: &mut State| {}), None),
    ] {
        let (mut state, received, key) = switching_state();
        state.set_agent_status(&key.workspace_id, &key.agent_id, AgentStatus::Idle);
        let target = view_of(&state).target;
        provider_switch::select_model(&mut state, &target, "codex", "gpt-b");
        state.set_composer_text(&key, "go".into());
        let mut rt = runtime(state);
        rt.update(submit);
        let send_id = sent_switch(&received).send_id.unwrap();
        rt.update(move |state, _| choose(state));
        assert_eq!(sent_config(&received), None);
        rt.update(move |state, _| message_send_finished(state, send_id, true));
        let sent = sent_config(&received);
        assert_eq!(sent, expected.map(|config| ("codex".to_owned(), config)));
        assert!(!rt.state.compose.drafts.contains_key(&key));
        assert!(rt.state.compose.sent_switches.is_empty());
    }
}

#[test]
fn changes_the_new_provider_refuses_can_be_tried_again() {
    let (mut state, received, key) = switching_state();
    state.set_agent_status(&key.workspace_id, &key.agent_id, AgentStatus::Idle);
    let target = view_of(&state).target;
    provider_switch::select_model(&mut state, &target, "codex", "gpt-b");
    state.set_composer_text(&key, "go".into());
    let mut rt = runtime(state);
    rt.update(submit);
    let send_id = sent_switch(&received).send_id.unwrap();
    rt.update(move |state, _| {
        apply_change(state, ConfigChange::Thinking(Some("low".into())));
        message_send_finished(state, send_id, true);
    });
    let first = sent_config(&received).expect("the edit");
    let refuse = |rt: &mut Runtime<State>| {
        let (agent, seq) = (key.agent_id.clone(), rt.state.compose.next_seq - 1);
        let error = Some("Not now".to_owned());
        rt.update(move |state, _| finish_config_change(state, &agent, seq, error, None));
        rt.frame(0.);
    };
    refuse(&mut rt);
    assert!(rt.state.visible_error.is_none());
    assert!(rt.find("composer-error").is_some());
    let config = &rt.state.selected_agent().unwrap().config;
    assert_ne!(config.thinking_option_id.as_deref(), Some("low"));
    rt.click("composer-error-retry");
    rt.frame(0.);
    assert_eq!(sent_config(&received), Some(first));
    assert!(rt.find("composer-error").is_none());
    refuse(&mut rt);
    rt.click("composer-error-dismiss");
    rt.frame(0.);
    assert!(rt.find("composer-error").is_none());
    assert_eq!(sent_config(&received), None);
}

#[test]
fn a_remote_agent_takes_the_profiles_of_its_host() {
    let (mut state, received, _) = switching_state();
    state.server_info.as_mut().unwrap().server_id = "manager".into();
    let config = |name: &str| {
        serde_json::json!({"agentProfiles":[
            {"id":"p","name":name,"provider":"claude","model":"claude-opus-5-5"}]})
    };
    update_profiles(&mut state, "manager", &config("Here"));
    drain(&received);
    let mut view = remote_view("agent-review", AgentStatus::Idle);
    view.session.config.provider = "claude".into();
    state.remote_agent = Some(view);
    state.sync_composer_owner();
    ensure_catalog(&mut state);
    assert!(drain(&received).iter().any(|command| matches!(
        command,
        BridgeCommand::FetchRemoteSettings { server_id } if server_id == "remote"
    )));
    assert!(state.compose.profiles.is_empty());
    update_profiles(&mut state, "remote", &config("There"));
    update_profiles(&mut state, "manager", &config("Here again"));
    assert_eq!(state.compose.profiles[0].name, "There");

    state.compose.catalogs = vec![ProviderCatalog::mock_claude()];
    apply_profile(&mut state, "p");
    let sent = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::SetRemoteAgentConfig {
                server_id,
                change: ConfigChange::Apply(config),
                ..
            } => Some((server_id, config)),
            _ => None,
        });
    let (server_id, bundle) = sent.expect("a bundle for the host");
    assert_eq!(server_id, "remote");
    assert_eq!(
        serde_json::to_value(bundle).unwrap(),
        serde_json::json!({"modelId":"claude-opus-5-5"})
    );
    edit_profiles(&mut state);
    assert_eq!(state.managed_host.as_deref(), Some("remote"));
}

#[test]
fn another_provider_chosen_while_a_switch_is_sent_stays_staged() {
    let (mut state, received, key) = switching_state();
    state.set_agent_status(&key.workspace_id, &key.agent_id, AgentStatus::Idle);
    let live = view_of(&state);
    provider_switch::select_model(&mut state, &live.target, "codex", "gpt-b");
    state.set_composer_text(&key, "go".into());
    let mut rt = runtime(state);
    rt.update(submit);
    let send_id = sent_switch(&received).send_id.unwrap();
    // Back to the provider it is just leaving.
    let model = live.model_id.clone().unwrap();
    rt.update(move |state, _| {
        let target = view_of(state).target;
        provider_switch::select_model(state, &target, "claude", &model);
        ensure_draft_controls(state);
        apply_change(state, ConfigChange::Mode("plan".into()));
    });
    // The agent is leaving: the change belongs to its way back.
    assert!(
        !drain(&received)
            .iter()
            .any(|command| matches!(command, BridgeCommand::SetAgentConfig { .. }))
    );
    rt.update(move |state, _| {
        message_send_finished(state, send_id, true);
        ensure_draft_controls(state);
    });
    let staged = provider_switch::staged(&rt.state, &key).expect("the way back");
    assert_eq!(staged.provider.as_deref(), Some("claude"));
    assert_eq!(staged.mode_id.as_deref(), Some("plan"));
    assert_eq!(sent_config(&received), None);
}

#[test]
fn a_profile_applied_again_while_a_switch_is_sent_takes_back_manual_options() {
    let (mut state, received, key) = switching_state();
    state.set_agent_status(&key.workspace_id, &key.agent_id, AgentStatus::Idle);
    state.compose.profiles = saved_profiles();
    state.compose.profiles[0].options =
        Some(serde_json::from_value(serde_json::json!({"fast_mode":true})).unwrap());
    state.compose.profiles[0].feature_values = None;
    apply_profile(&mut state, "review");
    let draft = state.compose.drafts.get_mut(&key).unwrap();
    draft.controls = mock_controls(Some("claude-opus-5-5"));
    draft.controls_loaded = draft.controls_model.clone();
    toggle_option(&mut state, "fast_mode");
    state.set_composer_text(&key, "go".into());
    let mut rt = runtime(state);
    drain(&received);
    rt.update(submit);
    let sent = sent_switch(&received);
    let options = sent.switch.unwrap().provider_options;
    assert_eq!(
        serde_json::json!(options),
        serde_json::json!({"fast_mode":false})
    );
    rt.update(|state, _| apply_profile(state, "review"));
    let send_id = sent.send_id.unwrap();
    rt.update(move |state, _| message_send_finished(state, send_id, true));
    assert_eq!(
        sent_config(&received),
        Some((
            "codex".to_owned(),
            serde_json::json!({"options":{"fast_mode":true}})
        ))
    );
}

#[test]
fn a_provider_starts_with_the_options_it_had_last() {
    let mut state = State::default();
    toggle_option(&mut state, "fast_mode");
    let on = view_of(&state)
        .toggles
        .iter()
        .find(|toggle| toggle.key == "fast_mode")
        .unwrap()
        .value;
    open_new_agent_tab(&mut state);
    let key = state.selected_composer_key().unwrap();
    let view = view_of(&state);
    let toggle = view.toggles.iter().find(|toggle| toggle.key == "fast_mode");
    assert_eq!(toggle.unwrap().value, on);
    let draft = &state.compose.drafts[&key];
    assert_eq!(draft.creation_options(&view.toggles)["fast_mode"], on);
    // A value the draft starts with wins.
    let draft = state.compose.drafts.get_mut(&key).unwrap();
    draft
        .profile_options
        .insert("fast_mode".into(), (!on).into());
    let toggles = view_of(&state).toggles;
    let draft = &state.compose.drafts[&key];
    assert_eq!(draft.creation_options(&toggles)["fast_mode"], !on);
}

#[test]
fn a_switch_during_a_turn_waits_in_the_queue_and_comes_back_for_editing() {
    let (mut state, received, key) = switching_state();
    state.settings.send_behavior = crate::preferences::SendBehavior::Interrupt;
    state.set_agent_status(&key.workspace_id, &key.agent_id, AgentStatus::Streaming);
    let target = view_of(&state).target;
    provider_switch::select_model(&mut state, &target, "codex", "gpt-b");
    state.set_composer_text(&key, "later".into());
    let mut rt = runtime(state);
    rt.frame(0.);
    drain(&received);
    rt.update(submit);
    let sent = sent_switch(&received);
    assert_eq!(sent.behavior, SendBehavior::Queue);
    let row = rt.state.queued_items(&key.agent_id)[0].clone();
    assert_eq!(row.provider_switch.as_ref(), sent.switch.as_deref());
    let send_id = sent.send_id.unwrap();
    rt.update(move |state, _| message_send_finished(state, send_id, true));
    assert_ne!(view_of(&rt.state).provider, "codex");

    let agent = key.agent_id.clone();
    rt.update(move |state, _| state.restore_queued(&agent, row));
    assert_eq!(rt.state.composer_text(&key), "later");
    let restored = view_of(&rt.state);
    assert_eq!(restored.provider, "codex");
    assert_eq!(restored.model_id.as_deref(), Some("gpt-b"));
    assert_eq!(restored.mode_id.as_deref(), Some("sandbox"));
}

#[test]
fn a_remote_agent_moves_to_the_provider_its_host_offers() {
    let (mut state, received, _) = switching_state();
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Idle));
    state.sync_composer_owner();
    let key = state.selected_composer_key().unwrap();
    let target = view_of(&state).target;
    // Until the host says it can, picking another provider does nothing.
    provider_switch::select_model(&mut state, &target, "codex", "gpt-b");
    assert_ne!(view_of(&state).provider, "codex");
    state.remote_host_features.insert(
        "remote".into(),
        [paseo_protocol::PROVIDER_SWITCHING_FEATURE.to_owned()].into(),
    );
    provider_switch::select_model(&mut state, &target, "codex", "gpt-b");
    assert_eq!(view_of(&state).provider, "codex");
    state.set_composer_text(&key, "go".into());
    drain(&received);
    let mut rt = runtime(state);
    rt.update(submit);
    let request_id = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::SendRemoteMessage {
                switch: Some(switch),
                request_id,
                ..
            } if switch.provider == "codex" => Some(request_id),
            _ => None,
        })
        .expect("a remote switch");
    assert!(provider_switch::in_flight(&rt.state, &key));
    rt.update(move |state, _| {
        state.apply_remote_message_sent("remote".into(), "agent-review".into(), request_id, Ok(()));
    });
    assert!(!rt.state.compose.drafts.contains_key(&key));
}

#[test]
fn missed_withdrawals_show_a_composer_notice() {
    for reason in ["already_dispatching", "not_found"] {
        let (mut state, _received) = live_state();
        let (feed, events) = channel();
        state.bridge_events = Some(events);
        let reply = paseo_protocol::SessionOutboundMessage::AgentQueueWithdrawResponse {
            payload: serde_json::from_value(serde_json::json!({
                "requestId":"r","agentId":state.selected_agent,"messageId":"q1",
                "withdrawn":false,"item":null,"reason":reason,"error":null
            }))
            .unwrap(),
        };
        feed.send(crate::bridge::queue_reply_for_test(&reply).unwrap())
            .unwrap();
        let mut rt = runtime(state);
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.);
        assert_eq!(
            selected_notice(&rt.state),
            Some("メッセージはすでに送信中です")
        );
        assert!(rt.find("composer-notice").is_some());
    }
}

#[test]
fn t2_queue_actions_wait_for_edit_and_merge_the_returned_message() {
    let (mut state, received) = live_state();
    let agent = state.selected_agent.clone();
    state.mock_queue(agent.clone(), vec![queue_item(1)]);
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    let mut rt = runtime(state);
    rt.frame(0.);
    drain(&received);
    rt.click("queue-send-q1");
    rt.click("queue-edit-q1");
    assert!(matches!(drain(&received).as_slice(),[
        BridgeCommand::PromoteQueued{agent_id,message_id,behavior:paseo_protocol::ActiveTurnBehavior::Steer, ..},
        BridgeCommand::WithdrawQueued{edit:true,..}
    ] if agent_id==&agent && message_id=="q1"));
    assert!(rt.state.composer.text.is_empty());
    assert_eq!(rt.state.queued_items(&agent).len(), 1);
    let mut item = queue_item(1);
    let attachment = paseo_protocol::AgentAttachment::from(fork_history());
    item.attachments = Some(vec![attachment.clone()]);
    item.text = "returned".into();
    rt.update(|s, tx| {
        let key = s.selected_composer_key().unwrap();
        s.set_composer_text(&key, "draft".into());
        s.restore_queued(&agent, item);
        assert_eq!(s.composer.text, "returned\n\ndraft");
        assert_eq!(s.compose.attachments[&key].len(), 1);
        submit(s, tx);
    });
    assert!(
        matches!(drain(&received).as_slice(),[BridgeCommand::SendMessage(msg)] if msg.attachments == [attachment])
    );
}

fn pick_search_result(
    state: &mut State,
    received: &Receiver<BridgeCommand>,
    source: search::Source,
    items: search::Items,
) {
    search::open(state, source);
    let request = drain(received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::SearchAttachments(request) => Some(request),
            _ => None,
        })
        .expect("picker starts a search");
    search::finish(state, request.id().to_owned(), Ok(items));
    search::select(state, 0);
}

#[test]
fn forge_picker_sends_issue_and_change_request_on_existing_and_new_agents() {
    use serde_json::json;

    for draft in [false, true] {
        let (mut state, received) = live_state();
        if draft {
            open_new_agent_tab(&mut state);
        }
        let key = state.selected_composer_key().unwrap();
        for (kind, number) in [("issue", 42), ("change_request", 43)] {
            let item = serde_json::from_value(json!({
                "kind": kind, "number": number, "title": "Fix", "url": "https://example.org/fix",
                "state": "open", "labels": [], "body": "Details", "projectPath": "org/repo",
                "baseRefName": "main", "headRefName": "topic"
            }))
            .unwrap();
            pick_search_result(
                &mut state,
                &received,
                search::Source::Forge("/repo".into()),
                search::Items::Forge(vec![item]),
            );
        }
        assert_eq!(state.compose.attachments[&key][0].name, "#42 Fix");
        assert_eq!(state.compose.attachments[&key][1].name, "#43 Fix");
        let mut rt = runtime(state);
        drain(&received);
        rt.update(submit);
        let commands = drain(&received);
        let attachments = match commands.as_slice() {
            [BridgeCommand::CreateAgent(request)] if draft => &request.attachments,
            [BridgeCommand::SendMessage(request)] if !draft => &request.attachments,
            other => panic!("unexpected submission {other:?}"),
        };
        assert_eq!(
            serde_json::to_value(attachments).unwrap(),
            json!([{
                "type": "forge_issue", "mimeType": "application/paseo-forge-issue",
                "forge": "github", "number": 42, "title": "Fix", "url": "https://example.org/fix",
                "body": "Details", "projectPath": "org/repo"
            }, {
                "type": "forge_change_request", "mimeType": "application/paseo-forge-change-request",
                "forge": "github", "number": 43, "title": "Fix", "url": "https://example.org/fix",
                "body": "Details", "projectPath": "org/repo", "baseRefName": "main", "headRefName": "topic"
            }])
        );
    }
}

fn pick_plugin_task(state: &mut State, received: &Receiver<BridgeCommand>, id: &str, title: &str) {
    let source = paseo_plugin_ui::AttachmentSourceContribution {
        id: id.into(),
        title: title.into(),
        icon: None,
        picker_title: "Choose task".into(),
        search_placeholder: "Search tasks".into(),
        method: "tasks.search".into(),
        output: None,
    };
    let item = serde_json::from_value(serde_json::json!({
        "id": "7", "identifier": "T-7", "title": "Launch", "subtitle": "Open",
        "url": "https://example.org/7", "text": "Task details", "resourceType": "task"
    }))
    .unwrap();
    pick_search_result(
        state,
        received,
        search::Source::Plugin("tracker".into(), Box::new(source)),
        search::Items::Plugin(vec![item]),
    );
}

#[test]
fn plugin_picker_removes_a_restored_queue_attachment() {
    let (mut state, received) = live_state();
    let key = state.selected_composer_key().unwrap();
    pick_plugin_task(&mut state, &received, "tasks", "Tasks");
    let AttachmentKind::Restored { value, .. } = state
        .compose
        .attachments
        .remove(&key)
        .unwrap()
        .pop()
        .unwrap()
        .kind
    else {
        panic!("expected a plugin attachment");
    };
    let mut item = queue_item(1);
    item.attachments = Some(vec![*value]);
    let agent = state.selected_agent.clone();
    state.restore_queued(&agent, item);
    pick_plugin_task(&mut state, &received, "tasks", "Tasks");
    assert!(
        state
            .compose
            .attachments
            .get(&key)
            .is_none_or(Vec::is_empty)
    );
}

#[test]
fn plugin_picker_distinguishes_sources_with_identical_titles_and_items() {
    let (mut state, received) = live_state();
    let key = state.selected_composer_key().unwrap();
    pick_plugin_task(&mut state, &received, "first", "Tasks");
    pick_plugin_task(&mut state, &received, "second", "Tasks");
    assert_eq!(state.compose.attachments[&key].len(), 2);
    let second = state.compose.attachments[&key][1].id;
    pick_plugin_task(&mut state, &received, "first", "Renamed");
    assert_eq!(state.compose.attachments[&key].len(), 1);
    assert_eq!(state.compose.attachments[&key][0].id, second);
}

#[test]
fn plugin_picker_sends_text_and_external_resource_metadata() {
    use serde_json::json;

    let (mut state, received) = live_state();
    pick_plugin_task(&mut state, &received, "tasks", "Tasks");
    let mut rt = runtime(state);
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::SendMessage(message)] = commands.as_slice() else {
        panic!("unexpected submission {commands:?}");
    };
    assert_eq!(
        serde_json::to_value(&message.attachments).unwrap(),
        json!([{
            "type": "text", "mimeType": "text/plain", "title": "T-7 Launch", "text": "Task details",
            "externalResource": {
                "provider": "tracker", "providerLabel": "Tasks", "resourceType": "task",
                "id": "7", "identifier": "T-7", "title": "Launch", "url": "https://example.org/7"
            }
        }])
    );
}

#[test]
fn forge_search_follows_the_active_checkout_and_its_git_status() {
    let mut state = State::default();
    let source = state.selected_workspace.clone();
    let id = state.selected_agent.clone();
    assert_eq!(
        forge_cwd(&state),
        Some(state.selected_workspace().unwrap().path.as_str())
    );
    let config = &mut state.agent_by_id_mut(&id).unwrap().config;
    config.cwd = "/agent/subdir".into();
    config.project = Some(ForkProject {
        id: "project".into(),
        name: "Project".into(),
        checkout: "/project".into(),
        is_git: false,
        branch: None,
    });
    assert_eq!(forge_cwd(&state), None);
    let config = &mut state.agent_by_id_mut(&id).unwrap().config;
    config.project.as_mut().unwrap().is_git = true;
    let mut fork = config.clone();
    assert_eq!(forge_cwd(&state), Some("/agent/subdir"));
    open_fork_draft(&mut state, &source, fork.clone(), fork_history(), false);
    assert_eq!(forge_cwd(&state), Some("/agent/subdir"));
    open_fork_draft(&mut state, &source, fork.clone(), fork_history(), true);
    assert_eq!(forge_cwd(&state), Some("/project"));
    fork.project.as_mut().unwrap().is_git = false;
    open_fork_draft(&mut state, &source, fork.clone(), fork_history(), false);
    assert_eq!(forge_cwd(&state), None);
    open_fork_draft(&mut state, &source, fork, fork_history(), true);
    assert_eq!(forge_cwd(&state), None);
}

#[test]
fn remote_composer_hides_and_ignores_forge_search() {
    let (mut state, received) = live_state();
    state.forge_search = true;
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Idle));
    state.sync_composer_owner();
    drain(&received);
    assert_eq!(forge_cwd(&state), None);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("remote-composer-remote-composer-attach");
    rt.frame(0.01);
    assert!(
        rt.elements().iter().all(|element| element
            .key
            .as_deref()
            .is_none_or(|key| !key.contains("composer-attach-forge"))),
        "the remote attach menu hides issue and PR search"
    );
    // A forge search command aimed at the remote composer does nothing.
    rt.update(|state, _| {
        search::open(state, search::Source::Forge("/checkout".into()));
    });
    assert!(rt.state.compose.picker.resources.is_none());
    rt.frame(0.02);
    assert!(
        !drain(&received)
            .iter()
            .any(|command| matches!(command, BridgeCommand::SearchAttachments(_)))
    );
}

#[test]
fn plus_menu_opens_forge_search_and_discards_superseded_results() {
    let (mut state, received) = live_state();
    state.forge_search = true;
    let workspace = state
        .workspaces
        .iter_mut()
        .find(|w| w.id == state.selected_workspace)
        .unwrap();
    workspace.path = "/checkout".into();
    workspace.forge = Some("gitlab".into());
    workspace.forge_web = Some(paseo_protocol::ForgeWeb {
        host: "gitlab.acme.com".into(),
        reference_repository: None,
    });
    let cwd = format!("{}/subdir", workspace.path);
    let id = state.selected_agent.clone();
    state.agent_by_id_mut(&id).unwrap().config.cwd = cwd.clone();
    let mut rt = runtime(state);
    rt.frame(0.);
    rt.click("composer-attach");
    rt.frame(0.1);
    rt.click("composer-attach-forge");
    rt.frame(0.2);
    assert!(rt.find("composer-picker-search").is_some());
    let request = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::SearchAttachments(search::Search::Forge(r, forge, host)) => {
                assert_eq!(host.as_deref(), Some("gitlab.acme.com"));
                assert_eq!(forge.as_deref(), Some("gitlab"));
                Some(r)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(request.cwd, cwd);
    assert_eq!(request.limit, Some(20));
    assert_eq!(request.kinds, None);
    assert!(request.query.is_empty());
    rt.key(KeyEvent::from(Key::Text("fix".into())));
    rt.frame(0.3);
    rt.update(|s, _| {
        assert_eq!(s.compose.picker.query.text, "fix");
        search::finish(s, request.request_id, Err("stale".into()));
        assert!(
            s.compose
                .picker
                .resources
                .as_ref()
                .unwrap()
                .results
                .is_none()
        );
    });
}

#[test]
fn explorer_d1_workspace_file_normalization_dedup_and_wire_roundtrip() {
    use WorkspaceFileSelection::{LineRange, WholeFile};
    let mut state = State::default();
    let key = state.selected_composer_key().unwrap();
    for selection in [WholeFile, LineRange { start: 4, end: 12 }] {
        for path in [" ./src/main.rs ", "src/main.rs"] {
            attach_workspace_file(&mut state, &key, path, selection);
        }
    }
    let list = &state.compose.attachments[&key];
    assert_eq!(list.len(), 2);
    let (images, ready) = outgoing_attachments(list);
    assert!(images.is_empty());
    assert_eq!(
        serde_json::to_value(&ready).unwrap(),
        serde_json::json!([
            {"type":"text","mimeType":"text/plain","title":"main.rs","text":"Workspace file: src/main.rs"},
            {"type":"text","mimeType":"text/plain","title":"main.rs","text":"Workspace file: src/main.rs\nLines: 4-12"}
        ])
    );
    for (item, value) in list.iter().zip(ready) {
        assert_eq!(ComposerAttachment::from_wire(item.id, value, None), *item);
    }
}

#[test]
fn client_slash_commands_submit_locally_and_seed_a_clean_draft() {
    for name in ["exit", "quit", "q", "clear", "new"] {
        let (mut state, received) = live_state();
        let key = state.selected_composer_key().unwrap();
        let config = &mut state.agent_by_id_mut(&key.agent_id).unwrap().config;
        config.cwd = "/custom".into();
        config.model = Some("custom-model".into());
        config.mode_id = Some("plan".into());
        config.thinking_option_id = Some("high".into());
        let provider = config.provider.clone();
        state
            .selected_composer_mut()
            .replace_text(format!("  /{name}\n"));
        submit(&mut state, &mut Tx::default());
        let commands = drain(&received);
        assert!(
            commands.contains(&BridgeCommand::ArchiveAgents(vec![key.agent_id.clone()])),
            "{commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, BridgeCommand::SendMessage(_)))
        );
        assert!(state.composer_text(&key).is_empty());
        if matches!(name, "clear" | "new") {
            let draft_key = state.selected_composer_key().unwrap();
            assert!(draft_key.is_draft());
            let draft = &state.compose.drafts[&draft_key];
            let setup = draft.fork.as_ref().unwrap();
            assert_eq!(setup.provider, provider);
            assert_eq!(setup.cwd, "/custom");
            assert!(setup.history.is_none());
            assert_eq!(draft.model.as_deref(), Some("custom-model"));
            assert_eq!(draft.mode_id.as_deref(), Some("plan"));
            assert_eq!(draft.thinking_option_id.as_deref(), Some("high"));
        }
    }
}

#[test]
fn client_slash_commands_win_root_collisions_but_leave_inline_skills() {
    use crate::completion::{Row, accept, commands_loaded, popup};
    let (mut state, received) = live_state();
    let mut tx = Tx::default();
    state.composer.replace_text("/");
    state.composer_changed(&mut tx);
    let BridgeCommand::ListCommands(q) = received.try_recv().unwrap() else {
        panic!()
    };
    let names = ["exit", "quit", "q", "clear", "new"];
    let commands = names.map(|name| paseo_protocol::AgentSlashCommand {
        name: name.into(),
        description: "provider".into(),
        argument_hint: String::new(),
        kind: Some(paseo_protocol::SlashCommandKind::Skill),
    });
    commands_loaded(&mut state, &q.request_id, Some(commands.to_vec()));
    let rows = &popup(&state).unwrap().rows;
    assert_eq!(rows.len(), names.len());
    for name in names {
        assert!(
            rows.iter()
                .any(|row| matches!(row, Row::Command(c, _) if c.name == name && c.kind.is_none()))
        );
    }
    state.composer.replace_text("use /quit");
    state.composer_changed(&mut tx);
    accept(&mut state, 0, &mut tx);
    assert_eq!(state.composer.text, "use /quit ");
    state.composer.replace_text("/qui");
    state.composer_changed(&mut tx);
    accept(&mut state, 0, &mut tx);
    assert!(
        received
            .try_iter()
            .any(|c| matches!(c, BridgeCommand::ArchiveAgents(_)))
    );
}

#[test]
fn client_slash_commands_send_arguments_and_attachments_normally() {
    for text in ["/exit now", "/NEW", "/clear\nmore"] {
        let (mut state, received) = live_state();
        state.selected_composer_mut().replace_text(text);
        submit(&mut state, &mut Tx::default());
        assert!(matches!(
            received.try_recv(),
            Ok(BridgeCommand::SendMessage(_))
        ));
    }
    let (state, received) = live_state();
    send_with_file(&mut runtime(state), &received, "/q");
}

#[test]
fn client_slash_commands_complete_without_executing_before_more_text() {
    for (text, caret) in [("/exit later", 5), ("/ex later", 3)] {
        let (mut state, received) = live_state();
        let mut tx = Tx::default();
        state.composer.replace_text(text);
        state.composer.set_selection(caret, caret);
        state.composer_changed(&mut tx);
        let BridgeCommand::ListCommands(query) = received.try_recv().unwrap() else {
            panic!("expected command lookup");
        };
        crate::completion::commands_loaded(&mut state, &query.request_id, Some(vec![]));
        assert!(!crate::completion::popup(&state).unwrap().rows.is_empty());
        crate::completion::accept(&mut state, 0, &mut tx);
        assert_eq!(state.composer.text, "/exit later");
        assert!(state.pending_archives.is_empty());
        assert!(
            !received
                .try_iter()
                .any(|c| matches!(c, BridgeCommand::ArchiveAgents(_)))
        );
    }
}

#[test]
fn client_slash_commands_clear_running_agent_immediately() {
    let (mut state, received) = live_state();
    stream_selected(&mut state);
    let key = state.selected_composer_key().unwrap();
    state.selected_composer_mut().replace_text("/clear");
    submit(&mut state, &mut Tx::default());
    assert!(drain(&received).contains(&BridgeCommand::ArchiveAgents(vec![key.agent_id.clone()])));
    assert!(state.pending_archives.contains_key(&key.agent_id));
    assert!(state.composer_text(&key).is_empty());
    assert!(state.selected_composer_key().unwrap().is_draft());
}

#[test]
fn client_slash_commands_archive_subagent_tabs() {
    for text in ["/exit", "/clear"] {
        let (mut state, received) = live_state();
        let id = state.selected_agent.clone();
        state.agent_by_id_mut(&id).unwrap().parent_agent_id = Some("parent".into());
        state.selected_composer_mut().replace_text(text);
        submit(&mut state, &mut Tx::default());
        assert!(drain(&received).contains(&BridgeCommand::ArchiveAgents(vec![id.clone()])));
        assert!(state.pending_archives.contains_key(&id));
        assert!(
            !state
                .selected_workspace_tabs()
                .contains(&WorkspaceTabSlot::Agent(id))
        );
        if text == "/clear" {
            assert!(state.selected_composer_key().unwrap().is_draft());
        }
    }
}

#[test]
fn lightbox_toolbar_blocks_backdrop_at_fit() {
    let mut state = State::default();
    let image = state.compose.image_cache.rgba(1, 4, vec![255; 16]);
    state.compose.lightbox = Some(Lightbox::Ready(image));
    let mut rt = runtime(state);
    rt.frame(0.0);
    let [x, y, w, h] = rt.presented("lightbox-out").unwrap().0;
    for px in [x + w / 2.0, x + w + 2.0, x + w + 4.0 + w / 2.0] {
        rt.pointer_down(px, y + h / 2.0);
        rt.pointer_up(px, y + h / 2.0);
        rt.frame(0.0);
        assert_eq!(
            rt.state.compose.lightbox.as_ref().unwrap().transform(),
            crate::view::zoom_geometry::FIT
        );
    }
}

#[test]
fn lightbox_wheel_pinch_drag_and_reset() {
    use crate::view::zoom_geometry::FIT;
    let mut state = State::default();
    let image = state.compose.image_cache.rgba(16, 9, vec![255; 16 * 9 * 4]);
    state.compose.lightbox = Some(Lightbox::Ready(image));
    let mut rt = runtime(state);
    let transform = |rt: &Runtime<State>| rt.state.compose.lightbox.as_ref().unwrap().transform();
    rt.frame(0.0);
    rt.wheel_event(rune::WheelEvent::new(0.0, 100.0).at(800.0, 400.0));
    rt.frame(0.0);
    assert_eq!(transform(&rt).scale, 1.25);
    rt.pointer_down(640.0, 400.0);
    rt.pointer_move(640.0, 20.0);
    rt.pointer_up(640.0, 20.0);
    rt.frame(0.0);
    assert_eq!(transform(&rt).offset, [0.0; 2]);
    rt.magnify_event(rune::MagnifyEvent::new(0.6).at(800.0, 400.0));
    rt.frame(0.0);
    assert_eq!(transform(&rt).scale, 2.0);
    assert!((transform(&rt).offset[0] + 96.0).abs() < 0.01);
    rt.pointer_down(640.0, 400.0);
    rt.pointer_move(700.0, 430.0);
    rt.pointer_up(700.0, 430.0);
    rt.frame(0.0);
    assert!((transform(&rt).offset[0] + 36.0).abs() < 0.01);
    assert_eq!(transform(&rt).offset[1], 30.0);
    for _ in 0..2 {
        rt.pointer_down(600.0, 400.0);
        rt.pointer_up(600.0, 400.0);
        rt.frame(0.0);
    }
    assert_eq!(transform(&rt), FIT);
    rt.click("lightbox-in");
    assert_eq!(transform(&rt).scale, 1.25);
    rt.click("lightbox-out");
    assert_eq!(transform(&rt), FIT);
    rt.click("lightbox-in");
    rt.click("lightbox-fit");
    assert_eq!(transform(&rt), FIT);
    for _ in 0..2 {
        rt.wheel_event(rune::WheelEvent::new(0.0, 100.0).at(800.0, 400.0));
        rt.frame(0.0);
    }
    assert_eq!(transform(&rt).offset, [-40.0, 0.0]);
    rt.click("lightbox-close");
    assert!(rt.state.compose.lightbox.is_none());
}

#[test]
fn t6_plugin_chip_survives_recorded_send() {
    let (mut state, received) = live_state();
    pick_plugin_task(&mut state, &received, "tasks", "Tasks");
    let key = state.selected_composer_key().unwrap();
    let attachment = state.compose.attachments[&key][0].clone();
    let mut rt = runtime(state);
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::SendMessage(message)] = commands.as_slice() else {
        panic!("unexpected submission {commands:?}");
    };
    let id = message.message_id.clone();
    let send_id = message.send_id.unwrap();
    rt.update(move |state, _| {
        message_send_finished(state, send_id, true);
        let agent = state.agent_by_id_mut("agent-claude").unwrap();
        agent.timeline.push(crate::state::TimelineEntry {
            id: "recorded".into(),
            kind: TimelineKind::User,
            client_message_id: Some(id),
            ..Default::default()
        });
        forget_recorded_sends(state);
    });
    rt.frame(0.0);
    assert!(rt.state.compose.pending_sends.is_empty());
    assert_eq!(
        rt.state.compose.recorded_attachments[&message.message_id].as_slice(),
        std::slice::from_ref(&attachment)
    );
    let chip = format!("timeline-entry-recorded-attachment-{}", attachment.id);
    assert!(rt.find(&chip).is_some());
}

#[test]
fn t6_plugin_chip_survives_draft_creation() {
    let (mut state, received) = live_state();
    open_new_agent_tab(&mut state);
    drain(&received);
    pick_plugin_task(&mut state, &received, "tasks", "Tasks");
    let key = state.selected_composer_key().unwrap();
    let attachment = state.compose.attachments[&key][0].clone();
    let mut rt = runtime(state);
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::CreateAgent(request)] = commands.as_slice() else {
        panic!("unexpected submission {commands:?}");
    };
    let agent_id = request.agent_id.clone();
    let id = crate::bridge_composer::initial_message_id(&agent_id);
    rt.update(move |state, _| agent_created(state, &key.workspace_id, &key.agent_id, &agent_id));
    assert_eq!(
        rt.state
            .compose
            .recorded_attachments
            .get(&id)
            .map(Vec::as_slice),
        Some(std::slice::from_ref(&attachment))
    );
}

#[test]
fn t2_unattended_picker_warning_respects_explicit_flag_and_legacy_tier() {
    let mut mode = crate::bridge_composer::mode_choice(
        serde_json::from_value(serde_json::json!({
            "id":"custom","label":"Custom","colorTier":"dangerous","isUnattended":false
        }))
        .unwrap(),
    );
    assert!(!mode.unattended());
    mode.is_unattended = None;
    assert!(mode.unattended());
    let mut state = State::default();
    state.sidebar_open = false;
    let mut rt = Runtime::new(state, view, (212., 900.), Env::new(true, 1.));
    rt.frame(0.);
    rt.frame(1. / 60.);
    rt.click("composer-model");
    rt.paste("Bypass");
    rt.frame(0.);
    assert!(rt.find("composer-mode-bypassPermissions-warning").is_some());
}

#[test]
fn t2_plugin_chip_is_session_local() {
    let (mut state, received) = live_state();
    pick_plugin_task(&mut state, &received, "tasks", "Tasks");
    let key = state.selected_composer_key().unwrap();
    let chips = state.compose.attachments.remove(&key).unwrap();
    state.compose.record_attachments("sent".into(), chips);
    assert!(state.compose.recorded_attachments.contains_key("sent"));
    state.compose.reset_for_live();
    assert!(state.compose.recorded_attachments.is_empty());
}

#[test]
fn t2_optimistic_queue_until_sync_and_rollback() {
    let (mut state, received) = live_state();
    let agent = state.selected_agent.clone();
    state.mock_queue(agent.clone(), vec![queue_item(1)]);
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    stream_selected(&mut state);
    let (feed, events) = channel();
    state.bridge_events = Some(events);
    let mut rt = runtime(state);
    drain(&received);
    rt.update(|s, tx| {
        add_image_bytes(s, Arc::from(tiny_png()));
        s.selected_composer_mut().replace_text("next");
        submit(s, tx);
    });
    let commands = drain(&received);
    let [BridgeCommand::SendMessage(message)] = commands.as_slice() else {
        panic!("{commands:?}")
    };
    let row = &rt.state.queued_items(&agent)[1];
    assert_eq!(row.id, message.message_id);
    assert_eq!(row.attachments.as_ref().unwrap().len(), 1);
    let send_id = message.send_id.unwrap();
    rt.update(move |s, _| message_send_finished(s, send_id, false));
    assert_eq!(rt.state.queued_items(&agent), [queue_item(1)]);
    rt.update(submit);
    let commands = drain(&received);
    let [BridgeCommand::SendMessage(message)] = commands.as_slice() else {
        panic!("{commands:?}")
    };
    let mut canonical = queue_item(7);
    canonical.id = message.message_id.clone();
    let send_id = message.send_id.unwrap();
    rt.update(move |s, _| message_send_finished(s, send_id, true));
    assert_eq!(rt.state.queued_items(&agent).len(), 2);
    rt.state.queue_snapshot(
        agent.clone(),
        paseo_protocol::AgentQueueSnapshot {
            items: vec![paseo_protocol::VersionedQueuedItem {
                seq: 1,
                value: canonical.clone(),
            }],
            ..Default::default()
        },
        paseo_protocol::SyncCursor {
            epoch: "a".into(),
            after_seq: 1,
        },
    );
    assert_eq!(
        rt.state.queued_items(&agent),
        std::slice::from_ref(&canonical)
    );
    rt.state.withdraw_queued(&agent, &canonical.id, false);
    assert!(rt.state.queued_items(&agent).is_empty());
    let reply = paseo_protocol::SessionOutboundMessage::AgentQueueWithdrawResponse {
        payload: serde_json::from_value(serde_json::json!({
            "requestId":"r","agentId":agent,"messageId":canonical.id,
            "withdrawn":false,"item":null,"reason":"already_dispatching","error":null
        }))
        .unwrap(),
    };
    feed.send(crate::bridge::queue_reply_for_test(&reply).unwrap())
        .unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0., tx);
    });
    assert_eq!(rt.state.queued_items(&agent), [canonical]);
}

#[test]
fn optimistic_queue_actions_wait_for_admission() {
    let (mut state, received) = live_state();
    let agent = state.selected_agent.clone();
    state.mock_queue(agent.clone(), vec![]);
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    stream_selected(&mut state);
    let mut rt = runtime(state);
    rt.update(|s, tx| {
        add_image_bytes(s, Arc::from(tiny_png()));
        s.selected_composer_mut().replace_text("upload");
        submit(s, tx);
    });
    rt.frame(0.);
    drain(&received);
    let row = rt.state.queued_items(&agent)[0].clone();
    for action in ["cancel", "edit", "send"] {
        let key = format!("queue-{action}-{}", row.id);
        assert!(
            rt.elements().iter().any(|element| {
                element.key.as_deref() == Some(key.as_str()) && !element.focusable
            })
        );
        rt.click(&key);
    }
    rt.state.withdraw_queued(&agent, &row.id, false);
    rt.state.withdraw_queued(&agent, &row.id, true);
    rt.state.promote_queued(&agent, &row.id);
    assert!(drain(&received).is_empty());
    assert_eq!(rt.state.queued_items(&agent), std::slice::from_ref(&row));

    rt.state.queue_snapshot(
        agent.clone(),
        paseo_protocol::AgentQueueSnapshot {
            items: vec![paseo_protocol::VersionedQueuedItem {
                seq: 1,
                value: row.clone(),
            }],
            ..Default::default()
        },
        paseo_protocol::SyncCursor {
            epoch: "a".into(),
            after_seq: 1,
        },
    );
    rt.frame(0.);
    for action in ["send", "edit", "cancel"] {
        rt.click(&format!("queue-{action}-{}", row.id));
    }
    assert!(matches!(
        drain(&received).as_slice(),
        [
            BridgeCommand::PromoteQueued { .. },
            BridgeCommand::WithdrawQueued { edit: true, .. },
            BridgeCommand::WithdrawQueued { edit: false, .. },
        ]
    ));
}

#[test]
fn optimistic_queue_ack_after_return_resyncs_missing_row() {
    let (mut state, received) = live_state();
    let agent = state.selected_agent.clone();
    state.mock_queue(agent.clone(), vec![]);
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    stream_selected(&mut state);
    let mut rt = runtime(state);
    drain(&received);
    rt.update(|s, tx| {
        s.selected_composer_mut()
            .replace_text("delivered while away");
        submit(s, tx);
    });
    let send_id = match drain(&received).as_slice() {
        [BridgeCommand::SendMessage(message)] => message.send_id.unwrap(),
        other => panic!("{other:?}"),
    };
    select_agent(&mut rt.state, "ws-paseo", "agent-review");
    select_agent(&mut rt.state, "ws-paseo", &agent);
    rt.state.queue_snapshot(
        agent.clone(),
        Default::default(),
        paseo_protocol::SyncCursor {
            epoch: "a".into(),
            after_seq: 2,
        },
    );
    assert_eq!(rt.state.queued_items(&agent).len(), 1);
    drain(&received);
    message_send_finished(&mut rt.state, send_id, true);
    assert!(rt.state.queued_items(&agent).is_empty());
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::SyncQueue { agent_id, .. }] if agent_id == &agent
    ));
}

#[test]
fn optimistic_queue_switch_drops_only_committed_additions() {
    let (mut state, received) = live_state();
    let agent = state.selected_agent.clone();
    state.mock_queue(agent.clone(), vec![]);
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    stream_selected(&mut state);
    let mut rt = runtime(state);
    drain(&received);
    let mut send = |text: &'static str| {
        rt.update(move |s, tx| {
            s.selected_composer_mut().replace_text(text);
            submit(s, tx);
        });
        match drain(&received).as_slice() {
            [BridgeCommand::SendMessage(message)] => message.send_id.unwrap(),
            other => panic!("{other:?}"),
        }
    };
    let before = send("before");
    let away = send("away");
    send("pending");
    assert_eq!(rt.state.queued_items(&agent).len(), 3);
    message_send_finished(&mut rt.state, before, true);
    select_agent(&mut rt.state, "ws-paseo", "agent-review");
    assert_eq!(rt.state.queued_items(&agent).len(), 2);
    message_send_finished(&mut rt.state, away, true);
    assert_eq!(rt.state.queued_items(&agent).len(), 1);
    select_agent(&mut rt.state, "ws-paseo", &agent);
    rt.state.queue_snapshot(
        agent.clone(),
        Default::default(),
        paseo_protocol::SyncCursor {
            epoch: "a".into(),
            after_seq: 1,
        },
    );
    let rows = rt.state.queued_items(&agent);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "pending");
    let mut update = paseo_protocol::AgentQueueUpdatePayload {
        subscription_id: None,
        epoch: "a".into(),
        prev_seq: 1,
        seq: 2,
        event: Default::default(),
    };
    update
        .event
        .removals
        .push(paseo_protocol::VersionedRemoval {
            id: rows[0].id.clone(),
            seq: 2,
        });
    rt.state.queue_update(agent.clone(), update);
    assert!(rt.state.queued_items(&agent).is_empty());
}

/// A displayed remote agent with `status` and an empty timeline, for composer tests.
fn remote_view(agent_id: &str, status: AgentStatus) -> crate::state::RemoteAgentView {
    let mut session = crate::state::AgentSession {
        id: agent_id.to_owned(),
        title: agent_id.to_owned(),
        ..Default::default()
    };
    session.status = status;
    crate::state::RemoteAgentView {
        server_id: "remote".into(),
        agent_id: agent_id.to_owned(),
        workspace_id: None,
        host_label: "Build".into(),
        request_id: 1,
        loading: false,
        pending_before: None,
        error: None,
        session,
        start_cursor: None,
        has_older: false,
        loaded_older: false,
        retention: Default::default(),
        epoch: None,
        retirements: Default::default(),
        active_segment_start_seq: None,
        live: false,
        pending_permissions: Default::default(),
        supports_rewind: false,
        rewind_applies_live: false,
        pending_rewind: None,
        sending: false,
        send_request_id: 0,
        send_error: None,
        controls_provider: None,
        controls_model: None,
        controls_loaded: None,
    }
}

#[test]
fn remote_queue_shows_rows_and_sends_host_scoped_commands() {
    use paseo_protocol::{AgentQueueSnapshot, SyncCursor, VersionedQueuedItem};
    let (mut state, received) = live_state();
    state.queue_supported = true;
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Streaming));
    state.sync_composer_owner();
    let key = state.selected_composer_key().expect("remote composer key");
    assert!(key.is_remote());
    // A local queue with the same agent id stays separate from the remote composer's queue.
    state.queue_snapshot(
        "agent-review".into(),
        AgentQueueSnapshot::default(),
        SyncCursor {
            epoch: "local".into(),
            after_seq: 0,
        },
    );
    state.queue_snapshot(
        key.queue_key(),
        AgentQueueSnapshot {
            items: vec![VersionedQueuedItem {
                seq: 1,
                value: queue_item(1),
            }],
            ..Default::default()
        },
        SyncCursor {
            epoch: "remote".into(),
            after_seq: 1,
        },
    );
    assert_eq!(state.queued_items_for(&key).len(), 1);
    assert!(state.queued_items("agent-review").is_empty());
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("composer-queue").is_some());
    assert!(rt.find("queue-row-q1").is_some());
    drain(&received);
    rt.click("queue-send-q1");
    rt.click("queue-edit-q1");
    rt.click("queue-cancel-q1");
    let commands = drain(&received);
    assert!(
        matches!(
            commands.as_slice(),
            [
                BridgeCommand::PromoteQueued {
                    server_id: Some(server_id),
                    agent_id,
                    message_id,
                    ..
                },
                BridgeCommand::WithdrawQueued {
                    server_id: Some(edit_server_id),
                    agent_id: edit_agent_id,
                    message_id: edit_message_id,
                    edit: true,
                },
                BridgeCommand::WithdrawQueued {
                    server_id: Some(cancel_server_id),
                    agent_id: cancel_agent_id,
                    message_id: cancel_message_id,
                    edit: false,
                },
            ] if server_id == "remote"
                && agent_id == "agent-review"
                && message_id == "q1"
                && edit_server_id == "remote"
                && edit_agent_id == "agent-review"
                && edit_message_id == "q1"
                && cancel_server_id == "remote"
                && cancel_agent_id == "agent-review"
                && cancel_message_id == "q1"
        ),
        "{commands:?}"
    );
}

#[test]
fn remote_queue_gap_resyncs_on_the_remote_host() {
    use paseo_protocol::{AgentQueueSnapshot, AgentQueueUpdatePayload, SyncCursor};
    let (mut state, received) = live_state();
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Streaming));
    state.sync_composer_owner();
    let key = state.selected_composer_key().expect("remote composer key");
    state.queue_snapshot(
        key.queue_key(),
        AgentQueueSnapshot::default(),
        SyncCursor {
            epoch: "current".into(),
            after_seq: 4,
        },
    );
    drain(&received);
    state.queue_update_host(
        Some("remote".into()),
        "agent-review".into(),
        AgentQueueUpdatePayload {
            subscription_id: None,
            epoch: "other".into(),
            prev_seq: 8,
            seq: 9,
            event: Default::default(),
        },
    );
    assert!(matches!(
        drain(&received).as_slice(),
        [BridgeCommand::SyncQueue {
            server_id: Some(server_id),
            agent_id,
        }] if server_id == "remote" && agent_id == "agent-review"
    ));
}

#[test]
fn remote_send_queues_during_a_running_turn_and_failure_restores_the_draft() {
    let (mut state, received) = live_state();
    state.queue_supported = true;
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    state.remote_host_features.insert(
        "remote".into(),
        ["agentMessageQueue".to_owned()].into_iter().collect(),
    );
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Streaming));
    state.sync_composer_owner();
    let key = state.selected_composer_key().expect("remote composer key");
    state.set_composer_text(&key, "queued for remote".into());
    let mut rt = runtime(state);
    rt.frame(0.0);
    drain(&received);
    rt.update(submit);
    let commands = drain(&received);
    let [
        BridgeCommand::SendRemoteMessage {
            server_id,
            agent_id,
            request_id,
            message_id,
            behavior: crate::composer::SendBehavior::Queue,
            ..
        },
    ] = commands.as_slice()
    else {
        panic!("expected one queued remote send, got {commands:?}");
    };
    assert_eq!(server_id, "remote");
    assert_eq!(agent_id, "agent-review");
    // The optimistic row shows the queued message while the composer clears.
    let rows = rt.state.queued_items_for(&key);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, *message_id);
    assert_eq!(rows[0].text, "queued for remote");
    assert!(rt.state.composer_text(&key).is_empty());
    rt.frame(1.0 / 60.0);
    assert!(rt.find(&format!("queue-row-{message_id}")).is_some());

    let request_id = *request_id;
    let message_id = message_id.clone();
    rt.update(move |state, _| {
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-review".into(),
            request_id,
            Err("offline".into()),
        );
    });
    assert!(rt.state.queued_items_for(&key).is_empty());
    assert_eq!(rt.state.composer_text(&key), "queued for remote");
    assert!(rt.state.remote_agent.as_ref().unwrap().send_error.is_some());

    // A retry accepted by the host leaves the queued row for the host's snapshot.
    rt.update(submit);
    let commands = drain(&received);
    let [
        BridgeCommand::SendRemoteMessage {
            request_id,
            message_id: retried_id,
            ..
        },
    ] = commands.as_slice()
    else {
        panic!("expected a retried queued send, got {commands:?}");
    };
    assert_eq!(*retried_id, message_id);
    let request_id = *request_id;
    rt.update(|state, _| {
        state.apply_remote_message_sent("remote".into(), "agent-review".into(), request_id, Ok(()));
    });
    assert_eq!(rt.state.queued_items_for(&key).len(), 1);
    assert!(!rt.state.remote_agent.as_ref().unwrap().sending);
    assert!(rt.state.remote_agent.as_ref().unwrap().send_error.is_none());
}

#[test]
fn remote_send_queue_becomes_interrupt_when_a_permission_is_pending() {
    for (pending, expected) in [
        (true, SendBehavior::Interrupt),
        (false, SendBehavior::Queue),
    ] {
        let (mut state, received) = live_state();
        state.queue_supported = true;
        state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
        state.remote_host_features.insert(
            "remote".into(),
            ["agentMessageQueue".to_owned()].into_iter().collect(),
        );
        let permission = crate::state::sample_permission(&state);
        state.remote_agent = Some(remote_view("agent-review", AgentStatus::Streaming));
        if pending {
            state
                .remote_agent
                .as_mut()
                .unwrap()
                .pending_permissions
                .push(permission);
        }
        state.sync_composer_owner();
        let key = state.selected_composer_key().expect("remote composer key");
        state.set_composer_text(&key, "hello".into());
        state.send_remote_message();
        let commands = drain(&received);
        let behaviors: Vec<_> = commands
            .iter()
            .filter_map(|command| match command {
                BridgeCommand::SendRemoteMessage { behavior, .. } => Some(*behavior),
                _ => None,
            })
            .collect();
        assert_eq!(behaviors, [expected], "pending={pending} {commands:?}");
    }
}

#[test]
fn remote_send_failure_keeps_the_new_draft_with_the_queued_text() {
    let (mut state, received) = live_state();
    state.queue_supported = true;
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    state.remote_host_features.insert(
        "remote".into(),
        ["agentMessageQueue".to_owned()].into_iter().collect(),
    );
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Streaming));
    state.sync_composer_owner();
    let key = state.selected_composer_key().expect("remote composer key");
    state.set_composer_text(&key, "queued for remote".into());
    state.send_remote_message();
    let commands = drain(&received);
    let request_id = commands
        .iter()
        .find_map(|command| match command {
            BridgeCommand::SendRemoteMessage {
                request_id,
                behavior: SendBehavior::Queue,
                ..
            } => Some(*request_id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected one queued remote send, got {commands:?}"));
    assert!(state.composer_text(&key).is_empty());
    state.set_composer_text(&key, "new draft".into());
    state.apply_remote_message_sent(
        "remote".into(),
        "agent-review".into(),
        request_id,
        Err("offline".into()),
    );
    assert_eq!(state.composer_text(&key), "queued for remote\n\nnew draft");
}

#[test]
fn remote_send_keeps_a_draft_edit_that_only_adds_whitespace() {
    let (mut state, received) = live_state();
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Idle));
    state.sync_composer_owner();
    let key = state.selected_composer_key().expect("remote composer key");
    state.set_composer_text(&key, "hello".into());
    state.send_remote_message();
    let commands = drain(&received);
    let request_id = commands
        .iter()
        .find_map(|command| match command {
            BridgeCommand::SendRemoteMessage { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected one remote send, got {commands:?}"));
    state.set_composer_text(&key, "hello\n".into());
    state.apply_remote_message_sent("remote".into(), "agent-review".into(), request_id, Ok(()));
    assert_eq!(state.composer_text(&key), "hello\n");
}

#[test]
fn remote_send_success_drops_sent_attachment_thumbnails() {
    for queued in [false, true] {
        let (mut state, received) = live_state();
        if queued {
            state.queue_supported = true;
            state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
            state.remote_host_features.insert(
                "remote".into(),
                ["agentMessageQueue".to_owned()].into_iter().collect(),
            );
        }
        let status = if queued {
            AgentStatus::Streaming
        } else {
            AgentStatus::Idle
        };
        state.remote_agent = Some(remote_view("agent-review", status));
        state.sync_composer_owner();
        let key = state.selected_composer_key().expect("remote composer key");
        add_image_bytes(&mut state, std::sync::Arc::from(tiny_png()));
        let id = state.compose.attachments[&key][0].id;
        assert!(state.compose.thumbnails.contains_key(&id));
        state.set_composer_text(&key, "look".into());
        state.send_remote_message();
        let commands = drain(&received);
        let request_id = commands
            .iter()
            .find_map(|command| match command {
                BridgeCommand::SendRemoteMessage { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected one remote send, got {commands:?}"));
        state.apply_remote_message_sent("remote".into(), "agent-review".into(), request_id, Ok(()));
        assert!(
            !state.compose.attachments.contains_key(&key),
            "queued={queued}"
        );
        assert!(
            !state.compose.thumbnails.contains_key(&id),
            "queued={queued}"
        );
    }
}

#[test]
fn remote_stop_interrupts_the_remote_agent_not_the_selected_local_agent() {
    use crate::bridge::BridgeEvent;
    let (mut state, received) = live_state();
    let (feed, events) = channel();
    state.bridge_events = Some(events);
    // The local agent selected behind the remote view is also running.
    stream_selected(&mut state);
    state.remote_agent = Some(remote_view("agent-review", AgentStatus::Streaming));
    state.sync_composer_owner();
    drain(&received);
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("remote-composer-remote-interrupt").is_some());

    // Escape in the remote composer stops its agent on its host.
    rt.update(|_, tx| tx.focus("remote-composer-remote", false));
    rt.frame(0.01);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.02);
    let commands = drain(&received);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            BridgeCommand::InterruptRemoteAgent { server_id, agent_id }
                if server_id == "remote" && agent_id == "agent-review"
        )),
        "{commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, BridgeCommand::InterruptAgent { .. }))
    );

    feed.send(BridgeEvent::RemoteInterruptFinished {
        server_id: "remote".into(),
        agent_id: "agent-review".into(),
        result: Ok(()),
    })
    .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.02);
    // The stop disc stops the same remote agent, never the local one.
    rt.click("remote-composer-remote-interrupt");
    let commands = drain(&received);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            BridgeCommand::InterruptRemoteAgent { server_id, agent_id }
                if server_id == "remote" && agent_id == "agent-review"
        )),
        "{commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, BridgeCommand::InterruptAgent { .. }))
    );
}

#[test]
fn remote_controls_query_carries_snapshot_values_and_keeps_them() {
    let (mut state, received) = live_state();
    let mut view = remote_view("agent-review", AgentStatus::Idle);
    view.session.config = mock_agent_config("high", true, false);
    view.session.config.cwd = "/remote/repo".into();
    state.remote_agent = Some(view);
    state.compose.catalog_key = Some(selected_catalog(&state));
    state.compose.catalogs = vec![ProviderCatalog::mock_claude()];
    state.sync_composer_owner();
    let (query, options) = drain(&received)
        .into_iter()
        .find_map(|command| match command {
            BridgeCommand::FetchRemoteAgentControls { query, options, .. } => {
                Some((query, options))
            }
            _ => None,
        })
        .expect("remote controls query");
    assert_eq!(query.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(query.mode_id.as_deref(), Some("auto"));
    assert_eq!(query.thinking_option_id.as_deref(), Some("high"));
    assert_eq!(options.get("fast_mode"), Some(&serde_json::json!(true)));
    assert_eq!(options.get("ultracode"), Some(&serde_json::json!(false)));

    // A response carrying provider defaults must not replace the snapshot's actual values.
    remote_controls_loaded(
        &mut state,
        "remote",
        "agent-review",
        "claude",
        Some("claude-opus-5-5".into()),
        mock_controls(Some("claude-opus-5-5")),
    );
    let view = controls_view(&state).expect("remote controls");
    let fast = view
        .toggles
        .iter()
        .find(|toggle| toggle.key == "fast_mode")
        .expect("fast_mode toggle");
    assert!(fast.value, "the snapshot's Fast value is kept");
}

#[test]
fn remote_recall_uses_the_remote_timeline_not_the_selected_local_agent() {
    let (mut state, _received) = live_state();
    let local_agent = state.selected_agent.clone();
    state
        .agent_by_id_mut(&local_agent)
        .unwrap()
        .timeline
        .push(crate::state::TimelineEntry {
            kind: TimelineKind::User,
            body: "local secret".into(),
            ..Default::default()
        });
    let mut view = remote_view("agent-review", AgentStatus::Idle);
    view.session.timeline.push(crate::state::TimelineEntry {
        kind: TimelineKind::User,
        body: "remote prompt".into(),
        ..Default::default()
    });
    state.remote_agent = Some(view);
    state.sync_composer_owner();
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|_, tx| tx.focus("remote-composer-remote", false));
    rt.frame(0.01);
    rt.key(KeyEvent::from(Key::Up));
    rt.frame(0.02);
    assert_eq!(rt.state.composer.text, "remote prompt");

    // An empty remote timeline recalls nothing rather than falling back to the local agent.
    rt.update(|state, _| {
        state.remote_agent = Some(remote_view("agent-review", AgentStatus::Idle));
        state.composer.clear();
    });
    rt.key(KeyEvent::from(Key::Up));
    rt.frame(0.03);
    assert!(rt.state.composer.text.is_empty());
}
