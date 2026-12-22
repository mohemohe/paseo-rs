//! Durable intent only. Turn IDs, explicit reports and permission checkpoints
//! belong to the running provider session.
use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Subscription {
    pub id: String,
    pub caller_agent_id: String,
    pub child_agent_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_parent_ownership: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

impl Subscription {
    pub fn new(child: &str, caller: &str, message: Option<&str>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            caller_agent_id: caller.into(),
            child_agent_id: child.into(),
            require_parent_ownership: message.is_none(),
            message_id: message.map(str::to_owned),
        }
    }
}

// Serialize mutations independently of the agent state lock. Move the guard
// into the blocking task so cancellation cannot let an older write win.
#[derive(Default)]
pub(super) struct Store(Arc<Mutex<Vec<Subscription>>>);

impl AgentServiceInner {
    fn finish_path(&self) -> PathBuf {
        self.paseo_home.join("finish-subscriptions.json")
    }

    pub(super) async fn load_subscriptions(&self) -> Result<Vec<Subscription>, String> {
        let path = self.finish_path();
        let records: Vec<Subscription> = match tokio::fs::read(&path).await {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|error| format!("invalid {}: {error}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
        };
        self.finish_store.0.lock().await.clone_from(&records);
        Ok(records)
    }

    async fn update_subscriptions(
        &self,
        change: impl FnOnce(&mut Vec<Subscription>),
    ) -> Result<(), String> {
        let mut records = self.finish_store.0.clone().lock_owned().await;
        let mut next = records.clone();
        change(&mut next);
        let path = self.finish_path();
        tokio::task::spawn_blocking(move || {
            write_json_file_atomic(&path, &next)
                .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
            *records = next;
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(super) async fn save_subscription(&self, record: Subscription) -> Result<(), String> {
        self.update_subscriptions(|records| records.push(record))
            .await
    }

    pub(super) async fn forget_subscriptions(&self, ids: Vec<String>) {
        // The watches left memory first, so their callers wait on one agent less.
        work::sync(self).await;
        if !ids.is_empty()
            && let Err(error) = self
                .update_subscriptions(|records| records.retain(|record| !ids.contains(&record.id)))
                .await
        {
            tracing::warn!(%error, "Failed to remove finish subscriptions");
        }
    }
}
