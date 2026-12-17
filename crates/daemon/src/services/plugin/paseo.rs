//! Server-plugin Paseo API calls routed through the daemon's existing session
//! handlers. Each call runs against a private synthetic session so the plugin
//! receives the same wire-shaped result as a regular modern client.

use std::sync::{Arc, OnceLock, Weak};

use paseo_protocol::{DaemonPermission, SessionInboundMessage};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::router::{DeliveryCapabilities, OutboundFrame, SessionContext, outbound_channel};
use crate::services::DaemonServices;

pub(super) type ServicesCell = Arc<OnceLock<Weak<DaemonServices>>>;

pub(super) async fn call(
    services: ServicesCell,
    method: String,
    payload: Value,
) -> Result<Value, String> {
    let services = services
        .get()
        .and_then(Weak::upgrade)
        .ok_or_else(|| "Plugin has no daemon connection".to_owned())?;
    match method.as_str() {
        "agents.list" => agents_list(services, payload).await,
        "workspaces.list" => workspaces_list(services, payload).await,
        "workspaces.create" => workspaces_create(services, payload).await,
        "workspaces.find" => workspaces_find(services, payload).await,
        "projects.list" => projects_list(services, payload).await,
        "providers.listModels" => {
            provider_message(
                services,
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
                payload,
                "provider.controls.list.request",
                "provider.controls.list.response",
            )
            .await
        }
        "providers.listFeatures" => {
            provider_draft_message(
                services,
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
                payload,
                "provider_diagnostic_request",
                &["provider"],
                "provider_diagnostic_response",
            )
            .await
        }
        "providers.listUsage" => {
            Err("providers.listUsage is not supported by the paseo-rs plugin runtime".into())
        }
        "config.get" => config_get(services, payload).await,
        "config.patch" => config_patch(services, payload).await,
        "hosts.list" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            perform(
                services,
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

async fn agents_list(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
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
    perform(services, Value::Object(message), "fetch_agents_response").await
}

async fn workspaces_list(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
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
        Value::Object(message),
        "fetch_workspaces_response",
    )
    .await
}

async fn workspaces_create(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    if options.get("onEvent").is_some_and(|value| !value.is_null()) {
        return Err(
            "workspaces.create onEvent is not supported by the paseo-rs plugin runtime".into(),
        );
    }
    options.remove("onEvent");
    if options
        .get("workspaceId")
        .is_some_and(|value| !value.is_null())
    {
        return Err("Update the host to use caller-selected creation IDs.".into());
    }
    options.remove("workspaceId");
    if options
        .get("agent")
        .and_then(Value::as_object)
        .and_then(|agent| agent.get("agentId"))
        .is_some_and(|value| !value.is_null())
    {
        return Err("Update the host to use caller-selected creation IDs.".into());
    }
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("workspace.create.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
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
        Value::Object(message),
        "workspace.create.response",
    )
    .await
}

async fn workspaces_find(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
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

async fn projects_list(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("project.list.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, &["sync"]);
    perform(services, Value::Object(message), "project.list.response").await
}

async fn provider_message(
    services: Arc<DaemonServices>,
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
    perform(services, Value::Object(message), response_type).await
}

async fn provider_draft_message(
    services: Arc<DaemonServices>,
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
    perform(services, message, response_type).await
}

async fn config_get(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    perform(
        services,
        json!({"type": "get_daemon_config_request", "requestId": request_id}),
        "get_daemon_config_response",
    )
    .await
}

async fn config_patch(services: Arc<DaemonServices>, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let config = options
        .remove("config")
        .filter(Value::is_object)
        .ok_or_else(|| "config.patch requires a config object".to_owned())?;
    perform(
        services,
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
    let (cancel, disconnect) = watch::channel(false);
    let (outbound, mut frames) = outbound_channel(256, disconnect.clone());
    let ctx = SessionContext::new(0, outbound, disconnect);
    ctx.set_auth_method(crate::services::password::AuthMethod::Plugin);
    ctx.set_client_id("paseo-plugin".to_owned());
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
    ctx.hosts.hello(services.server_info(), Some(false), None);
    crate::router::dispatch(services, ctx, inbound).await;
    let mut response = None;
    while let Ok(frame) = frames.try_recv() {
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
            drop(cancel);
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
                response = Some(payload);
            }
        }
    }
    drop(cancel);
    response.ok_or_else(|| "No response from daemon for Paseo API request".to_owned())
}
