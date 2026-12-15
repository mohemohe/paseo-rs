//! Desktop alerts for changes in the live directory and pending requests.
use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use crate::state::{AgentSession, AgentStatus, State};

thread_local! {
    static FOCUSED: Cell<bool> = const { Cell::new(true) };
}

pub(crate) fn set_focused(focused: bool) {
    FOCUSED.set(focused);
}

struct AgentSnapshot {
    status: AgentStatus,
    running: bool,
    pending: HashSet<String>,
}

impl From<&AgentSession> for AgentSnapshot {
    fn from(agent: &AgentSession) -> Self {
        Self {
            status: agent.status,
            running: agent.turn_running(),
            pending: agent
                .pending_permissions
                .iter()
                .map(|p| p.id.clone())
                .collect(),
        }
    }
}

pub(crate) struct Snapshot(HashMap<String, AgentSnapshot>);

pub(crate) fn snapshot(state: &State) -> Option<Snapshot> {
    if !state.live_mode || FOCUSED.get() || !state.settings.notifications.enabled {
        return None;
    }
    Some(Snapshot(
        state
            .visible_workspaces()
            .flat_map(|w| &w.agents)
            .filter(|a| state.sidebar_layout.show_background || !a.background)
            .map(|a| (a.id.clone(), AgentSnapshot::from(a)))
            .collect(),
    ))
}

#[derive(Debug, PartialEq)]
enum Event {
    Permission,
    Error,
    Finished,
}

fn transitions<'a>(
    before: &'a AgentSnapshot,
    after: &'a AgentSession,
) -> impl Iterator<Item = Event> {
    let status = if after.status == AgentStatus::Error && before.status != AgentStatus::Error {
        Some(Event::Error)
    } else if before.running
        && before.status != AgentStatus::Error
        && after.status == AgentStatus::Idle
        && !after.turn_running()
    {
        // The desktop projection has no separate canceled lifecycle state.
        Some(Event::Finished)
    } else {
        None
    };
    after
        .pending_permissions
        .iter()
        .filter(|p| !before.pending.contains(&p.id))
        .map(|_| Event::Permission)
        .chain(status)
}

impl Snapshot {
    pub(crate) fn notify(self, state: &State) {
        self.deliver(state, post);
    }

    fn deliver(self, state: &State, mut sink: impl FnMut(&str, &str)) {
        let flags = &state.settings.notifications.events;
        let mut previous = self.0;
        for workspace in state.visible_workspaces() {
            for agent in &workspace.agents {
                if agent.background && !state.sidebar_layout.show_background {
                    continue;
                }
                // Initial directory hydration is not a transition.
                let Some(before) = previous.remove(&agent.id) else {
                    continue;
                };
                let title = if agent.title.trim().is_empty() {
                    &workspace.name
                } else {
                    &agent.title
                };
                for event in transitions(&before, agent) {
                    let body = match event {
                        Event::Permission if flags.agent_permission => "権限を要求しています",
                        Event::Error if flags.agent_error => "エラーが発生しました",
                        Event::Finished if flags.agent_finished => "完了しました",
                        _ => continue,
                    };
                    sink(title, body);
                }
            }
        }
    }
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
        assert!(!FOCUSED.get());
        rt.window_focus(true);
        rt.frame(0.0);
        assert!(FOCUSED.get());
    }

    #[test]
    fn running_transitions_exclude_errors_and_open_turns() {
        let mut agent = AgentSession {
            status: AgentStatus::Streaming,
            ..Default::default()
        };
        let before = AgentSnapshot::from(&agent);
        agent.status = AgentStatus::Idle;
        agent.turn_open = true;
        assert_eq!(transitions(&before, &agent).next(), None);
        agent.turn_open = false;
        assert!(transitions(&before, &agent).eq([Event::Finished]));
        agent.status = AgentStatus::Error;
        assert!(transitions(&before, &agent).eq([Event::Error]));
        assert_eq!(
            transitions(&AgentSnapshot::from(&agent), &agent).next(),
            None
        );
    }

    #[test]
    fn background_workspaces_only_contribute_notifications_when_shown() {
        let mut state = State::default();
        state.live_mode = true;
        state.settings.notifications.enabled = true;
        state.workspaces[0].background = true;
        let id = state.workspaces[0].agents[0].id.clone();
        set_focused(false);
        assert!(!snapshot(&state).unwrap().0.contains_key(&id));
        state.sidebar_layout.show_background = true;
        assert!(snapshot(&state).unwrap().0.contains_key(&id));
        set_focused(true);
    }

    #[test]
    fn background_live_only_and_pending_id_deduplication() {
        let mut state = State::default();
        set_focused(false);
        assert!(snapshot(&state).is_none());
        state.live_mode = true;
        state.settings.notifications.enabled = false;
        assert!(snapshot(&state).is_none());
        state.settings.notifications.enabled = true;
        set_focused(true);
        assert!(snapshot(&state).is_none());
        set_focused(false);
        let request = crate::state::sample_permission(&state);
        let before = snapshot(&state).unwrap();
        let muted = snapshot(&state).unwrap();
        state.upsert_live_permission(&request.agent_id, &request);
        let mut messages = Vec::new();
        let mut sink = |_: &str, body: &str| messages.push(body.to_owned());
        state.settings.notifications.events.agent_permission = false;
        muted.deliver(&state, &mut sink);
        // Replaying the same id must stay silent even after re-enabling.
        let repeated = snapshot(&state).unwrap();
        state.settings.notifications.events.agent_permission = true;
        before.deliver(&state, &mut sink);
        state.upsert_live_permission(&request.agent_id, &request);
        repeated.deliver(&state, &mut sink);
        set_focused(true);
        assert_eq!(messages, ["権限を要求しています"]);
    }
}
