use super::*;
use paseo_protocol::{WorkspaceScript, WorkspaceSetupSnapshot};

#[derive(Clone, Debug, PartialEq)]
pub enum SetupCommand {
    Observe(String),
    Run(String),
    List(String),
    Start(String, String),
    Stop(String, String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetupUpdate {
    Descriptor(String, bool, Vec<WorkspaceScript>),
    Snapshot(String, Option<WorkspaceSetupSnapshot>),
    Scripts(String, Vec<WorkspaceScript>),
    Script(String, WorkspaceScript),
}

pub(super) fn supports(client: &DaemonClient, key: &str) -> bool {
    client
        .server_info()
        .features
        .as_ref()
        .and_then(|f| f.get(key))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

impl SetupCommand {
    pub(super) fn request(
        self,
        client: &DaemonClient,
        observed: &mut BTreeSet<String>,
    ) -> Option<SessionInboundMessage> {
        use paseo_client::*;
        let id = &new_request_id();
        Some(match self {
            Self::Observe(w)
                if supports(client, "workspaceSetupObservation") && observed.insert(w.clone()) =>
            {
                workspace_setup_subscribe_request(id, &w)
            }
            Self::Observe(w) => workspace_setup_status_request(id, &w),
            Self::Run(w) if supports(client, "workspaceSetupRun") => {
                workspace_setup_run_request(id, &w)
            }
            Self::Run(_) => return None,
            _ if !supports(client, "workspaceScriptManagement") => return None,
            Self::List(w) => workspace_script_list_request(id, &w),
            Self::Start(w, n) => workspace_script_start_request(id, &w, &n),
            Self::Stop(w, n) => workspace_script_stop_request(id, &w, &n),
        })
    }
}

impl DirectoryState {
    pub(super) fn setup_descriptor(&self, w: &WorkspaceDescriptor, waker: &BridgeWaker) {
        if let Some(reply) = &self.setup_reply {
            reply.clone().send(SetupUpdate::Descriptor(
                w.id.clone(),
                w.setup_status.as_value().is_some(),
                w.scripts.clone(),
            ));
            waker();
        }
    }

    pub(super) fn setup_message(
        &self,
        msg: &SessionOutboundMessage,
        events: &Sender<BridgeEvent>,
        waker: &BridgeWaker,
    ) -> bool {
        use SessionOutboundMessage::*;
        let update = match msg {
            WorkspaceSetupStatusResponse { payload: p } => {
                SetupUpdate::Snapshot(p.workspace_id.clone(), p.snapshot.as_option().cloned())
            }
            WorkspaceSetupSubscribeResponse { payload: p } => {
                SetupUpdate::Snapshot(p.workspace_id.clone(), p.snapshot.as_option().cloned())
            }
            WorkspaceSetupProgress { payload: p } => {
                SetupUpdate::Snapshot(p.workspace_id.clone(), Some(p.snapshot.clone()))
            }
            WorkspaceSetupRunResponse { payload: p } => {
                if let Some(error) = p.error.as_option() {
                    emit(events, waker, tab_error(error.clone()));
                }
                return true;
            }
            ScriptStatusUpdate { payload: p } => {
                SetupUpdate::Scripts(p.workspace_id.clone(), p.scripts.clone())
            }
            WorkspaceScriptListResponse { payload: p }
            | WorkspaceScriptStartResponse { payload: p }
            | WorkspaceScriptStopResponse { payload: p } => {
                if let Some(error) = p.error.as_option() {
                    emit(events, waker, tab_error(error.clone()));
                    return true;
                }
                if let Some(scripts) = &p.scripts {
                    SetupUpdate::Scripts(p.workspace_id.clone(), scripts.clone())
                } else if let Some(script) = p.script.as_value() {
                    SetupUpdate::Script(p.workspace_id.clone(), script.clone())
                } else {
                    return true;
                }
            }
            _ => return false,
        };
        if let Some(reply) = &self.setup_reply {
            reply.clone().send(update);
            waker();
        }
        true
    }
}
