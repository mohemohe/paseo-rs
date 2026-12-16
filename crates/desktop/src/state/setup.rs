use super::*;
use crate::bridge::{ProjectReply, SetupCommand, SetupUpdate};
use paseo_protocol::{WorkspaceScript, WorkspaceSetupSnapshot};

#[derive(Default)]
pub struct SetupState {
    pub snapshots: BTreeMap<String, WorkspaceSetupSnapshot>,
    pub scripts: BTreeMap<String, Vec<WorkspaceScript>>,
    pub(crate) expanded: BTreeMap<(String, u64), bool>,
    pub(crate) pending_runs: BTreeSet<String>,
    pub(crate) run_errors: BTreeMap<String, String>,
    status: BTreeSet<String>,
    observed: BTreeSet<String>,
    updates: Option<Receiver<SetupUpdate>>,
}

impl SetupState {
    fn apply(&mut self, update: SetupUpdate) {
        match update {
            SetupUpdate::Descriptor(id, status, scripts) => {
                if status {
                    self.status.insert(id.clone());
                } else {
                    self.status.remove(&id);
                }
                self.scripts.insert(id, scripts);
            }
            SetupUpdate::Snapshot(id, Some(snapshot)) => {
                self.snapshots.insert(id, snapshot);
            }
            SetupUpdate::Snapshot(id, None) => {
                self.snapshots.remove(&id);
            }
            SetupUpdate::RunResult(id, error) => {
                self.pending_runs.remove(&id);
                if let Some(error) = error {
                    self.run_errors.insert(id, error);
                } else {
                    self.run_errors.remove(&id);
                }
            }
            SetupUpdate::Scripts(id, scripts) => {
                self.scripts.insert(id, scripts);
            }
            SetupUpdate::Script(id, script) => {
                let scripts = self.scripts.entry(id).or_default();
                if let Some(old) = scripts
                    .iter_mut()
                    .find(|s| s.script_name == script.script_name)
                {
                    *old = script;
                } else {
                    scripts.push(script);
                }
            }
        }
    }
}

impl State {
    pub(crate) fn show_setup(&self, w: &Workspace) -> bool {
        w.kind == WorkspaceKind::Worktree
            || self.setup.status.contains(&w.id)
            || self.setup.snapshots.contains_key(&w.id)
    }

    pub(crate) fn workspace_scripts(&self) -> Option<&[WorkspaceScript]> {
        if !self.host_supports("workspaceScriptManagement") {
            return None;
        }
        self.setup
            .scripts
            .get(&self.selected_workspace)
            .filter(|s| !s.is_empty())
            .map(Vec::as_slice)
    }

    pub(super) fn watch_setup(&mut self) {
        let Some(commands) = &self.bridge_commands else {
            return;
        };
        let (reply, rx) = ProjectReply::channel();
        if commands.send(BridgeCommand::WatchSetup(reply)).is_ok() {
            self.setup = SetupState {
                updates: Some(rx),
                ..Default::default()
            };
        }
    }

    pub(crate) fn poll_setup(&mut self) -> bool {
        let mut changed = false;
        while let Some(rx) = &self.setup.updates {
            match rx.try_recv() {
                Ok(update) => self.setup.apply(update),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Commands queued just before disconnect may never reach the socket.
                    self.setup.updates = None;
                    for id in std::mem::take(&mut self.setup.pending_runs) {
                        self.setup.apply(SetupUpdate::RunResult(
                            id,
                            Some(tr(self.settings.lang(), "ホストとの接続が切れました").into()),
                        ));
                    }
                }
            }
            changed = true;
        }
        // Restored tabs and reconnects also need a subscription on the new socket.
        if self.selected_workspace_layout().is_some_and(|layout| {
            layout.panes().any(|(pane, _)| {
                matches!(
                    pane.selected,
                    Some(WorkspaceTabSlot::Other(WorkspaceTab::Setup))
                )
            })
        }) {
            self.observe_setup();
        }
        changed
    }

    fn observe_setup(&mut self) {
        let id = &self.selected_workspace;
        if !self.setup.observed.contains(id)
            && send_host_command(
                self,
                BridgeCommand::Setup(SetupCommand::Observe(id.clone())),
            )
        {
            self.setup.observed.insert(id.clone());
        }
    }

    pub(crate) fn setup_action(&mut self, command: SetupCommand) {
        if let SetupCommand::Run(id) = command {
            if !self.setup.pending_runs.insert(id.clone()) {
                return;
            }
            self.setup.run_errors.remove(&id);
            if !send_host_command(self, BridgeCommand::Setup(SetupCommand::Run(id.clone()))) {
                self.setup.apply(SetupUpdate::RunResult(
                    id,
                    Some(tr(self.settings.lang(), "ホストが接続されていません").into()),
                ));
            }
        } else if !send_host_command(self, BridgeCommand::Setup(command)) && self.live_mode {
            crate::sidebar_archive::toast(
                self,
                tr(self.settings.lang(), "ホストが接続されていません"),
            );
        }
    }
}

pub(crate) fn open_setup_tab(state: &mut State) {
    open_workspace_tab(state, WorkspaceTab::Setup);
    state.observe_setup();
}

#[cfg(test)]
mod desktop_setup {
    use super::*;
    use paseo_protocol::WorkspaceScriptLifecycle;
    #[test]
    fn setup_tab_and_snapshots() {
        let mut state = State::default();
        let id = state.selected_workspace.clone();
        open_setup_tab(&mut state);
        open_setup_tab(&mut state);
        assert_eq!(state.active_tab, ActiveTab::Other(WorkspaceTab::Setup));
        for status in ["running", "completed"] {
            let snapshot=serde_json::from_value(serde_json::json!({"status":status,"error":null,"detail":{"type":"worktree_setup","worktreePath":"/repo","branchName":"topic","commands":[],"log":status}})).unwrap();
            state
                .setup
                .apply(SetupUpdate::Snapshot(id.clone(), Some(snapshot)));
            assert_eq!(state.setup.snapshots[&id].detail.log, status);
        }
        close_workspace_tab(&mut state, &WorkspaceTab::Setup);
        assert!(
            !state
                .selected_workspace_tabs()
                .contains(&WorkspaceTabSlot::Other(WorkspaceTab::Setup))
        );
        state.setup.apply(SetupUpdate::Snapshot(id.clone(), None));
        assert!(!state.setup.snapshots.contains_key(&id));
    }

    #[test]
    fn run_waits_for_response_and_allows_retry() {
        let mut state = State::default();
        let id = state.selected_workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.connection = ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.setup_action(SetupCommand::Run(id.clone()));
        state.setup_action(SetupCommand::Run(id.clone()));
        assert!(matches!(rx.try_recv(), Ok(BridgeCommand::Setup(SetupCommand::Run(w))) if w == id));
        assert!(rx.try_recv().is_err());
        assert!(state.setup.pending_runs.contains(&id));
        let (reply, updates) = ProjectReply::channel();
        state.setup.updates = Some(updates);
        reply.clone().send(SetupUpdate::RunResult(
            id.clone(),
            Some("cannot write metadata".into()),
        ));
        assert!(state.poll_setup());
        assert!(!state.setup.pending_runs.contains(&id));
        assert_eq!(state.setup.run_errors[&id], "cannot write metadata");
        state.setup_action(SetupCommand::Run(id.clone()));
        assert!(!state.setup.run_errors.contains_key(&id));
        drop(reply);
        assert!(state.poll_setup());
        assert!(!state.setup.pending_runs.contains(&id));
        assert_eq!(state.setup.run_errors[&id], "ホストとの接続が切れました");
        state.setup_action(SetupCommand::Run(id.clone()));
        state.setup.apply(SetupUpdate::RunResult(id.clone(), None));
        assert!(!state.setup.pending_runs.contains(&id));
    }

    #[test]
    fn scripts_follow_host_and_pushes() {
        let mut state = State::default();
        let id = state.selected_workspace.clone();
        let script:WorkspaceScript=serde_json::from_value(serde_json::json!({"scriptName":"web","hostname":"localhost","port":null,"health":null,"lifecycle":"stopped"})).unwrap();
        state.setup.apply(SetupUpdate::Descriptor(
            id.clone(),
            true,
            vec![script.clone()],
        ));
        assert!(state.workspace_scripts().is_none());
        state.server_info = Some(ServerInfoView {
            features: ["workspaceScriptManagement".into()].into(),
            ..Default::default()
        });
        assert_eq!(
            state.workspace_scripts().unwrap()[0].lifecycle,
            WorkspaceScriptLifecycle::Stopped
        );
        state.setup.apply(SetupUpdate::Scripts(
            id,
            vec![WorkspaceScript {
                lifecycle: WorkspaceScriptLifecycle::Running,
                ..script
            }],
        ));
        assert_eq!(
            state.workspace_scripts().unwrap()[0].lifecycle,
            WorkspaceScriptLifecycle::Running
        );
    }
}
