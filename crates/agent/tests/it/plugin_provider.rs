//! The plugin provider adapter against a scripted connection.

use std::collections::BTreeMap;
use std::path::PathBuf;

use paseo_agent::providers::{
    PluginAgentSession, PluginConnection, PluginInput, ProviderKind, ProviderLaunchSpec,
};
use paseo_agent::{ClaudeProcessState, ClaudePromptInput};
use paseo_protocol::{AgentStreamEvent, AgentTimelineItem};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Answers a session's inputs the way a provider does, and records them.
struct Provider {
    inputs: mpsc::UnboundedReceiver<PluginInput>,
    events: mpsc::UnboundedSender<Value>,
}

impl Provider {
    async fn next(&mut self) -> Value {
        let input = self.inputs.recv().await.expect("an input");
        input.accepted.send(Ok(())).unwrap();
        input.value
    }

    fn emit(&self, session: &Value, mut event: Value) {
        event["sessionId"] = session.clone();
        self.events.send(event).unwrap();
    }
}

fn spec() -> ProviderLaunchSpec {
    ProviderLaunchSpec {
        provider_id: "example".to_owned(),
        kind: ProviderKind::Plugin,
        executable: PathBuf::new(),
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: PathBuf::from("/tmp"),
        model: None,
        mode_id: None,
        thinking_option_id: None,
        system_prompt: None,
        provider_options: BTreeMap::new(),
        mcp_servers: BTreeMap::new(),
        resume_session_id: None,
        native_handle: None,
        disallowed_tools: Vec::new(),
    }
}

async fn open() -> (PluginAgentSession, Provider, Value) {
    let (inputs_tx, inputs) = mpsc::unbounded_channel();
    let (events, events_rx) = mpsc::unbounded_channel();
    let mut provider = Provider { inputs, events };
    let connection = PluginConnection {
        inputs: inputs_tx,
        events: events_rx,
    };
    let start = tokio::spawn(PluginAgentSession::start(spec(), connection));
    let opening = provider.next().await;
    assert_eq!(opening["type"], "session.open");
    // Values nobody set are left out, as the protocol rejects null.
    assert!(opening["config"].get("model").is_none(), "{opening}");
    assert!(opening.get("persistence").is_none(), "{opening}");
    let session = opening["sessionId"].clone();
    provider.emit(
        &session,
        json!({"type": "session.opened", "requestId": opening["requestId"], "cwd": "/tmp",
            "capabilities": ["prompt.message", "prompt.command", "prompt.steer"],
            "restoration": "core", "persistence": {"version": 2, "data": "abc"}}),
    );
    provider.emit(
        &session,
        json!({"type": "session.commands", "commands": [{"name": "compact", "description": "Compact"}]}),
    );
    provider.emit(
        &session,
        json!({"type": "session.ready", "requestId": opening["requestId"]}),
    );
    (start.await.unwrap().unwrap(), provider, session)
}

/// Sends `text`, which the provider answers with `result`.
async fn prompt(
    agent: &mut PluginAgentSession,
    provider: &mut Provider,
    session: &Value,
    text: &str,
    result: Value,
) -> (String, Value) {
    let answer = async {
        let input = provider.next().await;
        provider.emit(
            session,
            json!({"type": "session.prompt_result", "result": result,
                "clientMessageId": input["prompt"]["clientMessageId"]}),
        );
        input
    };
    let (turn, input) = tokio::join!(agent.send_prompt(ClaudePromptInput::from(text)), answer);
    (turn.unwrap(), input)
}

#[tokio::test]
async fn turns_stream_only_new_text_and_accept_steers_and_interrupts() {
    let (mut agent, mut provider, session) = open().await;
    assert_eq!(
        agent.session_id().as_deref(),
        Some(r#"plugin:{"version":2,"data":"abc"}"#)
    );
    let turn = json!({"type": "turn", "turnId": "t1"});
    let (turn_id, input) = prompt(&mut agent, &mut provider, &session, "/unknown x", turn).await;
    assert_eq!(turn_id, "t1");
    assert_eq!(input["prompt"]["input"]["type"], "message");
    assert!(matches!(
        agent.process_state(),
        ClaudeProcessState::InTurn { .. }
    ));

    let item = |item: Value| json!({"type": "timeline.item", "item": item});
    let turn = |state: &str| json!({"type": "session.turn", "turnId": "t1", "state": state});
    let sent = &input["prompt"]["clientMessageId"];
    for event in [
        turn("started"),
        item(json!({"type": "user_message", "id": sent, "text": "x", "clientMessageId": sent})),
        item(json!({"type": "assistant_message", "id": "a", "text": "Hel"})),
        item(json!({"type": "assistant_message", "id": "a", "text": "Hello"})),
    ] {
        provider.emit(&session, event);
    }
    assert!(matches!(
        agent.next_event().await,
        Some(AgentStreamEvent::TurnStarted { .. })
    ));
    for expected in ["Hel", "lo"] {
        let Some(AgentStreamEvent::Timeline { item, turn_id, .. }) = agent.next_event().await
        else {
            panic!("expected a timeline item");
        };
        assert_eq!(turn_id.as_deref(), Some("t1"));
        assert!(
            matches!(&*item, AgentTimelineItem::AssistantMessage { text, .. } if text == expected),
            "{item:?}"
        );
    }

    let steered = async {
        let input = provider.next().await;
        provider.emit(
            &session,
            json!({"type": "session.prompt_result", "result": {"type": "steer", "turnId": "t1"},
                "clientMessageId": input["prompt"]["clientMessageId"]}),
        );
        input
    };
    let (result, input) = tokio::join!(agent.steer("more".into()), steered);
    result.unwrap();
    assert_eq!(input["prompt"]["delivery"], "steer");

    let interrupted = async {
        let input = provider.next().await;
        provider.emit(&session, turn("canceled"));
        provider
            .events
            .send(json!({"type": "request.completed", "requestId": input["requestId"]}))
            .unwrap();
        input
    };
    let (result, input) = tokio::join!(agent.interrupt(), interrupted);
    result.unwrap();
    assert_eq!(input["type"], "session.interrupt");
    assert!(matches!(
        agent.next_event().await,
        Some(AgentStreamEvent::TurnCanceled { .. })
    ));
    assert!(matches!(
        agent.process_state(),
        ClaudeProcessState::Ready { .. }
    ));
    assert!(agent.set_mode("code").await.is_err());
}

#[tokio::test]
async fn a_command_without_a_turn_still_completes_one() {
    let (mut agent, mut provider, session) = open().await;
    let done = json!({"type": "completed"});
    let (turn_id, input) = prompt(&mut agent, &mut provider, &session, "/compact now", done).await;
    assert_eq!(
        input["prompt"]["input"],
        json!({"type": "command", "name": "compact", "arguments": "now"})
    );
    for _ in 0..2 {
        assert!(matches!(
            agent.next_event().await,
            Some(AgentStreamEvent::TurnStarted { turn_id: id, .. }
                | AgentStreamEvent::TurnCompleted { turn_id: id, .. })
                if id.as_deref() == Some(turn_id.as_str())
        ));
    }
}

#[tokio::test]
async fn a_stopped_plugin_fails_only_an_interrupted_turn() {
    let (mut idle, provider, _) = open().await;
    drop(provider);
    assert!(idle.next_event().await.is_none());
    assert!(matches!(
        idle.process_state(),
        ClaudeProcessState::Exited { code: Some(0), .. }
    ));

    let (mut busy, mut provider, session) = open().await;
    let turn = json!({"type": "turn", "turnId": "t1"});
    prompt(&mut busy, &mut provider, &session, "hello", turn).await;
    drop(provider);
    assert!(matches!(
        busy.next_event().await,
        Some(AgentStreamEvent::TurnFailed { .. })
    ));
    assert!(busy.next_event().await.is_none());
    assert!(busy.send_prompt("again".into()).await.is_err());
}
