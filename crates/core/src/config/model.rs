use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::serde_helpers::{
    strict_i64_option, strict_option, strict_trimmed_option, strict_u64_option,
};

pub type JsonObject = Map<String, Value>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TrueOrStringList {
    Bool(bool),
    Strings(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedConfig {
    #[serde(
        rename = "$schema",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub schema: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_u64_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub version: Option<u64>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub daemon: Option<DaemonConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub app: Option<AppConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub providers: Option<SpeechProvidersConfig>,
    #[serde(
        rename = "pluginRegistries",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugin_registries: Option<BTreeMap<String, PluginRegistryAuthorization>>,
    #[serde(
        rename = "pluginsEnabled",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugins_enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugins: Option<BTreeMap<String, PluginSourceConfig>>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktrees: Option<WorktreesConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub agents: Option<AgentsConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub features: Option<FeaturesConfig>,
    #[serde(
        rename = "log",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub log: Option<LogConfig>,
}

impl PersistedConfig {
    pub(crate) fn apply_input_transforms(&mut self) {
        if let Some(daemon) = &mut self.daemon {
            daemon.apply_allowed_hosts_compat();
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub listen: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hostnames: Option<TrueOrStringList>,
    #[serde(
        rename = "allowedHosts",
        default,
        deserialize_with = "strict_option",
        skip_serializing
    )]
    pub(crate) allowed_hosts: Option<TrueOrStringList>,
    #[serde(
        rename = "trustedProxies",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub trusted_proxies: Option<TrueOrStringList>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mcp: Option<DaemonMcpConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tools: Option<DaemonToolsConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub usage: Option<DaemonUsageConfig>,
    #[serde(
        rename = "browserTools",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub browser_tools: Option<DaemonBrowserToolsConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub git: Option<DaemonGitConfig>,
    #[serde(
        rename = "autoArchiveAfterMerge",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_archive_after_merge: Option<bool>,
    #[serde(
        rename = "enableTerminalAgentHooks",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_terminal_agent_hooks: Option<bool>,
    #[serde(
        rename = "appendSystemPrompt",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub append_system_prompt: Option<String>,
    #[serde(
        rename = "terminalProfiles",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_profiles: Option<Vec<TerminalProfile>>,
    #[serde(
        rename = "agentProfiles",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_profiles: Option<Vec<AgentProfile>>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub cors: Option<DaemonCorsConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub relay: Option<DaemonRelayConfig>,
    #[serde(
        rename = "serviceProxy",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub service_proxy: Option<DaemonServiceProxyConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub auth: Option<DaemonAuthConfig>,
    /// Paseo's tools over HTTP at `/mcp` for clients outside Paseo.
    #[serde(
        rename = "mcpServer",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mcp_server: Option<DaemonMcpServerConfig>,
}

impl DaemonConfig {
    pub(crate) fn apply_allowed_hosts_compat(&mut self) {
        if self.hostnames.is_none() {
            self.hostnames = self.allowed_hosts.take();
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonMcpConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        rename = "injectIntoAgents",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub inject_into_agents: Option<bool>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonToolsConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub groups: Option<DaemonToolGroupsConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonToolGroupsConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub orchestration: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub schedules: Option<bool>,
    #[serde(
        rename = "changeRequests",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub change_requests: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub browser: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonMcpServerConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    /// The tunnel provider that adds a public URL. Needs an auth method to stay on.
    #[serde(
        rename = "tunnelProviderId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub tunnel_provider_id: Option<String>,
    /// The owner's own URL for a reverse proxy or domain in front of the daemon.
    #[serde(rename = "publicUrl", default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub auth: Option<DaemonMcpServerAuthConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonMcpServerAuthConfig {
    /// Accept tokens created in Paseo. On by default.
    #[serde(
        rename = "bearerTokens",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub bearer_tokens: Option<bool>,
    /// Accept OAuth 2.1 sign-ins the owner approves. Off by default.
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub oauth: Option<bool>,
    /// Granted to every request while both methods are off.
    #[serde(
        rename = "defaultPermissions",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_permissions: Option<Vec<String>>,
}

/// Intentionally loose: upstream accepts unknown keys here and strips them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonUsageConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonBrowserToolsConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonGitConfig {
    #[serde(
        rename = "maxProcessesPerSecond",
        default,
        deserialize_with = "strict_u64_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_processes_per_second: Option<u64>,
    #[serde(
        rename = "maxProcessConcurrency",
        default,
        deserialize_with = "strict_u64_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_process_concurrency: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TerminalProfile {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub args: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<String>,
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        rename = "modeId",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<String>,
    #[serde(
        rename = "thinkingOptionId",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_option_id: Option<String>,
    #[serde(
        rename = "featureValues",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub feature_values: Option<JsonObject>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<JsonObject>,
    #[serde(
        rename = "systemPrompt",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub system_prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notes: Option<String>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonCorsConfig {
    #[serde(
        rename = "allowedOrigins",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_origins: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonRelayConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        rename = "requireProtectedSecurity",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub require_protected_security: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub endpoint: Option<String>,
    #[serde(
        rename = "publicEndpoint",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub public_endpoint: Option<String>,
    #[serde(
        rename = "useTls",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub use_tls: Option<bool>,
    #[serde(
        rename = "publicUseTls",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub public_use_tls: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonServiceProxyConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub listen: Option<String>,
    #[serde(
        rename = "publicBaseUrl",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub public_base_url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonAuthConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    #[serde(
        rename = "baseUrl",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechProvidersConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub local: Option<LocalSpeechProviderConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSpeechProviderConfig {
    #[serde(
        rename = "modelsDir",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub models_dir: Option<String>,
}

/// Registry authorization objects are intentionally loose: unknown keys are
/// accepted and stripped from the parsed representation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginRegistryAuthorization {
    pub authorization: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSourceConfig {
    pub source: String,
    pub path: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    /// The daemon neither starts nor keeps running without this plugin.
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub required: Option<bool>,
}

impl PluginSourceConfig {
    pub fn is_enabled_required(&self) -> bool {
        self.enabled != Some(false) && self.required == Some(true)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreesConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub root: Option<String>,
    #[serde(
        rename = "servicePorts",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub service_ports: Option<ServicePortAllocation>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePortAllocation {
    #[serde(
        default,
        deserialize_with = "strict_trimmed_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub range: Option<String>,
    #[serde(
        rename = "portScript",
        default,
        deserialize_with = "strict_trimmed_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub port_script: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub providers: Option<BTreeMap<String, ProviderOverride>>,
    #[serde(
        rename = "idleRuntimeCleanup",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub idle_runtime_cleanup: Option<bool>,
    #[serde(
        rename = "resumeOnStartup",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_on_startup: Option<bool>,
    #[serde(
        rename = "resumePrompt",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_prompt: Option<String>,
    #[serde(
        rename = "catalogRefreshTimeoutMs",
        default,
        deserialize_with = "strict_u64_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub catalog_refresh_timeout_ms: Option<u64>,
    #[serde(
        rename = "metadataGeneration",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata_generation: Option<AgentMetadataGenerationConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub skills: Option<AgentSkillsConfig>,
}

/// Provider override objects are intentionally loose. Unknown keys are
/// discarded, while known `options`/`params` objects retain arbitrary JSON.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderOverride {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub extends: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub command: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<JsonObject>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub params: Option<JsonObject>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub models: Option<Vec<ProviderProfileModel>>,
    #[serde(
        rename = "additionalModels",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub additional_models: Option<Vec<ProviderProfileModel>>,
    #[serde(
        rename = "shownModels",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub shown_models: Option<Vec<String>>,
    #[serde(
        rename = "disallowedTools",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub disallowed_tools: Option<Vec<String>>,
    #[serde(
        rename = "paseoTools",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub paseo_tools: Option<ProviderPaseoToolsPolicy>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub order: Option<f64>,
    /// Gives this instance its own directory under the daemon home. Upstream only knows `true`.
    #[serde(
        rename = "instanceDir",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub instance_dir: Option<bool>,
    /// Values for the fields the base provider declares. Secrets are stored apart from them.
    #[serde(
        rename = "instanceSettings",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub instance_settings: Option<JsonObject>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderPaseoToolsPolicy {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        rename = "disabledTools",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub disabled_tools: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderProfileModel {
    pub id: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        rename = "isDefault",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_default: Option<bool>,
    #[serde(
        rename = "thinkingOptions",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_options: Option<Vec<ProviderProfileThinkingOption>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderProfileThinkingOption {
    pub id: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        rename = "isDefault",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_default: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMetadataGenerationConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub providers: Option<Vec<StructuredGenerationProviderConfig>>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredGenerationProviderConfig {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        rename = "thinkingOptionId",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_option_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSkillsConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub selection: Option<AgentSkillSelection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", deny_unknown_fields)]
pub enum AgentSkillSelection {
    #[serde(rename = "all")]
    All {},
    #[serde(rename = "custom")]
    Custom { skills: Vec<String> },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeaturesConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dictation: Option<FeatureDictationConfig>,
    #[serde(
        rename = "voiceMode",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice_mode: Option<FeatureVoiceModeConfig>,
    #[serde(
        rename = "webUi",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub web_ui: Option<FeatureWebUiConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureDictationConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stt: Option<SpeechSttConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureVoiceModeConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub llm: Option<VoiceModeLlmConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stt: Option<SpeechSttConfig>,
    #[serde(
        rename = "turnDetection",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub turn_detection: Option<VoiceTurnDetectionConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tts: Option<SpeechTtsConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceModeLlmConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceTurnDetectionConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider: Option<SpeechProviderId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpeechProviderId {
    Openai,
    Local,
}

impl Serialize for SpeechProviderId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match self {
            Self::Openai => "openai",
            Self::Local => "local",
        })
    }
}

impl<'de> Deserialize<'de> for SpeechProviderId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.trim().to_lowercase().as_str() {
            "openai" => Ok(Self::Openai),
            "local" => Ok(Self::Local),
            _ => Err(serde::de::Error::custom(
                "expected one of \"openai\" or \"local\"",
            )),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureWebUiConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        rename = "distDir",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dist_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provider", deny_unknown_fields)]
pub enum SpeechSttConfig {
    #[serde(rename = "local")]
    Local {
        #[serde(
            default,
            deserialize_with = "strict_option",
            skip_serializing_if = "Option::is_none"
        )]
        model: Option<String>,
        #[serde(
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        language: Option<String>,
    },
    #[serde(rename = "openai")]
    Openai {
        #[serde(
            rename = "apiKey",
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        api_key: Option<String>,
        #[serde(
            rename = "baseUrl",
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        base_url: Option<String>,
        #[serde(
            default,
            deserialize_with = "strict_option",
            skip_serializing_if = "Option::is_none"
        )]
        model: Option<String>,
        #[serde(
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        language: Option<String>,
        #[serde(
            rename = "confidenceThreshold",
            default,
            deserialize_with = "strict_option",
            skip_serializing_if = "Option::is_none"
        )]
        confidence_threshold: Option<f64>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provider", deny_unknown_fields)]
pub enum SpeechTtsConfig {
    #[serde(rename = "local")]
    Local {
        #[serde(
            default,
            deserialize_with = "strict_option",
            skip_serializing_if = "Option::is_none"
        )]
        model: Option<String>,
        #[serde(
            rename = "speakerId",
            default,
            deserialize_with = "strict_i64_option",
            skip_serializing_if = "Option::is_none"
        )]
        speaker_id: Option<i64>,
        #[serde(
            default,
            deserialize_with = "strict_option",
            skip_serializing_if = "Option::is_none"
        )]
        speed: Option<f64>,
    },
    #[serde(rename = "openai")]
    Openai {
        #[serde(
            rename = "apiKey",
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        api_key: Option<String>,
        #[serde(
            rename = "baseUrl",
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        base_url: Option<String>,
        #[serde(
            default,
            deserialize_with = "strict_option",
            skip_serializing_if = "Option::is_none"
        )]
        model: Option<String>,
        #[serde(
            default,
            deserialize_with = "strict_trimmed_option",
            skip_serializing_if = "Option::is_none"
        )]
        voice: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Pretty,
    Json,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub level: Option<LogLevel>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub format: Option<LogFormat>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub console: Option<LogConsoleConfig>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub file: Option<LogFileConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConsoleConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub level: Option<LogLevel>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub format: Option<LogFormat>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogFileConfig {
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub level: Option<LogLevel>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub path: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rotate: Option<LogRotateConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogRotateConfig {
    #[serde(
        rename = "maxSize",
        default,
        deserialize_with = "strict_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_size: Option<String>,
    #[serde(
        rename = "maxFiles",
        default,
        deserialize_with = "strict_u64_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_files: Option<u64>,
}
