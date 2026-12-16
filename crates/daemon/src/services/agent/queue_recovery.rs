//! Reconcile durable queue ownership before a client can prompt or wait on an agent.
use super::*;
use crate::services::workspace::iso8601_to_unix_ms;

pub(crate) struct QueueRecovery {
    inner: Arc<AgentServiceInner>,
    retries: Vec<(messaging::Report, String)>,
    claims: Vec<QueueClaim>,
    resumes: Vec<restart_recovery::PendingResume>,
}

impl QueueRecovery {
    pub(crate) fn start(self) {
        for (report, error) in self.retries {
            report.retry(&self.inner, error);
        }
        for resume in self.resumes {
            resume.start();
        }
        for claim in self.claims {
            resume_owned_queue(claim, None);
        }
    }
}

impl AgentService {
    pub(crate) async fn prepare_queue_recovery(&self) -> Result<QueueRecovery, String> {
        let resumes = self.prepare_restarts().await?;
        let inner = &self.inner;
        let rows = with_agent_database(inner.paseo_home.clone(), |database| {
            create_sqlite_agent_message_queue_store(database)
                .list_all()
                .map_err(|error| error.to_string())
        })
        .await?;
        let mut recipients = BTreeMap::<String, Vec<_>>::new();
        for row in rows {
            recipients
                .entry(row.recipient_id.clone())
                .or_default()
                .push(row);
        }
        let mut claims = Vec::new();
        let mut queued = HashMap::<String, HashSet<String>>::new();
        for (id, mut rows) in recipients {
            let storage = inner.storage.clone();
            let recipient = id.clone();
            let record = tokio::task::spawn_blocking(move || storage.get(&recipient))
                .await
                .map_err(|error| error.to_string())?
                .map_err(io_error_message)?;
            let archived = record
                .as_ref()
                .is_some_and(|r| r.archived_at.as_option().is_some());
            let mut purged = Vec::new();
            rows.retain(|row| {
                if record.is_none() || (archived && !row.unarchive) {
                    purged.push(row.id.clone());
                    return false;
                }
                true
            });
            if !purged.is_empty() {
                remove_agent_queue_items(inner.clone(), &id, purged).await?;
            }
            let interrupted = rows
                .iter()
                .filter(|row| row.state == QueuedMessageState::Dispatching)
                .collect::<Vec<_>>();
            if !interrupted.is_empty() {
                let submitted = reconcile(inner, &id, &interrupted).await?;
                rows.retain(|row| !submitted.contains(row.id.lossy()));
            }
            for row in &rows {
                if !row
                    .source
                    .as_ref()
                    .is_some_and(|source| source.lossy_value()["kind"] == "agent-notification")
                {
                    queued
                        .entry(id.clone())
                        .or_default()
                        .insert(row.id.lossy().to_owned());
                }
            }
            if rows.iter().all(|row| row.held) {
                continue;
            }
            // Only explicit unarchive requests survived the archive filter.
            if archived {
                let storage = inner.storage.clone();
                let recipient = id.clone();
                tokio::task::spawn_blocking(move || {
                    storage.update_with(&recipient, |record| {
                        record.archived_at = StoredOptionalNullable::Null;
                        record.updated_at = iso8601_utc_now();
                    })
                })
                .await
                .map_err(|error| error.to_string())?
                .map_err(io_error_message)?;
            }
            claims.push(claim_agent_queue(inner, &id));
        }
        let retries = messaging::restore(inner, &queued, &mut claims).await?;
        Ok(QueueRecovery {
            inner: inner.clone(),
            retries,
            claims,
            resumes,
        })
    }
}

async fn reconcile(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    interrupted: &[&PersistedQueuedMessage],
) -> Result<HashSet<String>, String> {
    let scope = TimelineScope::root(agent_id.to_owned());
    let history = with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        backend.read_rows(&scope).map_err(|error| error.to_string())
    })
    .await
    .unwrap_or_else(|error| {
        // As in delivery.ts, prefer a possible repeat over losing an interrupted send.
        eprintln!("queued message history unavailable: agent_id={agent_id} error={error}");
        Vec::new()
    });
    let mut projected = HashSet::new();
    let attempted = match interrupted {
        [only] if only.source.is_none() => only
            .dispatch_attempted_at
            .as_deref()
            .and_then(iso8601_to_unix_ms),
        _ => None,
    };
    let mut recent_users = Vec::new();
    for row in &history {
        let item = &row.row.item;
        match item["type"].as_str() {
            Some("user_message") => {
                if let Some(start) = attempted
                    && iso8601_to_unix_ms(&row.row.timestamp).is_none_or(|time| time >= start)
                {
                    // An undated user event also makes the fallback ambiguous.
                    recent_users.push(&row.row);
                }
                projected.extend(item["clientMessageId"].as_str());
                projected.extend(item["messageId"].as_str());
            }
            Some("tool_call") => {
                if let Some(call) = item["callId"].as_str() {
                    projected.extend(call.strip_prefix("paseo-agent-message:"));
                    projected.extend(call.strip_prefix("paseo-change-request:"));
                }
            }
            _ => {}
        }
    }
    // submitted.ts also recognizes a single human prompt when the provider dropped its id.
    if let [only] = interrupted
        && let [last] = recent_users.as_slice()
        && !last.rejected
        && iso8601_to_unix_ms(&last.timestamp).is_some()
        && last.item["clientMessageId"].is_null()
        && last.item["text"]
            .as_str()
            .is_some_and(|text| text.trim() == only.text.lossy().trim())
    {
        projected.insert(only.id.lossy());
    }
    let mut submitted = HashSet::new();
    let mut remove = Vec::new();
    let mut retry = Vec::new();
    for row in interrupted {
        let id = row.id.lossy();
        let mut delivered = projected.contains(id);
        if let Some(fingerprint) = &row.fingerprint {
            let key = direct_message_receipt_key(agent_id, id);
            let receipt = read_direct_message_receipt(inner.paseo_home.clone(), &key)
                .await
                .unwrap_or_else(|error| {
                    eprintln!("warning: queue receipt unavailable: agent_id={agent_id} message_id={id} error={error}");
                    None
                });
            if receipt.is_some_and(|r| {
                r.agent_id == agent_id
                    && r.fingerprint == fingerprint.lossy()
                    && matches!(r.state, DirectMessageReceiptState::Completed)
            }) {
                delivered = true;
            } else if delivered
                && let Err(error) =
                    complete_agent_message_receipt(inner.clone(), agent_id, id, fingerprint.lossy())
                        .await
            {
                // Keep the durable marker for repair, but finish waits must ignore it.
                inner
                    .state
                    .lock()
                    .await
                    .settled_queue_rows
                    .insert((agent_id.to_owned(), row.id.clone()));
                eprintln!(
                    "warning: queue receipt repair deferred: agent_id={agent_id} message_id={id} error={error}"
                );
                submitted.insert(id.to_owned());
                continue;
            }
        }
        if delivered {
            submitted.insert(id.to_owned());
            remove.push(row.id.clone());
        } else {
            retry.push(row.id.clone());
        }
    }
    if !remove.is_empty() {
        remove_agent_queue_items(inner.clone(), agent_id, remove).await?;
    }
    if !retry.is_empty() {
        revert_agent_queue_dispatching(inner.clone(), agent_id, retry).await?;
    }
    Ok(submitted)
}
