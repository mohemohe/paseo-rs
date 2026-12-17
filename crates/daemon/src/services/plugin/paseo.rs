//! Server-plugin Paseo API calls routed through the daemon's existing session
//! handlers. Each call runs against a private synthetic session so the plugin
//! receives the same wire-shaped result as a regular modern client.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::services::usage::USAGE_OFF_MESSAGE;
use paseo_protocol::{
    DaemonPermission, SessionInboundMessage, UsageEntryReport, UsageListReportsResponsePayload,
    UsageListReportsUpdatePayload, UsageProblem, UsageReportEntry,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::router::{
    DeliveryCapabilities, OutboundFrame, OutboundSender, SessionContext, outbound_channel,
};
use crate::services::DaemonServices;

pub(super) type ServicesCell = Arc<OnceLock<Weak<DaemonServices>>>;

static NEXT_SUBSCRIPTION_CONNECTION_ID: AtomicU64 = AtomicU64::new(1 << 63);

fn next_subscription_connection_id() -> u64 {
    NEXT_SUBSCRIPTION_CONNECTION_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
pub(super) enum PaseoDelivery {
    Subscribed {
        subscription_id: u64,
        result: Result<Value, String>,
    },
    Event {
        subscription_id: u64,
        event: Value,
    },
    Closed {
        subscription_id: u64,
        error: Option<String>,
    },
}

pub(super) type PaseoDeliver = Arc<dyn Fn(PaseoDelivery) -> bool + Send + Sync>;

struct ActiveSubscription {
    disconnect: watch::Sender<bool>,
    abort: tokio::task::AbortHandle,
}

impl Drop for ActiveSubscription {
    fn drop(&mut self) {
        let _ = self.disconnect.send_replace(true);
        self.abort.abort();
    }
}

/// Per-worker bridge for the long-lived Paseo API subscriptions owned by one
/// plugin process. Dropping it disconnects every session and stops their
/// forwarders.
pub(super) struct PaseoHost {
    services: ServicesCell,
    plugin_id: String,
    deliver: PaseoDeliver,
    handle: tokio::runtime::Handle,
    active: Mutex<HashMap<u64, ActiveSubscription>>,
}

impl PaseoHost {
    pub(super) fn new(services: ServicesCell, plugin_id: String, deliver: PaseoDeliver) -> Self {
        Self {
            services,
            plugin_id,
            deliver,
            handle: tokio::runtime::Handle::current(),
            active: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn release(&self, subscription_id: u64) {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&subscription_id);
        drop(active);
    }

    pub(super) fn subscribe(
        self: &Arc<Self>,
        subscription_id: u64,
        method: String,
        payload: Value,
    ) {
        let services = match self.services.get().and_then(Weak::upgrade) {
            Some(services) => services,
            None => {
                (self.deliver)(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err("Plugin has no daemon connection".to_owned()),
                });
                return;
            }
        };
        let request = match build_subscription(&method, payload) {
            Ok(request) => request,
            Err(error) => {
                (self.deliver)(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err(error),
                });
                return;
            }
        };
        let (disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, frames) = outbound_channel(256, disconnect_rx.clone());
        let ctx = plugin_session_context(
            next_subscription_connection_id(),
            &services,
            &self.plugin_id,
            disconnect_rx,
            outbound,
        );
        let deliver = Arc::clone(&self.deliver);
        let task = self.handle.spawn(async move {
            // Hosts list observers keep only their outbound sender and a weak
            // handle to the subscription registry; the session context must
            // stay alive for the whole subscription.
            let _session = ctx.clone();
            let BuildSubscription {
                inbound,
                response_type,
                request_id,
            } = request;
            let dispatch = crate::router::dispatch(Arc::clone(&services), ctx, inbound);
            serve_subscription(
                frames,
                response_type,
                request_id,
                subscription_id,
                deliver,
                dispatch,
            )
            .await;
        });
        let abort = task.abort_handle();
        drop(task);
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(subscription_id, ActiveSubscription { disconnect, abort });
    }
}

struct BuildSubscription {
    inbound: SessionInboundMessage,
    response_type: &'static str,
    request_id: String,
}

pub(super) async fn call(
    services: ServicesCell,
    plugin_id: &str,
    method: String,
    payload: Value,
) -> Result<Value, String> {
    let services = services
        .get()
        .and_then(Weak::upgrade)
        .ok_or_else(|| "Plugin has no daemon connection".to_owned())?;
    match method.as_str() {
        "agents.list" => agents_list(services, plugin_id, payload).await,
        "agents.create" => agents_create(services, plugin_id, payload).await,
        "workspaces.list" => workspaces_list(services, plugin_id, payload).await,
        "workspaces.create" => workspaces_create(services, plugin_id, payload).await,
        "workspaces.find" => workspaces_find(services, plugin_id, payload).await,
        "workspaces.open" => workspaces_open(services, plugin_id, payload).await,
        "workspaces.archive" => workspaces_archive(services, plugin_id, payload).await,
        "workspaces.setTitle" => workspace_title_set(services, plugin_id, payload).await,
        "workspaces.setMetadata" => workspace_metadata_update(services, plugin_id, payload).await,
        "workspaces.setPinned" => workspace_pin_set(services, plugin_id, payload).await,
        "workspaces.setLabel" => workspace_label_set(services, plugin_id, payload).await,
        "workspaces.listLabels" => workspace_label_list(services, plugin_id, payload).await,
        "workspaces.setBaseBranch" => workspace_base_branch_set(services, plugin_id, payload).await,
        "projects.list" => projects_list(services, plugin_id, payload).await,
        "providers.listModels" => {
            provider_message(
                services,
                plugin_id,
                payload,
                "list_provider_models_request",
                &["provider", "cwd"],
                "list_provider_models_response",
            )
            .await
        }
        "providers.listModes" => {
            provider_message(
                services,
                plugin_id,
                payload,
                "list_provider_modes_request",
                &["provider", "cwd"],
                "list_provider_modes_response",
            )
            .await
        }
        "providers.listControls" => {
            provider_draft_message(
                services,
                plugin_id,
                payload,
                "provider.controls.list.request",
                "provider.controls.list.response",
            )
            .await
        }
        "providers.listFeatures" => {
            provider_draft_message(
                services,
                plugin_id,
                payload,
                "list_provider_features_request",
                "list_provider_features_response",
            )
            .await
        }
        "providers.listAvailable" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            perform(
                services,
                plugin_id,
                json!({
                    "type": "list_available_providers_request",
                    "requestId": request_id,
                }),
                "list_available_providers_response",
            )
            .await
        }
        "providers.snapshot" => {
            provider_message(
                services,
                plugin_id,
                payload,
                "get_providers_snapshot_request",
                &["cwd", "ifNoneMatch"],
                "get_providers_snapshot_response",
            )
            .await
        }
        "providers.refresh" => {
            provider_message(
                services,
                plugin_id,
                payload,
                "refresh_providers_snapshot_request",
                &["cwd", "providers"],
                "refresh_providers_snapshot_response",
            )
            .await
        }
        "providers.diagnostic" => {
            provider_message(
                services,
                plugin_id,
                payload,
                "provider_diagnostic_request",
                &["provider"],
                "provider_diagnostic_response",
            )
            .await
        }
        "providers.listUsage" => providers_list_usage(services, plugin_id, payload).await,
        "config.get" => config_get(services, plugin_id, payload).await,
        "config.patch" => config_patch(services, plugin_id, payload).await,
        "hosts.list" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            perform(
                services,
                plugin_id,
                json!({"type": "hosts.list.request", "requestId": request_id}),
                "hosts.list.response",
            )
            .await
        }
        "hosts.add" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            let input = options
                .remove("input")
                .filter(Value::is_object)
                .ok_or_else(|| "hosts.add requires an input object".to_owned())?;
            perform(
                services,
                plugin_id,
                json!({
                    "type": "hosts.add.request",
                    "requestId": request_id,
                    "input": input,
                }),
                "hosts.add.response",
            )
            .await
        }
        "hosts.update" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            let registration_id = options
                .get("registrationId")
                .and_then(Value::as_str)
                .ok_or_else(|| "hosts.update requires a string registrationId".to_owned())?
                .to_owned();
            let patch = options
                .remove("patch")
                .filter(Value::is_object)
                .ok_or_else(|| "hosts.update requires a patch object".to_owned())?;
            perform(
                services,
                plugin_id,
                json!({
                    "type": "hosts.update.request",
                    "requestId": request_id,
                    "registrationId": registration_id,
                    "patch": patch,
                }),
                "hosts.update.response",
            )
            .await
        }
        "hosts.remove" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            let registration_id = options
                .get("registrationId")
                .and_then(Value::as_str)
                .ok_or_else(|| "hosts.remove requires a string registrationId".to_owned())?
                .to_owned();
            perform(
                services,
                plugin_id,
                json!({
                    "type": "hosts.remove.request",
                    "requestId": request_id,
                    "registrationId": registration_id,
                }),
                "hosts.remove.response",
            )
            .await
        }
        other => Err(format!(
            "Paseo API method '{other}' is not supported by the paseo-rs plugin runtime"
        )),
    }
}

fn object(payload: &Value) -> Result<Map<String, Value>, String> {
    match payload {
        Value::Object(map) => Ok(map.clone()),
        Value::Null => Ok(Map::new()),
        _ => Err("Paseo API options must be an object".to_owned()),
    }
}

fn take_request_id(options: &mut Map<String, Value>) -> Result<String, String> {
    match options.remove("requestId") {
        None | Some(Value::Null) => Ok(uuid::Uuid::new_v4().to_string()),
        Some(Value::String(id)) if !id.is_empty() => Ok(id),
        Some(Value::String(_)) => Ok(uuid::Uuid::new_v4().to_string()),
        Some(_) => Err("requestId must be a string".to_owned()),
    }
}

fn copy_fields(target: &mut Map<String, Value>, source: &Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(value) = source.get(*field)
            && !value.is_null()
        {
            target.insert((*field).to_owned(), value.clone());
        }
    }
}

async fn agents_list(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    options.remove("timeout");
    options.remove("signal");
    if options
        .get("subscribe")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "agents.list subscriptions are not supported by the paseo-rs plugin runtime".into(),
        );
    }
    options.remove("subscribe");
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("fetch_agents_request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
            "scope",
            "filter",
            "order",
            "sort",
            "page",
            "sync",
            "includeBackground",
        ],
    );
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "fetch_agents_response",
    )
    .await
}

fn agents_create_message(payload: &Value, subscribe: bool) -> Result<Map<String, Value>, String> {
    let mut options = object(payload)?;
    options.remove("onEvent");
    options.remove("workspaceId");
    let workspace_id = payload
        .get("workspaceId")
        .filter(|value| !value.is_null())
        .cloned();
    let request_id = take_request_id(&mut options)?;
    if !options.get("idempotencyKey").is_some_and(Value::is_string) {
        options.insert(
            "idempotencyKey".into(),
            json!(uuid::Uuid::new_v4().to_string()),
        );
    }
    let mut message = Map::new();
    message.insert("type".into(), json!("agent.create.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
            "idempotencyKey",
            "config",
            "env",
            "callerAgentId",
            "initialPrompt",
            "clientMessageId",
            "outputSchema",
            "images",
            "autoArchive",
            "internal",
            "background",
            "labels",
            "metadata",
            "worktreeName",
            "git",
            "worktree",
            "attachments",
            "agentId",
            "subscribe",
        ],
    );
    if subscribe {
        message.insert("subscribe".into(), json!(true));
    }
    if !message.get("config").is_some_and(Value::is_object) {
        return Err("agents.create requires a config object".into());
    }
    if let Some(workspace_id) = workspace_id {
        message.insert("workspaceId".into(), workspace_id);
    }
    Ok(message)
}

async fn agents_create(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let message = agents_create_message(&payload, false)?;
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "agent.create.response",
    )
    .await
}

async fn workspaces_open(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let cwd = options
        .remove("cwd")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| "workspaces.open requires a string cwd".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({"type": "open_project_request", "requestId": request_id, "cwd": cwd}),
        "open_project_response",
    )
    .await
}

async fn workspaces_archive(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.archive requires a string workspaceId".to_owned())?
        .to_owned();
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("archive_workspace_request"));
    message.insert("requestId".into(), json!(request_id));
    message.insert("workspaceId".into(), json!(workspace_id));
    copy_fields(&mut message, &options, &["force"]);
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "archive_workspace_response",
    )
    .await
}

async fn workspace_title_set(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setTitle requires a string workspaceId".to_owned())?
        .to_owned();
    let title = options
        .remove("title")
        .ok_or_else(|| "workspaces.setTitle requires a title string or null".to_owned())?;
    if !(title.is_null() || title.is_string()) {
        return Err("workspaces.setTitle requires a title string or null".into());
    }
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({
            "type": "workspace.title.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "title": title,
        }),
        "workspace.title.set.response",
    )
    .await
}

async fn workspace_metadata_update(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setMetadata requires a string workspaceId".to_owned())?
        .to_owned();
    let patch = options
        .remove("patch")
        .filter(Value::is_object)
        .ok_or_else(|| "workspaces.setMetadata requires a patch object".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({
            "type": "workspace.metadata.update.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "patch": patch,
        }),
        "workspace.metadata.update.response",
    )
    .await
}

async fn workspace_pin_set(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setPinned requires a string workspaceId".to_owned())?
        .to_owned();
    let pinned = options
        .remove("pinned")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| "workspaces.setPinned requires a boolean pinned".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({
            "type": "workspace.pin.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "pinned": pinned,
        }),
        "workspace.pin.set.response",
    )
    .await
}

async fn workspace_label_list(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("workspace.label.list.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, &["sync"]);
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "workspace.label.list.response",
    )
    .await
}

async fn workspace_label_set(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setLabel requires a string workspaceId".to_owned())?
        .to_owned();
    let label = options
        .remove("label")
        .filter(Value::is_object)
        .ok_or_else(|| "workspaces.setLabel requires a label object".to_owned())?;
    let assigned = options
        .remove("assigned")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| "workspaces.setLabel requires a boolean assigned".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({
            "type": "workspace.label.assignment.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "label": label,
            "assigned": assigned,
        }),
        "workspace.label.assignment.set.response",
    )
    .await
}

async fn workspace_base_branch_set(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setBaseBranch requires a string workspaceId".to_owned())?
        .to_owned();
    let base_ref = options
        .remove("baseRef")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| "workspaces.setBaseBranch requires a string baseRef".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({
            "type": "workspace.base_branch.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "baseRef": base_ref,
        }),
        "workspace.base_branch.set.response",
    )
    .await
}

async fn providers_list_usage(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let inbound: SessionInboundMessage = serde_json::from_value(json!({
        "type": "usage.list_reports.request",
        "requestId": request_id,
    }))
    .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    let (cancel, disconnect) = watch::channel(false);
    let (outbound, mut frames) = outbound_channel(256, disconnect.clone());
    let ctx = plugin_session_context(0, &services, plugin_id, disconnect, outbound);
    crate::router::dispatch(services, ctx, inbound).await;
    let mut reports = Vec::new();
    let response = loop {
        let Some(frame) = frames.recv().await else {
            return Err("No response from daemon for Paseo API request".to_owned());
        };
        let OutboundFrame::Text(text) = frame else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
        let message = value.get("message").cloned().unwrap_or(value);
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error"
            && payload.get("requestId").and_then(Value::as_str) == Some(request_id.as_str())
        {
            return Err(payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Paseo API request failed")
                .to_owned());
        }
        let matches_id = payload
            .get("requestId")
            .and_then(Value::as_str)
            .is_none_or(|id| id == request_id);
        if !matches_id {
            continue;
        }
        match kind {
            "usage.list_reports.update" => {
                let update: UsageListReportsUpdatePayload = serde_json::from_value(payload)
                    .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
                reports.push(*update.report);
            }
            "usage.list_reports.response" => {
                let response_payload: UsageListReportsResponsePayload =
                    serde_json::from_value(payload)
                        .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
                break response_payload;
            }
            _ => {}
        }
    };
    drop(cancel);
    if let Some(error) = response.error.as_option() {
        if error == USAGE_OFF_MESSAGE {
            return Err(error.clone());
        }
        return Err(format!("Failed to list provider usage: {error}"));
    }
    Ok(legacy_provider_usage(request_id, reports))
}

fn legacy_provider_usage(request_id: String, reports: Vec<UsageReportEntry>) -> Value {
    let now_ms = crate::router::unix_time_ms();
    let fetched_at = reports
        .iter()
        .map(|entry| entry.fetched_at.as_str())
        .min()
        .map(str::to_owned)
        .unwrap_or_else(crate::router::iso8601_utc_now);
    let providers = reports
        .into_iter()
        .filter_map(|entry| {
            let (status, report) = match &entry.report {
                UsageEntryReport::Available(report) => ("available", Some(report)),
                UsageEntryReport::Unavailable { .. } => ("unavailable", None),
                UsageEntryReport::Error(_) => ("error", None),
                UsageEntryReport::NotFetched => return None,
            };
            let display_name = match entry
                .account
                .label
                .as_deref()
                .filter(|label| !label.is_empty())
            {
                Some(label) => format!("{} ({label})", entry.source_label),
                None => entry.source_label.clone(),
            };
            let error = match &entry.report {
                UsageEntryReport::Error(error) => json!(error.error),
                UsageEntryReport::Unavailable { problem } => {
                    json!(legacy_usage_problem(problem, now_ms))
                }
                UsageEntryReport::Available(_) | UsageEntryReport::NotFetched => Value::Null,
            };
            let (plan_label, windows, balances, details) = match report {
                Some(report) => (
                    json!(report.plan_label),
                    json!(report.windows),
                    json!(report.balances.clone().unwrap_or_default()),
                    json!(report.details.clone().unwrap_or_default()),
                ),
                None => (Value::Null, json!([]), json!([]), json!([])),
            };
            Some(json!({
                "providerId": entry.source_id,
                "displayName": display_name,
                "status": status,
                "planLabel": plan_label,
                "windows": windows,
                "balances": balances,
                "details": details,
                "error": error,
            }))
        })
        .collect::<Vec<_>>();
    json!({
        "requestId": request_id,
        "fetchedAt": fetched_at,
        "providers": providers,
    })
}

fn legacy_usage_problem(problem: &UsageProblem, now_ms: i64) -> String {
    if let UsageProblem::NoQuota { detail } = problem {
        return detail.clone();
    }
    let refreshed_by = match problem {
        UsageProblem::Expired { refreshed_by, .. }
        | UsageProblem::Rejected { refreshed_by, .. } => refreshed_by.as_deref(),
        UsageProblem::NoQuota { .. } => None,
    };
    let remedy = match refreshed_by.filter(|tool| !tool.is_empty()) {
        Some(tool) => format!("Run {tool} to refresh it."),
        None => "Sign in again.".to_owned(),
    };
    match problem {
        UsageProblem::Rejected { status, .. } => {
            format!("Login rejected (HTTP {status}). {remedy}")
        }
        UsageProblem::Expired { expires_at, .. } => {
            let elapsed = crate::services::workspace::iso8601_to_unix_ms(expires_at.as_str())
                .map(|expires_at| now_ms.saturating_sub(expires_at).max(0))
                .unwrap_or(0);
            let ago = if elapsed >= 86_400_000 {
                format!("{}d ago", elapsed / 86_400_000)
            } else if elapsed >= 3_600_000 {
                format!("{}h ago", elapsed / 3_600_000)
            } else if elapsed >= 60_000 {
                format!("{}m ago", elapsed / 60_000)
            } else {
                "just now".to_owned()
            };
            format!("Login expired {ago}. {remedy}")
        }
        UsageProblem::NoQuota { .. } => unreachable!(),
    }
}

async fn workspaces_list(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    options.remove("timeout");
    options.remove("signal");
    if options
        .get("subscribe")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "workspaces.list subscriptions are not supported by the paseo-rs plugin runtime".into(),
        );
    }
    options.remove("subscribe");
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("fetch_workspaces_request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &["filter", "sort", "page", "sync", "includeBackground"],
    );
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "fetch_workspaces_response",
    )
    .await
}

async fn workspaces_create(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    if options.get("onEvent").is_some_and(|value| !value.is_null()) {
        return Err(
            "workspaces.create onEvent is not supported by the paseo-rs plugin runtime".into(),
        );
    }
    options.remove("onEvent");
    if let Some(agent) = options.get_mut("agent").and_then(Value::as_object_mut) {
        // The embedded workspace-agent creation path rejects callerAgentId,
        // so keep the parent relationship as the label upstream records.
        if let Some(caller) = agent.remove("callerAgentId")
            && let Some(caller) = caller.as_str().filter(|id| !id.is_empty())
            && let Some(labels) = agent
                .entry("labels")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        {
            labels
                .entry("paseo.parent-agent-id")
                .or_insert_with(|| json!(caller));
        }
    }
    let request_id = take_request_id(&mut options)?;
    if !options.get("idempotencyKey").is_some_and(Value::is_string) {
        options.insert(
            "idempotencyKey".into(),
            json!(uuid::Uuid::new_v4().to_string()),
        );
    }
    let mut message = Map::new();
    message.insert("type".into(), json!("workspace.create.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
            "workspaceId",
            "agent",
            "idempotencyKey",
            "title",
            "metadata",
            "firstAgentContext",
            "internal",
            "background",
            "callerAgentId",
            "source",
        ],
    );
    if !message.contains_key("source") {
        return Err("workspaces.create requires a source".into());
    }
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "workspace.create.response",
    )
    .await
}

async fn workspaces_find(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.find requires a string workspaceId".to_owned())?
        .to_owned();
    let mut request_id = take_request_id(&mut options)?;
    let mut cursor: Option<String> = None;
    loop {
        let mut page = Map::new();
        page.insert("limit".into(), json!(200));
        if let Some(cursor) = &cursor {
            page.insert("cursor".into(), json!(cursor));
        }
        let mut filter = Map::new();
        filter.insert("query".into(), json!(workspace_id));
        filter.insert("includeBackground".into(), json!(true));
        let mut message = Map::new();
        message.insert("type".into(), json!("fetch_workspaces_request"));
        message.insert("requestId".into(), json!(request_id));
        message.insert("filter".into(), Value::Object(filter));
        message.insert("page".into(), Value::Object(page));
        let result = perform(
            Arc::clone(&services),
            plugin_id,
            Value::Object(message),
            "fetch_workspaces_response",
        )
        .await?;
        if let Some(entry) = result
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| {
                entries.iter().find(|entry| {
                    entry.get("id").and_then(Value::as_str) == Some(workspace_id.as_str())
                })
            })
        {
            return Ok(entry.clone());
        }
        let next = result
            .get("pageInfo")
            .and_then(|page| page.get("nextCursor"))
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_owned);
        match next {
            Some(next) => {
                cursor = Some(next);
                request_id = uuid::Uuid::new_v4().to_string();
            }
            None => return Ok(Value::Null),
        }
    }
}

async fn projects_list(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("project.list.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, &["sync"]);
    perform(
        services,
        plugin_id,
        Value::Object(message),
        "project.list.response",
    )
    .await
}

async fn provider_message(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
    kind: &str,
    fields: &[&str],
    response_type: &str,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!(kind));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, fields);
    perform(services, plugin_id, Value::Object(message), response_type).await
}

async fn provider_draft_message(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
    kind: &str,
    response_type: &str,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let draft_config = options
        .remove("draftConfig")
        .filter(Value::is_object)
        .ok_or_else(|| format!("{kind} requires a draftConfig object"))?;
    let message = json!({
        "type": kind,
        "requestId": request_id,
        "draftConfig": draft_config,
    });
    perform(services, plugin_id, message, response_type).await
}

async fn config_get(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        plugin_id,
        json!({"type": "get_daemon_config_request", "requestId": request_id}),
        "get_daemon_config_response",
    )
    .await
}

async fn config_patch(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    payload: Value,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let config = options
        .remove("config")
        .filter(Value::is_object)
        .ok_or_else(|| "config.patch requires a config object".to_owned())?;
    perform(
        services,
        plugin_id,
        json!({
            "type": "set_daemon_config_request",
            "requestId": request_id,
            "config": config,
        }),
        "set_daemon_config_response",
    )
    .await
}

async fn perform(
    services: Arc<DaemonServices>,
    plugin_id: &str,
    message: Value,
    response_type: &str,
) -> Result<Value, String> {
    let request_id = message
        .get("requestId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Paseo API request is missing requestId".to_owned())?
        .to_owned();
    let inbound: SessionInboundMessage = serde_json::from_value(message)
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    let (_cancel, disconnect) = watch::channel(false);
    let (outbound, mut frames) = outbound_channel(256, disconnect.clone());
    let ctx = plugin_session_context(0, &services, plugin_id, disconnect, outbound);
    crate::router::dispatch(services, ctx, inbound).await;
    loop {
        let Some(frame) = frames.recv().await else {
            return Err("No response from daemon for Paseo API request".to_owned());
        };
        let OutboundFrame::Text(text) = frame else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
        let message = value.get("message").cloned().unwrap_or(value);
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error"
            && payload.get("requestId").and_then(Value::as_str) == Some(request_id.as_str())
        {
            return Err(payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Paseo API request failed")
                .to_owned());
        }
        if kind == response_type {
            let matches_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .is_none_or(|id| id == request_id);
            if matches_id {
                return Ok(payload);
            }
        }
    }
}

fn plugin_session_context(
    connection_id: u64,
    services: &Arc<DaemonServices>,
    plugin_id: &str,
    disconnect: watch::Receiver<bool>,
    outbound: OutboundSender,
) -> SessionContext {
    let ctx = SessionContext::new(connection_id, outbound, disconnect);
    ctx.set_auth_method(crate::services::password::AuthMethod::Plugin);
    let plugin_identity = format!("plugin:{plugin_id}");
    ctx.set_client_id(plugin_identity.clone());
    ctx.set_owned_subscriptions(true);
    ctx.set_effective_permissions(vec![
        DaemonPermission::DaemonRead,
        DaemonPermission::DaemonManage,
        DaemonPermission::TunnelManage,
        DaemonPermission::AccessManage,
        DaemonPermission::WorkspaceRead,
        DaemonPermission::WorkspaceWrite,
        DaemonPermission::WorkspaceManage,
        DaemonPermission::AutomationManage,
        DaemonPermission::HubExecute,
    ]);
    ctx.set_delivery_capabilities(DeliveryCapabilities {
        background_agents: true,
        agent_active_turn_behaviors: true,
        timeline_rewind_operations: true,
        timeline_notifications: true,
        plugin_timeline_items: true,
        timeline_provider_switches: true,
        reasoning_merge_enum: true,
        ..Default::default()
    });
    let mut server_info = services.server_info().clone();
    server_info.source_id = Some(plugin_identity);
    ctx.hosts.hello(&server_info, Some(false), None);
    ctx
}

fn build_subscription(method: &str, payload: Value) -> Result<BuildSubscription, String> {
    match method {
        "events.observe" => {
            let mut options = object(&payload)?;
            let events = options
                .get("events")
                .cloned()
                .filter(Value::is_array)
                .ok_or_else(|| "events.observe requires an events array".to_owned())?;
            let request_id = take_request_id(&mut options)?;
            let mut message = Map::new();
            message.insert(
                "type".into(),
                json!("session.events.set_subscription.request"),
            );
            message.insert("requestId".into(), json!(request_id));
            message.insert("events".into(), events);
            copy_fields(&mut message, &options, &["notifications"]);
            subscription_request(message, "session.events.set_subscription.response")
        }
        "hosts.observe" => {
            let request_id = uuid::Uuid::new_v4().to_string();
            let mut message = Map::new();
            message.insert("type".into(), json!("hosts.list.request"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("observe".into(), json!(true));
            subscription_request(message, "hosts.list.response")
        }
        "agents.create" => {
            let message = agents_create_message(&payload, true)?;
            subscription_request(message, "agent.create.response")
        }
        "agents.list" => {
            let mut options = object(&payload)?;
            let subscribe = options.remove("subscribe").filter(|value| !value.is_null());
            let Some(subscribe) = subscribe else {
                return Err("agents.list subscription requires subscribe".into());
            };
            if matches!(subscribe, Value::Bool(false)) {
                return Err("agents.list subscription requires subscribe".into());
            }
            if subscribe
                .as_object()
                .and_then(|object| object.get("subscriptionId"))
                .is_some_and(|value| !value.is_null())
            {
                return Err("Subscription IDs are assigned by the host".into());
            }
            let request_id = take_request_id(&mut options)?;
            let mut message = Map::new();
            message.insert("type".into(), json!("fetch_agents_request"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("subscribe".into(), json!({}));
            copy_fields(
                &mut message,
                &options,
                &[
                    "scope",
                    "filter",
                    "order",
                    "sort",
                    "page",
                    "sync",
                    "includeBackground",
                ],
            );
            subscription_request(message, "fetch_agents_response")
        }
        "workspaces.list" => {
            let mut options = object(&payload)?;
            let subscribe = options.remove("subscribe").filter(|value| !value.is_null());
            let Some(subscribe) = subscribe else {
                return Err("workspaces.list subscription requires subscribe".into());
            };
            if matches!(subscribe, Value::Bool(false)) {
                return Err("workspaces.list subscription requires subscribe".into());
            }
            if subscribe
                .as_object()
                .and_then(|object| object.get("subscriptionId"))
                .is_some_and(|value| !value.is_null())
            {
                return Err("Subscription IDs are assigned by the host".into());
            }
            let request_id = take_request_id(&mut options)?;
            let mut message = Map::new();
            message.insert("type".into(), json!("fetch_workspaces_request"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("subscribe".into(), json!({}));
            copy_fields(
                &mut message,
                &options,
                &["filter", "sort", "page", "sync", "includeBackground"],
            );
            subscription_request(message, "fetch_workspaces_response")
        }
        other => Err(format!(
            "Paseo API subscription '{other}' is not supported by the paseo-rs plugin runtime"
        )),
    }
}

fn subscription_request(
    message: Map<String, Value>,
    response_type: &'static str,
) -> Result<BuildSubscription, String> {
    let request_id = message
        .get("requestId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Paseo API request is missing requestId".to_owned())?
        .to_owned();
    let inbound: SessionInboundMessage = serde_json::from_value(Value::Object(message))
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    Ok(BuildSubscription {
        inbound,
        response_type,
        request_id,
    })
}

enum SnapshotOutcome {
    Snapshot(Value),
    Failed(String),
    Closed,
}

async fn serve_subscription<F>(
    mut frames: tokio::sync::mpsc::Receiver<OutboundFrame>,
    response_type: &'static str,
    request_id: String,
    subscription_id: u64,
    deliver: PaseoDeliver,
    dispatch: F,
) where
    F: std::future::Future<Output = ()>,
{
    let frames_task = async move {
        let snapshot = match read_subscription_snapshot(
            &mut frames,
            response_type,
            &request_id,
            &deliver,
            subscription_id,
        )
        .await
        {
            SnapshotOutcome::Snapshot(snapshot) => snapshot,
            SnapshotOutcome::Failed(error) => {
                deliver(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err(error),
                });
                return;
            }
            SnapshotOutcome::Closed => return,
        };
        if !deliver(PaseoDelivery::Subscribed {
            subscription_id,
            result: Ok(snapshot),
        }) {
            return;
        }
        let mut connected = true;
        while let Some(frame) = frames.recv().await {
            let OutboundFrame::Text(text) = frame else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(event) = value.get("message").cloned() else {
                continue;
            };
            if !deliver(PaseoDelivery::Event {
                subscription_id,
                event,
            }) {
                connected = false;
                break;
            }
        }
        if connected {
            deliver(PaseoDelivery::Closed {
                subscription_id,
                error: None,
            });
        }
    };
    tokio::join!(dispatch, frames_task);
}

async fn read_subscription_snapshot(
    frames: &mut tokio::sync::mpsc::Receiver<OutboundFrame>,
    response_type: &str,
    request_id: &str,
    deliver: &PaseoDeliver,
    subscription_id: u64,
) -> SnapshotOutcome {
    loop {
        let Some(frame) = frames.recv().await else {
            return SnapshotOutcome::Failed(
                "No response from daemon for Paseo API request".to_owned(),
            );
        };
        let OutboundFrame::Text(text) = frame else {
            continue;
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                return SnapshotOutcome::Failed(format!("Invalid Paseo API response: {error}"));
            }
        };
        let message = value.get("message").cloned().unwrap_or(value);
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error"
            && payload.get("requestId").and_then(Value::as_str) == Some(request_id)
        {
            return SnapshotOutcome::Failed(
                payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Paseo API request failed")
                    .to_owned(),
            );
        }
        if kind == response_type {
            let matches_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .is_none_or(|id| id == request_id);
            if matches_id {
                return SnapshotOutcome::Snapshot(payload);
            }
        }
        if !deliver(PaseoDelivery::Event {
            subscription_id,
            event: message,
        }) {
            return SnapshotOutcome::Closed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn subscription_reads_frames_while_dispatch_is_running() {
        let (deliveries_tx, deliveries_rx) = std::sync::mpsc::channel();
        let deliveries_tx = Mutex::new(deliveries_tx);
        let deliver: PaseoDeliver = Arc::new(move |delivery| {
            deliveries_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .send(delivery)
                .is_ok()
        });
        let (_disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, frames) = outbound_channel(256, disconnect_rx);
        let dispatch = async move {
            let response = json!({
                "message": {
                    "type": "fetch_agents_response",
                    "payload": {
                        "requestId": "req-1",
                        "entries": [],
                        "pageInfo": {"hasMore": false, "nextCursor": null}
                    }
                }
            });
            assert!(outbound.send_text(response.to_string()).await);
            for revision in 0..300 {
                let update = json!({
                    "message": {
                        "type": "agent_update",
                        "payload": {"revision": revision}
                    }
                });
                if !outbound.send_text(update.to_string()).await {
                    break;
                }
            }
        };
        let started = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_subscription(
                frames,
                "fetch_agents_response",
                "req-1".to_owned(),
                7,
                deliver,
                dispatch,
            ),
        )
        .await
        .expect("subscription service should finish");
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "subscription frames waited for dispatch: {:?}",
            started.elapsed()
        );
        let deliveries: Vec<PaseoDelivery> = deliveries_rx.try_iter().collect();
        assert!(
            matches!(
                deliveries.first(),
                Some(PaseoDelivery::Subscribed {
                    subscription_id: 7,
                    result: Ok(_)
                })
            ),
            "{deliveries:?}"
        );
        assert_eq!(
            deliveries
                .iter()
                .filter(|delivery| matches!(delivery, PaseoDelivery::Event { .. }))
                .count(),
            300
        );
    }
}
