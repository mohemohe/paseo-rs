//! Presence, per-agent read receipts and daemon-selected desktop alerts.
use crate::bridge::{AttentionClear, BridgeCommand};
use crate::i18n::tr;
use crate::locale_time::iso8601_now;
use crate::state::{ActiveTab, Page, State};
use paseo_protocol::{
    AgentAttentionRequiredPayload, AttentionReason, ClientDeviceType, ClientHeartbeatPayload,
    OptionalNullable, PluginNotificationPayload, TerminalAttentionReason,
    TerminalAttentionRequiredPayload,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(15);

pub(crate) struct Attention {
    visible: bool,
    visibility_changed: String,
    last_activity: String,
    focused: Option<String>,
    input_focused: bool,
    pending_focus: bool,

    next: Option<Instant>,
    clearing: HashSet<String>,
    notified: HashMap<String, i64>,
    sink: fn(&str, &str),
}

impl Default for Attention {
    fn default() -> Self {
        let now = iso8601_now();
        Self {
            visible: true,
            visibility_changed: now.clone(),
            last_activity: now,
            focused: None,
            input_focused: false,
            pending_focus: false,

            next: None,
            clearing: HashSet::new(),
            notified: HashMap::new(),
            sink: |_, _| {},
        }
    }
}

impl Attention {
    pub(crate) fn enable_os_notifications(&mut self) {
        self.sink = post;
    }
    pub(crate) fn activity(&mut self) {
        self.last_activity = iso8601_now();
    }
    pub(crate) fn request_focus(&mut self) {
        self.pending_focus = true;
    }
    pub(crate) fn disconnected(&mut self) {
        self.focused = None;
        self.next = None;
        self.clearing.clear();
    }
}

fn shown(state: &State) -> Option<&str> {
    if state.page != Page::Workspace || state.active_tab != ActiveTab::Agent {
        return None;
    }
    state.selected_agent().map(|a| a.id.as_str())
}

pub(crate) fn window_focus(state: &mut State, visible: bool, tx: &mut rune::Tx) {
    if state.attention.visible != visible {
        state.attention.visible = visible;
        if visible {
            state.attention.activity();
            state.attention.request_focus();
        }
        state.attention.visibility_changed = iso8601_now();
        state.attention.next = None;
        poll(state, tx);
    }
}

pub(crate) fn poll(state: &mut State, tx: &mut rune::Tx) {
    if !state.live_mode {
        return;
    }
    let changed = shown(state) != state.attention.focused.as_deref();
    if changed {
        state.attention.focused = shown(state).map(str::to_owned);
    }
    let input = state.composer.focused;
    let entered = input && !state.attention.input_focused;
    state.attention.input_focused = input;
    if changed || entered {
        state.attention.request_focus();
    }
    if !state.attention.visible || state.attention.focused.is_none() {
        state.attention.pending_focus = false;
    }
    if !state.is_connected() {
        state.attention.next = None;
        return;
    }
    let now = Instant::now();
    let a = &mut state.attention;
    if changed || a.next.is_none_or(|next| now >= next) {
        let payload = ClientHeartbeatPayload {
            device_type: ClientDeviceType::Web,
            focused_agent_id: a.focused.clone().into(),
            focused_terminal_id: OptionalNullable::Null,
            last_activity_at: a.last_activity.clone(),
            app_visible: a.visible,
            app_visibility_changed_at: Some(a.visibility_changed.clone()),
        };
        if let Some(commands) = &state.bridge_commands {
            let _ = commands.send(BridgeCommand::Heartbeat(payload));
        }
        a.next = Some(now + INTERVAL);
    }
    if let Some(next) = a.next {
        tx.wake_after_key(
            rune::WakeKey::new(0x68656172),
            next.saturating_duration_since(now),
        );
    }
    if a.pending_focus
        && state
            .timeline_pages
            .get(&state.selected_agent)
            .is_some_and(|page| page.history_ready && page.load == crate::state::TimelineLoad::Idle)
    {
        a.pending_focus = false;
        acknowledge(state);
    }
}

pub(crate) fn acknowledge(state: &mut State) {
    if !state.live_mode
        || !state.is_connected()
        || !state.attention.visible
        || shown(state).is_none()
    {
        return;
    }
    let Some(agent) = state.selected_agent() else {
        return;
    };
    if !agent.requires_attention
        || agent.attention_reason.as_deref() == Some("permission")
        || state.attention.clearing.contains(&agent.id)
    {
        return;
    }
    let id = agent.id.clone();
    if state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::ClearAgentAttention(id.clone()))
            .is_ok()
    }) {
        state.attention.clearing.insert(id);
    }
}

pub(crate) fn cleared(state: &mut State, id: &str, result: Result<AttentionClear, String>) {
    if state.attention.clearing.remove(id)
        && result == Ok(AttentionClear::Live)
        && let Some(agent) = state
            .workspaces
            .iter_mut()
            .flat_map(|w| &mut w.agents)
            .find(|a| a.id == id)
        && agent.attention_reason.as_deref() != Some("permission")
    {
        agent.requires_attention = false;
        agent.attention_reason = None;
    }
}

#[cfg(debug_assertions)]
impl State {
    #[doc(hidden)]
    pub fn set_test_notification_sink(&mut self, sink: fn(&str, &str)) {
        self.attention.sink = sink;
    }
}

pub(crate) fn deliver_terminal(state: &State, payload: &TerminalAttentionRequiredPayload) {
    let prefs = &state.settings.notifications;
    let enabled = match payload.reason {
        TerminalAttentionReason::NeedsInput => prefs.events.terminal_needs_input,
        TerminalAttentionReason::Finished => prefs.events.terminal_finished,
    };
    if payload.should_notify && prefs.enabled && enabled {
        (state.attention.sink)(&payload.title, &payload.body);
    }
}

pub(crate) fn deliver_plugin(state: &State, payload: &PluginNotificationPayload) {
    let prefs = &state.settings.notifications;
    if payload.should_notify
        && prefs.enabled
        && prefs.plugins.enabled
        && !prefs.plugins.muted.contains(&payload.plugin_id)
    {
        (state.attention.sink)(&payload.title, &payload.body);
    }
}

pub(crate) fn deliver(state: &mut State, payload: &AgentAttentionRequiredPayload) {
    let prefs = &state.settings.notifications;
    if !payload.should_notify
        || !prefs.enabled
        || (state.attention.visible && shown(state) == Some(&payload.agent_id))
    {
        return;
    }
    if !state.sidebar_layout.show_background
        && state.workspaces.iter().any(|workspace| {
            workspace.agents.iter().any(|agent| {
                agent.id == payload.agent_id && (workspace.background || agent.background)
            })
        })
    {
        return;
    }
    let flags = &prefs.events;
    let lang = state.settings.lang();
    let fallback = match payload.reason {
        AttentionReason::Permission if flags.agent_permission => (
            tr(lang, "エージェントに権限が必要です"),
            tr(lang, "権限を要求しています"),
        ),
        AttentionReason::Error if flags.agent_error => (
            tr(lang, "エージェントの確認が必要です"),
            tr(lang, "エラーが発生しました"),
        ),
        AttentionReason::Finished if flags.agent_finished => (
            tr(lang, "エージェントが完了しました"),
            tr(lang, "完了しました"),
        ),
        _ => return,
    };
    let Some(time) = crate::sidebar_model::iso_millis(&payload.timestamp) else {
        return;
    };
    let a = &mut state.attention;
    if a.notified
        .get(&payload.agent_id)
        .is_some_and(|last| *last >= time)
    {
        return;
    }
    a.notified.insert(payload.agent_id.clone(), time);
    let (title, body) = payload
        .notification
        .as_ref()
        .map_or(fallback, |n| (n.title.as_str(), n.body.as_str()));
    (a.sink)(title, body);
}

#[cfg(all(target_os = "macos", not(test)))]
fn post(title: &str, body: &str) {
    let title = title.to_owned();
    let body = body.to_owned();
    let _ = std::thread::Builder::new()
        .name("desktop-notification".into())
        .spawn(move || {
            let _ = std::process::Command::new("/usr/bin/osascript")
                .args([
                    "-e",
                    "on run argv",
                    "-e",
                    "display notification (item 2 of argv) with title (item 1 of argv)",
                    "-e",
                    "end run",
                    "--",
                    &title,
                    &body,
                ])
                .status();
        });
}

#[cfg(any(not(target_os = "macos"), test))]
fn post(_: &str, _: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ConnectionStatus;
    use std::sync::mpsc::{Receiver, channel};

    #[test]
    fn root_receives_window_focus() {
        let mut rt = rune::Runtime::new(
            State::default(),
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.settle_all();
        rt.window_focus(true);
        rt.frame(0.0);
        rt.window_focus(false);
        rt.frame(0.0);
        assert!(!rt.state.attention.visible);
        rt.window_focus(true);
        rt.frame(0.0);
        assert!(rt.state.attention.visible);
    }

    fn live() -> (rune::Runtime<State>, Receiver<BridgeCommand>) {
        let mut state = State::default();
        let (tx, rx) = channel();
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        state.connection = ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        (
            rune::Runtime::new(
                state,
                crate::view,
                (1280.0, 800.0),
                rune::Env::new(true, 1.0),
            ),
            rx,
        )
    }

    fn unread(state: &mut State, reason: &str) -> String {
        let workspace = state.selected_workspace.clone();
        let id = state.selected_agent.clone();
        let agent = state.agent_mut(&workspace, &id).unwrap();
        agent.requires_attention = true;
        agent.attention_reason = Some(reason.into());
        id
    }

    fn heartbeat(rx: &Receiver<BridgeCommand>) -> ClientHeartbeatPayload {
        let BridgeCommand::Heartbeat(payload) = rx.try_recv().unwrap() else {
            panic!("expected heartbeat")
        };
        payload
    }

    #[test]
    fn attention_heartbeat_tracks_tab_visibility_and_real_activity() {
        let (mut rt, rx) = live();
        rt.state.page = Page::History;
        rt.update(poll);
        assert_eq!(heartbeat(&rx).focused_agent_id.0, None);
        rt.state.page = Page::Workspace;
        rt.update(poll);
        let first = heartbeat(&rx);
        assert_eq!(first.device_type, ClientDeviceType::Web);
        assert_eq!(
            first.focused_agent_id.0.as_ref(),
            Some(&rt.state.selected_agent)
        );
        assert!(first.app_visible);
        rt.update(poll);
        assert!(rx.try_recv().is_err());
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        assert_eq!(heartbeat(&rx), first);
        rt.update(|s, tx| window_focus(s, false, tx));
        let hidden = heartbeat(&rx);
        assert!(!hidden.app_visible);
        assert!(hidden.app_visibility_changed_at.is_some());
        assert_eq!(hidden.last_activity_at, first.last_activity_at);
    }

    #[test]
    fn attention_clear_waits_for_ready_and_consumes_each_focus_once() {
        let (mut rt, rx) = live();
        let id = unread(&mut rt.state, "finished");
        rt.state.connection = ConnectionStatus::Connecting {
            endpoint: "test".into(),
        };
        rt.update(poll);
        assert!(rx.try_recv().is_err());
        rt.state.connection = ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        rt.update(poll);
        heartbeat(&rx);
        let clear = BridgeCommand::ClearAgentAttention(id.clone());
        assert!(rx.try_recv().is_err());
        let page = rt.state.timeline_pages.entry(id.clone()).or_default();
        page.failed(None);
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        heartbeat(&rx);
        assert!(rx.try_recv().is_err());
        rt.state
            .timeline_pages
            .get_mut(&id)
            .unwrap()
            .finish(None, None, false);
        rt.update(poll);
        assert_eq!(rx.try_recv().unwrap(), clear);
        acknowledge(&mut rt.state);
        assert!(rx.try_recv().is_err());
        cleared(&mut rt.state, &id, Ok(AttentionClear::Live));
        assert!(!rt.state.selected_agent().unwrap().requires_attention);
        unread(&mut rt.state, "error");
        rt.update(poll);
        assert!(rx.try_recv().is_err());
        let workspace = rt.state.selected_workspace.clone();
        crate::state::select_agent(&mut rt.state, &workspace, &id);
        rt.update(poll);
        assert!(rx.try_iter().any(|cmd| cmd == clear));
        cleared(&mut rt.state, &id, Ok(AttentionClear::Stored));
        assert!(rt.state.selected_agent().unwrap().requires_attention);
        rt.state.composer.focused = true;
        rt.update(poll);
        assert_eq!(rx.try_recv().unwrap(), clear);
        cleared(&mut rt.state, &id, Ok(AttentionClear::Live));
        unread(&mut rt.state, "permission");
        rt.update(|s, tx| window_focus(s, false, tx));
        rt.update(|s, tx| window_focus(s, true, tx));
        heartbeat(&rx);
        heartbeat(&rx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn attention_prompt_submission_clears_before_send() {
        let (mut rt, rx) = live();
        let id = unread(&mut rt.state, "finished");
        rt.state.selected_composer_mut().replace_text("hello");
        rt.update(crate::composer::submit);
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::ClearAgentAttention(id)
        );
        assert!(matches!(rx.try_recv(), Ok(BridgeCommand::SendMessage(_))));
    }

    #[test]
    fn terminal_notifications_follow_reason_master_and_recipient() {
        use std::sync::Mutex;
        static MESSAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut state = State::default();
        state.attention.sink = |title, body| {
            MESSAGES.lock().unwrap().push(format!("{title}/{body}"));
        };
        let mut payload: TerminalAttentionRequiredPayload =
            serde_json::from_value(serde_json::json!({
                "terminalId": "term", "cwd": "/work", "reason": "needs_input",
                "title": "Terminal needs input", "body": "shell", "shouldNotify": true
            }))
            .unwrap();
        deliver_terminal(&state, &payload);
        state.settings.notifications.events.terminal_needs_input = false;
        deliver_terminal(&state, &payload);
        payload.reason = TerminalAttentionReason::Finished;
        payload.title = "Terminal finished".into();
        deliver_terminal(&state, &payload);
        state.settings.notifications.events.terminal_finished = true;
        deliver_terminal(&state, &payload);
        state.settings.notifications.enabled = false;
        deliver_terminal(&state, &payload);
        state.settings.notifications.enabled = true;
        payload.should_notify = false;
        deliver_terminal(&state, &payload);
        assert_eq!(
            *MESSAGES.lock().unwrap(),
            ["Terminal needs input/shell", "Terminal finished/shell"]
        );
    }

    #[test]
    fn plugin_notifications_follow_mutes_switches_and_recipient() {
        use std::sync::Mutex;
        static MESSAGES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let mut state = State::default();
        state.attention.sink = |title, body| {
            MESSAGES.lock().unwrap().push((title.into(), body.into()));
        };
        let mut payload: PluginNotificationPayload = serde_json::from_value(serde_json::json!({
            "pluginId": "example", "notificationId": "1", "title": " Hello ",
            "body": "本文", "shouldNotify": true
        }))
        .unwrap();
        state.settings.notifications.plugins.muted = vec!["other".into()];
        deliver_plugin(&state, &payload);
        state.settings.notifications.enabled = false;
        deliver_plugin(&state, &payload);
        state.settings.notifications.enabled = true;
        state.settings.notifications.plugins.enabled = false;
        deliver_plugin(&state, &payload);
        state.settings.notifications.plugins.enabled = true;
        payload.should_notify = false;
        deliver_plugin(&state, &payload);
        payload.should_notify = true;
        state.settings.notifications.plugins.muted = vec![payload.plugin_id.clone()];
        deliver_plugin(&state, &payload);
        assert_eq!(
            *MESSAGES.lock().unwrap(),
            [(" Hello ".into(), "本文".into())]
        );
    }

    #[test]
    fn attention_delivery_checks_recipient_preferences_focus_and_timestamp() {
        use std::sync::Mutex;
        static MESSAGES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let mut state = State::default();
        state.settings.notifications.enabled = true;
        state.settings.notifications.events.agent_finished = true;
        state.attention.sink =
            |title, body| MESSAGES.lock().unwrap().push((title.into(), body.into()));
        let mut event: AgentAttentionRequiredPayload = serde_json::from_value(serde_json::json!({
            "agentId": state.selected_agent, "reason":"finished","timestamp":"2026-12-14T12:00:00Z","shouldNotify":true,
            "notification":{"title":"title","body":"body","data":{"agentId":state.selected_agent,"serverId":"s","reason":"finished"}}
        })).unwrap();
        deliver(&mut state, &event);
        state.attention.visible = false;
        event.should_notify = false;
        deliver(&mut state, &event);
        event.should_notify = true;
        state.settings.notifications.events.agent_finished = false;
        deliver(&mut state, &event);
        assert!(MESSAGES.lock().unwrap().is_empty());
        state.settings.notifications.events.agent_finished = true;
        deliver(&mut state, &event);
        deliver(&mut state, &event);
        event.timestamp = "2026-12-14T11:00:00Z".into();
        deliver(&mut state, &event);
        state.attention.visible = true;
        event.agent_id = "other".into();
        event.notification = None;
        deliver(&mut state, &event);
        assert_eq!(
            *MESSAGES.lock().unwrap(),
            [
                ("title".into(), "body".into()),
                ("エージェントが完了しました".into(), "完了しました".into())
            ]
        );
    }
}
