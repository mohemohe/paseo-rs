//! Whole workspace and agent directories. A host answers with at most 200 rows, so the rest is
//! read page by page, as upstream's directory sync does.
use super::{
    DaemonClient, SessionInboundMessage, SessionOutboundMessage, SubscribeRequest, new_request_id,
};
use paseo_client::ClientError;
use paseo_protocol::workspace::{FetchWorkspacesResponsePayload, WorkspacePageRequest};
use paseo_protocol::{
    FetchAgentsRequestPayload, FetchAgentsResponsePayload, FetchWorkspacesRequestPayload,
    NonEmptyString, PageLimit, PageRequest, RequiredNullable,
};

fn limit() -> PageLimit {
    PageLimit::new(200).expect("the largest page a host serves")
}

/// Without a cursor the host sends the first page.
pub(super) fn workspaces_request(
    request_id: String,
    include_background: Option<bool>,
    cursor: Option<NonEmptyString>,
    subscribe: Option<SubscribeRequest>,
) -> SessionInboundMessage {
    SessionInboundMessage::FetchWorkspaces(Box::new(FetchWorkspacesRequestPayload {
        include_background,
        request_id,
        filter: None,
        sort: None,
        page: cursor.map(|cursor| WorkspacePageRequest {
            limit: limit(),
            cursor: Some(cursor),
        }),
        subscribe,
        sync: None,
    }))
}

/// Without a cursor the host sends the first page.
pub(super) fn agents_request(
    request_id: String,
    include_background: Option<bool>,
    cursor: Option<NonEmptyString>,
    subscribe: Option<SubscribeRequest>,
) -> SessionInboundMessage {
    SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
        request_id,
        scope: None,
        include_background,
        filter: None,
        order: None,
        sort: None,
        page: cursor.map(|cursor| PageRequest {
            limit: limit(),
            cursor: Some(cursor),
        }),
        subscribe,
        sync: None,
    }))
}

/// Where the next page starts, unless this was the last one.
pub(super) fn next(has_more: bool, cursor: &RequiredNullable<String>) -> Option<NonEmptyString> {
    let cursor = cursor.as_option().filter(|_| has_more)?;
    NonEmptyString::new(cursor.clone()).ok()
}

fn unexpected() -> ClientError {
    ClientError::Protocol {
        message: "unexpected directory response".to_owned(),
    }
}

/// Every workspace, in the first page's payload. Only the first request subscribes.
pub(super) async fn workspaces(
    client: &mut DaemonClient,
    include_background: Option<bool>,
    subscribe: Option<SubscribeRequest>,
) -> Result<FetchWorkspacesResponsePayload, ClientError> {
    let id = new_request_id();
    let request = workspaces_request(id.clone(), include_background, None, subscribe);
    let SessionOutboundMessage::FetchWorkspacesResponse { payload } =
        client.request(request, &id).await?
    else {
        return Err(unexpected());
    };
    let mut whole = *payload;
    while let Some(cursor) = next(whole.page_info.has_more, &whole.page_info.next_cursor) {
        let id = new_request_id();
        let request = workspaces_request(id.clone(), include_background, Some(cursor), None);
        let SessionOutboundMessage::FetchWorkspacesResponse { payload } =
            client.request(request, &id).await?
        else {
            return Err(unexpected());
        };
        whole.entries.extend(payload.entries);
        whole.page_info = payload.page_info;
    }
    Ok(whole)
}

/// Every agent, in the first page's payload.
pub(super) async fn agents(
    client: &mut DaemonClient,
) -> Result<FetchAgentsResponsePayload, ClientError> {
    let include_background = client.supports_background_workspaces().then_some(true);
    let id = new_request_id();
    let request = agents_request(id.clone(), include_background, None, None);
    let SessionOutboundMessage::FetchAgentsResponse { payload } =
        client.request(request, &id).await?
    else {
        return Err(unexpected());
    };
    let mut whole = *payload;
    while let Some(cursor) = next(whole.page_info.has_more, &whole.page_info.next_cursor) {
        let id = new_request_id();
        let request = agents_request(id.clone(), include_background, Some(cursor), None);
        let SessionOutboundMessage::FetchAgentsResponse { payload } =
            client.request(request, &id).await?
        else {
            return Err(unexpected());
        };
        whole.entries.extend(payload.entries);
        whole.page_info = payload.page_info;
    }
    Ok(whole)
}
