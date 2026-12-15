use crate::{router::SessionContext, services::DaemonServices};

pub(crate) async fn subscribe(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsFileSubscribeRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.file.subscribe.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn unsubscribe(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsFileUnsubscribeRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.file.unsubscribe.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}
