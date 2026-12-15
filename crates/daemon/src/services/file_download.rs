use crate::{router::SessionContext, services::DaemonServices};

pub(crate) async fn token(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FileDownloadTokenRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("file_download_token_request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}
