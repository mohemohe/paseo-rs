use crate::{router::SessionContext, services::DaemonServices};

pub(crate) async fn write(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsFileWriteRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.file.write.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn create(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsEntryCreateRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.entry.create.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn rename(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsEntryRenameRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.entry.rename.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn duplicate(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsEntryDuplicateRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.entry.duplicate.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn delete(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::FsEntryDeleteRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("fs.entry.delete.request".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}
