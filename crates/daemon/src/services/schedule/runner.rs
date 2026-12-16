use std::{future::Future, io::ErrorKind, pin::Pin};

use paseo_core::registry::WorkspaceRegistry;
use paseo_protocol::{
    AgentCreateRequest, AgentSessionConfig, CreationSnapshot, ScheduleIsolation,
    ScheduleNewAgentConfig, ScheduleTarget, StoredSchedule, WaitForFinishStatus,
};
use serde_json::json;
use uuid::Uuid;

use super::service::{
    RunProgress, ScheduleRunError, ScheduleRunOutcome, ScheduleRunner, should_archive_run_workspace,
};
use crate::services::{agent::AgentService, workspace::WorkspaceUpdatePublisher};

pub(crate) struct AgentRunner {
    agents: AgentService,
    workspaces: WorkspaceUpdatePublisher,
    registry: WorkspaceRegistry,
}

impl From<String> for ScheduleRunError {
    fn from(message: String) -> Self {
        Self {
            message,
            target_gone: false,
        }
    }
}

fn gone(message: String) -> ScheduleRunError {
    ScheduleRunError {
        message,
        target_gone: true,
    }
}

impl ScheduleRunner for AgentRunner {
    fn archive_workspace(
        &self,
        id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.workspaces
                .auto_archive_workspace(self.agents.clone(), id.clone())
                .await;
            // Auto-archive logs its own errors. Check the registry stamp separately
            // because a retained worktree can still be a successful archive.
            let registry = self.registry.clone();
            let record = tokio::task::spawn_blocking(move || registry.get(&id))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            match record {
                Some(record) if record.archived_at.as_option().is_some() => Ok(()),
                Some(_) => Err("Workspace is still active".into()),
                None => Err("Workspace was not found".into()),
            }
        })
    }

    fn run(
        &self,
        schedule: StoredSchedule,
        run_id: String,
        progress: RunProgress,
    ) -> Pin<Box<dyn Future<Output = Result<ScheduleRunOutcome, ScheduleRunError>> + Send + '_>>
    {
        Box::pin(async move {
            match &schedule.target {
                ScheduleTarget::Agent { agent_id } => {
                    let record = self
                        .agents
                        .schedule_target(agent_id)
                        .await?
                        .ok_or_else(|| gone(format!("Agent {agent_id} no longer exists")))?;
                    if record.archived_at.as_option().is_some() {
                        return Err(gone(format!("Agent {agent_id} is archived")));
                    }
                    let text = schedule_prompt(&schedule, &run_id);
                    self.agents.send_schedule_prompt(agent_id, text).await?;
                    progress.set_agent_id(agent_id.clone()).await;
                    self.wait(agent_id, &schedule.target).await
                }
                ScheduleTarget::NewAgent { config } => {
                    self.run_new_agent(&schedule, &run_id, config, progress)
                        .await
                }
            }
        })
    }
}

fn schedule_prompt(schedule: &StoredSchedule, run_id: &str) -> String {
    let name = schedule
        .name
        .as_option()
        .map(|name| format!(" \"{name}\""))
        .unwrap_or_default();
    let body = format!(
        "Schedule{name} fired (id={}, run={run_id}).\n{}",
        schedule.id, schedule.prompt
    );
    let length = body.encode_utf16().count();
    let id = Uuid::new_v4();
    format!("{body}\n\n<paseo-message kind=\"schedule\" message-id=\"{id}\" length=\"{length}\"/>")
}

impl AgentRunner {
    pub(crate) fn new(
        agents: AgentService,
        workspaces: WorkspaceUpdatePublisher,
        registry: WorkspaceRegistry,
    ) -> Self {
        Self {
            agents,
            workspaces,
            registry,
        }
    }

    async fn run_new_agent(
        &self,
        schedule: &StoredSchedule,
        run_id: &str,
        config: &ScheduleNewAgentConfig,
        progress: RunProgress,
    ) -> Result<ScheduleRunOutcome, ScheduleRunError> {
        let cwd = &config.cwd;
        match tokio::fs::metadata(cwd).await {
            Ok(stats) if stats.is_dir() => {}
            Ok(_) => return Err(gone(format!("Working directory {cwd} is not a directory"))),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Err(gone(format!("Working directory {cwd} no longer exists")));
            }
            Err(error) => return Err(error.to_string().into()),
        }
        if config.provider != "claude" {
            return Err(format!(
                "Unsupported schedule provider '{}': only claude is supported",
                config.provider
            )
            .into());
        }
        let source = match config.isolation {
            Some(ScheduleIsolation::Worktree) => json!({"kind":"worktree","cwd":cwd}),
            _ => json!({"kind":"directory","path":cwd}),
        };
        let request = serde_json::from_value(json!({
            "requestId":run_id, "source":source, "firstAgentContext":{"prompt":schedule.prompt}
        }))
        .map_err(|error| error.to_string())?;
        let workspace = self.workspaces.create_schedule_workspace(request).await?;
        progress.set_workspace_id(workspace.id.clone()).await;

        let creation = self
            .create_agent(
                schedule,
                run_id,
                config,
                &workspace.id,
                workspace.workspace_directory,
            )
            .await;
        // A failed first dispatch can still leave a registered agent. A reserved
        // ID on its own is not evidence that the agent was created.
        let agent = creation
            .as_ref()
            .ok()
            .and_then(|snapshot| snapshot.agent.as_ref());
        if let Some(agent) = agent {
            progress.set_agent_id(agent.id.clone()).await;
        }
        let result = match &creation {
            Err(error) => Err(error.clone().into()),
            Ok(snapshot) => match (snapshot.error.as_option(), agent) {
                (Some(error), _) => Err(error.clone().into()),
                (None, Some(agent)) => self.wait(&agent.id, &schedule.target).await,
                (None, None) => Err("Scheduled agent creation failed".to_owned().into()),
            },
        };
        if should_archive_run_workspace(agent.map(|a| a.id.as_str()), config.archive_on_finish) {
            self.workspaces
                .auto_archive_workspace(self.agents.clone(), workspace.id)
                .await;
        }
        result
    }

    async fn create_agent(
        &self,
        schedule: &StoredSchedule,
        run_id: &str,
        config: &ScheduleNewAgentConfig,
        workspace_id: &str,
        cwd: String,
    ) -> Result<CreationSnapshot, String> {
        let session = AgentSessionConfig {
            provider: config.provider.clone(),
            cwd,
            mode_id: config.mode_id.clone(),
            model: config.model.clone(),
            thinking_option_id: config.thinking_option_id.clone(),
            title: config.title.clone(),
            feature_values: config.feature_values.clone(),
            provider_options: config.provider_options.clone(),
            system_prompt: config.system_prompt.clone(),
            mcp_servers: config
                .mcp_servers
                .as_ref()
                .map(|servers| serde_json::from_value(json!(servers)))
                .transpose()
                .map_err(|error| error.to_string())?,
            tool_policy: None,
        };
        let request: AgentCreateRequest = serde_json::from_value(json!({
            "requestId":run_id, "workspaceId":workspace_id, "config":session,
            "labels":{"paseo.schedule-id":schedule.id, "paseo.schedule-run":run_id},
            "initialPrompt":schedule.prompt
        }))
        .map_err(|error| error.to_string())?;
        self.agents.create_scheduled_agent(request).await
    }

    async fn wait(
        &self,
        id: &str,
        target: &ScheduleTarget,
    ) -> Result<ScheduleRunOutcome, ScheduleRunError> {
        let (result, first_turn_canceled) = self.agents.wait_for_schedule_turn(id).await;
        if matches!(target, ScheduleTarget::NewAgent { .. }) && first_turn_canceled {
            return Err(format!("Scheduled agent {id} was canceled").into());
        }
        match result.status {
            WaitForFinishStatus::Idle => Ok(ScheduleRunOutcome {
                output: result
                    .last_message
                    .0
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty()),
            }),
            WaitForFinishStatus::Permission => {
                Err(format!("Scheduled agent {id} is waiting for permission").into())
            }
            WaitForFinishStatus::Error | WaitForFinishStatus::Timeout => Err(result
                .error
                .0
                .unwrap_or_else(|| format!("Scheduled agent {id} failed"))
                .into()),
        }
    }
}
