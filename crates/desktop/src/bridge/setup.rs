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
    RunResult(String, Option<String>),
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
        directory: &mut DirectoryState,
        waker: &BridgeWaker,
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
                let request = workspace_setup_run_request(id, &w);
                directory.setup_runs.insert(
                    id.clone(),
                    (w, time::Instant::now() + DEFAULT_REQUEST_TIMEOUT),
                );
                request
            }
            Self::Run(w) => {
                directory.setup_update(
                    SetupUpdate::RunResult(
                        w,
                        Some("ワークスペースのセットアップに失敗しました".into()),
                    ),
                    waker,
                );
                return None;
            }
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

    pub(super) fn reject_setup_run(
        &mut self,
        error: &paseo_client::ClientError,
        waker: &BridgeWaker,
    ) -> bool {
        use paseo_client::ClientError;
        let (ClientError::Rpc {
            request_id,
            message,
            ..
        }
        | ClientError::InvalidResponse {
            request_id,
            message,
            ..
        }) = error
        else {
            return false;
        };
        let Some((workspace, _)) = self.setup_runs.remove(request_id) else {
            return false;
        };
        self.setup_update(
            SetupUpdate::RunResult(workspace, Some(message.clone())),
            waker,
        );
        true
    }

    pub(super) fn expire_setup_runs(&mut self, now: time::Instant, waker: &BridgeWaker) {
        for (_, (workspace, _)) in self
            .setup_runs
            .extract_if(.., |_, (_, deadline)| now >= *deadline)
        {
            if let Some(reply) = &self.setup_reply {
                reply.clone().send(SetupUpdate::RunResult(
                    workspace,
                    Some("セットアップ要求がタイムアウトしました".into()),
                ));
                waker();
            }
        }
    }

    pub(super) fn disconnect_setup_runs(&mut self, exit: &LoopExit, waker: &BridgeWaker) {
        for (_, (workspace, _)) in std::mem::take(&mut self.setup_runs) {
            let reason = match exit {
                LoopExit::Disconnected(reason) => reason.clone(),
                _ => "ホストとの接続が切れました".into(),
            };
            self.setup_update(SetupUpdate::RunResult(workspace, Some(reason)), waker);
        }
    }

    pub(super) fn setup_message(
        &mut self,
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
                let Some((workspace, _)) = self.setup_runs.remove(&p.request_id) else {
                    return true;
                };
                SetupUpdate::RunResult(workspace, p.error.as_option().cloned())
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
        self.setup_update(update, waker);
        true
    }

    fn setup_update(&self, update: SetupUpdate, waker: &BridgeWaker) {
        if let Some(reply) = &self.setup_reply {
            reply.clone().send(update);
            waker();
        }
    }
}

#[cfg(test)]
mod desktop_setup {
    use super::*;

    #[test]
    fn run_rejection_timeout_and_disconnect_are_correlated() {
        let subscribe = SubscribeRequest {
            subscription_id: None,
        };
        let mut directory = DirectoryState::new(
            DirectorySubscription::requested("workspaces".into(), &subscribe),
            DirectorySubscription::requested("agents".into(), &subscribe),
        );
        let (reply, updates) = ProjectReply::channel();
        directory.setup_reply = Some(reply);
        let waker: BridgeWaker = Arc::new(|| {});
        let now = time::Instant::now();
        directory
            .setup_runs
            .insert("first".into(), ("a".into(), now));
        directory
            .setup_runs
            .insert("second".into(), ("b".into(), now));
        let rejection = |id: &str| paseo_client::ClientError::Rpc {
            request_id: id.into(),
            request_type: Some("workspace.setup.run.request".into()),
            code: None,
            message: "Permission denied".into(),
        };
        assert!(!directory.reject_setup_run(&rejection("other"), &waker));
        assert!(directory.reject_setup_run(&rejection("second"), &waker));
        assert_eq!(
            updates.try_recv().unwrap(),
            SetupUpdate::RunResult("b".into(), Some("Permission denied".into()))
        );
        directory.expire_setup_runs(now, &waker);
        assert!(matches!(updates.try_recv(), Ok(SetupUpdate::RunResult(id, Some(_))) if id == "a"));
        directory
            .setup_runs
            .insert("retry".into(), ("a".into(), now));
        let late = serde_json::from_value(serde_json::json!({
            "type":"workspace.setup.run.response",
            "payload":{"requestId":"first","workspaceId":"a","started":true,"error":null}
        }))
        .unwrap();
        directory.setup_message(&late, &std::sync::mpsc::channel().0, &waker);
        assert!(updates.try_recv().is_err());
        directory.disconnect_setup_runs(&LoopExit::Disconnected("lost".into()), &waker);
        assert_eq!(
            updates.try_recv().unwrap(),
            SetupUpdate::RunResult("a".into(), Some("lost".into()))
        );
    }
}
