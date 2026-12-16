//! Restore interrupted turns before handing their queues back to the provider.
use super::*;
use paseo_core::agent_storage::AgentStatus as Status;
use workspace_actions::{reconcile_startup_status, restart_eligible};

pub(super) struct PendingResume {
    service: AgentService,
    id: String,
}

impl AgentService {
    async fn restart_prompt(&self) -> Option<String> {
        self.inner.daemon_config.as_ref()?.restart_prompt().await
    }

    pub(super) async fn prepare_restarts(&self) -> Result<Vec<PendingResume>, String> {
        let enabled = self.restart_prompt().await.is_some();
        let inner = self.inner.clone();
        let ids = tokio::task::spawn_blocking(move || reconcile_startup_status(&inner, enabled))
            .await
            .map_err(|error| error.to_string())?;
        self.inner
            .state
            .lock()
            .await
            .restarting
            .extend(ids.iter().cloned());
        Ok(ids
            .into_iter()
            .map(|id| PendingResume {
                service: self.clone(),
                id,
            })
            .collect())
    }

    pub(super) async fn capture_running_agents(&self) {
        let enabled = self.restart_prompt().await.is_some();
        let inner = self.inner.clone();
        let result = tokio::task::spawn_blocking(move || {
            inner.storage.flush()?;
            for record in inner.storage.list_all()? {
                if record.last_status == Status::Running
                    && restart_eligible(&inner, &record)
                    && let Err(error) = inner.storage.update_with(&record.id, |current| {
                        if current.last_status == Status::Running {
                            current.resume_on_startup = Some(enabled);
                        }
                    })
                {
                    eprintln!("failed to mark agent {} for restart: {error}", record.id);
                }
            }
            Ok::<_, std::io::Error>(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            eprintln!("failed to capture running agents: {result:?}");
        }
    }
}

impl PendingResume {
    pub(super) fn start(self) {
        let inner = self.service.inner.clone();
        let mut tasks = inner
            .creations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        tasks.tasks.spawn(async move {
            if let Err(error) = self.dispatch().await {
                eprintln!("startup resume failed for {}: {error}", self.id);
            }
            let inner = &self.service.inner;
            inner.state.lock().await.restarting.remove(&self.id);
            note_agent_change(inner);
        });
    }

    async fn dispatch(&self) -> Result<(), String> {
        let inner = self.service.inner.clone();
        let id = self.id.clone();
        let eligible = tokio::task::spawn_blocking(move || {
            let mut pending = false;
            let record = inner.storage.update_with(&id, |record| {
                pending = record.resume_on_startup.replace(false) == Some(true);
            })?;
            Ok::<_, std::io::Error>(pending && record.is_some_and(|r| restart_eligible(&inner, &r)))
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(io_error_message)?;
        if eligible && let Some(prompt) = self.service.restart_prompt().await {
            self.service
                .send_background_prompt(&self.id, prompt, DirectDelivery::RestartRecovery)
                .await?;
        }
        Ok(())
    }
}
