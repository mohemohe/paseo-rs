use super::*;

impl AgentService {
    pub(crate) async fn tool_records(&self) -> Result<Vec<StoredAgentRecord>, String> {
        let mut records = load_agent_records(self.inner.clone()).await?;
        records.retain(|r| r.internal != Some(true));
        Ok(records)
    }

    pub(crate) async fn tool_snapshot(&self, record: &StoredAgentRecord) -> AgentSnapshot {
        snapshot_from_record_live(self.inner.clone(), record).await
    }

    pub(crate) async fn tool_directory(
        &self,
        request: FetchAgentsRequestPayload,
    ) -> Result<(Vec<AgentSnapshot>, AgentPageInfo), String> {
        let filter = DirectoryFilter::new(&request, true);
        let listing = directory::list(self.inner.clone(), &request, &filter)
            .await
            .map_err(|e| e.message())?;
        Ok((
            listing
                .entries
                .into_iter()
                .map(|entry| entry.agent)
                .collect(),
            listing.info,
        ))
    }
}
