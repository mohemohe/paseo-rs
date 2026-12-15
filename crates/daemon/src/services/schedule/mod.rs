use crate::{router::SessionContext, services::DaemonServices};

pub(crate) async fn list(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleListRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/list".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn create(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleCreateRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/create".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn inspect(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleInspectRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/inspect".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn logs(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleLogsRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/logs".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn pause(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::SchedulePauseRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/pause".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn resume(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleResumeRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/resume".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn delete(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleDeleteRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/delete".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn run_once(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleRunOnceRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/run-once".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

pub(crate) async fn update(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: paseo_protocol::ScheduleUpdateRequestPayload,
) {
    ctx.send_rpc_error(
        request.request_id,
        Some("schedule/update".into()),
        "Not implemented",
        Some("not_implemented".into()),
    )
    .await;
}

// Used by schedule handlers when a service operation fails.
#[allow(dead_code)]
pub(crate) async fn send_request_failed(
    ctx: &SessionContext,
    request_id: String,
    request_type: &str,
    error: String,
) {
    ctx.send_rpc_error(
        request_id,
        Some(request_type.into()),
        error,
        Some("schedule_request_failed".into()),
    )
    .await;
}
