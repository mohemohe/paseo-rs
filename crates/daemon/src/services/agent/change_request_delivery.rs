//! Admit watch digests through the same durable queue as agent messages.
use super::*;
use crate::services::change_requests::ChangeRequestSink;

struct DigestSink(Weak<AgentServiceInner>);

pub(crate) fn sink(agent: &AgentService) -> Arc<dyn ChangeRequestSink> {
    Arc::new(DigestSink(Arc::downgrade(&agent.inner)))
}

impl ChangeRequestSink for DigestSink {
    fn withdraw_pending<'a>(
        &'a self,
        agent_id: &'a str,
        url: &'a str,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let inner = self.0.upgrade().ok_or("Agent service stopped")?;
            let mut removed = false;
            for row in persisted_agent_queue(&inner, agent_id).await? {
                if row.state == QueuedMessageState::Queued
                    && let Some(source) = row.source.as_ref().map(LosslessJson::lossy_value)
                    && source["kind"] == "change-request-update"
                    && source["url"] == url
                {
                    let result =
                        withdraw_queued_message(inner.clone(), agent_id, row.id.lossy()).await?;
                    removed |= matches!(result, WithdrawStoreResult::Withdrawn { .. });
                }
            }
            Ok(removed)
        })
    }

    fn deliver(
        &self,
        agent_id: &str,
        message_id: &str,
        url: &str,
        text: &str,
    ) -> BoxFuture<'_, Result<(), String>> {
        let (input, fingerprint) = digest_input(agent_id, message_id, url, text);
        let key = direct_message_receipt_key(agent_id, message_id);
        Box::pin(async move {
            let inner = self.0.upgrade().ok_or("Agent service stopped")?;
            let recipient = &input.recipient_id;
            let record = lookup_agent_record(&inner, recipient).await?;
            check_visible_agent(recipient, record.as_ref(), None)?;

            // A restarted watch can retry after the queue row has already been consumed.
            let lock = message_receipt_lock(inner.clone(), &key).await;
            let guard = lock.lock().await;
            let result = admit(&inner, &key, &fingerprint, input).await;
            drop(guard);
            release_message_receipt_lock(inner, &key, &lock).await;
            if let Some(claim) = result? {
                resume_owned_queue(claim, None);
            }
            Ok(())
        })
    }
}

async fn admit(
    inner: &Arc<AgentServiceInner>,
    key: &str,
    fingerprint: &str,
    input: EnqueueStoreInput,
) -> Result<Option<QueueClaim>, String> {
    let recipient = input.recipient_id.clone();
    if let Some(receipt) = read_direct_message_receipt(inner.paseo_home.clone(), key).await? {
        if receipt.agent_id != recipient || receipt.fingerprint != fingerprint {
            return Err("Change request update ID conflict".into());
        }
        return match receipt.state {
            DirectMessageReceiptState::Completed => Ok(None),
            DirectMessageReceiptState::Pending => Err("Change request update pending".into()),
        };
    }
    let (result, claim) = enqueue_row(inner.clone(), &recipient, input, false).await?;
    match result {
        EnqueueStoreResult::Inserted { .. } => Ok(Some(claim)),
        EnqueueStoreResult::Duplicate { .. } => Ok(None),
        EnqueueStoreResult::Full { .. } => Err("Change request update queue is full".into()),
        EnqueueStoreResult::Conflict => Err("Change request update ID conflict".into()),
    }
}

fn digest_input(
    agent_id: &str,
    message_id: &str,
    url: &str,
    text: &str,
) -> (EnqueueStoreInput, String) {
    let source = json!({"kind":"change-request-update", "url":url});
    let fingerprint = digest_json(&json!({"kind":"change-request-update", "url":url, "text":text}));
    let input = EnqueueStoreInput {
        author: None,
        id: message_id.into(),
        recipient_id: agent_id.to_owned(),
        enqueued_at: iso8601_utc_now(),
        text: text.into(),
        source: Some(LosslessJson::from_value(source)),
        attachments: Vec::new(),
        session_mode: None,
        provider_switch: None,
        unarchive: false,
        clear_pending_permissions: false,
        urgency: None,
        held: false,
        fingerprint: Some(fingerprint.clone().into()),
        insert_before_id: None,
    };
    (input, fingerprint)
}

#[tokio::test]
async fn withdraw_only_matching_queued_digests() {
    use super::tests::{counting_failed_resumer, test_inner};
    let home = tempfile::tempdir().unwrap();
    let inner = test_inner(home.path(), counting_failed_resumer(Default::default()));
    let sink = DigestSink(Arc::downgrade(&inner));
    for url in ["one", "two"] {
        let (input, _) = digest_input("agent", url, url, "update");
        enqueue_row(inner.clone(), "agent", input, false)
            .await
            .unwrap();
    }
    assert!(sink.withdraw_pending("agent", "one").await.unwrap());
    assert!(!sink.withdraw_pending("agent", "one").await.unwrap());
    let rows = persisted_agent_queue(&inner, "agent").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id.lossy(), "two");
}
