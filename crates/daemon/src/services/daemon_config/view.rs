use std::collections::HashSet;

use paseo_core::config::{PersistedConfig, ProviderPaseoToolsPolicy, TrueOrStringList};
use serde_json::{Value, json};

use super::{profiles, speech};
use crate::services::paseo_tools::{self, ToolDefinition, ToolGroup};

impl super::DaemonConfigStore {
    pub(crate) async fn agent_profiles(&self) -> Vec<Value> {
        self.state.lock().await.view["agentProfiles"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Use the same resolved settings (including legacy aliases) as config.get.
    pub(crate) async fn claude_paseo_tools(&self) -> Vec<ToolDefinition> {
        let state = self.state.lock().await;
        let tools = &state.view["tools"];
        if tools["enabled"] != true {
            return Vec::new();
        }
        let groups = tools["groups"].clone();
        let policy = state.view["providers"]["claude"]["paseoTools"].clone();
        drop(state);
        let Ok(policy) = serde_json::from_value::<Option<ProviderPaseoToolsPolicy>>(policy) else {
            return Vec::new();
        };
        let policy = policy.unwrap_or_default();
        if policy.enabled == Some(false) {
            return Vec::new();
        }
        let disabled = policy.disabled_tools.unwrap_or_default();
        paseo_tools::definitions()
            .into_iter()
            .filter(|tool| {
                let group = match tool.group {
                    ToolGroup::Orchestration => "orchestration",
                    ToolGroup::Schedules => "schedules",
                    ToolGroup::ChangeRequests => "changeRequests",
                    ToolGroup::Browser => "browser",
                };
                groups[group] == true
            })
            .filter(|tool| !disabled.iter().any(|name| name == tool.name))
            .collect()
    }
}

/// bootstrap.ts createInitialMutableDaemonConfig + toWireDaemonConfig.
/// Rust has no speech environment provenance (envOverrides) or plugins.*.required.
/// Only expose mutable settings, never the persisted auth, registry or speech keys.
pub(super) fn wire_config(config: &PersistedConfig) -> Value {
    let empty_daemon = Default::default();
    let daemon = config.daemon.as_ref().unwrap_or(&empty_daemon);
    let empty_agents = Default::default();
    let agents = config.agents.as_ref().unwrap_or(&empty_agents);
    let relay = daemon.relay.as_ref();
    let git = daemon.git.as_ref();
    let mcp = daemon.mcp.as_ref();
    let tools = daemon.tools.as_ref();
    let groups = tools.and_then(|t| t.groups.as_ref());
    let explicit = tools.and_then(|t| t.enabled);
    let mcp_enabled = explicit.is_some() || mcp.and_then(|m| m.enabled) != Some(false);
    let enabled =
        explicit.unwrap_or(mcp_enabled && mcp.and_then(|m| m.inject_into_agents) != Some(false));
    let browser = groups
        .and_then(|g| g.browser)
        .or_else(|| daemon.browser_tools.as_ref().and_then(|b| b.enabled))
        .unwrap_or(false);

    let mut origins = daemon
        .cors
        .as_ref()
        .and_then(|c| c.allowed_origins.clone())
        .unwrap_or_default();
    let mut seen = HashSet::new();
    origins.retain(|origin| !origin.is_empty() && seen.insert(origin.clone()));
    let hostnames = match &daemon.hostnames {
        Some(TrueOrStringList::Bool(true)) => json!(true),
        Some(TrueOrStringList::Strings(names)) => {
            let mut seen = HashSet::new();
            json!(
                names
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty() && seen.insert(*s))
                    .collect::<Vec<_>>()
            )
        }
        _ => json!([]),
    };
    let metadata = agents.metadata_generation.as_ref();
    let mut view = json!({
        "relay": {
            "enabled": relay.and_then(|r| r.enabled).unwrap_or(true),
            "requireProtectedSecurity": relay.and_then(|r| r.require_protected_security).unwrap_or(true),
        },
        "mcp": {"enabled": mcp_enabled, "injectIntoAgents": enabled},
        "tools": {"enabled": enabled, "groups": {
            "orchestration": groups.and_then(|g| g.orchestration).unwrap_or(true),
            "schedules": groups.and_then(|g| g.schedules).unwrap_or(true),
            "changeRequests": groups.and_then(|g| g.change_requests).unwrap_or(true),
            "browser": browser,
        }},
        "browserTools": {"enabled": browser},
        "hostnames": hostnames,
        "cors": {"allowedOrigins": origins},
        "trustedProxies": daemon.trusted_proxies.as_ref().map_or_else(|| json!(["loopback"]), |p| json!(p)),
        "git": {
            "maxProcessesPerSecond": git.and_then(|g| g.max_processes_per_second).unwrap_or(64),
            "maxProcessConcurrency": git.and_then(|g| g.max_process_concurrency).unwrap_or(8),
        },
        "app": {"baseUrl": config.app.as_ref().and_then(|a| a.base_url.as_deref()).unwrap_or("https://app.paseo.sh")},
        "usage": {"enabled": daemon.usage.as_ref().and_then(|u| u.enabled).unwrap_or(true)},
        "providers": agents.providers.as_ref().map_or_else(|| json!({}), |p| json!(p)),
        "metadataGeneration": {"providers": metadata.and_then(|m| m.providers.as_deref()).unwrap_or_default()},
        "autoArchiveAfterMerge": daemon.auto_archive_after_merge.unwrap_or(false),
        "enableTerminalAgentHooks": daemon.enable_terminal_agent_hooks.unwrap_or(false),
        "idleRuntimeCleanup": agents.idle_runtime_cleanup.unwrap_or(true),
        "resumeOnStartup": agents.resume_on_startup.unwrap_or(false),
        "resumePrompt": agents.resume_prompt.as_deref().unwrap_or("Resume working."),
        "appendSystemPrompt": daemon.append_system_prompt.as_deref().unwrap_or_default(),
        "skills": agents.skills.as_ref().map_or_else(|| json!({}), |s| json!(s)),
        "pluginsEnabled": config.plugins_enabled.unwrap_or(false),
        "plugins": config.plugins.as_ref().map_or_else(|| json!({}), |p| json!(p)),
        "features": speech::wire(config.features.as_ref()),
    });
    if let Some(timeout) = agents.catalog_refresh_timeout_ms {
        view["catalogRefreshTimeoutMs"] = json!(timeout);
    }
    if let Some(text) = metadata
        .and_then(|m| m.instructions.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        view["metadataGeneration"]["instructions"] = json!(text);
    }
    if let Some(profiles) = &daemon.terminal_profiles {
        view["terminalProfiles"] = json!(profiles);
    }
    if let Some(profiles) = &daemon.agent_profiles {
        view["agentProfiles"] = profiles::wire_profiles(profiles, &view["providers"]);
    }
    view
}
