//! Selected-agent read receipts (upstream session.ts handleClearAgentAttention).

use super::*;
use futures_util::future::join_all;
use paseo_protocol::{AgentIds, ClearAgentAttentionResponsePayload};

impl AgentService {
    pub(crate) async fn clear_agent_attention(
        &self,
        ctx: &SessionContext,
        request_id: Option<String>,
        agent_id: AgentIds,
    ) {
        let ids = match &agent_id {
            AgentIds::One(id) => std::slice::from_ref(id),
            AgentIds::Many(ids) => ids.as_slice(),
        };
        match self.clear_selected_agents(ids, request_id.is_some()).await {
            Ok(agents) => {
                if let Some(request_id) = request_id {
                    ctx.send_session(SessionOutboundMessage::ClearAgentAttentionResponse {
                        payload: Box::new(ClearAgentAttentionResponsePayload {
                            request_id,
                            agent_id,
                            agents,
                        }),
                    })
                    .await;
                }
            }
            // Upstream logs failures without sending even a correlated RPC error.
            Err(error) => eprintln!("Failed to clear agent attention for {ids:?}: {error}"),
        }
    }

    async fn clear_selected_agents(
        &self,
        ids: &[String],
        include_snapshots: bool,
    ) -> Result<Vec<AgentSnapshot>, String> {
        // Validate the entire batch before allowing any write.
        for id in ids {
            if !self.inner.state.lock().await.live.contains_key(id) {
                load_agent_record(&self.inner, id).await?;
            }
        }
        for result in join_all(ids.iter().map(|id| self.clear_selected_agent(id))).await {
            result?;
        }

        let mut agents = Vec::new();
        if include_snapshots {
            for id in ids {
                let live = self.inner.state.lock().await.live.contains_key(id);
                if live && let Some(record) = lookup_agent_record(&self.inner, id).await? {
                    agents.push(snapshot_from_record_live(self.inner.clone(), &record).await);
                }
            }
        }
        Ok(agents)
    }
}
