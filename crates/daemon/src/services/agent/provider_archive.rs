//! Tells a plugin provider that the sessions of an agent were archived or restored (upstream
//! `syncNativeArchiveState`).
use super::*;

/// Archiving never fails for this. Restoring does when the current session cannot be restored.
pub(super) async fn sync(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    archived: bool,
) -> Result<(), String> {
    if let Some(handle) = record.persistence.as_option()
        && let Err(error) = sync_session(inner, handle, archived).await
    {
        if !archived {
            return Err(error);
        }
        eprintln!(
            "Failed to archive the session of agent {}: {error}",
            record.id
        );
    }
    // Sessions from before a provider switch do not decide whether the agent restores.
    for handle in record.previous_sessions.iter().flatten() {
        if let Err(error) = sync_session(inner, handle, archived).await {
            eprintln!(
                "Failed to update a previous session of agent {}: {error}",
                record.id
            );
        }
    }
    Ok(())
}

async fn sync_session(
    inner: &AgentServiceInner,
    handle: &StoredHandle,
    archived: bool,
) -> Result<(), String> {
    if handle.provider == "claude" {
        return Ok(());
    }
    let Some(provider) = resolve_provider(inner, &handle.provider).await? else {
        return Ok(());
    };
    if provider.kind != ProviderKind::Plugin || !provider.enabled {
        return Ok(());
    }
    if archived {
        let storage = inner.storage.clone();
        let (id, session) = (handle.provider.clone(), handle.session_id.clone());
        let owners =
            tokio::task::spawn_blocking(move || storage.list_by_provider_session(&id, &session))
                .await
                .map_err(|error| error.to_string())?
                .map_err(io_error_message)?;
        if owners
            .iter()
            .any(|owner| owner.archived_at.as_option().is_none())
        {
            return Ok(());
        }
    }
    let connection = connect_plugin_provider(inner, &provider).await?;
    paseo_agent::providers::archive_plugin_session(
        &provider.id,
        connection,
        &handle.session_id,
        archived,
    )
    .await
}
