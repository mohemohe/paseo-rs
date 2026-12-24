use std::collections::HashSet;

use paseo_core::config::{PersistedConfig, ProviderPaseoToolsPolicy, TrueOrStringList};
use serde_json::{Value, json};

use super::{profiles, speech};
use crate::services::paseo_tools::{self, ToolDefinition, ToolGroup, ToolScope};

impl super::DaemonConfigStore {
    pub(crate) async fn agent_profiles(&self) -> Vec<Value> {
        self.state.lock().await.view["agentProfiles"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Use the same resolved settings (including legacy aliases) as config.get.
    pub(crate) async fn offers_paseo_mcp(&self, agent_id: &str, provider: &str) -> bool {
        let offered = self.catalog(Some(provider)).await.1.is_some();
        if offered {
            let mut state = self.state.lock().await;
            state
                .launched_agents
                .insert(agent_id.to_owned(), provider.to_owned());
        }
        offered
    }

    #[cfg(test)]
    pub(crate) async fn paseo_tools(&self, scope: &ToolScope) -> Vec<ToolDefinition> {
        self.paseo_catalog(scope).await.0
    }

    pub(crate) async fn paseo_catalog(
        &self,
        scope: &ToolScope,
    ) -> (Vec<ToolDefinition>, Option<Vec<String>>) {
        let launched;
        let provider = match scope {
            // Permissions alone decide here. The tool settings are about Paseo's own agents.
            ToolScope::Granted(permissions) => {
                let mut tools = paseo_tools::definitions(true);
                tools.retain(|tool| permissions.contains(&paseo_tools::permission(tool.name)));
                return (tools, None);
            }
            ToolScope::TopLevel => None,
            ToolScope::Agent(caller) => Some(caller.provider_id.as_str()),
            ToolScope::UnknownAgent(id) => {
                launched = self.state.lock().await.launched_agents.get(id).cloned();
                Some(launched.as_deref().unwrap_or("claude"))
            }
        };
        self.catalog(provider).await
    }

    // None denies all plugin tools. Otherwise only the named tools are disabled.
    // `provider` is the calling agent's, whose policy applies.
    async fn catalog(&self, provider: Option<&str>) -> (Vec<ToolDefinition>, Option<Vec<String>>) {
        let state = self.state.lock().await;
        let tools = &state.view["tools"];
        let groups = tools["groups"].clone();
        let policy = match provider {
            None => Value::Null,
            Some(_) if tools["enabled"] != true => return (Vec::new(), None),
            Some(provider) => state.view["providers"][provider]["paseoTools"].clone(),
        };
        drop(state);
        let Ok(policy) = serde_json::from_value::<Option<ProviderPaseoToolsPolicy>>(policy) else {
            return (Vec::new(), None);
        };
        let policy = policy.unwrap_or_default();
        if policy.enabled == Some(false) {
            return (Vec::new(), None);
        }
        let disabled = policy.disabled_tools.unwrap_or_default();
        let builtins = paseo_tools::definitions(provider.is_none())
            .into_iter()
            .filter(|tool| {
                let group = match tool.group {
                    ToolGroup::Orchestration => "orchestration",
                    ToolGroup::Schedules => "schedules",
                    ToolGroup::ChangeRequests => "changeRequests",
                    ToolGroup::Plugin => return true,
                    ToolGroup::Browser => "browser",
                };
                groups[group] == true
            })
            .filter(|tool| !disabled.iter().any(|name| name == tool.name))
            .collect();
        (builtins, Some(disabled))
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

#[cfg(test)]
mod paseo_tools_tests {
    use super::*;

    #[tokio::test]
    async fn empty_catalog_respects_agent_policy() {
        let ctx = paseo_tools::mcp::test_context();
        let config = ctx.config();
        config.state.lock().await.view["tools"]["groups"] = json!({});
        assert!(config.offers_paseo_mcp("agent", "claude").await);
        config.state.lock().await.view["providers"]["claude"]["paseoTools"] =
            json!({"enabled":false});
        assert!(!config.offers_paseo_mcp("agent", "claude").await);
        assert!(config.offers_paseo_mcp("new", "codex").await);
        // The new agent lists its tools before its record is saved.
        config.state.lock().await.view["tools"]["groups"] = json!({"orchestration":true});
        let tools = |id: &str| ToolScope::UnknownAgent(id.into());
        assert!(!config.paseo_tools(&tools("new")).await.is_empty());
        assert!(config.paseo_tools(&tools("other")).await.is_empty());
        config.state.lock().await.view["providers"]["claude"]["paseoTools"] = Value::Null;
        config.state.lock().await.view["tools"]["enabled"] = json!(false);
        assert!(!config.offers_paseo_mcp("agent", "claude").await);
    }

    #[tokio::test]
    async fn top_level_uses_only_groups_and_scope() {
        let ctx = paseo_tools::mcp::test_context();
        let config = ctx.config();
        let top = ToolScope::TopLevel;
        let unknown = ToolScope::UnknownAgent("missing".into());
        let tools = config.paseo_tools(&top).await;
        let schedule = tools
            .iter()
            .find(|tool| tool.name == "create_schedule")
            .unwrap();
        assert!(
            schedule.input_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("provider"))
        );
        let names = |tools: Vec<ToolDefinition>| {
            tools.into_iter().map(|tool| tool.name).collect::<Vec<_>>()
        };
        let expected = names(tools);
        assert!(
            !expected
                .iter()
                .any(|name| name.ends_with("_heartbeat") || name.starts_with("browser_"))
        );
        config.state.lock().await.view["tools"]["groups"]["browser"] = json!(true);
        config.state.lock().await.view["providers"]["claude"]["paseoTools"] =
            json!({"disabledTools":["create_agent"]});
        let agent = names(config.paseo_tools(&unknown).await);
        assert!(agent.contains(&"create_heartbeat") && agent.contains(&"browser_list_hosts"));
        assert!(!agent.contains(&"create_agent"));
        assert_eq!(names(config.paseo_tools(&top).await), expected);
        config.state.lock().await.view["tools"]["enabled"] = json!(false);
        assert!(config.paseo_tools(&unknown).await.is_empty());
        assert_eq!(names(config.paseo_tools(&top).await), expected);
        config.state.lock().await.view["tools"]["groups"]["schedules"] = json!(false);
        let remaining = config.paseo_tools(&top).await;
        assert!(
            remaining
                .iter()
                .all(|t| t.group == ToolGroup::Orchestration)
        );
        assert!(names(remaining).contains(&"create_agent"));
    }
}
