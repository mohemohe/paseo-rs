//! Presence, per-agent read receipts and daemon-selected desktop alerts.
use crate::bridge::{AttentionClear, BridgeCommand};
use crate::i18n::tr;
use crate::locale_time::iso8601_now;
use crate::plugin_notifications::PluginNotificationTarget;
use crate::state::{ActiveTab, Page, State, displayed_host};
use paseo_protocol::{
    AgentAttentionRequiredPayload, AttentionReason, ClientDeviceType, ClientHeartbeatPayload,
    OptionalNullable, PluginNotificationPayload, TerminalAttentionReason,
    TerminalAttentionRequiredPayload,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(15);

/// What a notification click should open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotificationTarget {
    Agent {
        server_id: String,
        agent_id: String,
    },
    Terminal {
        server_id: String,
        workspace_id: String,
        terminal_id: String,
    },
    Plugin(PluginNotificationTarget),
    /// A host, by its id, when nothing on it is named.
    Host(String),
}

#[cfg(any(target_os = "macos", test))]
const SERVER_ID_KEY: &str = "serverId";
#[cfg(any(target_os = "macos", test))]
const AGENT_ID_KEY: &str = "agentId";
#[cfg(any(target_os = "macos", test))]
const WORKSPACE_ID_KEY: &str = "workspaceId";
#[cfg(any(target_os = "macos", test))]
const TERMINAL_ID_KEY: &str = "terminalId";
#[cfg(any(target_os = "macos", test))]
const KIND_KEY: &str = "kind";
#[cfg(any(target_os = "macos", test))]
const PLUGIN_ID_KEY: &str = "pluginId";
#[cfg(any(target_os = "macos", test))]
const NOTIFICATION_ID_KEY: &str = "notificationId";
/// These two hold JSON.
#[cfg(any(target_os = "macos", test))]
const OPEN_KEY: &str = "open";
#[cfg(any(target_os = "macos", test))]
const DATA_KEY: &str = "data";

#[cfg(any(target_os = "macos", test))]
impl NotificationTarget {
    /// The `userInfo` entries that [`parse_target_user_info`] reads back.
    fn user_info(&self) -> Vec<(&'static str, String)> {
        let pairs = match self {
            Self::Agent {
                server_id,
                agent_id,
            } => vec![(SERVER_ID_KEY, server_id), (AGENT_ID_KEY, agent_id)],
            Self::Terminal {
                server_id,
                workspace_id,
                terminal_id,
            } => vec![
                (SERVER_ID_KEY, server_id),
                (WORKSPACE_ID_KEY, workspace_id),
                (TERMINAL_ID_KEY, terminal_id),
            ],
            Self::Host(server_id) => vec![(SERVER_ID_KEY, server_id)],
            Self::Plugin(target) => {
                let json = |value: Option<serde_json::Result<String>>| value?.ok();
                let open = json(target.open.as_ref().map(serde_json::to_string));
                let data = json(target.data.as_ref().map(serde_json::to_string));
                let mut pairs = vec![
                    (KIND_KEY, "plugin".to_owned()),
                    (SERVER_ID_KEY, target.server_id.clone()),
                    (PLUGIN_ID_KEY, target.plugin_id.clone()),
                    (NOTIFICATION_ID_KEY, target.notification_id.clone()),
                ];
                pairs.extend(open.map(|open| (OPEN_KEY, open)));
                pairs.extend(data.map(|data| (DATA_KEY, data)));
                return pairs;
            }
        };
        let pairs = pairs.into_iter();
        pairs.map(|(key, value)| (key, value.clone())).collect()
    }
}

#[cfg(any(target_os = "macos", test))]
fn user_info_field<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

/// Parses the `userInfo` dictionary of a clicked notification into its navigation target.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_target_user_info(pairs: &[(String, String)]) -> Option<NotificationTarget> {
    let server_id = user_info_field(pairs, SERVER_ID_KEY)?.to_owned();
    if user_info_field(pairs, KIND_KEY) == Some("plugin") {
        let json = |key| user_info_field(pairs, key);
        return Some(NotificationTarget::Plugin(PluginNotificationTarget {
            server_id,
            plugin_id: user_info_field(pairs, PLUGIN_ID_KEY)?.to_owned(),
            notification_id: user_info_field(pairs, NOTIFICATION_ID_KEY)?.to_owned(),
            open: json(OPEN_KEY).and_then(|open| serde_json::from_str(open).ok()),
            data: json(DATA_KEY).and_then(|data| serde_json::from_str(data).ok()),
        }));
    }
    if let Some((workspace_id, terminal_id)) =
        user_info_field(pairs, WORKSPACE_ID_KEY).zip(user_info_field(pairs, TERMINAL_ID_KEY))
    {
        return Some(NotificationTarget::Terminal {
            server_id,
            workspace_id: workspace_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        });
    }
    Some(match user_info_field(pairs, AGENT_ID_KEY) {
        Some(agent_id) => NotificationTarget::Agent {
            server_id,
            agent_id: agent_id.to_owned(),
        },
        None => NotificationTarget::Host(server_id),
    })
}

/// Clicks received from the native notification delegate, waiting for the UI thread.
static PENDING_CLICKS: Mutex<VecDeque<NotificationTarget>> = Mutex::new(VecDeque::new());
static CLICK_WAKER: Mutex<Option<rune::Waker>> = Mutex::new(None);

pub(crate) fn set_click_waker(waker: rune::Waker) {
    *CLICK_WAKER.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
}

/// Records a click on the notification delegate's queue and wakes the UI thread.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn clicked_pairs(pairs: &[(String, String)]) {
    let Some(target) = parse_target_user_info(pairs) else {
        return;
    };
    PENDING_CLICKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(target);
    let waker = {
        CLICK_WAKER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    if let Some(waker) = waker {
        waker();
    }
}

/// Applies queued notification clicks on the UI thread, activating the window and requesting
/// navigation through the deep-link resolver.
pub(crate) fn drain_click(state: &mut State, tx: &mut rune::Tx) -> bool {
    if !matches!(state.attention.sink, Sink::Targeted(_)) {
        return false;
    }
    let latest = {
        let mut clicks = PENDING_CLICKS.lock().unwrap_or_else(|e| e.into_inner());
        let mut latest = None;
        while let Some(target) = clicks.pop_front() {
            latest = Some(target);
        }
        latest
    };
    let Some(target) = latest else {
        return false;
    };
    match target {
        NotificationTarget::Agent {
            server_id,
            agent_id,
        } => {
            state.pending_agent_link = Some(crate::internal_link::AgentLink {
                server_id,
                agent_id,
            });
        }
        NotificationTarget::Terminal {
            server_id,
            workspace_id,
            terminal_id,
        } => crate::sidebar_actions::open_loaded_workspace(
            state,
            &server_id,
            &workspace_id,
            Some(terminal_id),
        ),
        NotificationTarget::Plugin(target) => crate::plugin_notifications::open(state, target),
        NotificationTarget::Host(server_id) => {
            crate::plugin_notifications::show_host(state, &server_id);
        }
    }
    if let Some(key) = tx.window_key() {
        tx.focus_window(key.to_owned());
    }
    true
}

#[derive(Clone, Copy)]
enum Sink {
    Silent,
    #[cfg(debug_assertions)]
    Legacy(fn(&str, &str)),
    Targeted(fn(&str, &str, Option<&NotificationTarget>)),
}

impl Sink {
    fn send(self, title: &str, body: &str, target: Option<&NotificationTarget>) {
        match self {
            Self::Silent => {}
            #[cfg(debug_assertions)]
            Self::Legacy(sink) => sink(title, body),
            Self::Targeted(sink) => sink(title, body, target),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FocusedAgent {
    server_id: Option<String>,
    agent_id: String,
    remote: bool,
}

pub(crate) struct Attention {
    visible: bool,
    visibility_changed: String,
    last_activity: String,
    focused: Option<FocusedAgent>,
    /// The terminal on screen, with its host when that is not the local one.
    terminal: Option<(Option<String>, String)>,
    /// Host that currently has a dedicated remote heartbeat connection.
    remote_heartbeat: Option<String>,
    input_focused: bool,
    pending_focus: bool,

    next: Option<Instant>,
    clearing: HashSet<String>,
    clearing_remote: HashSet<(String, String)>,
    notified: HashMap<(Option<String>, String), i64>,
    sink: Sink,
}

impl Default for Attention {
    fn default() -> Self {
        let now = iso8601_now();
        Self {
            visible: true,
            visibility_changed: now.clone(),
            last_activity: now,
            focused: None,
            terminal: None,
            remote_heartbeat: None,
            input_focused: false,
            pending_focus: false,

            next: None,
            clearing: HashSet::new(),
            clearing_remote: HashSet::new(),
            notified: HashMap::new(),
            sink: Sink::Silent,
        }
    }
}

impl Attention {
    pub(crate) fn enable_os_notifications(&mut self) {
        self.sink = Sink::Targeted(post);
        #[cfg(all(target_os = "macos", not(test)))]
        macos::prepare();
    }
    pub(crate) fn activity(&mut self) {
        self.last_activity = iso8601_now();
    }
    pub(crate) fn request_focus(&mut self) {
        self.pending_focus = true;
    }
    pub(crate) fn disconnected(&mut self) {
        self.focused = None;
        self.terminal = None;
        self.remote_heartbeat = None;
        self.next = None;
        self.clearing.clear();
        self.clearing_remote.clear();
    }
}

/// The agent on screen, together with the host that owns it. A remote agent view replaces
/// the local conversation, so the selected local agent is not on screen while it is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShownAgent<'a> {
    server_id: Option<&'a str>,
    agent_id: &'a str,
    remote: bool,
}

impl ShownAgent<'_> {
    fn matches(self, server_id: Option<&str>, agent_id: &str) -> bool {
        self.server_id == server_id && self.agent_id == agent_id
    }
}

fn shown(state: &State) -> Option<ShownAgent<'_>> {
    if state.page != Page::Workspace {
        return None;
    }
    // The workspace view replaces any tab with the remote agent panel whenever one is open
    // (see view.rs), including when the active tab is an archived agent.
    if let Some(view) = &state.remote_agent {
        return Some(ShownAgent {
            server_id: Some(view.server_id.as_str()),
            agent_id: view.agent_id.as_str(),
            remote: true,
        });
    }
    if state.active_tab != ActiveTab::Agent {
        return None;
    }
    state.selected_agent().map(|a| ShownAgent {
        server_id: displayed_host(state),
        agent_id: a.id.as_str(),
        remote: false,
    })
}

/// The host an attention event came from. Events reach the desktop through the local
/// daemon, but a notification can identify the host that produced it.
fn source_server_id<'a>(
    state: &'a State,
    payload: &'a AgentAttentionRequiredPayload,
) -> Option<&'a str> {
    let local = displayed_host(state)?;
    Some(
        payload
            .notification
            .as_ref()
            .map(|notification| notification.data.server_id.trim())
            .filter(|id| !id.is_empty() && *id != local)
            .unwrap_or(local),
    )
}

pub(crate) fn window_focus(state: &mut State, visible: bool, tx: &mut rune::Tx) {
    if state.attention.visible != visible {
        state.attention.visible = visible;
        if visible {
            state.attention.activity();
            state.attention.request_focus();
            // Without a live subscription a remote agent's attention state only changes
            // through its page reply, so re-read it on return to pick up a turn that
            // finished while hidden (#503). An active live stream already delivered it.
            for (server_id, agent_id) in remote_on_screen(state) {
                state.refresh_remote_agent(&server_id, &agent_id);
            }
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
    let current = shown(state).map(|shown| FocusedAgent {
        server_id: shown.server_id.map(str::to_owned),
        agent_id: shown.agent_id.to_owned(),
        remote: shown.remote,
    });
    let changed = current != state.attention.focused;
    if changed {
        state.attention.focused = current;
    }
    let terminal = crate::terminal::on_screen(state);
    let terminal_changed = terminal != state.attention.terminal;
    state.attention.terminal = terminal;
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
    // A missing deadline starts the interval; only an elapsed one re-reads a remote page.
    let due = state.attention.next.is_some_and(|next| now >= next);
    let tick = changed || terminal_changed || state.attention.next.is_none_or(|next| now >= next);
    let a = &mut state.attention;
    if tick {
        // The heartbeat goes to the local daemon. A remote agent view belongs to its own
        // host, so the local daemon is not told that a local agent is focused.
        let focused_agent_id = a
            .focused
            .as_ref()
            .filter(|focused| !focused.remote)
            .map(|focused| focused.agent_id.clone());
        let payload = ClientHeartbeatPayload {
            device_type: ClientDeviceType::Web,
            focused_agent_id: focused_agent_id.into(),
            focused_terminal_id: match &a.terminal {
                Some((None, id)) => OptionalNullable::Value(id.clone()),
                _ => OptionalNullable::Null,
            },
            last_activity_at: a.last_activity.clone(),
            app_visible: a.visible,
            app_visibility_changed_at: Some(a.visibility_changed.clone()),
        };
        // What is displayed from another host belongs to that host, which only learns it is on
        // screen from a heartbeat sent over a persistent connection to it.
        let remote = a
            .focused
            .as_ref()
            .filter(|focused| focused.remote)
            .and_then(|focused| {
                let focus = ClientHeartbeatPayload {
                    focused_agent_id: a.visible.then(|| focused.agent_id.clone()).into(),
                    ..payload.clone()
                };
                Some((focused.server_id.clone()?, focus))
            })
            .or_else(|| {
                let (Some(server_id), terminal_id) = a.terminal.as_ref()? else {
                    return None;
                };
                let focus = ClientHeartbeatPayload {
                    focused_terminal_id: OptionalNullable::Value(terminal_id.clone()),
                    ..payload.clone()
                };
                Some((server_id.clone(), focus))
            });
        let previous_remote = a.remote_heartbeat.clone();
        if let Some(commands) = &state.bridge_commands {
            let _ = commands.send(BridgeCommand::Heartbeat(payload.clone()));
            if previous_remote.as_ref() != remote.as_ref().map(|(server_id, _)| server_id)
                && let Some(previous) = &previous_remote
            {
                let _ = commands.send(BridgeCommand::RemoteHeartbeat {
                    server_id: previous.clone(),
                    payload: None,
                });
            }
            if let Some((server_id, payload)) = &remote {
                let _ = commands.send(BridgeCommand::RemoteHeartbeat {
                    server_id: server_id.clone(),
                    payload: Some(payload.clone()),
                });
            }
        }
        a.remote_heartbeat = remote.map(|(server_id, _)| server_id);
        a.next = Some(now + INTERVAL);
    }
    if let Some(next) = a.next {
        tx.wake_after_key(
            rune::WakeKey::new(0x68656172),
            next.saturating_duration_since(now),
        );
    }
    if state.attention.pending_focus {
        let ready = match state.attention.focused.as_ref() {
            Some(FocusedAgent {
                server_id,
                agent_id,
                remote: true,
            }) => state.remote_agent.as_ref().is_some_and(|view| {
                Some(view.server_id.as_str()) == server_id.as_deref()
                    && view.agent_id == *agent_id
                    && !view.loading
                    && view.error.is_none()
            }),
            _ => state
                .timeline_pages
                .get(&state.selected_agent)
                .is_some_and(|page| {
                    page.history_ready && page.load == crate::state::TimelineLoad::Idle
                }),
        };
        if ready {
            state.attention.pending_focus = false;
            acknowledge(state);
        }
    }
    acknowledge_chats(state);
    // A remote agent's live subscription delivers changes while it is established (#533).
    // Only fall back to reading its page on the heartbeat's interval when the stream is not
    // active (a host without live subscriptions or while it reconnects), the window is in
    // front and older pages were not loaded (a tail read would discard them). A deleted
    // agent's terminal error stops the polling instead of opening a connection every tick (#653).
    if due && state.attention.visible {
        for (server_id, agent_id) in remote_on_screen(state) {
            let view = state.remote_view(&server_id, &agent_id);
            if view.is_some_and(|view| !view.loaded_older) {
                state.refresh_remote_agent(&server_id, &agent_id);
            }
        }
    }
}

/// The agents of other hosts on the screen: the open view's, and those of plugins' chats.
fn remote_on_screen(state: &State) -> Vec<(String, String)> {
    let view = shown(state)
        .filter(|shown| shown.remote)
        .and(state.remote_agent.as_ref());
    view.into_iter()
        .chain(&state.remote_chats)
        .map(|view| view.key())
        .collect()
}

pub(crate) fn acknowledge(state: &mut State) {
    if !state.live_mode || !state.is_connected() || !state.attention.visible {
        return;
    }
    let Some(shown) = shown(state) else {
        return;
    };
    if shown.remote {
        let key = state.remote_agent.as_ref().map(|view| view.key());
        if let Some((server_id, agent_id)) = key {
            clear_remote(state, &server_id, &agent_id);
        }
        return;
    }
    clear_local(state, &state.selected_agent.clone());
}

/// The user acts on an agent in a plugin's chat with a composer, so its being in front is enough.
fn acknowledge_chats(state: &mut State) {
    if !state.live_mode || !state.is_connected() || !state.attention.visible {
        return;
    }
    for agent in state.front_chat_agents() {
        match &agent.server_id {
            Some(server_id) => clear_remote(state, server_id, &agent.agent_id),
            None => clear_local(state, &agent.agent_id),
        }
    }
}

fn clear_remote(state: &mut State, server_id: &str, agent_id: &str) {
    let Some(view) = state.remote_view(server_id, agent_id) else {
        return;
    };
    let key = view.key();
    if !view.session.requires_attention
        || view.session.attention_reason.as_deref() == Some("permission")
        || state.attention.clearing_remote.contains(&key)
    {
        return;
    }
    if state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::ClearRemoteAgentAttention {
                server_id: key.0.clone(),
                agent_id: key.1.clone(),
            })
            .is_ok()
    }) {
        state.attention.clearing_remote.insert(key);
    }
}

fn clear_local(state: &mut State, agent_id: &str) {
    let Some(agent) = state.agent_by_id(agent_id) else {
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

pub(crate) fn remote_cleared(
    state: &mut State,
    server_id: &str,
    agent_id: &str,
    result: Result<AttentionClear, String>,
) {
    state
        .attention
        .clearing_remote
        .remove(&(server_id.to_owned(), agent_id.to_owned()));
    if result.is_ok()
        && let Some(view) = state.remote_view_mut(server_id, agent_id)
        && view.session.attention_reason.as_deref() != Some("permission")
    {
        view.session.requires_attention = false;
        view.session.attention_reason = None;
    }
}

#[cfg(debug_assertions)]
impl State {
    #[doc(hidden)]
    pub fn set_test_notification_sink(&mut self, sink: fn(&str, &str)) {
        self.attention.sink = Sink::Legacy(sink);
    }
}

pub(crate) fn deliver_terminal(state: &State, payload: &TerminalAttentionRequiredPayload) {
    let prefs = &state.settings.notifications;
    let enabled = match payload.reason {
        TerminalAttentionReason::NeedsInput => prefs.events.terminal_needs_input,
        TerminalAttentionReason::Finished => prefs.events.terminal_finished,
    };
    if payload.should_notify && prefs.enabled && enabled {
        let server_id = payload.server_id.as_deref().or(displayed_host(state));
        let target = server_id.map(|server_id| match payload.workspace_id.as_deref() {
            Some(workspace_id) => NotificationTarget::Terminal {
                server_id: server_id.to_owned(),
                workspace_id: workspace_id.to_owned(),
                terminal_id: payload.terminal_id.clone(),
            },
            None => NotificationTarget::Host(server_id.to_owned()),
        });
        state
            .attention
            .sink
            .send(&payload.title, &payload.body, target.as_ref());
    }
}

pub(crate) fn deliver_plugin(state: &State, payload: &PluginNotificationPayload) {
    let prefs = &state.settings.notifications;
    if payload.should_notify
        && prefs.enabled
        && prefs.plugins.enabled
        && !prefs.plugins.muted.contains(&payload.plugin_id)
    {
        let target = PluginNotificationTarget::new(state, payload).map(NotificationTarget::Plugin);
        state
            .attention
            .sink
            .send(&payload.title, &payload.body, target.as_ref());
    }
}

pub(crate) fn deliver(state: &mut State, payload: &AgentAttentionRequiredPayload) {
    let prefs = &state.settings.notifications;
    if !payload.should_notify || !prefs.enabled {
        return;
    }
    let source_server = source_server_id(state, payload);
    if state.attention.visible
        && shown(state).is_some_and(|shown| shown.matches(source_server, &payload.agent_id))
    {
        return;
    }
    if source_server == displayed_host(state)
        && !state.sidebar_layout.show_background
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
    let target = source_server.map(|server_id| NotificationTarget::Agent {
        server_id: server_id.to_owned(),
        agent_id: payload.agent_id.clone(),
    });
    let key = (source_server.map(str::to_owned), payload.agent_id.clone());
    let a = &mut state.attention;
    if a.notified.get(&key).is_some_and(|last| *last >= time) {
        return;
    }
    a.notified.insert(key, time);
    let (title, body) = payload
        .notification
        .as_ref()
        .map_or(fallback, |n| (n.title.as_str(), n.body.as_str()));
    a.sink.send(title, body, target.as_ref());
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
#[cfg_attr(test, allow(dead_code))]
mod macos;

#[cfg(all(target_os = "macos", not(test)))]
fn post(title: &str, body: &str, target: Option<&NotificationTarget>) {
    let title = title.to_owned();
    let body = body.to_owned();
    let target = target.cloned();
    let _ = std::thread::Builder::new()
        .name("desktop-notification".into())
        .spawn(move || {
            if !macos::post(&title, &body, target.as_ref()) {
                post_osascript(&title, &body);
            }
        });
}

#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
fn post_osascript(title: &str, body: &str) {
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
fn post(_: &str, _: &str, _: Option<&NotificationTarget>) {}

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

    fn remote_view(agent_id: &str, loading: bool) -> crate::state::RemoteAgentView {
        crate::state::RemoteAgentView {
            server_id: "remote".into(),
            agent_id: agent_id.into(),
            workspace_id: None,
            host_label: "Remote".into(),
            request_id: 0,
            loading,
            pending_before: None,
            error: None,
            session: crate::state::AgentSession::default(),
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
            controls_provider: None,
            controls_model: None,
            controls_loaded: None,
            sending: false,
            send_request_id: 0,
            send_error: None,
        }
    }

    #[test]
    fn remote_agent_view_hides_local_agent_from_attention() {
        let (mut rt, rx) = live();
        let local = rt.state.selected_agent.clone();
        assert!(matches!(
            shown(&rt.state),
            Some(ShownAgent { server_id: None, agent_id, remote: false }) if agent_id == local
        ));
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        assert!(matches!(
            shown(&rt.state),
            Some(ShownAgent {
                server_id: Some("remote"),
                agent_id: "agent-remote",
                remote: true
            })
        ));
        rt.update(poll);
        assert_eq!(heartbeat(&rx).focused_agent_id.0, None);
        rt.state.remote_agent = None;
        assert!(matches!(
            shown(&rt.state),
            Some(ShownAgent { server_id: None, agent_id, remote: false }) if agent_id == local
        ));
    }

    #[test]
    fn remote_agent_view_heartbeats_the_displayed_host() {
        let (mut rt, rx) = live();
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        rt.update(poll);
        let local = heartbeat(&rx);
        assert_eq!(local.focused_agent_id.0, None);
        let BridgeCommand::RemoteHeartbeat {
            server_id,
            payload: Some(remote),
        } = rx.try_recv().unwrap()
        else {
            panic!("expected remote heartbeat")
        };
        assert_eq!(server_id, "remote");
        assert_eq!(remote.focused_agent_id.0.as_deref(), Some("agent-remote"));
        assert_eq!(remote.device_type, ClientDeviceType::Web);
        assert!(remote.app_visible);
        assert_eq!(remote.last_activity_at, local.last_activity_at);
        assert!(rx.try_recv().is_err());
        // An inactive window does not report the remote agent as focused.
        rt.update(|s, tx| window_focus(s, false, tx));
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            commands.first(),
            Some(BridgeCommand::Heartbeat(_))
        ));
        let Some(BridgeCommand::RemoteHeartbeat {
            server_id,
            payload: Some(remote),
        }) = commands.get(1)
        else {
            panic!("expected remote heartbeat: {commands:?}")
        };
        assert_eq!(server_id, "remote");
        assert_eq!(remote.focused_agent_id.0, None);
        assert!(!remote.app_visible);
        // Switching to a remote agent on another host ends the previous host's heartbeat.
        rt.update(|s, tx| window_focus(s, true, tx));
        while rx.try_recv().is_ok() {}
        let view = rt.state.remote_agent.as_mut().unwrap();
        view.server_id = "other".into();
        view.agent_id = "agent-other".into();
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            commands.contains(&BridgeCommand::RemoteHeartbeat {
                server_id: "remote".into(),
                payload: None,
            }),
            "{commands:?}"
        );
        assert!(
            commands.iter().any(|command| matches!(
                command,
                BridgeCommand::RemoteHeartbeat {
                    server_id,
                    payload: Some(payload),
                } if server_id == "other"
                    && payload.focused_agent_id.0.as_deref() == Some("agent-other")
            )),
            "{commands:?}"
        );
        // Leaving the remote view ends the other host's heartbeat.
        rt.state.remote_agent = None;
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            commands.contains(&BridgeCommand::RemoteHeartbeat {
                server_id: "other".into(),
                payload: None,
            }),
            "{commands:?}"
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn remote_agent_view_suppresses_only_the_shown_remote_agent() {
        use std::sync::Mutex;
        static MESSAGES: Mutex<Vec<(String, String, Option<NotificationTarget>)>> =
            Mutex::new(Vec::new());
        let mut state = State::default();
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "here".into(),
            ..Default::default()
        });
        state.settings.notifications.enabled = true;
        state.settings.notifications.events.agent_finished = true;
        state.remote_agent = Some(remote_view("agent-remote", false));
        state.attention.sink = Sink::Targeted(|title, body, target| {
            MESSAGES
                .lock()
                .unwrap()
                .push((title.into(), body.into(), target.cloned()));
        });
        let event =
            |server_id: &str, agent_id: &str, timestamp: &str| -> AgentAttentionRequiredPayload {
                serde_json::from_value(serde_json::json!({
                    "agentId": agent_id, "reason": "finished", "timestamp": timestamp,
                    "shouldNotify": true,
                    "notification": {
                        "title": format!("{server_id}/{agent_id}"), "body": "body",
                        "data": { "serverId": server_id, "agentId": agent_id, "reason": "finished" }
                    }
                }))
                .unwrap()
            };
        // The host that owns the displayed remote agent is suppressed.
        deliver(
            &mut state,
            &event("remote", "agent-remote", "2026-12-14T12:00:00Z"),
        );
        // Another agent on the same remote host still notifies.
        deliver(
            &mut state,
            &event("remote", "agent-other", "2026-12-14T12:00:01Z"),
        );
        // A local agent is hidden behind the remote view, not shown, so it still notifies
        // (#465).
        let local_agent = state.selected_agent.clone();
        deliver(
            &mut state,
            &event("here", &local_agent, "2026-12-14T12:00:02Z"),
        );
        assert_eq!(
            *MESSAGES.lock().unwrap(),
            [
                (
                    "remote/agent-other".into(),
                    "body".into(),
                    Some(NotificationTarget::Agent {
                        server_id: "remote".into(),
                        agent_id: "agent-other".into(),
                    })
                ),
                (
                    format!("here/{local_agent}"),
                    "body".into(),
                    Some(NotificationTarget::Agent {
                        server_id: "here".into(),
                        agent_id: local_agent,
                    })
                )
            ]
        );
    }

    #[test]
    fn remote_agent_view_is_shown_while_an_archived_tab_is_active() {
        let (mut rt, _rx) = live();
        rt.state.active_tab = ActiveTab::Other(crate::state::WorkspaceTab::ArchivedAgent {
            agent_id: rt.state.selected_agent.clone(),
        });
        assert_eq!(shown(&rt.state), None);
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        assert!(matches!(
            shown(&rt.state),
            Some(ShownAgent {
                server_id: Some("remote"),
                agent_id: "agent-remote",
                remote: true
            })
        ));
    }

    #[test]
    fn refocus_refreshes_remote_agent_and_clears_new_attention() {
        let (mut rt, rx) = live();
        let mut view = remote_view("agent-remote", false);
        view.session.requires_attention = false;
        rt.state.remote_agent = Some(view);
        rt.update(|s, tx| window_focus(s, false, tx));
        while rx.try_recv().is_ok() {}
        rt.update(|s, tx| window_focus(s, true, tx));
        let mut request_id = None;
        for command in rx.try_iter() {
            if let BridgeCommand::FetchRemoteAgent {
                server_id,
                agent_id,
                request_id: id,
                before,
            } = command
            {
                assert_eq!(server_id, "remote");
                assert_eq!(agent_id, "agent-remote");
                assert!(before.is_none());
                request_id = Some(id);
            }
        }
        let request_id = request_id.expect("refocus re-reads the displayed remote agent");
        assert!(rt.state.remote_agent.as_ref().unwrap().loading);
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            request_id,
            Ok(crate::bridge::RemoteAgentPage {
                requires_attention: Some(true),
                attention_reason: Some("finished".into()),
                ..Default::default()
            }),
        );
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            commands.contains(&BridgeCommand::ClearRemoteAgentAttention {
                server_id: "remote".into(),
                agent_id: "agent-remote".into(),
            }),
            "{commands:?}"
        );
    }

    #[test]
    fn remote_agent_poll_refreshes_on_the_interval() {
        let (mut rt, rx) = live();
        rt.state.remote_agent = Some(remote_view("agent-remote", true));
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::Heartbeat(_))),
            "{commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "a read in flight is not repeated: {commands:?}"
        );
        rt.state.remote_agent.as_mut().unwrap().loading = false;
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "the heartbeat interval has not elapsed yet: {commands:?}"
        );
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let fetches: Vec<_> = rx
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::FetchRemoteAgent {
                    server_id,
                    agent_id,
                    request_id,
                    before,
                } => Some((server_id, agent_id, request_id, before)),
                _ => None,
            })
            .collect();
        assert_eq!(fetches.len(), 1, "{fetches:?}");
        assert_eq!(fetches[0].0, "remote");
        assert_eq!(fetches[0].1, "agent-remote");
        assert!(fetches[0].3.is_none());
        let view = rt.state.remote_agent.as_ref().unwrap();
        assert!(view.loading);
        assert_eq!(view.request_id, fetches[0].2);
    }

    #[test]
    fn remote_agent_poll_keeps_loaded_older_pages() {
        use crate::bridge::RemoteAgentPage;
        use crate::state::{TimelineEntry, TimelineKind, TimelinePosition};
        let entry = |id: &str, seq: u64, body: &str| TimelineEntry {
            id: id.into(),
            kind: TimelineKind::User,
            body: body.into(),
            position: Some(Box::new(TimelinePosition {
                epoch: "e".into(),
                seq,
                seq_end: seq,
                covers: vec![],
            })),
            ..Default::default()
        };
        let (mut rt, rx) = live();
        let tail_cursor = paseo_protocol::AgentTimelineCursor {
            epoch: "e".into(),
            seq: 2,
        };
        let mut view = remote_view("agent-remote", false);
        view.session.timeline = vec![entry("new", 2, "Latest")];
        view.start_cursor = Some(tail_cursor.clone());
        view.has_older = true;
        rt.state.remote_agent = Some(view);
        rt.update(|state, _| state.load_older_remote_agent("remote", "agent-remote"));
        let request_id = rx
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent {
                    request_id, before, ..
                } => {
                    assert_eq!(before.as_ref(), Some(&tail_cursor));
                    Some(request_id)
                }
                _ => None,
            })
            .expect("loads the older page");
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            request_id,
            Ok(RemoteAgentPage {
                reset: false,
                entries: vec![entry("old", 1, "Older")],
                start_cursor: Some(paseo_protocol::AgentTimelineCursor {
                    epoch: "e".into(),
                    seq: 1,
                }),
                has_older: false,
                ..Default::default()
            }),
        );
        let ids = |rt: &rune::Runtime<State>| {
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .session
                .timeline
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&rt), ["old", "new"]);
        assert!(rt.state.remote_agent.as_ref().unwrap().loaded_older);
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "the periodic re-read would discard the older page: {commands:?}"
        );
        assert_eq!(ids(&rt), ["old", "new"]);
    }

    #[test]
    fn remote_agent_poll_skips_refresh_while_live_and_falls_back_when_ended() {
        let (mut rt, rx) = live();
        let mut view = remote_view("agent-remote", false);
        view.live = true;
        rt.state.remote_agent = Some(view);
        rt.update(poll);
        while rx.try_recv().is_ok() {}
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "a live remote agent is not polled: {commands:?}"
        );
        // Returning to the window also leaves a live view to its subscription.
        rt.update(|s, tx| window_focus(s, false, tx));
        rt.update(|s, tx| window_focus(s, true, tx));
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "refocus does not re-read a live remote agent: {commands:?}"
        );
        // Once the live subscription ends, the periodic page read is the fallback.
        rt.state
            .apply_remote_agent_live_ended("remote", "agent-remote", "offline".into());
        assert!(!rt.state.remote_agent.as_ref().unwrap().live);
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let fetches: Vec<_> = rx
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::FetchRemoteAgent {
                    server_id,
                    agent_id,
                    before,
                    ..
                } => Some((server_id, agent_id, before)),
                _ => None,
            })
            .collect();
        assert_eq!(fetches, [("remote".into(), "agent-remote".into(), None)]);
    }

    #[test]
    fn remote_agent_poll_stops_after_terminal_error_but_keeps_unsupported_fallback() {
        let (mut rt, rx) = live();
        let mut view = remote_view("agent-remote", false);
        view.request_id = 1;
        rt.state.remote_agent = Some(view);
        rt.update(poll);
        while rx.try_recv().is_ok() {}
        // A terminal page error (the agent was deleted) stops the periodic re-read.
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            1,
            Err("Agent not found: gone".into()),
        );
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "a deleted agent is not polled: {commands:?}"
        );
        // Returning to the window does not restart the read either.
        rt.update(|s, tx| window_focus(s, false, tx));
        while rx.try_recv().is_ok() {}
        rt.update(|s, tx| window_focus(s, true, tx));
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "refocus does not re-read a deleted agent: {commands:?}"
        );

        // A terminal live-subscription end stops polling the same way.
        let mut view = remote_view("agent-remote", false);
        view.request_id = 2;
        rt.state.remote_agent = Some(view);
        rt.update(poll);
        while rx.try_recv().is_ok() {}
        rt.state.apply_remote_agent_live_ended(
            "remote",
            "agent-remote",
            "Agent not found: gone".into(),
        );
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. })),
            "a terminal live end stops the fallback polling: {commands:?}"
        );

        // Ending the live stream because the host lacks subscriptions keeps the fallback.
        let mut view = remote_view("agent-remote", false);
        view.request_id = 3;
        rt.state.remote_agent = Some(view);
        rt.update(poll);
        while rx.try_recv().is_ok() {}
        rt.state.apply_remote_agent_live_ended(
            "remote",
            "agent-remote",
            "このホストはリモートエージェントのライブ購読に対応していません".into(),
        );
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let fetches = rx
            .try_iter()
            .filter(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. }))
            .count();
        assert_eq!(
            fetches, 1,
            "an unsupported host still falls back to page reads"
        );
    }

    #[test]
    fn refocus_tail_refresh_after_older_pages_keeps_older_rows() {
        use crate::bridge::RemoteAgentPage;
        use crate::state::{TimelineEntry, TimelineKind, TimelinePosition};
        let entry = |id: &str, seq: u64, body: &str| TimelineEntry {
            id: id.into(),
            kind: TimelineKind::User,
            body: body.into(),
            position: Some(Box::new(TimelinePosition {
                epoch: "e".into(),
                seq,
                seq_end: seq,
                covers: vec![],
            })),
            ..Default::default()
        };
        let cursor = |seq: u64| paseo_protocol::AgentTimelineCursor {
            epoch: "e".into(),
            seq,
        };
        let (mut rt, rx) = live();
        let mut view = remote_view("agent-remote", false);
        view.session.timeline = vec![entry("old", 1, "Older"), entry("new", 2, "Latest")];
        view.start_cursor = Some(cursor(1));
        view.loaded_older = true;
        rt.state.remote_agent = Some(view);
        rt.update(|s, tx| window_focus(s, false, tx));
        while rx.try_recv().is_ok() {}
        rt.update(|s, tx| window_focus(s, true, tx));
        let request_id = rx
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent {
                    request_id, before, ..
                } => {
                    assert!(before.is_none());
                    Some(request_id)
                }
                _ => None,
            })
            .expect("refocus re-reads the latest page");
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            request_id,
            Ok(RemoteAgentPage {
                reset: false,
                entries: vec![
                    entry("new", 2, "Latest updated"),
                    entry("newer", 3, "Newest"),
                ],
                start_cursor: Some(cursor(2)),
                has_older: true,
                ..Default::default()
            }),
        );
        let ids = |rt: &rune::Runtime<State>| {
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .session
                .timeline
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&rt), ["old", "new", "newer"]);
        let view = rt.state.remote_agent.as_ref().unwrap();
        assert!(view.loaded_older);
        assert_eq!(view.start_cursor.as_ref().unwrap().seq, 1);
        assert!(!view.has_older);
        // Even a tail page without rows must not discard the loaded older rows.
        rt.update(|state, _| state.refresh_remote_agent("remote", "agent-remote"));
        let request_id = rx
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent { request_id, .. } => Some(request_id),
                _ => None,
            })
            .unwrap();
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            request_id,
            Ok(RemoteAgentPage {
                reset: false,
                ..Default::default()
            }),
        );
        assert_eq!(ids(&rt), ["old", "new", "newer"]);
    }

    #[test]
    fn remote_refresh_acknowledges_attention_while_shown_and_active() {
        let clear = BridgeCommand::ClearRemoteAgentAttention {
            server_id: "remote".into(),
            agent_id: "agent-remote".into(),
        };
        let (mut rt, rx) = live();
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        rt.update(poll);
        assert!(!rt.state.attention.pending_focus);
        while rx.try_recv().is_ok() {}
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let request_id = rx
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent { request_id, .. } => Some(request_id),
                _ => None,
            })
            .expect("the interval re-reads the shown agent");
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            request_id,
            Ok(crate::bridge::RemoteAgentPage {
                requires_attention: Some(true),
                attention_reason: Some("finished".into()),
                ..Default::default()
            }),
        );
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(commands.contains(&clear), "{commands:?}");

        // A permission prompt is not acknowledged by viewing.
        let (mut rt, rx) = live();
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        rt.update(poll);
        while rx.try_recv().is_ok() {}
        rt.state.attention.next = Some(Instant::now());
        rt.update(poll);
        let request_id = rx
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent { request_id, .. } => Some(request_id),
                _ => None,
            })
            .unwrap();
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            request_id,
            Ok(crate::bridge::RemoteAgentPage {
                requires_attention: Some(true),
                attention_reason: Some("permission".into()),
                ..Default::default()
            }),
        );
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(!commands.contains(&clear), "{commands:?}");
    }

    #[test]
    fn refocus_while_loading_schedules_one_refresh_after_the_read() {
        use crate::bridge::RemoteAgentPage;
        use crate::state::{TimelineEntry, TimelineKind, TimelinePosition};
        let entry = |id: &str, seq: u64, body: &str| TimelineEntry {
            id: id.into(),
            kind: TimelineKind::User,
            body: body.into(),
            position: Some(Box::new(TimelinePosition {
                epoch: "e".into(),
                seq,
                seq_end: seq,
                covers: vec![],
            })),
            ..Default::default()
        };
        let cursor = |seq: u64| paseo_protocol::AgentTimelineCursor {
            epoch: "e".into(),
            seq,
        };
        let ids = |rt: &rune::Runtime<State>| {
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .session
                .timeline
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        };
        let fetches = |rx: &Receiver<BridgeCommand>| -> Vec<(u64, Option<paseo_protocol::AgentTimelineCursor>)> {
            rx.try_iter()
                .filter_map(|command| match command {
                    BridgeCommand::FetchRemoteAgent {
                        request_id, before, ..
                    } => Some((request_id, before)),
                    _ => None,
                })
                .collect()
        };
        let (mut rt, rx) = live();
        let mut view = remote_view("agent-remote", false);
        view.session.timeline = vec![entry("new", 2, "Latest")];
        view.start_cursor = Some(cursor(2));
        view.has_older = true;
        rt.state.remote_agent = Some(view);
        rt.update(|state, _| state.load_older_remote_agent("remote", "agent-remote"));
        let older_id = fetches(&rx)
            .into_iter()
            .map(|(request_id, before)| {
                assert_eq!(before.as_ref(), Some(&cursor(2)));
                request_id
            })
            .next()
            .expect("loads the older page");
        // Refocus while the older page is in flight: the read is not repeated now, but one
        // refresh is queued behind it.
        rt.update(|s, tx| window_focus(s, false, tx));
        while rx.try_recv().is_ok() {}
        rt.update(|s, tx| window_focus(s, true, tx));
        assert!(
            fetches(&rx).is_empty(),
            "no immediate re-read while loading"
        );
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            older_id,
            Ok(RemoteAgentPage {
                reset: false,
                entries: vec![entry("old", 1, "Older")],
                start_cursor: Some(cursor(1)),
                has_older: false,
                ..Default::default()
            }),
        );
        let pending_fetches = fetches(&rx);
        assert_eq!(pending_fetches.len(), 1, "{pending_fetches:?}");
        assert!(pending_fetches[0].1.is_none());
        assert_eq!(ids(&rt), ["old", "new"]);
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            pending_fetches[0].0,
            Ok(RemoteAgentPage {
                reset: false,
                entries: vec![entry("new", 2, "Latest"), entry("newest", 3, "Newest")],
                start_cursor: Some(cursor(2)),
                has_older: true,
                ..Default::default()
            }),
        );
        assert_eq!(ids(&rt), ["old", "new", "newest"]);
        assert!(fetches(&rx).is_empty(), "the refresh is reserved only once");

        // A failed in-flight read also runs the queued refresh once.
        let view = rt.state.remote_agent.as_mut().unwrap();
        view.start_cursor = Some(cursor(1));
        view.has_older = true;
        rt.update(|state, _| state.load_older_remote_agent("remote", "agent-remote"));
        let older_id = fetches(&rx)
            .into_iter()
            .find_map(|(request_id, before)| before.is_some().then_some(request_id))
            .expect("loads the older page again");
        rt.update(|s, tx| window_focus(s, false, tx));
        while rx.try_recv().is_ok() {}
        rt.update(|s, tx| window_focus(s, true, tx));
        rt.state.apply_remote_agent(
            "remote".into(),
            "agent-remote".into(),
            older_id,
            Err("failed".into()),
        );
        let pending_fetches = fetches(&rx);
        assert_eq!(pending_fetches.len(), 1, "{pending_fetches:?}");
        assert!(pending_fetches[0].1.is_none());
        assert_eq!(ids(&rt), ["old", "new", "newest"]);
    }

    #[test]
    fn remote_refresh_queued_before_disconnect_runs_once_on_reconnect() {
        use crate::bridge::BridgeEvent;
        let (mut rt, rx) = live();
        let (events, events_rx) = channel();
        rt.state.bridge_events = Some(events_rx);
        rt.state.remote_agent = Some(remote_view("agent-remote", true));
        // Returning to the window while an older page is loading queues one refresh (#528).
        rt.update(|s, tx| window_focus(s, false, tx));
        while rx.try_recv().is_ok() {}
        rt.update(|s, tx| window_focus(s, true, tx));
        let fetches = |rx: &Receiver<BridgeCommand>| -> Vec<u64> {
            rx.try_iter()
                .filter_map(|command| match command {
                    BridgeCommand::FetchRemoteAgent { request_id, .. } => Some(request_id),
                    _ => None,
                })
                .collect()
        };
        assert!(
            fetches(&rx).is_empty(),
            "no immediate re-read while loading"
        );

        // The connection drops before the read is answered; the reservation survives (#547).
        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Disconnected {
                    reason: "lost".into(),
                },
            ))
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        assert!(!rt.state.remote_agent.as_ref().unwrap().loading);

        // The reconnect runs the reserved refresh exactly once.
        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Connected {
                    endpoint: "test".into(),
                },
            ))
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        assert_eq!(fetches(&rx).len(), 1);
        assert!(rt.state.remote_agent.as_ref().unwrap().loading);
        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Connected {
                    endpoint: "test".into(),
                },
            ))
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        assert!(fetches(&rx).is_empty(), "the refresh is reserved only once");
    }

    #[test]
    fn remote_agent_poll_skips_refresh_when_hidden_inactive_or_loading() {
        let (mut rt, rx) = live();
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        let refreshed = |rt: &mut rune::Runtime<State>, rx: &Receiver<BridgeCommand>| {
            rt.update(poll);
            rx.try_iter()
                .any(|command| matches!(command, BridgeCommand::FetchRemoteAgent { .. }))
        };
        // An inactive window does not re-read.
        rt.state.attention.visible = false;
        rt.state.attention.next = Some(Instant::now());
        assert!(!refreshed(&mut rt, &rx));
        // The remote view is only shown on the workspace page.
        rt.state.attention.visible = true;
        rt.state.page = Page::History;
        rt.state.attention.next = Some(Instant::now());
        assert!(!refreshed(&mut rt, &rx));
        // A read already in flight is not repeated.
        rt.state.page = Page::Workspace;
        rt.state.remote_agent.as_mut().unwrap().loading = true;
        rt.state.attention.next = Some(Instant::now());
        assert!(!refreshed(&mut rt, &rx));
        // Without a remote view there is nothing to re-read.
        rt.state.remote_agent = None;
        rt.state.attention.next = Some(Instant::now());
        assert!(!refreshed(&mut rt, &rx));
        // Shown, active and idle: the interval re-reads it.
        rt.state.attention.visible = true;
        rt.state.page = Page::Workspace;
        rt.state.remote_agent = Some(remote_view("agent-remote", false));
        rt.state.attention.next = Some(Instant::now());
        assert!(refreshed(&mut rt, &rx));
    }

    #[test]
    fn remote_agent_view_clears_displayed_agent_attention_once_ready() {
        let (mut rt, rx) = live();
        let mut view = remote_view("agent-remote", true);
        view.session.requires_attention = true;
        view.session.attention_reason = Some("finished".into());
        rt.state.remote_agent = Some(view);
        rt.update(poll);
        assert_eq!(heartbeat(&rx).focused_agent_id.0, None);
        assert!(matches!(
            rx.try_recv().unwrap(),
            BridgeCommand::RemoteHeartbeat {
                payload: Some(_),
                ..
            }
        ));
        rt.state.remote_agent.as_mut().unwrap().loading = false;
        rt.update(poll);
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::ClearRemoteAgentAttention {
                server_id: "remote".into(),
                agent_id: "agent-remote".into(),
            }
        );
        rt.update(poll);
        assert!(rx.try_recv().is_err());
        remote_cleared(
            &mut rt.state,
            "remote",
            "agent-remote",
            Ok(AttentionClear::Live),
        );
        let view = rt.state.remote_agent.as_ref().unwrap();
        assert!(!view.session.requires_attention);
        assert!(view.session.attention_reason.is_none());
        // A permission prompt is not cleared by viewing.
        let view = rt.state.remote_agent.as_mut().unwrap();
        view.session.requires_attention = true;
        view.session.attention_reason = Some("permission".into());
        remote_cleared(
            &mut rt.state,
            "remote",
            "agent-remote",
            Ok(AttentionClear::Live),
        );
        assert!(
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .session
                .requires_attention
        );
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
        state.attention.sink = Sink::Targeted(|title, body, target| {
            assert!(target.is_none());
            MESSAGES.lock().unwrap().push(format!("{title}/{body}"));
        });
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
        state.attention.sink = Sink::Targeted(|title, body, target| {
            let target = target.unwrap();
            let pairs = target.user_info().into_iter();
            let pairs: Vec<_> = pairs.map(|(key, value)| (key.to_owned(), value)).collect();
            assert_eq!(parse_target_user_info(&pairs).as_ref(), Some(target));
            let NotificationTarget::Plugin(target) = target else {
                panic!("{target:?}");
            };
            assert_eq!(target.server_id, "host");
            assert_eq!(
                target.data.as_ref().unwrap()["n"],
                serde_json::json!([1, "二"])
            );
            assert!(target.open.is_some());
            MESSAGES.lock().unwrap().push((title.into(), body.into()));
        });
        let mut payload: PluginNotificationPayload = serde_json::from_value(serde_json::json!({
            "pluginId": "example", "notificationId": "1", "title": " Hello ",
            "body": "本文", "shouldNotify": true, "serverId": "host",
            "open": {"type": "screen", "screenId": "home", "params": {"tab": " a "}},
            "data": {"n": [1, "二"]}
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
        state.attention.sink = Sink::Targeted(|title, body, _| {
            MESSAGES.lock().unwrap().push((title.into(), body.into()));
        });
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

    #[test]
    fn agent_attention_delivery_targets_clickable_agent() {
        use std::sync::Mutex;
        static MESSAGES: Mutex<Vec<(String, String, Option<NotificationTarget>)>> =
            Mutex::new(Vec::new());
        let mut state = State::default();
        state.settings.notifications.enabled = true;
        state.settings.notifications.events.agent_finished = true;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "host".into(),
            ..Default::default()
        });
        state.attention.sink = Sink::Targeted(|title, body, target| {
            MESSAGES
                .lock()
                .unwrap()
                .push((title.into(), body.into(), target.cloned()));
        });
        let event: AgentAttentionRequiredPayload = serde_json::from_value(serde_json::json!({
            "agentId": "agent-x", "reason": "finished",
            "timestamp": "2026-12-14T12:00:00Z", "shouldNotify": true
        }))
        .unwrap();
        deliver(&mut state, &event);
        assert_eq!(
            *MESSAGES.lock().unwrap(),
            [(
                "エージェントが完了しました".into(),
                "完了しました".into(),
                Some(NotificationTarget::Agent {
                    server_id: "host".into(),
                    agent_id: "agent-x".into(),
                })
            )]
        );
    }

    #[test]
    fn parses_click_user_info_target() {
        let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        assert_eq!(
            parse_target_user_info(&[
                pair("extra", "ignored"),
                pair("agentId", " agent-a "),
                pair("serverId", " host "),
            ]),
            Some(NotificationTarget::Agent {
                server_id: "host".into(),
                agent_id: "agent-a".into(),
            })
        );
        for pairs in [
            vec![pair("serverId", "host")],
            vec![pair("serverId", "host"), pair("agentId", "")],
        ] {
            let host = NotificationTarget::Host("host".into());
            assert_eq!(parse_target_user_info(&pairs), Some(host), "{pairs:?}");
        }
        for pairs in [
            vec![],
            vec![pair("agentId", "agent-a")],
            vec![pair("serverId", " "), pair("agentId", "agent-a")],
            vec![pair("other", "value")],
        ] {
            assert_eq!(parse_target_user_info(&pairs), None, "{pairs:?}");
        }
    }

    #[test]
    fn queued_notification_click_navigates_to_agent() {
        PENDING_CLICKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        clicked_pairs(&[
            ("serverId".into(), "host".into()),
            ("agentId".into(), "agent-review".into()),
        ]);
        let mut state = State::default();
        state.attention.enable_os_notifications();
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "host".into(),
            ..Default::default()
        });
        state.directory_loaded = true;
        state.page = Page::History;
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.update(|state, tx| {
            assert!(drain_click(state, tx));
        });
        assert_eq!(
            rt.state.pending_agent_link,
            Some(crate::internal_link::AgentLink {
                server_id: "host".into(),
                agent_id: "agent-review".into(),
            })
        );
        clicked_pairs(&[("other".into(), "host".into())]);
        rt.update(|state, tx| {
            assert!(!drain_click(state, tx));
        });
        crate::internal_link::resolve(&mut rt.state);
        assert_eq!(rt.state.page, Page::Workspace);
        assert_eq!(rt.state.selected_workspace, "ws-paseo");
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert!(rt.state.pending_agent_link.is_none());
        // One that names only the host shows it, wherever the app is.
        rt.update(|state, _| crate::state::open_settings(state));
        clicked_pairs(&[("serverId".into(), "host".into())]);
        rt.update(|state, tx| {
            assert!(drain_click(state, tx));
        });
        assert!(rt.state.pending_agent_link.is_none());
        assert_eq!(rt.state.page, Page::Workspace);

        let terminal = NotificationTarget::Terminal {
            server_id: "host".into(),
            workspace_id: "ws-paseo".into(),
            terminal_id: "term".into(),
        };
        let pairs: Vec<_> = terminal
            .user_info()
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        rt.state.page = Page::History;
        rt.state.directory_loaded = false;
        clicked_pairs(&pairs);
        rt.update(|state, tx| {
            assert!(drain_click(state, tx));
        });
        assert!(rt.state.pending_host_workspace.is_some());
        // The workspace directory arrives after the click that launched the app.
        rt.state.directory_loaded = true;
        rt.state.resolve_pending_host_workspace();
        assert_eq!(rt.state.page, Page::Workspace);
        assert_eq!(
            rt.state.active_tab,
            ActiveTab::Other(crate::state::WorkspaceTab::Terminal {
                terminal_id: "term".into()
            })
        );

        // A click that launched the app may be about a host that connects only later.
        rt.state.pending_host_workspace = Some(crate::state::PendingHostWorkspace {
            server_id: "peer".into(),
            workspace_id: "ws-peer".into(),
            file: None,
            terminal: Some("term".into()),
            project: None,
        });
        rt.state.server_info.as_mut().unwrap().features = ["connectedHosts".into()].into();
        rt.state.connected_hosts_loaded = false;
        rt.state.connected_hosts.clear();
        rt.state.follow_clicked_terminal();
        assert_eq!(crate::state::displayed_host_id(&rt.state), "host");
        rt.state.connected_hosts = vec![
            serde_json::from_value(serde_json::json!({
                "registrationId": "reg-peer", "serverId": "peer", "label": "peer",
                "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
                "status": "online", "targetDescription": "remote",
                "lastOnlineAt": null, "nextRetryAt": null, "error": null
            }))
            .unwrap(),
        ];
        rt.state.follow_clicked_terminal();
        assert_eq!(crate::state::displayed_host_id(&rt.state), "peer");
        assert!(rt.state.pending_host_workspace.is_some());
    }
}
