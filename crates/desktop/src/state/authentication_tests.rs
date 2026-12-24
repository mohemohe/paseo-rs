use super::*;
use serde_json::json;
use std::sync::mpsc;

fn source(status: serde_json::Value) -> AuthSource {
    serde_json::from_value(json!({
        "id": "acme", "label": "Acme", "supportsRevoke": true, "status": status,
        "methods": [{"id": "browser", "label": "Browser"}, {"id": "key", "label": "API key"}],
    }))
    .unwrap()
}

fn attempt(id: &str, state: &str, prompt: Option<&str>) -> Box<AuthAttempt> {
    let mut attempt = json!({
        "id": id, "sourceId": "acme", "methodId": "key", "state": state,
        "deadline": "2026-05-03T10:20:00Z",
    });
    if let Some(id) = prompt {
        attempt["prompt"] = json!({"id": id, "label": "API key", "secret": true});
    }
    Box::new(serde_json::from_value(attempt).unwrap())
}

/// Settings show a provider that signs in with `acme`.
fn shown() -> (State, mpsc::Receiver<BridgeCommand>) {
    let (tx, rx) = mpsc::channel();
    let mut state = State::default();
    crate::scenes::provider_detail_scene(&mut state);
    let info = state.server_info.as_mut().unwrap();
    info.features.insert("pluginAuthentication".into());
    let providers = state.host_providers.as_mut().unwrap().as_mut().unwrap();
    providers[0].authentication = Some(AuthenticationLink {
        source_id: "acme".into(),
        credential_type: None,
    });
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    (state, rx)
}

fn sent(rx: &mpsc::Receiver<BridgeCommand>) -> Vec<AuthCommand> {
    rx.try_iter()
        .filter_map(|command| match command {
            BridgeCommand::Authentication(command) => Some(command),
            _ => None,
        })
        .collect()
}

fn apply(state: &mut State, event: AuthEvent) {
    state.apply_authentication(state.account_views, "demo".into(), event);
}

fn account(state: &State) -> &Account {
    state.account.as_ref().unwrap()
}

fn signed_out(state: &mut State) {
    apply(state, AuthEvent::Online(true));
    let missing = json!({"status": "sign_in_required", "reason": "missing"});
    apply(state, AuthEvent::Sources(Some(vec![source(missing)])));
}

fn open(view: u64, attempt: Option<&str>) -> AuthCommand {
    AuthCommand::Open {
        view,
        server_id: "demo".into(),
        attempt: attempt.map(str::to_owned),
    }
}

fn start(state: &mut State) {
    signed_out(state);
    state.account.as_mut().unwrap().method_id = Some("key".into());
    state.start_sign_in();
}

fn started(state: &mut State, attempt: Box<AuthAttempt>) {
    apply(state, AuthEvent::Reply(AuthReply::Started(Ok(attempt))));
}

#[test]
fn a_sign_in_asks_and_ends() {
    let (mut state, rx) = shown();
    state.tick_authentication();
    state.tick_authentication();
    assert!(sent(&rx) == [open(1, None)]);
    signed_out(&mut state);
    // More than one method waits for a choice.
    state.start_sign_in();
    assert!(sent(&rx).is_empty());
    start(&mut state);
    state.start_sign_in();
    let ask = AuthAsk::Start {
        source_id: "acme".into(),
        method_id: "key".into(),
    };
    assert!(sent(&rx) == [AuthCommand::Ask(ask)]);

    started(&mut state, attempt("a", "waiting", Some("p")));
    assert!(sent(&rx) == [AuthCommand::Ask(AuthAsk::Observe("a".into()))]);
    assert!(account(&state).answer.is_secure());
    state.account.as_mut().unwrap().answer = TextEdit::new("secret");
    state.submit_auth_answer();
    state.submit_auth_answer();
    let ask = AuthAsk::Input {
        attempt_id: "a".into(),
        prompt_id: "p".into(),
        value: "secret".into(),
    };
    assert!(sent(&rx) == [AuthCommand::Ask(ask)]);
    let key = State::attempt_key("demo", "acme");
    let receipt = json!({"id": "a", "submittedPrompt": "p"});
    assert_eq!(state.prefs.get(&key), Some(&receipt));

    // The same prompt is never answered twice.
    apply(
        &mut state,
        AuthEvent::Reply(AuthReply::Answered("p".into(), Err(AuthFailure::Unknown))),
    );
    assert!(matches!(account(&state).notice, Some(AuthNotice::Error(_))));
    state.account.as_mut().unwrap().answer = TextEdit::new("again");
    state.submit_auth_answer();
    assert!(sent(&rx).is_empty());

    apply(
        &mut state,
        AuthEvent::Attempt(attempt("a", "succeeded", None)),
    );
    assert_eq!(state.prefs.get(&key), None);
    assert!(!active_attempt(account(&state).attempt.as_ref()));
}

#[test]
fn a_closed_section_comes_back_to_its_sign_in() {
    let (mut state, rx) = shown();
    state.tick_authentication();
    start(&mut state);
    state.provider_settings.select(None);
    state.tick_authentication();
    assert!(state.account.is_none());
    assert!(sent(&rx).last() == Some(&AuthCommand::Close));
    // The host answers after the section closed.
    started(&mut state, attempt("late", "starting", None));

    state.provider_settings.select(Some("studio".into()));
    state.tick_authentication();
    assert!(sent(&rx) == [open(2, Some("late"))]);
    signed_out(&mut state);
    assert!(account(&state).recovering);
    state.start_sign_in();
    assert!(sent(&rx).is_empty());
    // What the closed section still hears is not for this one.
    state.apply_authentication(
        1,
        "demo".into(),
        AuthEvent::Attempt(attempt("late", "failed", None)),
    );
    assert!(account(&state).attempt.is_none());
    apply(
        &mut state,
        AuthEvent::Attempt(attempt("late", "waiting", Some("p"))),
    );
    assert!(!account(&state).recovering);
    assert_eq!(account(&state).method_id.as_deref(), Some("key"));

    state.cancel_sign_in();
    assert!(sent(&rx) == [AuthCommand::Ask(AuthAsk::Cancel("late".into()))]);
    let cancelled = (
        AuthCancelOutcome::Cancelled,
        attempt("late", "cancelled", None),
    );
    apply(
        &mut state,
        AuthEvent::Reply(AuthReply::Cancelled(Ok(cancelled))),
    );
    let key = State::attempt_key("demo", "acme");
    assert_eq!(state.prefs.get(&key), None);
}

#[test]
fn disconnecting_is_confirmed_and_explains_what_failed() {
    let (mut state, rx) = shown();
    state.tick_authentication();
    apply(&mut state, AuthEvent::Online(true));
    let environment = json!({"status": "connected", "via": "env_override", "envKey": "ACME_KEY"});
    apply(
        &mut state,
        AuthEvent::Sources(Some(vec![source(environment)])),
    );
    sent(&rx);
    state.account.as_mut().unwrap().confirm = Some(AuthPending::Revoke);
    state.end_account();
    assert!(sent(&rx).is_empty());

    let connected = json!({"status": "connected", "accountLabel": "Ada"});
    apply(
        &mut state,
        AuthEvent::Sources(Some(vec![source(connected)])),
    );
    state.end_account();
    assert!(sent(&rx).is_empty());
    state.account.as_mut().unwrap().confirm = Some(AuthPending::Revoke);
    state.end_account();
    assert!(sent(&rx) == [AuthCommand::Ask(AuthAsk::Revoke("acme".into()))]);
    let failed = AuthReply::Revoked(Err(AuthFailure::LoginLeft));
    apply(&mut state, AuthEvent::Reply(failed));
    let Some(AuthNotice::Error(message)) = account(&state).notice else {
        panic!("expected an error");
    };
    assert!(message.starts_with("アクセスは取り消されました"));
    assert!(account(&state).idle());
}
