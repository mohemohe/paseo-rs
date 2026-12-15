//! Provider session discovery and immediate import on the connected host.
use crate::bridge::BridgeCommand;
use crate::state::{Page, State, select_agent};
use paseo_protocol::{
    FetchRecentProviderSessionsOptions, FetchRecentProviderSessionsResponsePayload,
    ImportAgentOptions, PageLimit, RecentProviderSessionDescriptor, RecentProviderSessionError,
};
use rune::{TextEdit, Tx};
use std::time::{Duration, Instant};

pub(crate) const TITLE: &str = "セッションをインポート";
const LIMITS: [u32; 4] = [15, 45, 90, 200];
const DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(PartialEq, Eq)]
pub(crate) enum ImportSessionSource {
    Workspace,
    CommandCenter,
    NewWorkspace,
}

#[derive(Default)]
pub(crate) struct ImportSession {
    pub workspace: Option<(String, String)>,
    pub scoped: bool,
    pub new_workspace: bool,
    pub query: TextEdit,
    pub loading: bool,
    pub failed_list: bool,
    pub failed_import: bool,
    pub pending: Option<usize>,
    pub entries: Vec<RecentProviderSessionDescriptor>,
    pub errors: Vec<RecentProviderSessionError>,
    pub filtered: u64,
    pub more: bool,
    pub page: usize,
    pub due: Option<Instant>,
}

impl State {
    pub(crate) fn open_import_session(&mut self, source: ImportSessionSource) {
        if self.import_session.is_some() {
            return;
        }
        let workspace = self
            .selected_workspace()
            .filter(|_| source == ImportSessionSource::Workspace)
            .map(|ws| (ws.id.clone(), ws.path.clone()));
        self.import_session = Some(ImportSession {
            scoped: workspace.is_some(),
            workspace,
            new_workspace: source == ImportSessionSource::NewWorkspace,
            ..Default::default()
        });
        request(self);
    }
}

pub(crate) fn close(state: &mut State) {
    if state
        .import_session
        .as_ref()
        .is_some_and(|s| s.pending.is_none())
    {
        state.import_session = None;
    }
}

pub(crate) fn disconnected(state: &mut State) {
    state.import_generation += 1;
    state.import_supported = false;
    state.import_search = false;
    state.imported_agent = None;
    if let Some(s) = &mut state.import_session {
        s.pending = None;
        s.due = None;
        s.loading = false;
        s.entries.clear();
    }
}

fn request(state: &mut State) {
    if !state.is_connected() || !state.import_supported {
        return;
    }
    let Some(s) = state
        .import_session
        .as_mut()
        .filter(|s| s.pending.is_none())
    else {
        return;
    };
    state.import_generation += 1;
    s.due = None;
    s.more = false;
    s.failed_import = false;
    s.errors.clear();
    s.filtered = 0;
    let query = s.query.text.trim();
    let options = FetchRecentProviderSessionsOptions {
        cwd: s
            .workspace
            .as_ref()
            .filter(|_| s.scoped)
            .map(|(_, cwd)| cwd.clone()),
        query: (state.import_search && !query.is_empty()).then(|| query.to_owned()),
        limit: Some(PageLimit::new(LIMITS[s.page]).unwrap()),
        ..Default::default()
    };
    s.loading = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::ListImportSessions {
                generation: state.import_generation,
                options,
            })
            .is_ok()
    });
    s.failed_list = !s.loading;
}

pub(crate) fn refresh(state: &mut State, _: &mut Tx) {
    request(state);
}

pub(crate) fn toggle_scope(state: &mut State, _: &mut Tx) {
    let Some(s) = state
        .import_session
        .as_mut()
        .filter(|s| s.pending.is_none() && s.workspace.is_some())
    else {
        return;
    };
    s.scoped = !s.scoped;
    s.page = 0;
    s.entries.clear();
    request(state);
}

pub(crate) fn load_more(state: &mut State, _: &mut Tx) {
    let Some(s) = state
        .import_session
        .as_mut()
        .filter(|s| s.pending.is_none() && s.more && s.page + 1 < LIMITS.len())
    else {
        return;
    };
    s.page += 1;
    request(state);
}

pub(crate) fn query_changed(state: &mut State, tx: &mut Tx) {
    let Some(s) = state
        .import_session
        .as_mut()
        .filter(|s| s.pending.is_none())
    else {
        return;
    };
    // Invalidate the previous response even during the debounce interval.
    state.import_generation += 1;
    s.page = 0;
    s.entries.clear();
    s.errors.clear();
    s.failed_list = false;
    s.failed_import = false;
    s.loading = true;
    s.more = false;
    s.due = Some(Instant::now() + DEBOUNCE);
    tx.wake_after(DEBOUNCE);
}

pub(crate) fn poll(state: &mut State, tx: &mut Tx) -> bool {
    let Some(due) = state.import_session.as_ref().and_then(|s| s.due) else {
        return false;
    };
    if let Some(delay) = due.checked_duration_since(Instant::now()) {
        tx.wake_after(delay);
        return false;
    }
    request(state);
    true
}

pub(crate) fn listed(
    state: &mut State,
    generation: u64,
    result: Result<FetchRecentProviderSessionsResponsePayload, String>,
) {
    let Some(s) = &mut state.import_session else {
        return;
    };
    if state.import_generation != generation || !s.loading || s.due.is_some() {
        return;
    }
    s.loading = false;
    let Ok(response) = result else {
        s.failed_list = true;
        return;
    };
    s.errors = response.provider_errors.unwrap_or_default();
    s.filtered = response.filtered_already_imported_count.unwrap_or_default();
    s.entries = response.entries;
    s.more = s.page + 1 < LIMITS.len() && s.entries.len() >= LIMITS[s.page] as usize;
}

fn options_for(s: &ImportSession, entry: &RecentProviderSessionDescriptor) -> ImportAgentOptions {
    let workspace_id = s
        .workspace
        .as_ref()
        .filter(|(_, cwd)| {
            !s.new_workspace
                && (s.scoped || cwd.trim_end_matches('/') == entry.cwd.trim_end_matches('/'))
        })
        .map(|(id, _)| id.clone());
    ImportAgentOptions {
        provider_id: Some(entry.provider_id.clone()),
        provider_handle_id: Some(entry.provider_handle_id.clone()),
        cwd: Some(entry.cwd.clone()),
        workspace_id,
        new_workspace: s.new_workspace.then_some(true),
        ..Default::default()
    }
}

pub(crate) fn select(state: &mut State, _: &mut Tx, index: usize) {
    if !state.is_connected() || !state.import_supported {
        return;
    }
    let Some(s) = state
        .import_session
        .as_mut()
        .filter(|s| !s.loading && s.pending.is_none())
    else {
        return;
    };
    let Some(entry) = s.entries.get(index) else {
        return;
    };
    state.import_generation += 1;
    let command = BridgeCommand::ImportSession {
        generation: state.import_generation,
        options: options_for(s, entry),
    };
    s.failed_import = !state
        .bridge_commands
        .as_ref()
        .is_some_and(|sender| sender.send(command).is_ok());
    s.pending = (!s.failed_import).then_some(index);
}

pub(crate) fn imported(state: &mut State, generation: u64, result: Result<String, String>) {
    let Some(s) = &mut state.import_session else {
        return;
    };
    if generation != state.import_generation || s.pending.take().is_none() {
        return;
    }
    match result {
        Err(_) => s.failed_import = true,
        Ok(id) => {
            state.import_session = None;
            state.imported_agent = Some(id);
            focus_imported(state);
        }
    }
}

// Directory upserts and the import RPC travel on independent connections.
pub(crate) fn focus_imported(state: &mut State) {
    let Some(id) = &state.imported_agent else {
        return;
    };
    if let Some(ws) = state
        .workspaces
        .iter()
        .find(|ws| ws.agents.iter().any(|a| a.id == *id))
    {
        let workspace_id = ws.id.clone();
        let agent_id = state.imported_agent.take().unwrap();
        state.page = Page::Workspace;
        select_agent(state, &workspace_id, &agent_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    use std::sync::mpsc::{Receiver, channel};

    fn setup() -> (Runtime<State>, Receiver<BridgeCommand>) {
        let mut state = State::default();
        crate::import_session_view::scene(&mut state);
        let (sender, receiver) = channel();
        state.bridge_commands = Some(sender);
        (
            Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.)),
            receiver,
        )
    }

    fn list(rx: &Receiver<BridgeCommand>) -> (u64, FetchRecentProviderSessionsOptions) {
        let BridgeCommand::ListImportSessions {
            generation,
            options,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected listing")
        };
        (generation, options)
    }

    #[test]
    fn stale_queries_debounce_and_limits_reset() {
        let (mut rt, rx) = setup();
        let entry = rt.state.import_session.as_ref().unwrap().entries[0].clone();
        rt.update(refresh);
        let (old, options) = list(&rx);
        assert_eq!(options.cwd.as_ref(), Some(&entry.cwd));
        rt.update(|state, tx| {
            state.import_session.as_mut().unwrap().query.text = "  search  ".into();
            let before = Instant::now();
            query_changed(state, tx);
            assert!(
                state.import_session.as_ref().unwrap().due.unwrap()
                    >= before + Duration::from_millis(200)
            );
            assert!(!poll(state, tx));
            listed(state, old, Err("late".into()));
            assert!(!state.import_session.as_ref().unwrap().failed_list);
            assert!(rx.try_recv().is_err());
            state.import_session.as_mut().unwrap().due =
                Some(Instant::now() - Duration::from_millis(1));
            assert!(poll(state, tx));
        });
        for limit in [15, 45, 90, 200] {
            let (generation, options) = list(&rx);
            assert_eq!(options.limit.unwrap().get(), limit);
            assert_eq!(options.query.as_deref(), Some("search"));
            listed(&mut rt.state, old, Err("late".into()));
            assert!(rt.state.import_session.as_ref().unwrap().loading);
            listed(
                &mut rt.state,
                generation,
                Ok(FetchRecentProviderSessionsResponsePayload {
                    request_id: "list".into(),
                    entries: vec![entry.clone(); limit as usize],
                    filtered_already_imported_count: None,
                    provider_errors: None,
                }),
            );
            rt.update(load_more);
        }
        assert!(rx.try_recv().is_err());
        rt.update(toggle_scope);
        let (_, options) = list(&rx);
        assert!(options.cwd.is_none());
        assert_eq!(options.limit.unwrap().get(), 15);
    }

    #[test]
    fn double_click_and_retry_after_failure() {
        let (mut rt, rx) = setup();
        rt.update(|state, tx| {
            select(state, tx, 0);
            select(state, tx, 1);
        });
        let BridgeCommand::ImportSession { generation, .. } = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(rx.try_recv().is_err());
        assert_eq!(rt.state.import_session.as_ref().unwrap().pending, Some(0));
        imported(&mut rt.state, generation, Err("failed".into()));
        assert!(rt.state.import_session.as_ref().unwrap().failed_import);
        rt.update(|state, tx| select(state, tx, 1));
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::ImportSession { .. })
        ));
        assert_eq!(rt.state.import_session.as_ref().unwrap().pending, Some(1));
    }

    #[test]
    fn targets_preserve_scoped_aliases_and_compare_host_wide_paths() {
        let (mut rt, _) = setup();
        let s = rt.state.import_session.as_mut().unwrap();
        let entry = &s.entries[0].clone();
        s.workspace = Some(("id".into(), "/alias".into()));
        assert_eq!(options_for(s, entry).workspace_id.as_deref(), Some("id"));
        s.scoped = false;
        assert_eq!(options_for(s, entry).workspace_id, None);
        s.workspace = Some(("id".into(), format!("{}/", entry.cwd)));
        assert_eq!(options_for(s, entry).workspace_id.as_deref(), Some("id"));
        s.new_workspace = true;
        let options = options_for(s, entry);
        assert_eq!(options.new_workspace, Some(true));
        assert_eq!(options.workspace_id, None);
        s.workspace = None;
        s.new_workspace = false;
        assert_eq!(options_for(s, entry).workspace_id, None);
        assert_eq!(options_for(s, entry).new_workspace, None);
    }
}
