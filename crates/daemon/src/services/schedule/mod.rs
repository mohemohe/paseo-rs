mod cron;
pub(crate) mod runner;
pub(crate) mod service;
mod store;
mod tz;

pub(super) use service::{iso, millis};

use crate::{router::SessionContext, services::DaemonServices};
use paseo_protocol::{RequiredNullable, SessionOutboundMessage};

pub(crate) async fn list(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleListRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.list().await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleListResponse {
                payload: Box::new(paseo_protocol::ScheduleListResponsePayload {
                    request_id,
                    schedules: value,
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/list", error).await,
    }
}

pub(crate) async fn create(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleCreateRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.create(request).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleCreateResponse {
                payload: Box::new(paseo_protocol::ScheduleCreateResponsePayload {
                    request_id,
                    schedule: RequiredNullable::value(value),
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/create", error).await,
    }
}

pub(crate) async fn inspect(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleInspectRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.inspect(request.schedule_id).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleInspectResponse {
                payload: Box::new(paseo_protocol::ScheduleInspectResponsePayload {
                    request_id,
                    schedule: RequiredNullable::value(value),
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/inspect", error).await,
    }
}

pub(crate) async fn logs(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleLogsRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.logs(request.schedule_id).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleLogsResponse {
                payload: Box::new(paseo_protocol::ScheduleLogsResponsePayload {
                    request_id,
                    runs: value,
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/logs", error).await,
    }
}

pub(crate) async fn pause(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::SchedulePauseRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.pause(request.schedule_id).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::SchedulePauseResponse {
                payload: Box::new(paseo_protocol::SchedulePauseResponsePayload {
                    request_id,
                    schedule: RequiredNullable::value(value),
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/pause", error).await,
    }
}

pub(crate) async fn resume(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleResumeRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.resume(request.schedule_id).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleResumeResponse {
                payload: Box::new(paseo_protocol::ScheduleResumeResponsePayload {
                    request_id,
                    schedule: RequiredNullable::value(value),
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/resume", error).await,
    }
}

pub(crate) async fn delete(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleDeleteRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.delete(request.schedule_id).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleDeleteResponse {
                payload: Box::new(paseo_protocol::ScheduleDeleteResponsePayload {
                    request_id,
                    schedule_id: value,
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/delete", error).await,
    }
}

pub(crate) async fn run_once(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleRunOnceRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.run_once(request.schedule_id).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleRunOnceResponse {
                payload: Box::new(paseo_protocol::ScheduleRunOnceResponsePayload {
                    request_id,
                    schedule: RequiredNullable::value(value),
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/run-once", error).await,
    }
}

pub(crate) async fn update(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: paseo_protocol::ScheduleUpdateRequestPayload,
) {
    let request_id = request.request_id.clone();
    match services.schedule.update(request).await {
        Ok(value) => {
            ctx.send_session(SessionOutboundMessage::ScheduleUpdateResponse {
                payload: Box::new(paseo_protocol::ScheduleUpdateResponsePayload {
                    request_id,
                    schedule: RequiredNullable::value(value),
                    error: RequiredNullable::null(),
                }),
            })
            .await;
        }
        Err(error) => send_request_failed(ctx, request_id, "schedule/update", error).await,
    }
}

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
