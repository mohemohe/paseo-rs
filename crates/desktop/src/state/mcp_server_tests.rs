use super::*;
use serde_json::json;
use std::sync::mpsc;

const REMOTE: &str = "c72436db-3060-4b9b-94fe-f8f9c3e33388";

fn connected() -> (State, mpsc::Receiver<BridgeCommand>) {
    let (tx, rx) = mpsc::channel();
    let mut state = State {
        page: Page::Settings,
        settings_section: SettingsSection::McpServer,
        bridge_commands: Some(tx),
        server_info: Some(ServerInfoView {
            server_id: "local".into(),
            features: ["mcpServer".into()].into(),
            ..Default::default()
        }),
        connected_hosts: sample_connected_hosts(),
        ..State::default()
    };
    state.connection = ConnectionStatus::Connected {
        endpoint: "local".into(),
    };
    (state, rx)
}

fn found() -> McpServerPart {
    McpServerPart::Found {
        signs_in: true,
        manages: true,
    }
}

fn status(enabled: bool) -> McpServerStatus {
    serde_json::from_value(json!({
        "enabled": enabled, "tunnel": null, "publicUrl": null, "mcpUrls": [],
        "auth": {"bearerTokens": true, "oauth": true, "defaultPermissions": []}
    }))
    .unwrap()
}

fn waiting(ids: &[&str]) -> McpServerPart {
    let approval = |id: &&str| {
        json!({"id": id, "clientName": id, "redirectHost": "app.example.com",
            "verificationCode": "AAAA-BBBB", "createdAt": "2026-05-03T10:20:00Z",
            "expiresAt": "2026-05-03T10:23:00Z"})
    };
    let approvals: Vec<_> = ids.iter().map(approval).collect();
    let access = json!({"credentials": [], "approvals": approvals});
    McpServerPart::Access(Ok(serde_json::from_value(access).unwrap()))
}

/// The request the page sent last.
fn asked(rx: &mpsc::Receiver<BridgeCommand>) -> (String, String, McpServerAsk) {
    let asked = rx.try_iter().filter_map(|command| match command {
        BridgeCommand::McpServer {
            server_id,
            request_id,
            ask,
        } => Some((server_id, request_id, ask)),
        _ => None,
    });
    asked.last().expect("a request")
}

fn prompt(state: &State) -> Option<(&str, &str)> {
    state
        .mcp_prompt()
        .map(|(host, item)| (host, item.id.as_str()))
}

#[test]
fn every_online_host_is_watched_once() {
    let (mut state, rx) = connected();
    state.tick_mcp();
    let watch = |hosts: &[&str]| {
        BridgeCommand::WatchMcpServers(hosts.iter().map(|host| (*host).to_owned()).collect())
    };
    assert!(rx.try_iter().collect::<Vec<_>>() == [watch(&[REMOTE])]);
    state.tick_mcp();
    assert!(rx.try_iter().next().is_none());
    // A host that lost its connection has nothing to show or to ask.
    state.apply_mcp_part(REMOTE.into(), found());
    state.apply_mcp_part(REMOTE.into(), waiting(&["a"]));
    assert_eq!(prompt(&state), Some((REMOTE, "a")));
    state.connected_hosts[0].status = HostStatus::Offline;
    state.tick_mcp();
    assert!(rx.try_iter().collect::<Vec<_>>() == [watch(&[])]);
    assert_eq!(prompt(&state), None);
    state.apply_mcp_part(REMOTE.into(), found());
    assert!(state.mcp.hosts.is_empty());
    // Without `access.manage` only its settings page needs it.
    state.connected_hosts[0].status = HostStatus::Online;
    state.connected_hosts[0].permissions = Some(vec![DaemonPermission::DaemonRead]);
    state.tick_mcp();
    assert!(rx.try_iter().next().is_none());
    state.managed_host = Some(REMOTE.into());
    state.tick_mcp();
    assert!(rx.try_iter().collect::<Vec<_>>() == [watch(&[REMOTE])]);
}

#[test]
fn a_closed_prompt_waits_in_settings() {
    let (mut state, rx) = connected();
    state.apply_mcp_part("local".into(), found());
    state.apply_mcp_part("local".into(), waiting(&["a", "b"]));
    assert_eq!(prompt(&state), Some(("local", "a")));
    state.dismiss_mcp_prompt();
    assert_eq!(prompt(&state), Some(("local", "b")));
    state.dismiss_mcp_prompt();
    assert_eq!(prompt(&state), None);
    // Another connection to the host does not ask again.
    state.mcp_disconnected();
    state.apply_mcp_part("local".into(), found());
    state.apply_mcp_part("local".into(), waiting(&["a", "b"]));
    assert_eq!(prompt(&state), None);
    state.review_mcp_sign_in("b".into());
    assert_eq!(prompt(&state), Some(("local", "b")));
    state.edit_mcp_decision(McpServerPreset::Full);
    state.dismiss_mcp_prompt();
    state.review_mcp_sign_in("b".into());
    assert!(state.mcp_decision("b").is_none());

    state.edit_mcp_decision(McpServerPreset::Full);
    state.decide_mcp_sign_in(true);
    let (host, request, ask) = asked(&rx);
    assert_eq!(host, "local");
    assert_eq!(
        ask,
        McpServerAsk::Approve("b".into(), McpServerPreset::Full)
    );
    state.decide_mcp_sign_in(false);
    assert!(rx.try_iter().next().is_none(), "one answer at a time");
    state.apply_mcp_answer("local", &request, Err("gone".into()));
    let decision = state.mcp_decision("b").unwrap();
    assert_eq!(decision.error.as_deref(), Some("gone"));
    assert_eq!(decision.preset, McpServerPreset::Full);
    state.decide_mcp_sign_in(false);
    let (_, request, ask) = asked(&rx);
    assert_eq!(ask, McpServerAsk::Deny("b".into()));
    state.apply_mcp_answer("local", &request, Ok(McpServerAnswer::Done));
    assert_eq!(prompt(&state), None);
}

#[test]
fn a_change_shows_its_answer_or_why_it_failed() {
    let (mut state, rx) = connected();
    state.apply_mcp_part("local".into(), found());
    state.apply_mcp_part("local".into(), McpServerPart::Status(Ok(status(false))));
    let enable = McpServerConfigPatch {
        enabled: Some(true),
        ..Default::default()
    };
    state.configure_mcp(enable.clone());
    assert_eq!(state.remote_settings.mcp.changing(), Some(&enable));
    let (_, request, _) = asked(&rx);
    state.apply_mcp_answer("local", &request, Err("disk full".into()));
    let refused = |state: &State| {
        let page = &state.remote_settings.mcp;
        page.refused_change(|patch| patch.enabled.is_some())
            .map(str::to_owned)
    };
    assert_eq!(refused(&state).as_deref(), Some("disk full"));
    state.configure_mcp(enable);
    assert_eq!(refused(&state), None);
    let (_, request, _) = asked(&rx);
    let answer = McpServerAnswer::Status(Box::new(status(true)));
    state.apply_mcp_answer("local", &request, Ok(answer));
    assert_eq!(state.mcp_host().unwrap().status, Some(Ok(status(true))));
    assert!(!state.remote_settings.mcp.pending());
}

#[test]
fn opening_the_page_reads_the_tunnel_providers_again() {
    let (mut state, rx) = connected();
    state.apply_mcp_part("local".into(), found());
    state.tick_mcp();
    let (_, request, ask) = asked(&rx);
    assert_eq!(ask, McpServerAsk::Providers);
    let none = Ok(McpServerAnswer::Providers(Vec::new()));
    state.apply_mcp_answer("local", &request, none);
    state.tick_mcp();
    assert!(rx.try_iter().next().is_none());
    select_settings_section(&mut state, SettingsSection::McpServer);
    state.tick_mcp();
    assert_eq!(asked(&rx).2, McpServerAsk::Providers);
}

#[test]
fn a_new_token_shows_only_in_the_sheet_that_asked_for_it() {
    let (mut state, rx) = connected();
    state.open_mcp_sheet(McpSheet::Connect(Some(ConnectApp::Codex)));
    state.create_mcp_secret();
    let (_, request, ask) = asked(&rx);
    assert_eq!(
        ask,
        McpServerAsk::CreateToken("Codex".into(), McpServerPreset::Read)
    );
    let answer = || Ok(McpServerAnswer::Secret("pmcp_a_b".into()));
    state.apply_mcp_answer("local", &request, answer());
    assert_eq!(
        state.remote_settings.mcp.secret.as_deref(),
        Some("pmcp_a_b")
    );

    state.open_mcp_sheet(McpSheet::Code);
    assert_eq!(state.remote_settings.mcp.secret, None);
    state.create_mcp_secret();
    let (_, request, _) = asked(&rx);
    state.open_mcp_sheet(McpSheet::Token);
    state.apply_mcp_answer("local", &request, answer());
    assert_eq!(state.remote_settings.mcp.secret, None);
}
