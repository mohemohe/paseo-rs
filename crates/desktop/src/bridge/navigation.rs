//! Conversation navigation reads.
use super::*;
use paseo_client::ClientError;

pub(super) async fn search(
    lang: &LangHandle,
    client: &mut DaemonClient,
    agent_id: &str,
    query: &str,
    cursor: Option<u64>,
) -> Result<Option<AgentTimelineSearchResponsePayload>, String> {
    // Upstream does not negotiate chat search. The agentHistorySearch feature
    // is for the directory, so try the RPC even when that feature is absent.
    match client.search_agent_timeline(agent_id, query, cursor).await {
        Ok(mut page) if page.agent_id == agent_id => match page.error.0.take() {
            Some(error) => Err(error),
            None => Ok(Some(page)),
        },
        Ok(_) => Err(tr(lang.get(), "別のエージェントの検索結果が返されました").into()),
        Err(error) if unsupported_request(&error) => Ok(None),
        Err(error) => Err(client_error_parts(lang.get(), error).1),
    }
}

pub(super) fn unsupported_request(error: &ClientError) -> bool {
    matches!(error, ClientError::Rpc { code, message, .. }
        if message.starts_with("Unknown request")
            || matches!(code.as_deref(), Some("unknown_schema" | "unknown_request" | "unsupported_request")))
}

pub(super) async fn prompts(
    client: &mut DaemonClient,
    agent_id: &str,
) -> Option<AgentTimelineListPromptsResponsePayload> {
    if !client.supports_timeline_prompt_index() {
        return None;
    }
    client
        .list_agent_timeline_prompts(agent_id)
        .await
        .ok()
        .filter(|page| page.agent_id == agent_id && page.error.0.is_none())
}

pub(super) async fn fetch_window(
    lang: &LangHandle,
    client: &mut DaemonClient,
    request: &OlderRequest,
) -> Result<TimelineHistory, String> {
    let mut page = client
        .fetch_agent_timeline_window(
            &request.agent_id,
            request.cursor.clone(),
            TIMELINE_PAGE_LIMIT,
        )
        .await
        .map_err(|error| client_error_parts(lang.get(), error).1)?;
    if page.agent_id != request.agent_id {
        return Err(tr(lang.get(), "別のエージェントのタイムラインが返されました").into());
    }
    if let Some(error) = page.error.0.take() {
        return Err(error);
    }
    if page.epoch != request.cursor.epoch || page.reset || page.stale_cursor || page.gap {
        return Err("History changed; search again".into());
    }
    Ok(timeline_page_history(page, TimelineHistory::default()))
}

pub(super) fn window(
    directory: &mut DirectoryState,
    request: &OlderRequest,
    history: TimelineHistory,
) -> Result<TimelineWindow, String> {
    let (Some(start_cursor), Some(end)) = (history.start_cursor, history.end) else {
        return Err(tr(
            directory.lang.get(),
            "タイムラインの表示範囲を示すカーソルがありません",
        )
        .into());
    };
    // The UI can still discard this window if another jump won the race.
    // Keep its positions out of both the live deduplication set and the
    // contiguous resume cursor, even if it overlaps the newest page.
    let entries = history
        .rows
        .into_iter()
        .map(|row| projected_timeline_entry(directory, &request.agent_id, row))
        .collect();
    Ok(TimelineWindow {
        retirements: history.retirements,
        active_segment_start_seq: history.active_segment_start_seq,
        entries,
        start_cursor,
        end_cursor: AgentTimelineCursor {
            epoch: request.cursor.epoch.clone(),
            seq: end,
        },
        has_older: history.has_older,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_page_rpc_errors_are_retryable_unless_unsupported() {
        let rejected = |code: &str| {
            timeline_page_result(
                "old",
                Err(ClientError::Rpc {
                    request_id: "1".into(),
                    request_type: Some("fetch_agent_timeline_request".into()),
                    code: Some(code.into()),
                    message: "History unavailable".into(),
                }),
            )
        };
        assert_eq!(
            rejected("permission_denied").err().as_deref(),
            Some("History unavailable")
        );
        for code in ["unknown_schema", "unknown_request", "unsupported_request"] {
            assert!(matches!(rejected(code), Ok(None)));
        }
    }

    #[test]
    fn only_an_unknown_search_request_falls_back_to_loaded_entries() {
        let rpc = |code: Option<&str>, message: &str| ClientError::Rpc {
            request_id: "1".into(),
            request_type: Some("agent.timeline.search.request".into()),
            code: code.map(str::to_owned),
            message: message.to_owned(),
        };
        assert!(unsupported_request(&rpc(
            Some("unknown_schema"),
            "Unknown request"
        )));
        assert!(unsupported_request(&rpc(
            None,
            "Unknown request, try upgrading the daemon"
        )));
        assert!(!unsupported_request(&rpc(
            Some("permission_denied"),
            "Not authorized"
        )));
        assert!(!unsupported_request(&rpc(
            None,
            "History changed; search again"
        )));
    }

    #[test]
    fn unknown_request_message_is_unsupported_even_with_a_code() {
        let rpc = ClientError::Rpc {
            request_id: "1".into(),
            request_type: Some("agent.timeline.search.request".into()),
            code: Some("request_error".into()),
            message: "Unknown request, try upgrading the daemon".into(),
        };
        assert!(unsupported_request(&rpc));
    }
}
