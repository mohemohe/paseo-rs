//! Workspace operations multiplexed on the directory connection. Sending never waits for a
//! response, including preflights and archives in a selection. Archive has no client timeout.

use paseo_client::{
    DaemonClient, archive_workspace_request, checkout_status_request,
    workspace_archive_inspect_request, workspace_archive_undo_request,
    workspace_clear_attention_request, workspace_label_assignment_set_request,
    workspace_label_delete_inspect_request, workspace_label_delete_request,
    workspace_label_update_request, workspace_mark_unread_request, workspace_title_set_request,
};
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WorkspaceIds, WorkspaceLabelColor,
    WorkspaceLabelDefinition,
};

use super::BridgeEvent;
use crate::archive_warnings::ArchiveWarnings;
use crate::i18n::{Lang, tr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabelOperation {
    Update {
        new_name: Option<String>,
        color: Option<WorkspaceLabelColor>,
    },
    Inspect,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceAction {
    ManageLabel {
        name: String,
        operation: LabelOperation,
    },
    Rename {
        workspace_id: String,
        title: String,
    },
    Read {
        workspace_id: String,
        unread: bool,
    },
    Label {
        workspace_id: String,
        label: WorkspaceLabelDefinition,
        assigned: bool,
    },
    Preflight {
        /// Local correlation key echoed unchanged, never sent to the daemon.
        workspace_id: String,
        cwd: String,
    },
    /// Asks what archiving these workspaces together would lose.
    Inspect {
        /// Local correlation key echoed unchanged, never sent to the daemon.
        key: String,
        workspace_ids: Vec<String>,
    },
    Archive {
        workspace_id: String,
        force: bool,
    },
    Undo {
        workspace_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogEvent {
    Snapshot(Vec<WorkspaceLabelDefinition>),
    Managed {
        name: String,
        operation: LabelOperation,
        result: Result<u64, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceActionEvent {
    Toast(String),
    Features {
        labels: bool,
        pinning: bool,
        mark_unread: bool,
        undo: bool,
        archive_warnings: bool,
        local: bool,
    },
    Catalog(CatalogEvent),
    Renamed {
        workspace_id: String,
        error: Option<String>,
    },
    Read {
        workspace_id: String,
        unread: bool,
        error: Option<String>,
    },
    Labelled {
        workspace_id: String,
        name: String,
        result: Result<Vec<String>, String>,
    },
    /// Checkout status: dirty flag and number of unpushed commits.
    Preflight {
        /// Local correlation key echoed unchanged, never sent to the daemon.
        workspace_id: String,
        result: Result<(bool, u64), String>,
    },
    Inspected {
        key: String,
        result: Result<ArchiveWarnings, String>,
    },
    Archived {
        workspace_id: String,
        error: Option<String>,
    },
    /// The host refused an archive without `force`, and changed nothing.
    ArchiveBlocked {
        workspace_id: String,
        warnings: Vec<paseo_protocol::WorkspaceArchiveWarning>,
    },
    Undone {
        workspace_id: String,
        error: Option<String>,
    },
}

pub(super) fn supports_pinning(client: &DaemonClient) -> bool {
    client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get("workspacePinning"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

pub(super) fn features(client: &DaemonClient, local: bool) -> BridgeEvent {
    BridgeEvent::WorkspaceAction(WorkspaceActionEvent::Features {
        labels: client.supports_workspace_labels(),
        pinning: supports_pinning(client),
        mark_unread: client.supports_workspace_mark_unread(),
        undo: client.supports_workspace_archive_undo(),
        archive_warnings: client.supports_workspace_archive_warnings(),
        local,
    })
}

impl WorkspaceAction {
    pub(super) fn supported(&self, client: &DaemonClient) -> bool {
        match self {
            Self::Label { .. } | Self::ManageLabel { .. } => client.supports_workspace_labels(),
            Self::Read { unread: true, .. } => client.supports_workspace_mark_unread(),
            Self::Undo { .. } => client.supports_workspace_archive_undo(),
            _ => true,
        }
    }

    pub(crate) fn request(&self, id: &str) -> SessionInboundMessage {
        match self {
            Self::Rename {
                workspace_id,
                title,
            } => workspace_title_set_request(id, workspace_id, Some(title.clone())),
            Self::Read {
                workspace_id,
                unread: true,
            } => workspace_mark_unread_request(id, workspace_id),
            Self::Read {
                workspace_id,
                unread: false,
            } => workspace_clear_attention_request(id, workspace_id.as_str()),
            Self::Label {
                workspace_id,
                label,
                assigned,
            } => workspace_label_assignment_set_request(id, workspace_id, label.clone(), *assigned),
            Self::ManageLabel { name, operation } => match operation {
                LabelOperation::Update { new_name, color } => {
                    workspace_label_update_request(id, name, new_name.clone(), *color)
                }
                LabelOperation::Inspect => workspace_label_delete_inspect_request(id, name),
                LabelOperation::Delete => workspace_label_delete_request(id, name),
            },
            // 0.20.3 has no refresh flag. Issue a direct RPC for every check.
            Self::Preflight { cwd, .. } => checkout_status_request(id, cwd),
            Self::Inspect { workspace_ids, .. } => {
                workspace_archive_inspect_request(id, workspace_ids.clone())
            }
            Self::Archive {
                workspace_id,
                force,
            } => archive_workspace_request(id, workspace_id, *force),
            Self::Undo { workspace_id } => workspace_archive_undo_request(id, workspace_id),
        }
    }

    pub(crate) fn response_id(message: &SessionOutboundMessage) -> Option<&str> {
        use SessionOutboundMessage as M;
        Some(match message {
            M::WorkspaceTitleSetResponse { payload } => &payload.request_id,
            M::WorkspaceMarkUnreadResponse { payload } => &payload.request_id,
            M::WorkspaceClearAttentionResponse { payload } => &payload.request_id,
            M::WorkspaceLabelAssignmentSetResponse { payload } => &payload.request_id,
            M::WorkspaceLabelUpdateResponse { payload } => &payload.request_id,
            M::WorkspaceLabelDeleteInspectResponse { payload } => &payload.request_id,
            M::WorkspaceLabelDeleteResponse { payload } => &payload.request_id,
            M::CheckoutStatusResponse { payload } => &payload.request_id,
            M::WorkspaceArchiveInspectResponse { payload } => &payload.request_id,
            M::ArchiveWorkspaceResponse { payload } => &payload.request_id,
            M::WorkspaceArchiveUndoResponse { payload } => &payload.request_id,
            _ => return None,
        })
    }

    pub(crate) fn reject(self, message: String, lang: Lang) -> BridgeEvent {
        self.finish(Err(message), lang)
    }

    pub(crate) fn finish(
        self,
        response: Result<&SessionOutboundMessage, String>,
        lang: Lang,
    ) -> BridgeEvent {
        use SessionOutboundMessage as M;
        use WorkspaceActionEvent as E;
        let mismatch = || tr(lang, "ワークスペース操作への応答が不正です").to_owned();
        let check = |success: bool, error: Option<&String>, fallback: &str| {
            if let Some(error) = error {
                Err(error.clone())
            } else if !success {
                Err(tr(lang, fallback).to_owned())
            } else {
                Ok(())
            }
        };
        BridgeEvent::WorkspaceAction(match self {
            Self::ManageLabel { name, operation } => {
                let result = response.and_then(|msg| match (&operation, msg) {
                    (
                        LabelOperation::Update { .. },
                        M::WorkspaceLabelUpdateResponse { payload },
                    ) => Ok(payload.affected_workspace_count),
                    (
                        LabelOperation::Inspect,
                        M::WorkspaceLabelDeleteInspectResponse { payload },
                    ) => Ok(payload.affected_workspace_count),
                    (LabelOperation::Delete, M::WorkspaceLabelDeleteResponse { payload }) => {
                        Ok(payload.affected_workspace_count)
                    }
                    _ => Err(mismatch()),
                });
                E::Catalog(CatalogEvent::Managed {
                    name,
                    operation,
                    result,
                })
            }
            Self::Rename { workspace_id, .. } => {
                let error = response
                    .and_then(|msg| match msg {
                        M::WorkspaceTitleSetResponse { payload }
                            if payload.workspace_id == workspace_id =>
                        {
                            check(
                                payload.accepted,
                                payload.error.as_option(),
                                "保存できません",
                            )
                        }
                        _ => Err(mismatch()),
                    })
                    .err();
                E::Renamed {
                    workspace_id,
                    error,
                }
            }
            Self::Read {
                workspace_id,
                unread,
            } => {
                let error = response
                    .and_then(|msg| match msg {
                        M::WorkspaceMarkUnreadResponse { payload }
                            if unread && payload.workspace_id == workspace_id =>
                        {
                            check(
                                payload.success,
                                payload.error.as_option(),
                                "ワークスペースを未読にできませんでした",
                            )
                        }
                        M::WorkspaceClearAttentionResponse { payload } if !unread => {
                            if !matches!(&payload.workspace_id, WorkspaceIds::One(id) if *id == workspace_id) {
                                return Err(mismatch());
                            }
                            check(
                                payload.success,
                                payload.error.as_option(),
                                "ワークスペースを既読にできませんでした",
                            )
                        }
                        _ => Err(mismatch()),
                    })
                    .err();
                E::Read {
                    workspace_id,
                    unread,
                    error,
                }
            }
            Self::Label {
                workspace_id,
                label,
                ..
            } => {
                let result = response.and_then(|msg| match msg {
                    M::WorkspaceLabelAssignmentSetResponse { payload } => {
                        Ok(payload.workspace_labels.clone())
                    }
                    _ => Err(mismatch()),
                });
                E::Labelled {
                    workspace_id,
                    name: label.name,
                    result,
                }
            }
            Self::Preflight { workspace_id, cwd } => {
                let result = response.and_then(|msg| match msg {
                    M::CheckoutStatusResponse { payload } if payload.cwd == cwd => {
                        if let Some(error) = payload.error.as_option() {
                            return Err(error.message.clone());
                        }
                        Ok((
                            payload.is_dirty.as_option().copied().ok_or_else(|| {
                                tr(lang, "ワークスペースのアーカイブに失敗しました").to_owned()
                            })?,
                            payload
                                .ahead_of_origin
                                .as_option()
                                .copied()
                                .unwrap_or_default() as u64,
                        ))
                    }
                    _ => Err(mismatch()),
                });
                E::Preflight {
                    workspace_id,
                    result,
                }
            }
            Self::Inspect { key, .. } => {
                let result = response.and_then(|msg| match msg {
                    M::WorkspaceArchiveInspectResponse { payload } => {
                        if let Some(error) = payload.error.as_option() {
                            return Err(error.clone());
                        }
                        payload
                            .results
                            .iter()
                            .map(|result| match result.error.as_option() {
                                Some(error) => Err(error.clone()),
                                None => Ok((result.workspace_id.clone(), result.warnings.clone())),
                            })
                            .collect()
                    }
                    _ => Err(mismatch()),
                });
                E::Inspected { key, result }
            }
            Self::Archive { workspace_id, .. } => {
                if let Ok(M::ArchiveWorkspaceResponse { payload }) = &response
                    && payload.workspace_id == workspace_id
                    && let Some(warnings) = &payload.warnings
                    && !warnings.is_empty()
                {
                    return BridgeEvent::WorkspaceAction(E::ArchiveBlocked {
                        workspace_id,
                        warnings: warnings.clone(),
                    });
                }
                let error = response
                    .and_then(|msg| match msg {
                        M::ArchiveWorkspaceResponse { payload }
                            if payload.workspace_id == workspace_id =>
                        {
                            check(
                                payload.canceled != Some(true),
                                payload.error.as_option(),
                                "キャンセル",
                            )
                        }
                        _ => Err(mismatch()),
                    })
                    .err();
                E::Archived {
                    workspace_id,
                    error,
                }
            }
            Self::Undo { workspace_id } => {
                let error = response
                    .and_then(|msg| match msg {
                        M::WorkspaceArchiveUndoResponse { payload }
                            if payload.workspace_id == workspace_id =>
                        {
                            check(
                                payload.accepted,
                                payload.error.as_option(),
                                "アーカイブを元に戻せませんでした",
                            )
                        }
                        _ => Err(mismatch()),
                    })
                    .err();
                E::Undone {
                    workspace_id,
                    error,
                }
            }
        })
    }
}

#[test]
fn file_manager_requires_a_local_endpoint() {
    use super::local_workspace_endpoint;

    #[cfg(unix)]
    for socket in ["/tmp/paseo.sock", "unix:///tmp/paseo.sock"] {
        assert!(local_workspace_endpoint(socket));
    }
    for host in ["127.0.0.1:1234", "[::1]:1234", "localhost:1234"] {
        assert!(local_workspace_endpoint(host));
    }
    for host in [
        "192.168.0.5:1234",
        "localhost.example:1234",
        "0.0.0.0:1234",
        "ssh://localhost",
        "invalid://localhost",
    ] {
        assert!(!local_workspace_endpoint(host));
    }
}

#[test]
fn archive_preflight_rejects_unknown_dirty_state() {
    let response: SessionOutboundMessage = serde_json::from_value(serde_json::json!({
        "type":"checkout_status_response", "payload":{
            "requestId":"r", "cwd":"/tree", "error":null, "isGit":false,
            "isPaseoOwnedWorktree":false, "repoRoot":null, "currentBranch":null,
            "isDirty":null, "baseRef":null, "aheadBehind":null, "aheadOfOrigin":null,
            "behindOfOrigin":null, "hasRemote":false, "remoteUrl":null
        }
    }))
    .unwrap();
    let action = WorkspaceAction::Preflight {
        workspace_id: "w".into(),
        cwd: "/tree".into(),
    };
    assert!(matches!(
        action.finish(Ok(&response), Lang::Ja),
        BridgeEvent::WorkspaceAction(WorkspaceActionEvent::Preflight { result: Err(_), .. })
    ));
}
