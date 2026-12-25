use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};

use paseo_core::paths::{get_relative_path_inside_root, resolve_path_string};
use paseo_core::{
    PersistedConfig, PluginSourceConfig, read_persisted_config, save_persisted_config,
};
use paseo_plugin_compiler::{
    CompiledPlugin, PluginManifest, PluginMedia, PluginRequirements as CompilerPluginRequirements,
    SemverRequirement,
};
use paseo_plugin_runtime::{
    PluginLogEntry as RuntimePluginLogEntry, PluginLogStream as RuntimePluginLogStream,
    PluginOutput, PluginProviderMetadata, PluginTunnelProviderMetadata,
};
use paseo_protocol::binary_frames::encode_plugin_output_frame;
use paseo_protocol::{
    IsoDateTimeString, OptionalNullable, PluginCatalogEntry, PluginCatalogGetRequestPayload,
    PluginCatalogGetResponsePayload, PluginDirectoryInspectRequestPayload,
    PluginDirectoryInspectResponsePayload, PluginDirectoryInstallRequestPayload,
    PluginIdRequestPayload, PluginListItem, PluginListRequestPayload, PluginListResponsePayload,
    PluginLogEntry as ProtocolPluginLogEntry, PluginLogStream as ProtocolPluginLogStream,
    PluginLogsGetRequestPayload, PluginLogsGetResponsePayload, PluginMutationResponsePayload,
    PluginRegistryGetRequestPayload, PluginRegistryGetResponsePayload,
    PluginRegistryListRequestPayload, PluginRegistryListResponsePayload,
    PluginRemoveResponsePayload, PluginRequirements as ProtocolPluginRequirements,
    PluginRpcInvokeRequestPayload, PluginRpcInvokeResponsePayload,
    PluginRpcSubscribeRequestPayload, PluginSetRequiredRequestPayload, PluginSourceIdentity,
    PluginSourceInstallRequestPayload, PluginSourceKind, PluginSourceUpdateApplyRequestPayload,
    PluginSourceUpdatePreviewRequestPayload, PluginStatus, PluginUpdateApply,
    PluginUpdateApplyOutcome, PluginUpdatePreview, PluginUpdateResponse, SessionOutboundMessage,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::access::Requirement;
use super::events::EventSources;
use crate::router::{SessionContext, iso8601_utc_from_unix_ms};
use paseo_protocol::{OtherStatusPayload, SessionEventSubscription};

mod access;
pub(crate) use access::{Admission, Connecting, Identity, Limits, Refusal, Via, session_closed};
#[allow(dead_code)]
mod agent_tools;
mod archive_checks;
pub(crate) mod caller;
#[allow(unused_imports)]
pub(crate) use agent_tools::{
    AgentLaunch, AgentOpenRequest, AgentOpening, AgentToolDescriptor, AgentToolResult,
    PluginAgentTools, PluginHookAgent, SessionCapabilities,
};
pub(crate) mod lifecycle;
mod managed_source;
use managed_source::{
    InstallInput, ManagedPluginSources, ManagedSourceOptions,
    PluginUpdatePreview as ManagedUpdatePreview, PluginUpdateProposal as ManagedUpdateProposal,
    PluginUpdateSelection, RegistryOptions,
};
mod icon;
mod notifications;
mod paseo;
pub(crate) use paseo::legacy_provider_usage;
mod policy;
pub(crate) use policy::{MessagePolicyAgent, MessagePolicyRequest, PermissionDecision};
mod runtime_controller;
mod subscriptions;
mod supervisor;
pub(crate) use runtime_controller::PluginRuntimeController as WorktreePlugins;
pub(crate) use runtime_controller::worktree::{
    validate_worktree_path, worktree_create_plugins, worktree_plugins,
};
use runtime_controller::{PluginRuntimeController, PluginRuntimeStatus};
use subscriptions::SubscriptionRelease;
pub(crate) use supervisor::InstallationCall;

use super::usage::plugin_sources::PluginUsageSource;

pub(crate) enum PluginRequest {
    RegistryList(Box<PluginRegistryListRequestPayload>),
    RegistryGet(Box<PluginRegistryGetRequestPayload>),
    List(Box<PluginListRequestPayload>),
    LogsGet(Box<PluginLogsGetRequestPayload>),
    DirectoryInstall(Box<PluginDirectoryInstallRequestPayload>),
    DirectoryInspect(Box<PluginDirectoryInspectRequestPayload>),
    SourceInstall(Box<PluginSourceInstallRequestPayload>),
    UpdatePreview(Box<PluginSourceUpdatePreviewRequestPayload>),
    UpdateApply(Box<PluginSourceUpdateApplyRequestPayload>),
    CatalogGet(Box<PluginCatalogGetRequestPayload>),
    Enable(Box<PluginIdRequestPayload>),
    SetRequired(Box<PluginSetRequiredRequestPayload>),
    Disable(Box<PluginIdRequestPayload>),
    Reload(Box<PluginIdRequestPayload>),
    Remove(Box<PluginIdRequestPayload>),
    RpcInvoke(Box<PluginRpcInvokeRequestPayload>),
    RpcSubscribe(Box<PluginRpcSubscribeRequestPayload>),
}

#[derive(Clone, Debug)]
struct OperationError {
    message: String,
}

impl OperationError {
    fn upstream(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

pub(crate) struct PluginService {
    daemon_config: super::daemon_config::DaemonConfigStore,
    paseo_home: PathBuf,
    /// The registry to use in place of the default one.
    registry: Option<String>,
    config_lifecycle: AsyncMutex<()>,
    managed_source_lifecycle: AsyncMutex<()>,
    plugin_lifecycles: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    runtime: Arc<PluginRuntimeController>,
    shutting_down: AtomicBool,
    /// Every configured plugin had its chance to start.
    started: AtomicBool,
    exits: AsyncMutex<mpsc::UnboundedReceiver<(String, String)>>,
}

impl EventSources {
    async fn catalog_changed(&self, plugin_id: &str) {
        self.announce_status(
            SessionEventSubscription::StatusPluginCatalogChanged,
            OtherStatusPayload {
                status: "plugin_catalog_changed".into(),
                fields: BTreeMap::from([("pluginId".into(), plugin_id.into())]),
            },
        )
        .await;
    }

    async fn settings_changed(&self, plugin_id: &str, settings_id: String) {
        self.announce_status(
            SessionEventSubscription::StatusPluginSettingsChanged,
            OtherStatusPayload {
                status: "plugin_settings_changed".into(),
                fields: BTreeMap::from([
                    ("pluginId".into(), plugin_id.into()),
                    ("settingsId".into(), settings_id.into()),
                ]),
            },
        )
        .await;
    }
}

impl PluginService {
    pub(crate) fn new(
        paseo_home: PathBuf,
        events: Arc<EventSources>,
        daemon_config: super::daemon_config::DaemonConfigStore,
        agent: super::agent::AgentService,
        registry: Option<String>,
    ) -> Self {
        let (exit_sender, exits) = mpsc::unbounded_channel();
        let runtime = Arc::new(PluginRuntimeController::new(
            events,
            Some(agent),
            Some(paseo_home.join("plugin-settings")),
            exit_sender,
        ));
        runtime_controller::worktree::register(&paseo_home, &runtime);
        Self {
            daemon_config,
            paseo_home,
            registry,
            config_lifecycle: AsyncMutex::new(()),
            managed_source_lifecycle: AsyncMutex::new(()),
            plugin_lifecycles: StdMutex::new(HashMap::new()),
            runtime,
            shutting_down: AtomicBool::new(false),
            started: AtomicBool::new(false),
            exits: AsyncMutex::new(exits),
        }
    }

    pub(crate) fn attach_services(&self, services: std::sync::Weak<super::DaemonServices>) {
        self.runtime.attach_services(services);
    }

    pub(crate) fn authentication(&self) -> &super::authentication::AuthenticationService {
        &self.runtime.authentication
    }

    pub(crate) fn provider_registrations(&self) -> Vec<(String, u64, PluginProviderMetadata)> {
        self.runtime.plugin_providers()
    }

    pub(crate) fn usage_sources(&self) -> Vec<PluginUsageSource> {
        self.runtime.plugin_usage_sources()
    }

    pub(crate) async fn usage_discover(
        &self,
        plugin_id: &str,
        source_id: &str,
        scope: Value,
    ) -> Result<Value, String> {
        self.runtime
            .usage_discover(plugin_id, source_id, scope)
            .await
    }

    pub(crate) async fn usage_fetch(
        &self,
        plugin_id: &str,
        source_id: &str,
        input: Value,
    ) -> Result<Value, String> {
        self.runtime.usage_fetch(plugin_id, source_id, input).await
    }

    #[allow(dead_code)]
    pub(crate) fn tunnel_provider_registrations(
        &self,
    ) -> Vec<(String, PluginTunnelProviderMetadata)> {
        self.runtime.plugin_tunnel_providers()
    }

    pub(crate) async fn provider_status(
        &self,
        plugin_id: &str,
        provider_id: &str,
        request: Value,
    ) -> Result<Value, String> {
        self.runtime
            .provider_status(plugin_id, provider_id, request)
            .await
    }

    /// Runs a hook of the provider for one of its instances.
    pub(crate) async fn provider_instance(
        &self,
        plugin_id: &str,
        provider_id: &str,
        request: Value,
    ) -> Result<Value, String> {
        self.runtime
            .provider_instance(plugin_id, provider_id, request)
            .await
    }

    /// Workspaces for which a provider returns the same key share its models and modes.
    pub(crate) async fn provider_catalog_key(
        &self,
        plugin_id: &str,
        provider_id: &str,
        options: Value,
    ) -> Result<Option<String>, String> {
        self.runtime
            .provider_catalog_key(plugin_id, provider_id, options)
            .await
    }

    pub(crate) async fn provider_catalog(
        &self,
        plugin_id: &str,
        provider_id: &str,
        options: Value,
    ) -> Result<Value, String> {
        self.runtime
            .provider_catalog(plugin_id, provider_id, options)
            .await
    }

    /// `reports` gets the output of an update while it runs.
    pub(crate) async fn provider_installation(
        &self,
        plugin_id: &str,
        provider_id: &str,
        call: InstallationCall,
        request: Value,
        timeout: std::time::Duration,
        reports: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Value, String> {
        self.runtime
            .provider_installation(plugin_id, provider_id, call, request, timeout, reports)
            .await
    }

    pub(crate) async fn connect_provider(
        &self,
        plugin_id: &str,
        provider_id: &str,
        request: Value,
    ) -> Result<paseo_agent::providers::PluginConnection, String> {
        self.runtime
            .connect_provider(plugin_id, provider_id, request)
            .await
    }

    pub(crate) async fn handle(&self, ctx: &SessionContext, message: PluginRequest) {
        match message {
            PluginRequest::RegistryList(payload) => {
                let request_id = payload.request_id.clone();
                match self.list_registry_plugins().await {
                    Ok(index) => {
                        ctx.send_session(SessionOutboundMessage::PluginRegistryListResponse {
                            payload: Box::new(PluginRegistryListResponsePayload {
                                request_id,
                                index,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.registry.list.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::RegistryGet(payload) => {
                let request_id = payload.request_id.clone();
                let id = payload.id.clone();
                match self.get_registry_plugin(&id).await {
                    Ok(plugin) => {
                        ctx.send_session(SessionOutboundMessage::PluginRegistryGetResponse {
                            payload: Box::new(PluginRegistryGetResponsePayload {
                                request_id,
                                plugin,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.registry.get.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::List(payload) => {
                let request_id = payload.request_id.clone();
                match self.list_plugins().await {
                    Ok(plugins) => {
                        ctx.send_session(SessionOutboundMessage::PluginListResponse {
                            payload: Box::new(PluginListResponsePayload {
                                request_id,
                                plugins,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.list.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::LogsGet(payload) => {
                let plugin_id = payload.plugin_id.to_string();
                match self.logs_get(&plugin_id).await {
                    Ok(entries) => {
                        ctx.send_session(SessionOutboundMessage::PluginLogsGetResponse {
                            payload: Box::new(PluginLogsGetResponsePayload {
                                request_id: payload.request_id.clone(),
                                plugin_id: payload.plugin_id.clone(),
                                entries,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.logs.get.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::DirectoryInstall(payload) => {
                let id = payload.id.as_ref().map(|id| id.as_str().to_owned());
                match self
                    .install_directory(payload.path.as_str(), id.as_deref())
                    .await
                {
                    Ok(plugin) => {
                        ctx.send_session(SessionOutboundMessage::PluginDirectoryInstallResponse {
                            payload: Box::new(PluginMutationResponsePayload {
                                request_id: payload.request_id.clone(),
                                plugin,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.directory.install.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::DirectoryInspect(payload) => {
                match self.inspect_directory(payload.path.as_str()).await {
                    Ok(id) => {
                        let id = paseo_protocol::PluginId::new(id)
                            .expect("validated plugin manifests contain valid ids");
                        ctx.send_session(SessionOutboundMessage::PluginDirectoryInspectResponse {
                            payload: Box::new(PluginDirectoryInspectResponsePayload {
                                request_id: payload.request_id.clone(),
                                id,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.directory.inspect.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::SourceInstall(payload) => match self.install_source(&payload).await {
                Ok(plugin) => {
                    ctx.send_session(SessionOutboundMessage::PluginSourceInstallResponse {
                        payload: Box::new(PluginMutationResponsePayload {
                            request_id: payload.request_id.clone(),
                            plugin,
                        }),
                    })
                    .await;
                }
                Err(error) => {
                    send_operation_error(
                        ctx,
                        "plugin.source.install.request",
                        &payload.request_id,
                        error,
                    )
                    .await;
                }
            },
            PluginRequest::UpdatePreview(payload) => {
                let request_id = payload.request_id.clone();
                match self.preview_updates(&payload).await {
                    Ok(plugins) => {
                        ctx.send_session(SessionOutboundMessage::PluginUpdatePreviewResponse {
                            payload: Box::new(PluginUpdateResponse {
                                request_id,
                                plugins,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.source.update.preview.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::UpdateApply(payload) => {
                let request_id = payload.request_id.clone();
                match parse_update_proposals(&payload.proposals) {
                    Ok(proposals) => {
                        let plugins = self.apply_updates(proposals).await;
                        ctx.send_session(SessionOutboundMessage::PluginUpdateApplyResponse {
                            payload: Box::new(PluginUpdateResponse {
                                request_id,
                                plugins,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.source.update.apply.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::Enable(payload) => {
                let plugin_id = payload.plugin_id.to_string();
                match self.enable_plugin(&plugin_id).await {
                    Ok(plugin) => {
                        ctx.send_session(SessionOutboundMessage::PluginEnableResponse {
                            payload: Box::new(PluginMutationResponsePayload {
                                request_id: payload.request_id.clone(),
                                plugin,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.enable.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::SetRequired(payload) => {
                let plugin_id = payload.plugin_id.to_string();
                match self.set_plugin_required(&plugin_id, payload.required).await {
                    Ok(plugin) => {
                        ctx.send_session(SessionOutboundMessage::PluginSetRequiredResponse {
                            payload: Box::new(PluginMutationResponsePayload {
                                request_id: payload.request_id.clone(),
                                plugin,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.set_required.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::Disable(payload) => {
                let plugin_id = payload.plugin_id.to_string();
                match self.disable_plugin(&plugin_id).await {
                    Ok(plugin) => {
                        ctx.send_session(SessionOutboundMessage::PluginDisableResponse {
                            payload: Box::new(PluginMutationResponsePayload {
                                request_id: payload.request_id.clone(),
                                plugin,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.disable.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::Remove(payload) => {
                let plugin_id = payload.plugin_id.to_string();
                match self.remove_plugin(&plugin_id).await {
                    Ok(()) => {
                        ctx.send_session(SessionOutboundMessage::PluginRemoveResponse {
                            payload: Box::new(PluginRemoveResponsePayload {
                                request_id: payload.request_id.clone(),
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.remove.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::Reload(payload) => {
                let plugin_id = payload.plugin_id.to_string();
                match self.reload_plugin(&plugin_id).await {
                    Ok(plugin) => {
                        ctx.send_session(SessionOutboundMessage::PluginReloadResponse {
                            payload: Box::new(PluginMutationResponsePayload {
                                request_id: payload.request_id.clone(),
                                plugin,
                            }),
                        })
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(
                            ctx,
                            "plugin.reload.request",
                            &payload.request_id,
                            error,
                        )
                        .await;
                    }
                }
            }
            PluginRequest::RpcInvoke(payload) => {
                let request_id = payload.request_id.clone();
                const TYPE: &str = "plugin.rpc.invoke.request";
                let call = (payload.plugin_id.as_str(), payload.method.as_str(), false);
                if !self.may_call(ctx, TYPE, &request_id, call).await {
                    return;
                }
                if let Err(error) = self.invoke_plugin_rpc(ctx, *payload).await {
                    send_operation_error(ctx, TYPE, &request_id, error).await;
                }
            }
            PluginRequest::CatalogGet(payload) => match self.catalog_plugins(&payload) {
                Ok(plugins) => {
                    ctx.send_session(SessionOutboundMessage::PluginCatalogGetResponse {
                        payload: Box::new(PluginCatalogGetResponsePayload {
                            request_id: payload.request_id.clone(),
                            plugins,
                        }),
                    })
                    .await;
                }
                Err(error) => {
                    send_operation_error(
                        ctx,
                        "plugin.catalog.get.request",
                        &payload.request_id,
                        error,
                    )
                    .await;
                }
            },
            PluginRequest::RpcSubscribe(payload) => {
                let request_id = payload.request_id.clone();
                const TYPE: &str = "plugin.rpc.subscribe.request";
                let call = (payload.plugin_id.as_str(), payload.method.as_str(), true);
                if !self.may_call(ctx, TYPE, &request_id, call).await {
                    return;
                }
                if let Err(error) = self.subscribe_plugin_rpc(ctx, *payload).await {
                    send_operation_error(ctx, TYPE, &request_id, error).await;
                }
            }
        }
    }

    pub(crate) async fn reconcile_plugins(&self, config: &serde_json::Value) -> Result<(), String> {
        if config["pluginsEnabled"] == true {
            self.start_configured_plugins().await;
        } else if let Some(plugins) = config["plugins"].as_object() {
            // Individual stops allow a later re-enable, unlike stop_all.
            let stops = futures_util::future::join_all(plugins.keys().map(|id| async move {
                let lifecycle = self.plugin_lifecycle(id);
                let _operation = lifecycle.lock().await;
                self.runtime.stop(id).await
            }))
            .await;
            for stop in stops {
                stop?;
            }
        }
        Ok(())
    }

    /// Starts every plugin and checks the required ones, when there are any.
    pub(crate) async fn start_required_plugins(&self) -> Result<(), String> {
        // The background start reports a configuration it cannot read.
        let Ok(config) = self.read_config().await else {
            return Ok(());
        };
        let required = config
            .plugins
            .iter()
            .flatten()
            .filter(|(_, source)| source.is_enabled_required())
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>();
        if required.is_empty() {
            return Ok(());
        }
        if config.plugins_enabled != Some(true) {
            return Err(format!(
                "Required plugin{} failed to start because plugins are disabled: {}. Enable plugins with \"paseo daemon config set pluginsEnabled true\", or clear the required flag with \"{}\" or in config.json.",
                if required.len() == 1 { "" } else { "s" },
                required.join(", "),
                unrequire_command(&required),
            ));
        }
        self.start_configured_plugins().await;
        let failed = required
            .into_iter()
            .map(|id| (id, self.runtime.status(id)))
            .filter(|(_, runtime)| runtime.status != PluginRuntimeStatus::Running)
            .collect::<Vec<_>>();
        if failed.is_empty() {
            return Ok(());
        }
        let ids = failed.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let details = failed
            .iter()
            .map(|(id, runtime)| {
                let error = runtime.error.as_deref().unwrap_or("plugin did not start");
                format!("{id} ({error})")
            })
            .collect::<Vec<_>>();
        Err(format!(
            "Required plugin{} failed to start: {}. Fix the plugin, or clear the required flag with \"{}\" or in config.json.",
            if ids.len() == 1 { "" } else { "s" },
            details.join("; "),
            unrequire_command(&ids),
        ))
    }

    /// Resolves when a required plugin is gone and the daemon must stop.
    pub(crate) async fn required_failure(&self) -> String {
        let mut exits = self.exits.lock().await;
        loop {
            let exit = tokio::select! {
                message = self.runtime.required.failure() => return message,
                exit = exits.recv() => exit,
            };
            let (id, reason) = exit.expect("the runtime keeps the exit channel open");
            if self.runtime.status(&id).status != PluginRuntimeStatus::Running {
                self.fail_if_required(&id, &reason).await;
            }
        }
    }

    async fn fail_if_required(&self, plugin_id: &str, reason: &str) {
        let required = !self.shutting_down.load(AtomicOrdering::SeqCst)
            && self.daemon_config.requires_plugin(plugin_id).await;
        if required {
            self.runtime.required.fail(format!(
                "Required plugin \"{plugin_id}\" stopped unexpectedly ({reason}). Stopping daemon to fail closed. Fix the plugin, or clear the required flag with \"{}\" or in config.json.",
                unrequire_command(&[plugin_id]),
            ));
        }
    }

    /// Whether a provider that no plugin registered is really missing.
    pub(crate) fn started(&self) -> bool {
        self.started.load(AtomicOrdering::SeqCst)
    }

    pub(crate) async fn start_configured_plugins(&self) {
        self.start_enabled_plugins().await;
        self.started.store(true, AtomicOrdering::SeqCst);
    }

    async fn start_enabled_plugins(&self) {
        if self.shutting_down.load(AtomicOrdering::SeqCst) {
            return;
        }
        let config = match self.read_config().await {
            Ok(config) => config,
            Err(_) => {
                eprintln!("failed to read plugin configuration for startup");
                return;
            }
        };
        if config.plugins_enabled != Some(true) {
            return;
        }
        let configured = config
            .plugins
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, source)| source.enabled != Some(false))
            .map(|(plugin_id, _)| plugin_id)
            .collect::<Vec<_>>();
        futures_util::future::join_all(configured.into_iter().map(|plugin_id| async move {
            if self.shutting_down.load(AtomicOrdering::SeqCst) {
                return;
            }
            let lifecycle = self.plugin_lifecycle(&plugin_id);
            let _operation = lifecycle.lock().await;
            if self.shutting_down.load(AtomicOrdering::SeqCst) {
                return;
            }
            let current_source_path = {
                let _config_write = self.config_lifecycle.lock().await;
                match self.read_config().await {
                    Ok(config) if config.plugins_enabled == Some(true) => config
                        .plugins
                        .as_ref()
                        .and_then(|plugins| plugins.get(&plugin_id))
                        .filter(|source| source.enabled != Some(false))
                        .map(|source| PathBuf::from(source.path.as_str())),
                    _ => None,
                }
            };
            let Some(source_path) = current_source_path else {
                return;
            };
            if let Err(error) = self.start_plugin_runtime(&plugin_id, &source_path).await {
                let message = error.message;
                eprintln!("failed to start configured plugin {plugin_id}: {message}");
            }
        }))
        .await;
    }

    pub(crate) async fn shutdown(&self) {
        self.shutting_down.store(true, AtomicOrdering::SeqCst);
        self.runtime.stop_all().await;
    }

    fn plugin_lifecycle(&self, plugin_id: &str) -> Arc<AsyncMutex<()>> {
        self.plugin_lifecycles
            .lock()
            .expect("plugin lifecycle mutex poisoned")
            .entry(plugin_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn catalog_plugins(
        &self,
        payload: &PluginCatalogGetRequestPayload,
    ) -> Result<Vec<PluginCatalogEntry>, OperationError> {
        let cached = payload.cached_client_bundles.as_ref().map(|entries| {
            entries
                .iter()
                .map(|entry| (entry.id.as_str(), entry.client_bundle_hash.as_str()))
                .collect::<BTreeMap<_, _>>()
        });
        let mut plugins = Vec::new();
        for (plugin_id, data) in self.runtime.catalog() {
            let id = paseo_protocol::PluginId::new(plugin_id.as_str()).map_err(|error| {
                OperationError::upstream(format!(
                    "invalid running plugin id {plugin_id:?}: {error}"
                ))
            })?;
            let cache_hit = cached
                .as_ref()
                .and_then(|entries| entries.get(plugin_id.as_str()))
                .is_some_and(|hash| *hash == data.client_bundle_hash.as_str());
            plugins.push(PluginCatalogEntry {
                id,
                client_bundle: if cache_hit {
                    None
                } else {
                    Some(data.client_bundle)
                },
                client_bundle_hash: Some(data.client_bundle_hash),
                requirements: data.requirements.as_ref().map(protocol_plugin_requirements),
            });
        }
        Ok(plugins)
    }

    async fn start_plugin_runtime(
        &self,
        plugin_id: &str,
        source_path: &Path,
    ) -> Result<(), OperationError> {
        if self.shutting_down.load(AtomicOrdering::SeqCst) {
            return Err(OperationError::upstream(format!(
                "Plugin service is shutting down: {plugin_id}"
            )));
        }
        self.runtime.clear_failure(plugin_id);
        self.runtime
            .start(plugin_id, source_path)
            .await
            .map_err(OperationError::upstream)
    }

    async fn list_plugins(&self) -> Result<Vec<PluginListItem>, OperationError> {
        let config = self.read_config().await?;
        let globally_enabled = config.plugins_enabled == Some(true);
        let configured = config
            .plugins
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect::<Vec<_>>();
        let manifests = futures_util::future::join_all(
            configured
                .iter()
                .map(|(_, source)| self.read_manifest_for_list(&source.path)),
        )
        .await;
        let mut plugins = Vec::new();
        for ((id, source), manifest) in configured.into_iter().zip(manifests) {
            plugins.push(
                self.list_item_for(&id, &source, globally_enabled, manifest.as_ref())
                    .await?,
            );
        }
        Ok(plugins)
    }

    async fn logs_get(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<ProtocolPluginLogEntry>, OperationError> {
        let config = self.read_config().await?;
        require_source(&config, plugin_id)?;
        Ok(self
            .runtime
            .logs(plugin_id)
            .into_iter()
            .map(protocol_log_entry)
            .collect())
    }

    async fn inspect_directory(&self, path: &str) -> Result<String, OperationError> {
        let directory = resolve_path_string(path);
        tokio::task::spawn_blocking(move || {
            paseo_plugin_compiler::read_directory_manifest(Path::new(&directory), None)
        })
        .await
        .map_err(|error| {
            OperationError::upstream(format!("plugin inspection task failed: {error}"))
        })?
        .map(|manifest| manifest.id.to_string())
        .map_err(|error| OperationError::upstream(error.to_string()))
    }

    async fn install_directory(
        &self,
        path: &str,
        id: Option<&str>,
    ) -> Result<PluginListItem, OperationError> {
        self.install_directory_inner(path, id).await
    }

    async fn install_directory_inner(
        &self,
        path: &str,
        id: Option<&str>,
    ) -> Result<PluginListItem, OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let directory = resolve_path_string(path);
        let compiled = compile_plugin(&directory).await?;
        validate_manifest_compatibility(&compiled.manifest)?;
        let plugin_id = id.unwrap_or(compiled.manifest.id.as_str()).to_owned();
        assert_plugin_id_not_reserved(&plugin_id)?;

        let lifecycle = self.plugin_lifecycle(&plugin_id);
        let _operation = lifecycle.lock().await;
        let (config, source) = {
            let _config_write = self.config_lifecycle.lock().await;
            let mut config = self.read_config().await?;
            if config
                .plugins
                .as_ref()
                .is_some_and(|plugins| plugins.contains_key(&plugin_id))
            {
                return Err(OperationError::upstream(format!(
                    "Plugin ID \"{plugin_id}\" is already configured; choose another ID with --id"
                )));
            }

            let source = PluginSourceConfig {
                source: "directory".to_owned(),
                path: directory.clone(),
                enabled: Some(true),
                required: None,
            };
            config
                .plugins
                .get_or_insert_with(BTreeMap::new)
                .insert(plugin_id.clone(), source.clone());
            self.save_config(&config, gate.clone()).await?;
            (config, source)
        };

        if config.plugins_enabled == Some(true) {
            self.start_plugin_runtime(&plugin_id, Path::new(&directory))
                .await?;
        } else {
            self.runtime.events.catalog_changed(&plugin_id).await;
        }

        let manifest = self.read_manifest_for_list(&directory).await;
        let item = self
            .list_item_for(
                &plugin_id,
                &source,
                config.plugins_enabled == Some(true),
                manifest.as_ref(),
            )
            .await?;
        if item.status == PluginStatus::Failed {
            return Err(OperationError::upstream(
                item.error
                    .clone()
                    .unwrap_or_else(|| format!("Plugin failed to start: {plugin_id}")),
            ));
        }
        self.daemon_config
            .plugin_applied(&plugin_id, Some(&source))
            .await;
        Ok(item)
    }

    async fn install_source(
        &self,
        payload: &PluginSourceInstallRequestPayload,
    ) -> Result<PluginListItem, OperationError> {
        let formatted = format_plugin_source_reference(
            payload.source.as_str(),
            payload.plugin_path.as_ref().map(|path| path.as_str()),
        )?;
        if let Some(id) = &payload.id {
            assert_plugin_id_not_reserved(id.as_str())?;
        }
        let reference = parse_plugin_source_reference(&formatted);
        if reference.kind == PluginSourceReferenceKind::Managed {
            return self.install_managed_source(payload, &reference).await;
        }

        let directory = resolve_path_string(&expand_tilde(&reference.source));
        if !path_is_directory(directory.clone()).await {
            return Err(OperationError::upstream(format!(
                "Plugin directory does not exist: {directory}"
            )));
        }
        if payload.r#ref.is_some() {
            return Err(OperationError::upstream(
                "Plugin --ref is only valid for Git sources",
            ));
        }
        let plugin_directory =
            resolve_local_plugin_path(&directory, reference.plugin_path.as_deref())?;
        self.install_directory_inner(&plugin_directory, payload.id.as_ref().map(|id| id.as_str()))
            .await
    }

    async fn install_managed_source(
        &self,
        payload: &PluginSourceInstallRequestPayload,
        reference: &ParsedPluginSourceReference,
    ) -> Result<PluginListItem, OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let config = self.read_config().await?;
        let options = managed_source_options(&config, self.registry.clone());
        let prepare_sources = ManagedPluginSources::load(&self.paseo_home, options.clone())
            .map_err(OperationError::upstream)?;
        let input = InstallInput {
            source: reference.source.clone(),
            r#ref: payload
                .r#ref
                .as_ref()
                .map(|value| value.as_str().to_owned()),
            plugin_path: reference.plugin_path.clone(),
        };
        let candidate = prepare_sources
            .prepare_install(input, None)
            .await
            .map_err(OperationError::upstream)?;
        if let Err(error) =
            validate_candidate_requirements(&candidate.directory.to_string_lossy()).await
        {
            prepare_sources.discard(&candidate).await;
            return Err(error);
        }
        if let Err(error) = prepare_sources.run_build(&candidate).await {
            prepare_sources.discard(&candidate).await;
            return Err(OperationError::upstream(error));
        }
        let compiled = match compile_plugin(&candidate.directory.to_string_lossy()).await {
            Ok(compiled) => compiled,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(error);
            }
        };
        if let Err(error) = validate_manifest_compatibility(&compiled.manifest) {
            prepare_sources.discard(&candidate).await;
            return Err(error);
        }
        let plugin_id = payload
            .id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_else(|| compiled.manifest.id.as_str().to_owned());
        if let Err(error) = assert_plugin_id_not_reserved(&plugin_id) {
            prepare_sources.discard(&candidate).await;
            return Err(error);
        }

        let lifecycle = self.plugin_lifecycle(&plugin_id);
        let _operation = lifecycle.lock().await;
        let _managed = self.managed_source_lifecycle.lock().await;
        let sources = match ManagedPluginSources::load(&self.paseo_home, options) {
            Ok(sources) => sources,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(OperationError::upstream(error));
            }
        };
        let placed = match sources.place(&plugin_id, &candidate).await {
            Ok(placed) => placed,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(OperationError::upstream(error));
            }
        };
        if let Err(error) = sources.verify_candidate(&plugin_id, &placed, None).await {
            sources.discard(&placed).await;
            return Err(OperationError::upstream(error));
        }
        let config_outcome = {
            let _config_write = self.config_lifecycle.lock().await;
            match self.read_config().await {
                Ok(mut config) => {
                    if config
                        .plugins
                        .as_ref()
                        .is_some_and(|plugins| plugins.contains_key(&plugin_id))
                    {
                        Err(OperationError::upstream(format!(
                            "Plugin ID \"{plugin_id}\" is already configured; choose another ID with --id"
                        )))
                    } else {
                        let source = PluginSourceConfig {
                            source: "directory".to_owned(),
                            path: placed.directory.to_string_lossy().into_owned(),
                            enabled: Some(true),
                            required: None,
                        };
                        config
                            .plugins
                            .get_or_insert_with(BTreeMap::new)
                            .insert(plugin_id.clone(), source.clone());
                        match self.save_config(&config, gate.clone()).await {
                            Ok(()) => Ok((config, source)),
                            Err(error) => Err(error),
                        }
                    }
                }
                Err(error) => Err(error),
            }
        };
        let (config, source) = match config_outcome {
            Ok(value) => value,
            Err(error) => {
                sources.discard(&placed).await;
                return Err(error);
            }
        };
        if config.plugins_enabled == Some(true) {
            if let Err(error) = self
                .start_plugin_runtime(&plugin_id, &placed.directory)
                .await
            {
                let _ = self.runtime.stop(&plugin_id).await;
                self.rollback_managed_source_config(&plugin_id, &gate).await;
                sources.discard(&placed).await;
                return Err(error);
            }
        } else {
            self.runtime.events.catalog_changed(&plugin_id).await;
        }
        if let Err(error) = sources.commit(&plugin_id, placed.record.clone()) {
            let _ = self.runtime.stop(&plugin_id).await;
            self.rollback_managed_source_config(&plugin_id, &gate).await;
            sources.discard(&placed).await;
            return Err(OperationError::upstream(error));
        }
        self.daemon_config
            .plugin_applied(&plugin_id, Some(&source))
            .await;
        let manifest = self.read_manifest_for_list(&source.path).await;
        let item = self
            .list_item_for(
                &plugin_id,
                &source,
                config.plugins_enabled == Some(true),
                manifest.as_ref(),
            )
            .await?;
        if item.status == PluginStatus::Failed {
            return Err(OperationError::upstream(
                item.error
                    .clone()
                    .unwrap_or_else(|| format!("Plugin failed to start: {plugin_id}")),
            ));
        }
        Ok(item)
    }

    async fn list_registry_plugins(
        &self,
    ) -> Result<paseo_protocol::PluginListingIndex, OperationError> {
        let config = self.read_config().await?;
        let options = managed_source_options(&config, self.registry.clone());
        let sources = ManagedPluginSources::load(&self.paseo_home, options)
            .map_err(OperationError::upstream)?;
        sources
            .list_registry()
            .await
            .map_err(OperationError::upstream)
    }

    async fn get_registry_plugin(
        &self,
        id: &str,
    ) -> Result<paseo_protocol::PluginListingDetail, OperationError> {
        let config = self.read_config().await?;
        let options = managed_source_options(&config, self.registry.clone());
        let sources = ManagedPluginSources::load(&self.paseo_home, options)
            .map_err(OperationError::upstream)?;
        sources
            .get_registry_plugin(id)
            .await
            .map_err(OperationError::upstream)
    }

    async fn preview_updates(
        &self,
        payload: &PluginSourceUpdatePreviewRequestPayload,
    ) -> Result<Vec<PluginUpdatePreview>, OperationError> {
        let target = payload
            .target
            .as_ref()
            .map(|value| {
                serde_json::from_value::<PluginUpdateSelection>(value.clone()).map_err(|error| {
                    OperationError::upstream(format!("Invalid plugin update target: {error}"))
                })
            })
            .transpose()?;
        if target.is_some() && payload.plugin_id.is_none() {
            return Err(OperationError::upstream(
                "An explicit update target requires one plugin ID",
            ));
        }
        let config = self.read_config().await?;
        let options = managed_source_options(&config, self.registry.clone());
        let sources = ManagedPluginSources::load(&self.paseo_home, options)
            .map_err(OperationError::upstream)?;
        let ids: Vec<String> = match &payload.plugin_id {
            Some(id) => vec![id.as_str().to_owned()],
            None => config
                .plugins
                .as_ref()
                .map(|plugins| plugins.keys().cloned().collect())
                .unwrap_or_default(),
        };
        let mut entries = Vec::with_capacity(ids.len());
        for id in ids {
            let wire_id = match &payload.plugin_id {
                Some(id) => id.clone(),
                None => paseo_protocol::PluginId::new(id.clone()).map_err(|error| {
                    OperationError::upstream(format!("invalid plugin id {id:?}: {error}"))
                })?,
            };
            entries.push((id, wire_id));
        }
        let config = &config;
        let sources = &sources;
        let previews = futures_util::future::join_all(entries.into_iter().map(|(id, wire_id)| {
            let target = target.as_ref();
            async move {
                let result = async {
                    let source = require_source(config, &id).map_err(|error| error.message)?;
                    sources.preview(&id, &source.path, target).await
                }
                .await;
                let preview = match result {
                    Ok(preview) => protocol_update_preview(preview),
                    Err(message) => Err(message),
                };
                match preview {
                    Ok(preview) => preview,
                    Err(error) => PluginUpdatePreview {
                        id: wire_id,
                        outcome: paseo_protocol::PluginUpdatePreviewOutcome::Error,
                        links: Value::Array(Vec::new()),
                        current: None,
                        target: None,
                        proposal: None,
                        error: Some(error),
                    },
                }
            }
        }))
        .await;
        Ok(previews)
    }

    async fn apply_updates(&self, proposals: Vec<ManagedUpdateProposal>) -> Vec<PluginUpdateApply> {
        let mut results = Vec::with_capacity(proposals.len());
        for proposal in &proposals {
            let Ok(wire_id) = paseo_protocol::PluginId::new(proposal.id.clone()) else {
                continue;
            };
            match self.apply_update(proposal).await {
                Ok((plugin, warning)) => results.push(PluginUpdateApply {
                    id: wire_id,
                    outcome: PluginUpdateApplyOutcome::Updated,
                    plugin: serde_json::to_value(&plugin).ok(),
                    error: None,
                    warning,
                }),
                Err(error) => results.push(PluginUpdateApply {
                    id: wire_id,
                    outcome: PluginUpdateApplyOutcome::Error,
                    plugin: None,
                    error: Some(error.message),
                    warning: None,
                }),
            }
        }
        results
    }

    async fn apply_update(
        &self,
        proposal: &ManagedUpdateProposal,
    ) -> Result<(PluginListItem, Option<String>), OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let plugin_id = proposal.id.clone();
        let initial_config = self.read_config().await?;
        let initial_source = require_source(&initial_config, &plugin_id)?;
        let options = managed_source_options(&initial_config, self.registry.clone());
        let prepare_sources = ManagedPluginSources::load(&self.paseo_home, options.clone())
            .map_err(OperationError::upstream)?;
        let candidate = prepare_sources
            .prepare_update(proposal, &initial_source.path)
            .await
            .map_err(OperationError::upstream)?;
        if let Err(error) =
            validate_candidate_requirements(&candidate.directory.to_string_lossy()).await
        {
            prepare_sources.discard(&candidate).await;
            return Err(error);
        }
        if let Err(error) = prepare_sources.run_build(&candidate).await {
            prepare_sources.discard(&candidate).await;
            return Err(OperationError::upstream(error));
        }
        let compiled = match compile_plugin(&candidate.directory.to_string_lossy()).await {
            Ok(compiled) => compiled,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(error);
            }
        };
        if let Err(error) = validate_manifest_compatibility(&compiled.manifest) {
            prepare_sources.discard(&candidate).await;
            return Err(error);
        }

        let lifecycle = self.plugin_lifecycle(&plugin_id);
        let _operation = lifecycle.lock().await;
        let _managed = self.managed_source_lifecycle.lock().await;
        let sources = match ManagedPluginSources::load(&self.paseo_home, options) {
            Ok(sources) => sources,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(OperationError::upstream(error));
            }
        };
        let config = match self.read_config().await {
            Ok(config) => config,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(error);
            }
        };
        let source = match require_source(&config, &plugin_id) {
            Ok(source) => source,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(error);
            }
        };
        if let Err(error) = sources.assert_current(proposal, &source.path).await {
            prepare_sources.discard(&candidate).await;
            return Err(OperationError::upstream(error));
        }
        let placed = match sources.place(&plugin_id, &candidate).await {
            Ok(placed) => placed,
            Err(error) => {
                prepare_sources.discard(&candidate).await;
                return Err(OperationError::upstream(error));
            }
        };
        if let Err(error) = sources
            .verify_candidate(&plugin_id, &placed, Some(&proposal.target))
            .await
        {
            sources.discard(&placed).await;
            return Err(OperationError::upstream(error));
        }
        if let Err(error) = sources.assert_current(proposal, &source.path).await {
            sources.discard(&placed).await;
            return Err(OperationError::upstream(error));
        }

        let globally_enabled = config.plugins_enabled == Some(true);
        let should_activate = source.enabled != Some(false) && globally_enabled;
        let is_running = self
            .runtime
            .catalog()
            .iter()
            .any(|(id, _)| id == &plugin_id);
        let _restart = (should_activate && source.required == Some(true))
            .then(|| self.runtime.required.restarting());
        if should_activate
            && is_running
            && let Err(error) = self.runtime.stop(&plugin_id).await
        {
            self.fail_if_required(&plugin_id, &error).await;
            sources.discard(&placed).await;
            return Err(OperationError::upstream(error));
        }
        if should_activate
            && let Err(error) = self
                .start_plugin_runtime(&plugin_id, &placed.directory)
                .await
        {
            let recovery = self
                .restore_previous_runtime(&plugin_id, &source.path, is_running, should_activate)
                .await;
            if recovery.is_err() || !is_running {
                self.fail_if_required(&plugin_id, &error.message).await;
            }
            sources.discard(&placed).await;
            return Err(update_rollback_error(error, recovery));
        }

        let patch_result = async {
            let _config_write = self.config_lifecycle.lock().await;
            let mut latest = self.read_config().await?;
            let mut updated = require_source(&latest, &plugin_id)?;
            updated.path = placed.directory.to_string_lossy().into_owned();
            latest
                .plugins
                .get_or_insert_with(BTreeMap::new)
                .insert(plugin_id.clone(), updated.clone());
            self.save_config(&latest, gate.clone()).await?;
            Ok::<PluginSourceConfig, OperationError>(updated)
        }
        .await;
        let saved_source = match patch_result {
            Ok(source) => source,
            Err(error) => {
                let recovery = self
                    .restore_previous_runtime(&plugin_id, &source.path, is_running, should_activate)
                    .await;
                if should_activate && (recovery.is_err() || !is_running) {
                    self.fail_if_required(&plugin_id, &error.message).await;
                }
                sources.discard(&placed).await;
                return Err(update_rollback_error(error, recovery));
            }
        };
        self.daemon_config
            .plugin_applied(&plugin_id, Some(&saved_source))
            .await;
        self.runtime.clear_failure(&plugin_id);
        if !should_activate {
            self.runtime.events.catalog_changed(&plugin_id).await;
        }

        let mut warning = None;
        if let Err(error) = sources.remove_version(&plugin_id, &source.path).await {
            warning = Some(format!(
                "Plugin updated, but previous installation cleanup failed: {error}"
            ));
        }
        let manifest = self.read_manifest_for_list(&saved_source.path).await;
        let item = self
            .list_item_for(
                &plugin_id,
                &saved_source,
                globally_enabled,
                manifest.as_ref(),
            )
            .await?;
        Ok((item, warning))
    }

    async fn restore_previous_runtime(
        &self,
        plugin_id: &str,
        previous_path: &str,
        is_running: bool,
        should_activate: bool,
    ) -> Result<(), OperationError> {
        if should_activate {
            let _ = self.runtime.stop(plugin_id).await;
        }
        if is_running && should_activate {
            self.start_plugin_runtime(plugin_id, Path::new(previous_path))
                .await?;
        }
        Ok(())
    }

    async fn rollback_managed_source_config(&self, plugin_id: &str, gate: &ConfigReadGuard) {
        let _config_write = self.config_lifecycle.lock().await;
        if let Ok(mut config) = self.read_config().await {
            if let Some(plugins) = config.plugins.as_mut() {
                plugins.remove(plugin_id);
            }
            let _ = self.save_config(&config, gate.clone()).await;
        }
    }

    async fn enable_plugin(&self, plugin_id: &str) -> Result<PluginListItem, OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let lifecycle = self.plugin_lifecycle(plugin_id);
        let _operation = lifecycle.lock().await;
        let (config, mut source) = {
            let _config_write = self.config_lifecycle.lock().await;
            let mut config = self.read_config().await?;
            let mut source = require_source(&config, plugin_id)?;
            source.enabled = Some(true);
            config
                .plugins
                .as_mut()
                .expect("required plugin sources contain the plugin")
                .insert(plugin_id.to_owned(), source.clone());
            self.save_config(&config, gate.clone()).await?;
            (config, source)
        };

        if config.plugins_enabled == Some(true) {
            let _restart =
                (source.required == Some(true)).then(|| self.runtime.required.restarting());
            let started = self
                .start_plugin_runtime(plugin_id, Path::new(&source.path))
                .await;
            if let Err(error) = started {
                // A required plugin that stays enabled would keep the daemon from starting.
                if source.required == Some(true)
                    && self.runtime.status(plugin_id).status != PluginRuntimeStatus::Running
                {
                    source.enabled = Some(false);
                    match self.save_source(plugin_id, &source, &gate).await {
                        Ok(_) => {
                            self.daemon_config
                                .plugin_applied(plugin_id, Some(&source))
                                .await;
                        }
                        Err(_) => {
                            source.enabled = Some(true);
                            self.daemon_config
                                .plugin_applied(plugin_id, Some(&source))
                                .await;
                            self.fail_if_required(plugin_id, &error.message).await;
                        }
                    }
                }
                return Err(error);
            }
        } else {
            self.runtime.clear_failure(plugin_id);
            self.runtime.events.catalog_changed(plugin_id).await;
        }
        let manifest = self.read_manifest_for_list(&source.path).await;
        let item = self
            .list_item_for(
                plugin_id,
                &source,
                config.plugins_enabled == Some(true),
                manifest.as_ref(),
            )
            .await?;
        self.daemon_config
            .plugin_applied(plugin_id, Some(&source))
            .await;
        Ok(item)
    }

    async fn save_source(
        &self,
        plugin_id: &str,
        source: &PluginSourceConfig,
        gate: &ConfigReadGuard,
    ) -> Result<PersistedConfig, OperationError> {
        let _config_write = self.config_lifecycle.lock().await;
        let mut config = self.read_config().await?;
        require_source(&config, plugin_id)?;
        config
            .plugins
            .get_or_insert_default()
            .insert(plugin_id.to_owned(), source.clone());
        self.save_config(&config, gate.clone()).await?;
        Ok(config)
    }

    async fn set_plugin_required(
        &self,
        plugin_id: &str,
        required: bool,
    ) -> Result<PluginListItem, OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let lifecycle = self.plugin_lifecycle(plugin_id);
        let _operation = lifecycle.lock().await;
        let config = self.read_config().await?;
        let mut source = require_source(&config, plugin_id)?;
        let running = || self.runtime.status(plugin_id).status == PluginRuntimeStatus::Running;
        if required {
            if config.plugins_enabled != Some(true) {
                return Err(OperationError::upstream(
                    "Cannot mark a plugin as required while plugins are disabled",
                ));
            }
            if source.enabled == Some(false) {
                return Err(OperationError::upstream(format!(
                    "Cannot mark disabled plugin \"{plugin_id}\" as required; enable it first"
                )));
            }
            if !running() {
                return Err(OperationError::upstream(format!(
                    "Cannot mark failed plugin \"{plugin_id}\" as required; fix and reload it first"
                )));
            }
        }
        source.required = required.then_some(true);
        let config = self.save_source(plugin_id, &source, &gate).await?;
        self.daemon_config
            .plugin_applied(plugin_id, Some(&source))
            .await;
        if required && !running() {
            self.fail_if_required(plugin_id, "Plugin exited while being marked as required")
                .await;
            return Err(OperationError::upstream(format!(
                "Required plugin \"{plugin_id}\" exited while saving configuration; daemon is shutting down"
            )));
        }
        self.runtime.events.catalog_changed(plugin_id).await;
        let manifest = self.read_manifest_for_list(&source.path).await;
        self.list_item_for(
            plugin_id,
            &source,
            config.plugins_enabled == Some(true),
            manifest.as_ref(),
        )
        .await
    }

    async fn disable_plugin(&self, plugin_id: &str) -> Result<PluginListItem, OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let lifecycle = self.plugin_lifecycle(plugin_id);
        let _operation = lifecycle.lock().await;
        let (config, source) = {
            let _config_write = self.config_lifecycle.lock().await;
            let mut config = self.read_config().await?;
            let mut source = require_source(&config, plugin_id)?;
            source.enabled = Some(false);
            source.required = None;
            config
                .plugins
                .as_mut()
                .expect("required plugin sources contain the plugin")
                .insert(plugin_id.to_owned(), source.clone());
            self.save_config(&config, gate.clone()).await?;
            (config, source)
        };
        self.runtime
            .stop(plugin_id)
            .await
            .map_err(OperationError::upstream)?;
        self.runtime.clear_failure(plugin_id);
        let manifest = self.read_manifest_for_list(&source.path).await;
        let item = self
            .list_item_for(
                plugin_id,
                &source,
                config.plugins_enabled == Some(true),
                manifest.as_ref(),
            )
            .await?;
        self.daemon_config
            .plugin_applied(plugin_id, Some(&source))
            .await;
        Ok(item)
    }

    async fn remove_plugin(&self, plugin_id: &str) -> Result<(), OperationError> {
        let gate = self.daemon_config.plugin_read_guard().await;
        let lifecycle = self.plugin_lifecycle(plugin_id);
        let _operation = lifecycle.lock().await;
        let _managed = self.managed_source_lifecycle.lock().await;
        let sources = ManagedPluginSources::load(&self.paseo_home, ManagedSourceOptions::default())
            .map_err(OperationError::upstream)?;
        {
            let _config_write = self.config_lifecycle.lock().await;
            let mut config = self.read_config().await?;
            require_source(&config, plugin_id)?;
            config
                .plugins
                .as_mut()
                .expect("required plugin sources contain the plugin")
                .remove(plugin_id);
            self.save_config(&config, gate.clone()).await?;
        }
        self.runtime
            .stop(plugin_id)
            .await
            .map_err(OperationError::upstream)?;
        self.runtime.clear_failure(plugin_id);
        self.runtime.clear_logs(plugin_id);
        sources
            .remove(plugin_id)
            .await
            .map_err(OperationError::upstream)?;
        self.remove_plugin_settings(plugin_id).await?;
        self.daemon_config.plugin_applied(plugin_id, None).await;
        Ok(())
    }

    async fn reload_plugin(&self, plugin_id: &str) -> Result<PluginListItem, OperationError> {
        let lifecycle = self.plugin_lifecycle(plugin_id);
        let _operation = lifecycle.lock().await;
        let config = self.read_config().await?;
        let source = require_enabled_source(&config, plugin_id)?;
        if config.plugins_enabled != Some(true) {
            return Err(OperationError::upstream("Plugins are globally disabled"));
        }

        let required = self.daemon_config.requires_plugin(plugin_id).await;
        if required {
            // Keep the running plugin when its replacement cannot even be built.
            let compiled = compile_plugin(&source.path).await?;
            validate_manifest_compatibility(&compiled.manifest)?;
        }
        let restart = required.then(|| self.runtime.required.restarting());
        self.runtime.clear_failure(plugin_id);
        let restarted = async {
            self.runtime
                .stop(plugin_id)
                .await
                .map_err(OperationError::upstream)?;
            self.start_plugin_runtime(plugin_id, Path::new(&source.path))
                .await
        }
        .await;
        if let Err(error) = restarted {
            self.fail_if_required(plugin_id, &error.message).await;
            return Err(error);
        }
        drop(restart);
        let manifest = self.read_manifest_for_list(&source.path).await;
        let item = self
            .list_item_for(
                plugin_id,
                &source,
                config.plugins_enabled == Some(true),
                manifest.as_ref(),
            )
            .await?;
        self.daemon_config
            .plugin_applied(plugin_id, Some(&source))
            .await;
        Ok(item)
    }

    /// Whether the session holds a permission that the method asks for. Refuses the request if not.
    async fn may_call(
        &self,
        ctx: &SessionContext,
        request_type: &'static str,
        request_id: &str,
        (plugin_id, method, subscription): (&str, &str, bool),
    ) -> bool {
        let Some(permissions) = self
            .runtime
            .call_permissions(plugin_id, method, subscription)
        else {
            return true;
        };
        if ctx.has_any_permission(&permissions) {
            return true;
        }
        let call = format!("{plugin_id}.{method}");
        let reason = format!("Session is not authorized for plugin RPC {call}");
        let requirement = Requirement::Any(permissions).to_json();
        self.denied(ctx, &format!("plugin.rpc:{call}"), requirement, &reason);
        ctx.send_rpc_error(
            request_id.to_owned(),
            Some(request_type.to_owned()),
            reason,
            Some("access_denied".to_owned()),
        )
        .await;
        false
    }

    async fn invoke_plugin_rpc(
        &self,
        ctx: &SessionContext,
        request: PluginRpcInvokeRequestPayload,
    ) -> Result<(), OperationError> {
        let PluginRpcInvokeRequestPayload {
            request_id,
            plugin_id,
            method,
            input,
        } = request;
        let output = self
            .runtime
            .invoke_for(
                Some(ctx.clone()),
                plugin_id.as_str(),
                method.as_str(),
                rpc_input(input),
            )
            .await
            .map_err(OperationError::upstream)?;
        match output {
            PluginOutput::Json(value) => {
                ctx.send_session(SessionOutboundMessage::PluginRpcInvokeResponse {
                    payload: Box::new(PluginRpcInvokeResponsePayload {
                        request_id,
                        output: protocol_output(value),
                    }),
                })
                .await;
            }
            PluginOutput::Binary(bytes) => {
                if !ctx.supports_plugin_binary_payloads() {
                    return Err(OperationError::upstream(format!(
                        "Update Paseo to receive the binary output of plugin RPC {plugin_id}.{}",
                        method.as_str()
                    )));
                }
                let frame = encode_plugin_output_frame(&request_id, &bytes)
                    .map_err(OperationError::upstream)?;
                ctx.outbound().send_binary_and_wait(frame).await;
            }
        }
        Ok(())
    }

    async fn remove_plugin_settings(&self, plugin_id: &str) -> Result<(), OperationError> {
        let root = self.paseo_home.join("plugin-settings");
        let path = root.join(plugin_id);
        let display = path.display().to_string();
        let removed = tokio::task::spawn_blocking(move || {
            let root_metadata = match std::fs::symlink_metadata(&root) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            if !root_metadata.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!(
                        "plugin settings root is not a real directory: {}",
                        root.display()
                    ),
                ));
            }
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            if metadata.file_type().is_dir() {
                // Upstream stores one file per settings definition, <settingsId>.json.
                let ids = std::fs::read_dir(&path)?
                    .filter_map(Result::ok)
                    .filter_map(|entry| {
                        entry
                            .file_name()
                            .to_str()?
                            .strip_suffix(".json")
                            .map(str::to_owned)
                    })
                    .collect();
                std::fs::remove_dir_all(&path)?;
                Ok(ids)
            } else {
                std::fs::remove_file(&path)?;
                Ok(Vec::new())
            }
        })
        .await
        .map_err(|error| {
            OperationError::upstream(format!("plugin settings removal task failed: {error}"))
        })?
        .map_err(|error| {
            OperationError::upstream(format!(
                "failed to remove plugin settings directory {display}: {error}"
            ))
        })?;
        for settings_id in removed {
            self.runtime
                .events
                .settings_changed(plugin_id, settings_id)
                .await;
        }
        Ok(())
    }

    async fn read_manifest_for_list(&self, path: &str) -> Option<PluginManifest> {
        let path = PathBuf::from(path);
        tokio::task::spawn_blocking(move || {
            paseo_plugin_compiler::read_directory_manifest(&path, None).ok()
        })
        .await
        .ok()
        .flatten()
    }

    async fn list_item_for(
        &self,
        id: &str,
        source: &PluginSourceConfig,
        globally_enabled: bool,
        manifest: Option<&PluginManifest>,
    ) -> Result<PluginListItem, OperationError> {
        let wire_id = paseo_protocol::PluginId::new(id).map_err(|error| {
            OperationError::upstream(format!(
                "invalid plugin id in configuration {id:?}: {error}"
            ))
        })?;
        let enabled = source.enabled != Some(false);
        let runtime = self.runtime.status(id);
        let status = if !enabled || !globally_enabled {
            PluginStatus::Disabled
        } else if runtime.status == PluginRuntimeStatus::Running {
            PluginStatus::Running
        } else {
            PluginStatus::Failed
        };
        let error = if status == PluginStatus::Failed {
            runtime.error
        } else {
            None
        };
        let sources = ManagedPluginSources::load(&self.paseo_home, ManagedSourceOptions::default())
            .map_err(OperationError::upstream)?;
        let installation = sources
            .describe(id, &source.path)
            .await
            .map_err(OperationError::upstream)?;
        let (source_kind, remote, commit) = match &installation.identity {
            PluginSourceIdentity::Git { remote, .. } => (
                Some(PluginSourceKind::Git),
                Some(remote.clone()),
                installation.current_revision.clone(),
            ),
            _ => (None, None, None),
        };
        Ok(PluginListItem {
            id: wire_id,
            name: manifest.and_then(|manifest| manifest.name.clone()),
            icon: manifest.and_then(|manifest| manifest.icon.clone()),
            media: manifest.and_then(|manifest| {
                manifest.media.as_ref().map(|media| {
                    media
                        .iter()
                        .map(|medium| match medium {
                            PluginMedia::PackagePath(path) | PluginMedia::HttpsUrl(path) => {
                                path.clone()
                            }
                        })
                        .collect()
                })
            }),
            description: manifest.and_then(|manifest| manifest.description.clone()),
            path: source.path.clone(),
            enabled,
            required: Some(source.required == Some(true)),
            status,
            source: source_kind,
            npm: None,
            installation: Some(installation),
            remote,
            r#ref: None,
            commit,
            error,
        })
    }

    async fn read_config(&self) -> Result<PersistedConfig, OperationError> {
        let home = self.paseo_home.clone();
        tokio::task::spawn_blocking(move || read_persisted_config(home, true))
            .await
            .map_err(|error| {
                OperationError::upstream(format!("plugin configuration task failed: {error}"))
            })?
            .map_err(|error| OperationError::upstream(error.to_string()))
    }

    async fn save_config(
        &self,
        config: &PersistedConfig,
        gate: ConfigReadGuard,
    ) -> Result<(), OperationError> {
        let home = self.paseo_home.clone();
        let config = config.clone();
        blocking_config_write(gate, move || save_persisted_config(home, &config))
            .await
            .map_err(|error| {
                OperationError::upstream(format!("plugin configuration task failed: {error}"))
            })?
            .map_err(|error| OperationError::upstream(error.to_string()))
    }
}

// Keep the same read lock through RPC completion and any detached write.
// Acquiring a second read lock could deadlock behind a queued writer.
type ConfigReadGuard = Arc<tokio::sync::OwnedRwLockReadGuard<()>>;

async fn blocking_config_write<T: Send + 'static>(
    gate: ConfigReadGuard,
    write: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let _gate = gate;
        write()
    })
    .await
}

fn protocol_plugin_requirements(
    requirements: &CompilerPluginRequirements,
) -> ProtocolPluginRequirements {
    ProtocolPluginRequirements {
        paseo: requirements
            .paseo
            .as_ref()
            .map(|requirement| requirement.as_str().to_owned()),
        app: requirements
            .app
            .as_ref()
            .map(|requirement| requirement.as_str().to_owned()),
    }
}

fn parse_update_proposals(values: &[Value]) -> Result<Vec<ManagedUpdateProposal>, OperationError> {
    if values.is_empty() {
        return Err(OperationError::upstream(
            "At least one plugin update proposal is required",
        ));
    }
    let mut proposals = Vec::with_capacity(values.len());
    for value in values {
        let proposal: ManagedUpdateProposal =
            serde_json::from_value(value.clone()).map_err(|error| {
                OperationError::upstream(format!("Invalid plugin update proposal: {error}"))
            })?;
        paseo_protocol::PluginId::new(proposal.id.clone()).map_err(|error| {
            OperationError::upstream(format!("Invalid plugin update proposal: {error}"))
        })?;
        proposals.push(proposal);
    }
    Ok(proposals)
}

fn protocol_update_preview(preview: ManagedUpdatePreview) -> Result<PluginUpdatePreview, String> {
    let id = paseo_protocol::PluginId::new(preview.id).map_err(|error| error.to_string())?;
    let current = serde_json::to_value(&preview.current).map_err(|error| error.to_string())?;
    let target = preview
        .target
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|error| error.to_string())?;
    let proposal = preview
        .proposal
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|error| error.to_string())?;
    Ok(PluginUpdatePreview {
        id,
        outcome: preview.outcome,
        links: Value::Array(preview.links.into_iter().map(Value::String).collect()),
        current: Some(current),
        target,
        proposal,
        error: None,
    })
}

fn update_rollback_error(
    error: OperationError,
    recovery: Result<(), OperationError>,
) -> OperationError {
    match recovery {
        Ok(()) => error,
        Err(recovery_error) => OperationError::upstream(format!(
            "Update failed: {}; restoring previous plugin also failed: {}",
            error.message, recovery_error.message
        )),
    }
}

async fn send_operation_error(
    ctx: &SessionContext,
    request_type: &'static str,
    request_id: &str,
    error: OperationError,
) {
    let message = format!("Request failed: {}", error.message);
    ctx.send_rpc_error(
        request_id.to_owned(),
        Some(request_type.to_owned()),
        message,
        Some("handler_error".to_owned()),
    )
    .await;
    ctx.send_activity_log_error(format!("Error: {}", error.message))
        .await;
}

fn managed_source_options(
    config: &PersistedConfig,
    default_url: Option<String>,
) -> ManagedSourceOptions {
    let registries = config
        .plugin_registries
        .as_ref()
        .map(|registries| {
            registries
                .iter()
                .map(|(host, authorization)| (host.clone(), authorization.authorization.clone()))
                .collect()
        })
        .unwrap_or_default();
    ManagedSourceOptions {
        npm: None,
        registry: RegistryOptions {
            default_url,
            registries,
        },
    }
}

fn unrequire_command(ids: &[&str]) -> String {
    let id = match ids {
        [id] => id,
        _ => "<id>",
    };
    format!("paseo plugin unrequire {id} --offline")
}

fn require_source(
    config: &PersistedConfig,
    plugin_id: &str,
) -> Result<PluginSourceConfig, OperationError> {
    config
        .plugins
        .as_ref()
        .and_then(|plugins| plugins.get(plugin_id))
        .cloned()
        .ok_or_else(|| OperationError::upstream(format!("Plugin is not configured: {plugin_id}")))
}

fn require_enabled_source(
    config: &PersistedConfig,
    plugin_id: &str,
) -> Result<PluginSourceConfig, OperationError> {
    let source = require_source(config, plugin_id)?;
    if source.enabled == Some(false) {
        return Err(OperationError::upstream(format!(
            "Plugin is disabled: {plugin_id}"
        )));
    }
    Ok(source)
}

fn assert_plugin_id_not_reserved(plugin_id: &str) -> Result<(), OperationError> {
    if plugin_id == "paseo" {
        return Err(OperationError::upstream(format!(
            "Plugin ID \"{plugin_id}\" is reserved for Paseo"
        )));
    }
    Ok(())
}

async fn validate_candidate_requirements(path: &str) -> Result<(), OperationError> {
    let path = PathBuf::from(path);
    let manifest = tokio::task::spawn_blocking(move || {
        paseo_plugin_compiler::read_directory_manifest(&path, None)
    })
    .await
    .map_err(|error| OperationError::upstream(format!("plugin manifest task failed: {error}")))?
    .map_err(|error| OperationError::upstream(error.to_string()))?;
    validate_manifest_compatibility(&manifest)
}

async fn compile_plugin(path: &str) -> Result<CompiledPlugin, OperationError> {
    let path = PathBuf::from(path);
    tokio::task::spawn_blocking(move || paseo_plugin_compiler::compile_directory(&path, None))
        .await
        .map_err(|error| {
            OperationError::upstream(format!("plugin compilation task failed: {error}"))
        })?
        .map_err(|error| OperationError::upstream(error.to_string()))
}

async fn path_is_directory(path: String) -> bool {
    tokio::task::spawn_blocking(move || Path::new(&path).is_dir())
        .await
        .unwrap_or(false)
}

fn validate_manifest_compatibility(manifest: &PluginManifest) -> Result<(), OperationError> {
    let compatibility_version = paseo_plugin_compiler::plugin_compatibility_version();
    // Plugins predating requirements.paseo are legacy pre-0.8 plugins. They
    // remain runnable when their runtime entry points can be compiled.
    let Some(requirement) = manifest
        .requirements
        .as_ref()
        .and_then(|requirements| requirements.paseo.as_ref())
    else {
        return Ok(());
    };
    let version = SemverVersion::parse(&compatibility_version).map_err(|_| {
        OperationError::upstream(format!(
            "Plugin \"{}\" cannot be checked: PASEO_PLUGIN_COMPATIBILITY_VERSION ({}) is not valid semver.",
            manifest.id, compatibility_version
        ))
    })?;
    if semver_requirement_matches(requirement, &version) {
        return Ok(());
    }
    Err(OperationError::upstream(format!(
        "Plugin \"{}\" requires Paseo {}. Your daemon is {}. Use a compatible plugin version or update the daemon.",
        manifest.id,
        requirement.as_str(),
        compatibility_version
    )))
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum PrereleaseIdentifier {
    Numeric(u64),
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemverVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<PrereleaseIdentifier>,
}

impl SemverVersion {
    fn parse(input: &str) -> Result<Self, String> {
        let without_build = input.split('+').next().unwrap_or(input);
        let (core, prerelease) = without_build
            .split_once('-')
            .map_or((without_build, ""), |(core, prerelease)| (core, prerelease));
        let mut components = core.split('.');
        let parse_component = |component: Option<&str>, name: &str| -> Result<u64, String> {
            let component = component.ok_or_else(|| format!("missing {name} version"))?;
            if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!("invalid {name} version {component:?}"));
            }
            component
                .parse::<u64>()
                .map_err(|error| format!("invalid {name} version {component:?}: {error}"))
        };
        let major = parse_component(components.next(), "major")?;
        let minor = parse_component(components.next(), "minor")?;
        let patch = parse_component(components.next(), "patch")?;
        if components.next().is_some() {
            return Err("too many version components".to_owned());
        }
        let prerelease = if prerelease.is_empty() {
            Vec::new()
        } else {
            prerelease
                .split('.')
                .map(|identifier| {
                    if identifier.is_empty() {
                        return Err("empty prerelease identifier".to_owned());
                    }
                    if identifier.bytes().all(|byte| byte.is_ascii_digit()) {
                        identifier
                            .parse::<u64>()
                            .map(PrereleaseIdentifier::Numeric)
                            .map_err(|error| format!("invalid prerelease identifier: {error}"))
                    } else {
                        Ok(PrereleaseIdentifier::Text(identifier.to_owned()))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }
}

fn compare_semver_versions(left: &SemverVersion, right: &SemverVersion) -> Ordering {
    (left.major, left.minor, left.patch)
        .cmp(&(right.major, right.minor, right.patch))
        .then_with(|| compare_prerelease(&left.prerelease, &right.prerelease))
}

fn compare_prerelease(left: &[PrereleaseIdentifier], right: &[PrereleaseIdentifier]) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (left_identifier, right_identifier) in left.iter().zip(right.iter()) {
        let ordering = match (left_identifier, right_identifier) {
            (PrereleaseIdentifier::Numeric(left), PrereleaseIdentifier::Numeric(right)) => {
                left.cmp(right)
            }
            (PrereleaseIdentifier::Text(left), PrereleaseIdentifier::Text(right)) => {
                left.cmp(right)
            }
            (PrereleaseIdentifier::Numeric(_), PrereleaseIdentifier::Text(_)) => Ordering::Less,
            (PrereleaseIdentifier::Text(_), PrereleaseIdentifier::Numeric(_)) => Ordering::Greater,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn semver_requirement_matches(requirement: &SemverRequirement, version: &SemverVersion) -> bool {
    requirement
        .alternatives()
        .iter()
        .any(|alternative| version_requirement_text_matches(&alternative.to_string(), version))
}

fn version_requirement_text_matches(text: &str, version: &SemverVersion) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return true;
    }
    trimmed
        .split(',')
        .all(|comparator| comparator_matches(comparator.trim(), version))
}

fn comparator_matches(comparator: &str, version: &SemverVersion) -> bool {
    if comparator == "*" {
        return true;
    }
    let (operator, version_text) = if let Some(rest) = comparator.strip_prefix(">=") {
        (">=", rest)
    } else if let Some(rest) = comparator.strip_prefix("<=") {
        ("<=", rest)
    } else if let Some(rest) = comparator.strip_prefix('>') {
        (">", rest)
    } else if let Some(rest) = comparator.strip_prefix('<') {
        ("<", rest)
    } else if let Some(rest) = comparator.strip_prefix('=') {
        ("=", rest)
    } else {
        ("=", comparator)
    };
    let Ok(required) = SemverVersion::parse(version_text.trim()) else {
        return false;
    };
    let ordering = compare_semver_versions(version, &required);
    match operator {
        "=" => ordering == Ordering::Equal,
        ">" => ordering == Ordering::Greater,
        ">=" => ordering != Ordering::Less,
        "<" => ordering == Ordering::Less,
        "<=" => ordering != Ordering::Greater,
        _ => false,
    }
}

fn rpc_input(input: OptionalNullable<Value>) -> Option<Value> {
    match input {
        OptionalNullable::Missing => None,
        OptionalNullable::Null => Some(Value::Null),
        OptionalNullable::Value(value) => Some(value),
    }
}

fn protocol_output(output: Option<Value>) -> OptionalNullable<Value> {
    match output {
        Some(Value::Null) => OptionalNullable::Null,
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Missing,
    }
}

fn protocol_log_entry(entry: RuntimePluginLogEntry) -> ProtocolPluginLogEntry {
    let timestamp_ms = entry.timestamp_ms.min(i64::MAX as u64) as i64;
    ProtocolPluginLogEntry {
        sequence: entry.sequence,
        timestamp: IsoDateTimeString::new(iso8601_utc_from_unix_ms(timestamp_ms))
            .expect("plugin log timestamps are valid ISO datetimes"),
        stream: match entry.stream {
            RuntimePluginLogStream::Stdout | RuntimePluginLogStream::Runtime => {
                ProtocolPluginLogStream::Stdout
            }
            RuntimePluginLogStream::Stderr => ProtocolPluginLogStream::Stderr,
        },
        message: entry.message,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginSourceReferenceKind {
    Directory,
    Managed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedPluginSourceReference {
    kind: PluginSourceReferenceKind,
    source: String,
    plugin_path: Option<String>,
}

fn format_plugin_source_reference(
    source: &str,
    plugin_path: Option<&str>,
) -> Result<String, OperationError> {
    let Some(plugin_path) = plugin_path else {
        return Ok(source.to_owned());
    };
    if !is_portable_relative_plugin_path(plugin_path) {
        return Err(OperationError::upstream(
            "Plugin path must be a portable path relative to the repository",
        ));
    }
    Ok(format!("{source}:{plugin_path}"))
}

fn parse_plugin_source_reference(reference: &str) -> ParsedPluginSourceReference {
    let prefix = if reference.starts_with("npm:") {
        Some("npm:")
    } else if reference.starts_with("github:") {
        Some("github:")
    } else if reference.starts_with("git:") && !reference.starts_with("git://") {
        Some("git:")
    } else {
        None
    };
    let source_without_prefix = prefix.map_or(reference, |prefix| &reference[prefix.len()..]);
    let parsed = split_plugin_path(source_without_prefix, prefix != Some("npm:"));
    if prefix.is_none() && looks_like_directory_source(&parsed.source) {
        return ParsedPluginSourceReference {
            kind: PluginSourceReferenceKind::Directory,
            source: parsed.source,
            plugin_path: parsed.plugin_path,
        };
    }
    if prefix.is_none() && managed_source::parse_registry_reference(reference, None).is_some() {
        return ParsedPluginSourceReference {
            kind: PluginSourceReferenceKind::Managed,
            source: reference.to_owned(),
            plugin_path: None,
        };
    }
    ParsedPluginSourceReference {
        kind: PluginSourceReferenceKind::Managed,
        source: format!("{}{}", prefix.unwrap_or_default(), parsed.source),
        plugin_path: parsed.plugin_path,
    }
}

fn split_plugin_path(reference: &str, scp: bool) -> ParsedPluginSourceReference {
    let Some(separator) = reference.rfind(':') else {
        return ParsedPluginSourceReference {
            kind: PluginSourceReferenceKind::Managed,
            source: reference.to_owned(),
            plugin_path: None,
        };
    };
    let plugin_path = &reference[separator + 1..];
    if !is_portable_relative_plugin_path(plugin_path) {
        return ParsedPluginSourceReference {
            kind: PluginSourceReferenceKind::Managed,
            source: reference.to_owned(),
            plugin_path: None,
        };
    }

    if let Some(scheme) = reference.find("://") {
        let path_start = reference[scheme + 3..]
            .find('/')
            .map(|index| scheme + 3 + index);
        if path_start.is_none_or(|path_start| separator < path_start) {
            return ParsedPluginSourceReference {
                kind: PluginSourceReferenceKind::Managed,
                source: reference.to_owned(),
                plugin_path: None,
            };
        }
    } else if scp && scp_separator_length(reference).is_some_and(|length| separator == length - 1) {
        return ParsedPluginSourceReference {
            kind: PluginSourceReferenceKind::Managed,
            source: reference.to_owned(),
            plugin_path: None,
        };
    }

    ParsedPluginSourceReference {
        kind: PluginSourceReferenceKind::Managed,
        source: reference[..separator].to_owned(),
        plugin_path: Some(plugin_path.to_owned()),
    }
}

fn scp_separator_length(reference: &str) -> Option<usize> {
    let colon = reference.find(':')?;
    let at = reference[..colon].find('@')?;
    if at == 0
        || reference[..at]
            .chars()
            .any(|character| character == '/' || character.is_whitespace())
        || reference[at + 1..colon].chars().any(char::is_whitespace)
    {
        return None;
    }
    if at + 1 == colon {
        return None;
    }
    Some(colon + 1)
}

fn is_portable_relative_plugin_path(plugin_path: &str) -> bool {
    if plugin_path == "." {
        return true;
    }
    if plugin_path.is_empty()
        || plugin_path.starts_with('/')
        || plugin_path.starts_with('\\')
        || plugin_path.contains(':')
    {
        return false;
    }
    plugin_path
        .split(['/', '\\'])
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn looks_like_directory_source(source: &str) -> bool {
    source == "."
        || source == ".."
        || source.starts_with("./")
        || source.starts_with(".\\")
        || source.starts_with("../")
        || source.starts_with("..\\")
        || source.starts_with('/')
        || source.starts_with('~')
        || source.starts_with("\\\\")
        || (source.len() >= 3
            && source.as_bytes()[0].is_ascii_alphabetic()
            && source.as_bytes()[1] == b':'
            && matches!(source.as_bytes()[2], b'/' | b'\\'))
}

fn expand_tilde(path: &str) -> String {
    if path == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return home;
        }
    } else if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    path.to_owned()
}

fn resolve_local_plugin_path(
    directory: &str,
    plugin_path: Option<&str>,
) -> Result<String, OperationError> {
    let Some(plugin_path) = plugin_path else {
        return Ok(directory.to_owned());
    };
    if Path::new(plugin_path).is_absolute() {
        return Err(OperationError::upstream(
            "Plugin path must be relative to the source",
        ));
    }
    let combined = if plugin_path == "." {
        directory.to_owned()
    } else {
        Path::new(directory)
            .join(plugin_path)
            .to_string_lossy()
            .into_owned()
    };
    let resolved = resolve_path_string(&combined);
    if get_relative_path_inside_root(directory, &resolved).is_none() {
        return Err(OperationError::upstream(
            "Plugin path must stay inside the source directory",
        ));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_manifest_without_requirements_is_compatible() {
        let manifest = PluginManifest {
            id: paseo_plugin_compiler::PluginId::parse("legacy-plugin").unwrap(),
            name: None,
            description: None,
            icon: None,
            media: None,
            requirements: None,
            build: None,
        };
        assert!(validate_manifest_compatibility(&manifest).is_ok());

        let mut incompatible = manifest;
        incompatible.requirements = Some(CompilerPluginRequirements {
            paseo: Some(SemverRequirement::parse_npm(">=99.0.0").unwrap()),
            app: None,
        });
        assert!(validate_manifest_compatibility(&incompatible).is_err());
    }

    #[tokio::test]
    async fn cancelled_save_holds_gate_until_blocking_write_finishes() {
        let gate = Arc::new(tokio::sync::RwLock::new(()));
        let guard = Arc::new(gate.clone().read_owned().await);
        let (started, writing) = tokio::sync::oneshot::channel();
        let (finish, resume) = std::sync::mpsc::channel();
        let save = tokio::spawn(blocking_config_write(guard, move || {
            started.send(()).unwrap();
            resume.recv().unwrap();
        }));
        writing.await.unwrap();
        save.abort();
        assert!(save.await.unwrap_err().is_cancelled());
        assert!(gate.try_write().is_err());
        finish.send(()).unwrap();
        let _writer = tokio::time::timeout(std::time::Duration::from_secs(5), gate.write())
            .await
            .unwrap();
    }
}
