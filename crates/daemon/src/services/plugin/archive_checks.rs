//! What plugins say archiving a workspace would lose (upstream `checkWorkspaceArchive`).
use futures_util::future::join_all;
use paseo_core::registry::WorkspaceRecord;
use paseo_plugin_runtime::PluginLogStream;
use paseo_protocol::{WorkspaceArchiveWarning, WorkspaceArchiveWarningPlugin};
use serde::Deserialize;
use serde_json::json;

use super::PluginService;
use super::runtime_controller::worktree::{HOOK_TIMEOUT, WorktreeCall};

const HOOK: &str = "workspace.archive.before";

#[derive(Default, Deserialize)]
struct Answer {
    warnings: Vec<Warning>,
}

#[derive(Deserialize)]
struct Warning {
    message: String,
    code: Option<String>,
}

impl PluginService {
    /// Asks every plugin with the hook. One that fails to answer becomes a warning, so it cannot
    /// make a workspace impossible to archive.
    pub(crate) async fn check_workspace_archive(
        &self,
        workspace: &WorkspaceRecord,
    ) -> Vec<WorkspaceArchiveWarning> {
        let payload = json!({"workspace": {
            "id": workspace.workspace_id,
            "projectId": workspace.project_id,
            "cwd": workspace.cwd,
            "name": workspace.title,
            "archivedAt": workspace.archived_at,
            "untrusted": workspace.untrusted_source.is_some(),
            "metadata": workspace.metadata,
        }});
        let call = WorktreeCall::Hook(HOOK);
        let checks = self
            .runtime
            .workers_for(call)
            .into_iter()
            .map(|(id, worker)| {
                let payload = payload.clone();
                async move {
                    let plugin = id.clone();
                    let answer = tokio::task::spawn_blocking(move || {
                        worker.invoke(&plugin, call, payload, HOOK_TIMEOUT)
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result)
                    .and_then(|answer| {
                        answer.map_or_else(
                            || Ok(Answer::default()),
                            |answer| {
                                serde_json::from_value(answer)
                                    .map_err(|error| format!("{HOOK} returned {error}"))
                            },
                        )
                    });
                    let name = self.runtime.name(&id).unwrap_or_else(|| id.clone());
                    let warnings = answer.map_or_else(
                        |error| {
                            self.runtime.append_log(
                                &id,
                                PluginLogStream::Stderr,
                                format!("Lifecycle hook {HOOK} failed: {error}"),
                            );
                            vec![Warning {
                                message: format!("Couldn't check this workspace: {error}"),
                                code: Some("check_failed".into()),
                            }]
                        },
                        |answer| answer.warnings,
                    );
                    let plugin = WorkspaceArchiveWarningPlugin { id, name };
                    warnings
                        .into_iter()
                        .map(|warning| WorkspaceArchiveWarning {
                            message: warning.message,
                            code: warning.code,
                            params: None,
                            plugin: Some(plugin.clone()),
                        })
                        .collect::<Vec<_>>()
                }
            });
        join_all(checks).await.into_iter().flatten().collect()
    }
}
