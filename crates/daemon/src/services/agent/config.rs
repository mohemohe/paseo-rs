//! Per-agent config changes (`set_agent_mode_request`, `set_agent_model_request`,
//! `set_agent_thinking_request`, `set_agent_feature_request`, `agent.config.apply.request`) and
//! the Claude model/mode/option state they and agent snapshots share.
//!
//! Upstream: `session/agent-config/agent-config-session.ts` (the request envelope and the
//! bundle order), `agent/agent-manager.ts` `setAgentMode` / `setAgentModel` /
//! `setAgentThinkingOption` / `setAgentOptions`, and the Claude provider's `setMode`,
//! `setModel`, `setThinkingOption` and `applyOptions` (`providers/claude/agent.ts`). A live
//! Claude session takes each change through its control requests; a change Claude cannot take
//! while running (thinking off, the default or legacy Ultracode) relaunches the session, resuming
//! its conversation, before the next prompt. Stopped, unarchived agents load their session first.

use super::*;
use paseo_agent::providers::{
    CLAUDE_MODES, codex_option_controls, opencode_option_controls, read_legacy_mode,
};
use paseo_agent::{
    CLAUDE_ULTRACODE_THINKING_OPTION_ID, ClaudeCommandSpec, ClaudeFlagSettings,
    ClaudeModelSettings, claude_model_supports_fast_mode, claude_option_controls,
    resolve_claude_disabled_thinking_for_model, supports_independent_claude_ultracode,
};
use paseo_protocol::{
    AgentActionAck, AgentConfigApply, AgentFeature, AgentMode, AgentOptionControl,
    AgentProviderNotice, ProviderOptions,
};

/// Upstream `THINKING_APPLIES_NEXT_TURN_NOTICE` (warning).
pub(super) const THINKING_APPLIES_NEXT_TURN: &str = "Thinking level applies next turn";

/// The Claude modes paseo-rs offers: upstream's `CLAUDE_MODES` manifest.
pub(super) fn claude_modes() -> Vec<AgentMode> {
    CLAUDE_MODES
        .iter()
        .map(|mode| mode.to_agent_mode())
        .collect()
}

/// Upstream `isTruthyEnvValue`.
fn is_truthy_env_value(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let normalized = value.trim().to_ascii_lowercase();
        !normalized.is_empty() && !matches!(normalized.as_str(), "0" | "false" | "no" | "off")
    })
}

/// Upstream `claudeDefaultMode`: `default` when Claude runs on Bedrock or Vertex, else `auto`.
pub(super) fn claude_default_mode_id(provider_env: &BTreeMap<String, String>) -> &'static str {
    let lookup = |key: &str| {
        provider_env
            .get(key)
            .cloned()
            .or_else(|| paseo_agent::login_shell::var(key).and_then(|v| v.into_string().ok()))
    };
    if is_truthy_env_value(lookup("CLAUDE_CODE_USE_BEDROCK").as_deref())
        || is_truthy_env_value(lookup("CLAUDE_CODE_USE_VERTEX").as_deref())
    {
        "default"
    } else {
        "auto"
    }
}

/// Validates a Claude mode change: upstream's `VALID_CLAUDE_MODES`.
pub(super) fn validate_claude_mode(mode_id: &str) -> Result<ClaudePermissionMode, String> {
    match mode_id {
        "plan" | "default" | "acceptEdits" | "auto" | "bypassPermissions" => {
            parse_claude_permission_mode(mode_id)
        }
        other => Err(format!(
            "Invalid mode '{other}' for Claude provider. Valid modes: plan, default, acceptEdits, auto, bypassPermissions"
        )),
    }
}

/// Upstream ClaudeProviderOptionsSchema. Only the two composer flags support
/// live changes (including a null reset). Launch options are fixed at creation.
pub(super) fn validate_claude_options(
    options: &ProviderOptions,
    patch: bool,
) -> Result<(), String> {
    for (key, value) in options {
        match key.as_str() {
            "fast_mode" | "ultracode" => {
                if !(value.is_boolean() || patch && value.is_null()) {
                    return Err(format!(
                        "Invalid Claude provider option '{key}': expected a boolean"
                    ));
                }
            }
            "allowedTools"
            | "disallowedTools"
            | "additionalDirectories"
            | "extraArgs"
            | "sandbox"
            | "settings" => {
                if patch {
                    return Err(format!(
                        "Claude provider option '{key}' can only be set at launch"
                    ));
                }
                match key.as_str() {
                    "allowedTools" | "disallowedTools" | "additionalDirectories" => {
                        validate_string_list(key, value)?;
                    }
                    _ => validate_claude_object(key, value)?,
                }
            }
            other => return Err(format!("Unknown Claude provider option '{other}'")),
        }
    }
    Ok(())
}

fn validate_string_list(path: &str, value: &Value) -> Result<(), String> {
    if value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
    {
        Ok(())
    } else {
        Err(format!(
            "Invalid Claude provider option '{path}': expected an array of strings"
        ))
    }
}

/// The sandbox inside settings supports a strict subset of the top-level sandbox.
fn validate_claude_object(path: &str, value: &Value) -> Result<(), String> {
    const NETWORK: &str = "sandbox.network";
    const FILESYSTEM: &str = "sandbox.filesystem";
    // Keep the distinct sandbox root, but share its nested schemas.
    let schema = if path.starts_with("settings.sandbox.") {
        path.trim_start_matches("settings.")
    } else {
        path
    };
    let fields = value
        .as_object()
        .ok_or_else(|| format!("Invalid Claude provider option '{path}': expected an object"))?;
    if path == "sandbox.ripgrep" && !fields.contains_key("command") {
        return Err(
            "Invalid Claude provider option 'sandbox.ripgrep.command': expected a string".into(),
        );
    }
    for (key, value) in fields {
        let field = format!("{path}.{key}");
        let invalid = |expected: &str| {
            format!("Invalid Claude provider option '{field}': expected {expected}")
        };
        match (schema, key.as_str()) {
            ("extraArgs", _) => {
                ClaudeSessionOptions::validate_extra_arg(key)
                    .map_err(|err| format!("Invalid Claude provider option '{field}': {err}"))?;
                if !(value.is_string() || value.is_null()) {
                    return Err(invalid("a string or null"));
                }
            }
            ("settings", "permissions" | "sandbox")
            | ("sandbox", "ripgrep" | "ignoreViolations")
            | ("sandbox" | "settings.sandbox", "network" | "filesystem")
            | (NETWORK, "tlsTerminate") => {
                validate_claude_object(&field, value)?;
            }
            ("settings.permissions", "allow" | "ask" | "deny")
            | ("sandbox.ignoreViolations", _)
            | ("sandbox.ripgrep", "args")
            | ("sandbox" | "settings.sandbox", "excludedCommands")
            | (
                NETWORK,
                "allowedDomains" | "deniedDomains" | "allowUnixSockets" | "allowMachLookup",
            )
            | (FILESYSTEM, "allowWrite" | "denyWrite" | "denyRead" | "allowRead") => {
                validate_string_list(&field, value)?;
            }
            ("sandbox", "enableWeakerNestedSandbox")
            | (
                "sandbox" | "settings.sandbox",
                "enabled"
                | "failIfUnavailable"
                | "autoAllowBashIfSandboxed"
                | "allowUnsandboxedCommands",
            )
            | (
                NETWORK,
                "strictAllowlist"
                | "allowManagedDomainsOnly"
                | "allowAllUnixSockets"
                | "allowLocalBinding",
            )
            | (FILESYSTEM, "allowManagedReadPathsOnly" | "disabled") => {
                if !value.is_boolean() {
                    return Err(invalid("a boolean"));
                }
            }
            (NETWORK, "httpProxyPort" | "socksProxyPort") => {
                // z.number().int() uses JavaScript's safe integer range.
                if !value.as_f64().is_some_and(|port| {
                    port > 0.0 && port.fract() == 0.0 && port < 9_007_199_254_740_992.0
                }) {
                    return Err(invalid("a positive integer"));
                }
            }
            ("sandbox.ripgrep", "command")
            | ("sandbox.network.tlsTerminate", "caCertPath" | "caKeyPath") => {
                if !value.is_string() {
                    return Err(invalid("a string"));
                }
            }
            _ => return Err(format!("Unknown Claude provider option '{field}'")),
        }
    }
    Ok(())
}

/// Upstream `foldFeatureValues` (COMPAT(featureValues)): an explicit `providerOptions` key wins
/// over a `featureValues` key of the same name.
pub(super) fn fold_feature_values(
    feature_values: Option<&ProviderOptions>,
    provider_options: Option<&ProviderOptions>,
) -> Option<ProviderOptions> {
    match feature_values.filter(|values| !values.is_empty()) {
        None => provider_options.cloned(),
        Some(values) => {
            let mut folded = values.clone();
            for (key, value) in provider_options.into_iter().flatten() {
                folded.insert(key.clone(), value.clone());
            }
            Some(folded)
        }
    }
}

/// Upstream `convertLegacyOptions`: Codex once took `fast_mode` for its `service_tier`.
pub(super) fn convert_codex_fast_mode(options: &mut ProviderOptions) -> Result<(), String> {
    let tier = match options.get("fast_mode") {
        None => return Ok(()),
        Some(Value::Null) => Value::Null,
        Some(Value::Bool(fast)) => if *fast { "fast" } else { "default" }.into(),
        Some(_) => return Err("Codex fast_mode must be true, false or null".into()),
    };
    options.remove("fast_mode");
    options.entry("service_tier".to_owned()).or_insert(tier);
    Ok(())
}

/// Upstream `applyProviderOptionsPatch`: `null` removes a key.
fn apply_options_patch(options: &ProviderOptions, patch: &ProviderOptions) -> ProviderOptions {
    let mut next = options.clone();
    for (key, value) in patch {
        if value.is_null() {
            next.remove(key);
        } else {
            next.insert(key.clone(), value.clone());
        }
    }
    next
}

/// Merge only JSON objects recursively. Arrays, null and scalar overrides replace defaults.
pub(super) fn effective_options(
    provider: &paseo_core::config::ProviderOverride,
    owned: Option<&ProviderOptions>,
) -> ProviderOptions {
    fn merge(base: &mut Value, value: &Value) {
        if let (Value::Object(base), Value::Object(values)) = (&mut *base, value) {
            for (key, value) in values {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        } else {
            *base = value.clone();
        }
    }
    let mut options: ProviderOptions = provider
        .options
        .as_ref()
        .or(provider.params.as_ref())
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (key, value) in owned.into_iter().flatten() {
        merge(options.entry(key.clone()).or_default(), value);
    }
    options
}

/// Shared by initial launch, persisted resume and in-process replacement.
pub(super) fn launch_defaults(
    provider: &paseo_core::config::ProviderOverride,
    mut effective: ProviderOptions,
    config: Option<&SerializableAgentConfig>,
    daemon_prompt: Option<String>,
    internal: bool,
) -> Result<ClaudeSessionOptions, String> {
    validate_claude_options(&effective, false)?;
    if let Some(runtime) = &provider.disallowed_tools {
        let mut tools = effective
            .remove("disallowedTools")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        for name in runtime {
            if !tools.iter().any(|tool| tool == name) {
                tools.push(Value::String(name.clone()));
            }
        }
        effective.insert("disallowedTools".into(), Value::Array(tools));
    }
    let prompt = [
        config
            .and_then(|c| c.system_prompt.as_option())
            .map(String::as_str),
        daemon_prompt.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
    Ok(ClaudeSessionOptions {
        internal,
        command_args: provider
            .command
            .iter()
            .flat_map(|command| command.iter().skip(1))
            .cloned()
            .collect(),
        system_prompt: (!prompt.is_empty()).then_some(prompt),
        mcp_server_names: config
            .and_then(|config| config.mcp_servers.as_option())
            .map(|servers| servers.keys().cloned().collect())
            .unwrap_or_default(),
        preapproved_tools: config
            .and_then(|c| c.tool_policy.as_option())
            .into_iter()
            .flat_map(|policy| &policy.preapproved)
            .map(|tool| tool.claude_name())
            .collect(),
        provider_options: effective.into_iter().collect(),
        ..ClaudeSessionOptions::default()
    })
}

fn option_bool(options: &ProviderOptions, key: &str) -> Option<bool> {
    options.get(key).and_then(Value::as_bool)
}

/// Legacy Claude thinking selected both effort and a flag, even on older CLIs.
/// Apply the flag before provider defaults, preserving explicit overrides.
pub(super) fn normalize_legacy_ultracode(
    thinking: Option<&str>,
    mut options: Option<ProviderOptions>,
) -> (Option<&str>, Option<ProviderOptions>) {
    if thinking != Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID) {
        return (thinking, options);
    }
    options
        .get_or_insert_default()
        .entry("ultracode".to_owned())
        .or_insert(Value::Bool(true));
    (Some("xhigh"), options)
}

pub(super) fn model_settings(
    model: Option<&str>,
    thinking_option_id: Option<&str>,
    options: &ProviderOptions,
    independent_ultracode: bool,
) -> ClaudeModelSettings {
    // Creation passes the original thinking ID alongside already merged options.
    let thinking = match thinking_option_id {
        Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID) => Some("xhigh"),
        other => other,
    };
    claude_settings(model, thinking, options, independent_ultracode)
}

fn claude_settings(
    model: Option<&str>,
    thinking_option_id: Option<&str>,
    options: &ProviderOptions,
    independent_ultracode: bool,
) -> ClaudeModelSettings {
    ClaudeModelSettings {
        model: model.map(ToOwned::to_owned),
        thinking_option_id: thinking_option_id.map(ToOwned::to_owned),
        fast_mode: option_bool(options, "fast_mode")
            .map(|on| on && claude_model_supports_fast_mode(model)),
        ultracode: option_bool(options, "ultracode"),
        independent_ultracode,
    }
}

/// The stored provider options of a record's config.
pub(super) fn stored_provider_options(record: &StoredAgentRecord) -> ProviderOptions {
    record
        .config
        .as_option()
        .and_then(|config| config.provider_options.as_option())
        .map(|options| options.clone().into_iter().collect())
        .unwrap_or_default()
}

/// The model settings a stored Claude agent launches with.
pub(super) fn record_model_settings(
    provider: &paseo_core::config::ProviderOverride,
    record: &StoredAgentRecord,
    independent_ultracode: bool,
) -> ClaudeModelSettings {
    let config = record.config.as_option();
    let (thinking, options) = normalize_legacy_ultracode(
        config
            .and_then(|config| config.thinking_option_id.as_option())
            .map(String::as_str),
        Some(stored_provider_options(record)),
    );
    claude_settings(
        config
            .and_then(|config| config.model.as_option())
            .map(String::as_str),
        thinking,
        &effective_options(provider, options.as_ref()),
        independent_ultracode,
    )
}

pub(super) type VersionCache = Mutex<HashMap<ClaudeLaunch, (std::time::Instant, Option<String>)>>;

type SharedVersionKey = (PathBuf, Vec<String>, BTreeMap<String, String>);
type SharedVersions = HashMap<SharedVersionKey, (std::time::Instant, Option<String>)>;
static SHARED_VERSIONS: std::sync::OnceLock<std::sync::Mutex<SharedVersions>> =
    std::sync::OnceLock::new();

fn shared_versions() -> &'static std::sync::Mutex<SharedVersions> {
    SHARED_VERSIONS.get_or_init(Default::default)
}

fn shared_version_key(
    executable: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> SharedVersionKey {
    (executable.to_path_buf(), args.to_vec(), env.clone())
}

const SHARED_VERSION_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn fresh_shared_version(key: &SharedVersionKey) -> Option<Option<String>> {
    let versions = shared_versions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (at, version) = versions.get(key)?;
    (at.elapsed() < SHARED_VERSION_TTL).then(|| version.clone())
}

fn record_shared_version(launch: &ClaudeLaunch, version: &Option<String>) {
    let mut versions = shared_versions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    versions.insert(
        shared_version_key(&launch.executable, &launch.args, &launch.env),
        (std::time::Instant::now(), version.clone()),
    );
}

/// CLI version for callers that cannot reach the agent service's version cache:
/// the shared cache entry when fresh, otherwise a probe recorded in that cache.
pub(crate) fn probed_claude_version(
    executable: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let key = shared_version_key(executable, args, env);
    if let Some(version) = fresh_shared_version(&key) {
        return version;
    }
    let version = probe_version_blocking(executable, args, env);
    let mut versions = shared_versions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    versions.insert(key, (std::time::Instant::now(), version.clone()));
    version
}

/// Reuses the agent service's probe and timeout. Callers run on blocking
/// threads (`spawn_blocking`), never on an async worker.
fn probe_version_blocking(
    executable: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let locator = ClaudeCliLocator::with_executable(executable.to_path_buf());
    let probe = locator.probe_version_with(args, env);
    let result = match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(probe),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?
            .block_on(probe),
    };
    result.ok().and_then(|probe| probe.version)
}

pub(super) async fn claude_cli_version(
    inner: &AgentServiceInner,
    launch: &ClaudeLaunch,
) -> Option<String> {
    probe_claude(inner, launch, false).await
}

/// Wrappers may support streaming sessions without accepting --version.
pub(super) async fn session_cli(
    inner: &AgentServiceInner,
    launch: &ClaudeLaunch,
) -> Result<(PathBuf, Option<String>), String> {
    let executable = ClaudeCliLocator::with_executable(launch.executable.clone())
        .locate_with_env(&launch.env)
        .map_err(|error| error.to_string())?;
    let version = probe_claude(inner, launch, true).await;
    Ok((executable, version))
}

// Serialize the probe with invalidation so a late result cannot refill a cleared cache.
pub(super) async fn probe_claude(
    inner: &AgentServiceInner,
    launch: &ClaudeLaunch,
    force: bool,
) -> Option<String> {
    let mut versions = inner.claude_versions.lock().await;
    if !force
        && let Some((at, version)) = versions.get(launch)
        && at.elapsed() < std::time::Duration::from_secs(30 * 60)
    {
        return version.clone();
    }
    let version = ClaudeCliLocator::with_executable(launch.executable.clone())
        .probe_version_with(&launch.args, &launch.env)
        .await
        .ok()
        .and_then(|probe| probe.version);
    versions.insert(launch.clone(), (std::time::Instant::now(), version.clone()));
    record_shared_version(launch, &version);
    version
}

/// Protocol controls in the stored record's form.
pub(super) fn stored_controls(
    controls: &[AgentOptionControl],
) -> Option<Vec<paseo_core::agent_storage::AgentOptionControl>> {
    serde_json::to_value(controls)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// Keeps the controls of the session that an agent runs on now.
pub(super) fn store_session_controls(record: &mut StoredAgentRecord, session: &ProviderSession) {
    let controls = session.option_controls();
    if !controls.is_empty() {
        record.controls = stored_controls(&controls);
    }
}

/// A record's controls: the stored ones, or those of its provider and model.
pub(super) fn record_controls(
    record: &StoredAgentRecord,
    claude: bool,
) -> Option<Vec<AgentOptionControl>> {
    if let Some(controls) = record.controls.as_ref() {
        return serde_json::to_value(controls)
            .ok()
            .and_then(|value| serde_json::from_value(value).ok());
    }
    if !claude {
        // Agents from before the controls were stored.
        return match record.provider.as_str() {
            "codex" => Some(codex_option_controls()),
            "opencode" => Some(opencode_option_controls()),
            _ => None,
        };
    }
    let model = record
        .config
        .as_option()
        .and_then(|config| config.model.as_option())
        .map(String::as_str);
    // Unknown Claude Code versions count as new (upstream `supportsIndependentClaudeUltracode`).
    Some(claude_option_controls(model, true))
}

/// Upstream `featuresFromControls` (COMPAT(featureValues)): controls with their values, for apps
/// that predate controls.
pub(super) fn features_from_controls(
    controls: &[AgentOptionControl],
    options: Option<&ProviderOptions>,
) -> Vec<AgentFeature> {
    let empty = ProviderOptions::new();
    let options = options.unwrap_or(&empty);
    controls
        .iter()
        .map(|control| match control {
            AgentOptionControl::Toggle {
                key,
                label,
                description,
                tooltip,
                icon,
                default_value,
            } => AgentFeature::Toggle {
                id: key.clone(),
                label: label.clone(),
                description: description.clone(),
                tooltip: tooltip.clone(),
                icon: icon.clone(),
                value: option_bool(options, key).unwrap_or(default_value.unwrap_or(false)),
            },
            AgentOptionControl::Select {
                key,
                label,
                description,
                tooltip,
                icon,
                desktop_trigger,
                default_value,
                choices,
            } => {
                let selected = options
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|value| choices.iter().any(|choice| choice.value == *value))
                    .map(ToOwned::to_owned)
                    .or_else(|| default_value.clone());
                AgentFeature::Select {
                    id: key.clone(),
                    label: label.clone(),
                    description: description.clone(),
                    tooltip: tooltip.clone(),
                    icon: icon.clone(),
                    desktop_trigger: *desktop_trigger,
                    value: RequiredNullable::from(selected),
                    options: choices
                        .iter()
                        .map(|choice| paseo_protocol::AgentSelectOption {
                            id: choice.value.clone(),
                            label: choice.label.clone(),
                            description: choice.description.clone(),
                            is_default: (default_value.as_deref() == Some(choice.value.as_str()))
                                .then_some(true),
                            metadata: None,
                        })
                        .collect(),
                }
            }
        })
        .collect()
}

/// Normalize legacy thinking and disable unsupported fast mode before merging defaults.
pub(super) fn normalize_create_options(
    model: Option<&str>,
    thinking_option_id: Option<&str>,
    options: Option<ProviderOptions>,
    _independent_ultracode: bool,
) -> Option<ProviderOptions> {
    let (_, mut options) = normalize_legacy_ultracode(thinking_option_id, options);
    if options
        .as_ref()
        .is_some_and(|options| option_bool(options, "fast_mode") == Some(true))
        && !claude_model_supports_fast_mode(model)
    {
        options
            .get_or_insert_default()
            .insert("fast_mode".to_owned(), Value::Bool(false));
    }
    options
}

/// One change a live Claude session applies, in order.
pub(super) enum LiveConfigAction {
    SetMode(ClaudePermissionMode),
    /// A non-Claude provider's own mode id (Codex `auto-review`, ACP mode URLs, ...).
    SetProviderMode(String),
    SetModel(Option<String>),
    /// A non-Claude provider's thinking option.
    SetThinking(Option<String>),
    /// A non-Claude provider's option patch.
    ApplyOptions(ProviderOptions),
    ApplyFlags(ClaudeFlagSettings),
    /// Upstream `applyEffortToRunningQuery`: a rejected live effort change relaunches instead.
    ApplyFlagsOrRestart(ClaudeFlagSettings),
    RequireRestart,
}

/// Runs `actions` on the session actor's live session; `true` when the change needs the
/// process relaunched. The caller marks that only after it stored the new config, so a
/// relaunch never reads a record older than the change it is for.
pub(super) async fn apply_live_config(
    agent_id: &str,
    session: &mut ProviderSession,
    actions: Vec<LiveConfigAction>,
) -> Result<bool, String> {
    let mut restart_needed = false;
    for action in actions {
        match action {
            LiveConfigAction::SetMode(mode) => session
                .set_mode(mode.as_str())
                .await
                .map_err(|error| error.to_string())?,
            LiveConfigAction::SetProviderMode(mode) => session
                .set_mode(&mode)
                .await
                .map_err(|error| error.to_string())?,
            LiveConfigAction::SetModel(model) => session
                .set_model(model.as_deref())
                .await
                .map_err(|error| error.to_string())?,
            LiveConfigAction::SetThinking(_) | LiveConfigAction::ApplyOptions(_) => {
                return Err("Claude takes thinking and options through flag settings".to_owned());
            }
            LiveConfigAction::ApplyFlags(settings) => session
                .apply_flag_settings(&settings)
                .await
                .map_err(|error| error.to_string())?,
            LiveConfigAction::ApplyFlagsOrRestart(settings) => {
                if let Err(error) = session.apply_flag_settings(&settings).await {
                    eprintln!(
                        "agent config: Claude did not take a live effort change: agent_id={agent_id} error={error}"
                    );
                    restart_needed = true;
                }
            }
            LiveConfigAction::RequireRestart => restart_needed = true,
        }
    }
    Ok(restart_needed)
}

/// One config step on the session actor: the live change, then the stored change, then the
/// relaunch mark. The mark follows the store because a relaunch reads the record; the actor
/// takes no prompt in between, so none is dispatched on a process the step marked stale, and an
/// aborted request cannot leave a live change unstored.
pub(super) async fn configure_live_session(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    actions: Vec<LiveConfigAction>,
    change: RecordChange,
) -> Result<(), String> {
    if !session.is_claude() {
        for action in actions {
            match action {
                LiveConfigAction::SetMode(mode) => session
                    .set_mode(mode.as_str())
                    .await
                    .map_err(|e| e.to_string())?,
                LiveConfigAction::SetProviderMode(mode) => {
                    session.set_mode(&mode).await.map_err(|e| e.to_string())?;
                }
                LiveConfigAction::SetModel(model) => session
                    .set_model(model.as_deref())
                    .await
                    .map_err(|e| e.to_string())?,
                LiveConfigAction::SetThinking(thinking) => session
                    .set_thinking(thinking.as_deref())
                    .await
                    .map_err(|e| e.to_string())?,
                LiveConfigAction::ApplyOptions(patch) => {
                    let map: BTreeMap<String, Value> = patch.clone().into_iter().collect();
                    session
                        .apply_options(&map)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
                        live.effective_options =
                            apply_options_patch(&live.effective_options, &patch);
                    }
                }
                LiveConfigAction::ApplyFlags(_)
                | LiveConfigAction::ApplyFlagsOrRestart(_)
                | LiveConfigAction::RequireRestart => {}
            }
        }
        persist_record_change(inner, agent_id, change).await?;
        return Ok(());
    }
    let restart_needed = apply_live_config(agent_id, session, actions).await?;
    if let Some(patch) = &change.accepted_options
        && let Some(live) = inner.state.lock().await.live.get_mut(agent_id)
    {
        live.effective_options = apply_options_patch(&live.effective_options, patch);
    }
    persist_record_change(inner.clone(), agent_id, change).await?;
    if restart_needed {
        mark_restart_needed(&inner, agent_id).await;
    }
    Ok(())
}

async fn mark_restart_needed(inner: &Arc<AgentServiceInner>, agent_id: &str) {
    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
        live.restart_needed = true;
    }
}

/// Builds the launch command of a stored Claude agent: its cwd, launch env, mode (the last
/// live mode wins over the configured one, persistence-hooks.ts:73), model, thinking and
/// options. Returns the command and the model settings it was built with.
pub(super) async fn claude_launch_for_record(
    inner: Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
    session: ClaudeSessionSelection,
) -> Result<
    (ClaudeCommandSpec, ClaudeModelSettings, Option<String>),
    (AgentResumeFailureReason, String),
> {
    use AgentResumeFailureReason as Reason;
    let config = record.config.as_option();
    let mode_id = record
        .last_mode_id
        .as_option()
        .or_else(|| config.and_then(|config| config.mode_id.as_option()))
        .cloned();
    let permission_mode = mode_id
        .as_deref()
        .map(parse_claude_permission_mode)
        .transpose()
        .map_err(|error| (Reason::InvalidConfiguration, error))?;
    let provider = claude_provider_for(&inner, &record.provider)
        .await
        .map_err(|error| (Reason::InvalidConfiguration, error))?;
    let launch = resolve_claude_launch(&inner, &provider, record.launch_env.as_ref())
        .map_err(|error| (Reason::InvalidConfiguration, error))?;
    let (executable, version) = session_cli(&inner, &launch).await.map_err(|error| {
        (
            Reason::ClaudeCliUnavailable,
            format!("Claude Code CLI is not available: {error}"),
        )
    })?;
    let settings = record_model_settings(
        &provider,
        record,
        supports_independent_claude_ultracode(version.as_deref()),
    );
    let session = match session {
        ClaudeSessionSelection::Resume(id)
            if record.persistence.as_option().is_some_and(|handle| {
                handle.session_id == id
                    && handle
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get(super::rewind::FRESH_SESSION))
                        == Some(&Value::Bool(true))
            }) =>
        {
            ClaudeSessionSelection::FreshWithId(id)
        }
        other => other,
    };
    let mut options = ClaudeSessionOptions {
        cwd: PathBuf::from(&record.cwd),
        permission_mode,
        include_partial_messages: CLAUDE_INCLUDE_PARTIAL_MESSAGES,
        session,
        env: launch.env,
        ..launch_defaults(
            &provider,
            effective_options(&provider, Some(&stored_provider_options(record))),
            config,
            inner.append_system_prompt().await,
            record.internal == Some(true),
        )
        .map_err(|error| (Reason::InvalidConfiguration, error))?
    };
    settings
        .apply_to_launch(&mut options)
        .map_err(|error| (Reason::InvalidConfiguration, error.to_string()))?;
    let spec = ClaudeCliLauncher::new(executable)
        .build_spec_blocking(&options)
        .await
        .map_err(|error| {
            (
                Reason::ClaudeLaunchFailed,
                format!("Failed to build Claude launch command: {error}"),
            )
        })?;
    Ok((spec, settings, version))
}

pub(super) fn provider_image_store(home: &Path) -> paseo_agent::ProviderImageStore {
    use paseo_core::{NativePidLockSystem, PidLockSystem};
    paseo_agent::ProviderImageStore::new(home, NativePidLockSystem.current_uid() as u32, |reader| {
        let mut hash = Sha256::new();
        io::copy(reader, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()))
    })
}

/// Upstream sends the launch's fast mode / Ultracode flag settings again right after a query
/// starts (`applyFlagSettings` after `query()`).
pub(super) async fn apply_post_launch_settings(
    home: &Path,
    session: &mut ProviderSession,
    settings: &ClaudeModelSettings,
) -> Result<(), String> {
    session.set_image_store(provider_image_store(home));
    match settings.post_launch_flag_settings() {
        Some(flags) => session
            .apply_flag_settings(&flags)
            .await
            .map_err(|error| format!("Failed to apply Claude settings: {error}")),
        None => Ok(()),
    }
}

/// Whether a config change marked the agent's Claude process for a relaunch (upstream
/// `queryRestartNeeded`).
pub(super) async fn restart_needed(inner: &AgentServiceInner, agent_id: &str) -> bool {
    inner
        .state
        .lock()
        .await
        .live
        .get(agent_id)
        .is_some_and(|live| live.restart_needed)
}

/// Whether the plugins changed what the provider starts with, and nothing else would stop with
/// it (upstream `needsPluginSessionReload`). Work in the background delays the restart.
async fn plugins_need_restart(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &ProviderSession,
) -> bool {
    if !super::paseo_mcp::launch_is_stale(inner, agent_id).await {
        return false;
    }
    let (children, working) = {
        let state = inner.state.lock().await;
        let live = state.live.get(agent_id);
        let working = live
            .and_then(|live| live.background.summary())
            .is_some_and(|work| work.count > 0);
        (state.children.clone(), working)
    };
    !working
        && !children.lock().await.has_running(agent_id)
        && session.confirm_can_stop_runtime().await
}

/// Relaunches the session actor's Claude process when a config change needs it (upstream
/// `queryRestartNeeded`), resuming its conversation, before the next prompt starts a turn.
pub(super) async fn relaunch_if_needed(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Result<(), String> {
    if matches!(session.process_state(), ClaudeProcessState::InTurn { .. })
        || !(restart_needed(&inner, agent_id).await
            || plugins_need_restart(&inner, agent_id, session).await)
    {
        return Ok(());
    }
    relaunch(inner, agent_id, session, false).await
}

/// Replaces the session's provider process with one launched from the stored record, resuming
/// its conversation (upstream `retireQuery` + `launchQuery`). The retiring process's events
/// already received (a turn that just ended: its last rows, its completion) are handled
/// before it is dropped, so the relaunch loses none of them.
pub(super) async fn relaunch(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    missing: bool,
) -> Result<(), String> {
    let record = load_agent_record(&inner, agent_id).await?;
    if !session.is_claude() {
        let resume_id = if missing {
            None
        } else {
            session
                .session_id()
                .or_else(|| stored_provider_handle(&record).map(|h| h.session_id.clone()))
        };
        let _ = retire_provider(inner.clone(), agent_id, session).await;
        let relaunched = resume_non_claude(&inner, &record, resume_id, "refresh").await?;
        *session = relaunched;
        if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
            live.runtime_opened_at = crate::router::unix_time_ms();
            live.slash_commands = session.list_commands();
            live.capabilities = Some(session.capabilities());
            live.restart_needed = false;
            live.queued_successor_turns.clear();
            live.pending_turn_ids.clear();
        }
        return Ok(());
    }
    let selection = match session
        .session_id()
        .or_else(|| stored_resume_session_id(&record))
    {
        Some(session_id) if !missing => ClaudeSessionSelection::Resume(session_id),
        _ => ClaudeSessionSelection::New,
    };
    let (spec, settings, version) = claude_launch_for_record(inner.clone(), &record, selection)
        .await
        .map_err(|(_, error)| error)?;
    // A missing result can also be buffered when refresh starts retiring the child.
    let (spec, settings, version) = if retire_provider(inner.clone(), agent_id, session).await {
        claude_launch_for_record(inner.clone(), &record, ClaudeSessionSelection::New)
            .await
            .map_err(|(_, error)| error)?
    } else {
        (spec, settings, version)
    };
    let mut relaunched = ProviderSession::wrap_claude(
        record.provider.clone(),
        super::paseo_mcp::start(&inner, spec, &record, "refresh", version.as_deref())
            .await
            .map_err(|error| format!("Failed to restart Claude session: {error}"))?,
    );
    apply_post_launch_settings(&inner.paseo_home, &mut relaunched, &settings).await?;
    if let (Some(new_ctrl), Some(old_ctrl)) = (relaunched.control(), session.control()) {
        new_ctrl.inherit_plan_resume_mode(old_ctrl);
    }
    *session = relaunched;
    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
        live.runtime_opened_at = crate::router::unix_time_ms();
        live.slash_commands = session.list_commands();
        live.capabilities = Some(session.capabilities());
        live.restart_needed = false;
        // Queued successors dispatched to the retired process died with it: no terminal event
        // will ever name them, so they must not keep the agent running.
        live.queued_successor_turns.clear();
        live.pending_turn_ids.clear();
    }
    eprintln!("relaunched Claude session: agent_id={agent_id}");
    Ok(())
}

/// Drain the retiring process before starting its replacement, even when that launch
/// will fail. No terminal event here may dispatch a queued successor on this process.
pub(super) async fn retire_provider(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> bool {
    let provider_id = session.provider_id().to_owned();
    let mut unsettled = matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
    // The turn that would have recorded them does not end any more.
    super::rewind::record_message_ids(&inner, agent_id, session).await;
    let _ = session.close().await;
    while let Some(event) = session.try_next_event() {
        if is_terminal_turn_event(&event) {
            unsettled = false;
        }
        let missing =
            super::invalidate_missing_resumed_conversation(inner.clone(), agent_id, &event).await;
        handle_session_event(inner.clone(), agent_id, event, false).await;
        if missing {
            return true;
        }
    }
    if unsettled {
        // Upstream forceSettleTimedOutRun: the interrupted turn outlasted the deadline.
        handle_session_event(
            inner,
            agent_id,
            AgentStreamEvent::TurnCanceled {
                provider: provider_id,
                turn_id: None,
                reason: "interrupted".to_owned(),
            },
            false,
        )
        .await;
    }
    false
}

/// Which request a config change answers.
#[derive(Clone, Copy)]
pub(super) enum ConfigRequestKind {
    Mode,
    Model,
    Thinking,
    Feature,
    Apply,
}

impl ConfigRequestKind {
    fn failure_text(self) -> &'static str {
        match self {
            Self::Mode => "Failed to set agent mode",
            Self::Model => "Failed to set agent model",
            Self::Thinking => "Failed to set agent thinking option",
            Self::Feature => "Failed to set agent feature",
            Self::Apply => "Failed to apply agent config",
        }
    }

    fn response(self, payload: AgentActionAck) -> SessionOutboundMessage {
        let payload = Box::new(payload);
        match self {
            Self::Mode => SessionOutboundMessage::SetAgentModeResponse { payload },
            Self::Model => SessionOutboundMessage::SetAgentModelResponse { payload },
            Self::Thinking => SessionOutboundMessage::SetAgentThinkingResponse { payload },
            Self::Feature => SessionOutboundMessage::SetAgentFeatureResponse { payload },
            Self::Apply => SessionOutboundMessage::AgentConfigApplyResponse { payload },
        }
    }
}

/// The changes of one request, applied model, mode, thinking, then options (upstream
/// `applyBundle`). `Some(None)` clears the model or thinking option.
#[derive(Default)]
pub(super) struct ConfigBundle {
    pub(super) model: Option<Option<String>>,
    pub(super) mode: Option<String>,
    pub(super) thinking: Option<Option<String>>,
    pub(super) options: ProviderOptions,
}

impl ConfigBundle {
    pub(super) fn from_apply(config: AgentConfigApply) -> Self {
        // COMPAT(featureValues): `featureValues` is an options patch; `options` wins.
        let mut options = config.feature_values.unwrap_or_default();
        options.extend(config.options.unwrap_or_default());
        Self {
            model: match config.model_id {
                OptionalNullable::Missing => None,
                OptionalNullable::Null => Some(None),
                OptionalNullable::Value(model) => Some(Some(model)),
            },
            mode: config.mode_id,
            thinking: match config.thinking_option_id {
                OptionalNullable::Missing => None,
                OptionalNullable::Null => Some(None),
                OptionalNullable::Value(thinking) => Some(Some(thinking)),
            },
            options,
        }
    }
}

pub(super) struct ConfigRequest {
    pub(super) kind: ConfigRequestKind,
    pub(super) request_id: String,
    pub(super) agent_id: String,
    pub(super) expected_provider: Option<String>,
    pub(super) bundle: ConfigBundle,
}

impl AgentService {
    /// Upstream `AgentConfigSession.applyConfigChange`: the accepted response, or an
    /// `activity_log` error followed by the rejected response.
    pub(super) async fn handle_config(&self, ctx: &SessionContext, request: ConfigRequest) {
        let ConfigRequest {
            kind,
            request_id,
            agent_id,
            expected_provider,
            bundle,
        } = request;
        // The bundle is daemon work, as upstream's un-aborted `applyBundle` promise is: a
        // requester that disconnects stops waiting for the answer, never the bundle between
        // its steps.
        let inner = self.inner.clone();
        let target = agent_id.clone();
        let result = caller::spawn(async move {
            apply_agent_config(inner, &target, expected_provider, bundle).await
        })
        .await
        .unwrap_or_else(|error| Err(format!("agent config task failed: {error}")));
        let ack = match result {
            Ok(notice) => AgentActionAck {
                request_id,
                agent_id,
                accepted: true,
                error: RequiredNullable::null(),
                notice: match notice {
                    Some(notice) => OptionalNullable::Value(notice),
                    None => OptionalNullable::Null,
                },
            },
            Err(error) => {
                ctx.send_activity_log_error(format!("{}: {error}", kind.failure_text()))
                    .await;
                AgentActionAck {
                    request_id,
                    agent_id,
                    accepted: false,
                    error: RequiredNullable::value(error),
                    notice: OptionalNullable::Missing,
                }
            }
        };
        ctx.send_session(kind.response(ack)).await;
    }
}

/// The agent's config as the request's steps change it.
struct WorkingConfig {
    provider: paseo_core::config::ProviderOverride,
    model: Option<String>,
    thinking: Option<String>,
    options: ProviderOptions,
    independent_ultracode: bool,
}

impl WorkingConfig {
    fn effective(&self) -> ProviderOptions {
        effective_options(&self.provider, Some(&self.options))
    }

    fn settings(&self) -> ClaudeModelSettings {
        claude_settings(
            self.model.as_deref(),
            self.thinking.as_deref(),
            &self.effective(),
            self.independent_ultracode,
        )
    }
}

/// What one step changes in the stored record.
#[derive(Clone, Default)]
pub(super) struct RecordChange {
    accepted_options: Option<ProviderOptions>,
    model: Option<Option<String>>,
    mode: Option<String>,
    thinking: Option<Option<String>>,
    options: Option<ProviderOptions>,
    controls: Option<Vec<AgentOptionControl>>,
}

impl RecordChange {
    fn accept_flag(&mut self, key: &str, value: bool) {
        self.accepted_options
            .get_or_insert_default()
            .insert(key.to_owned(), Value::Bool(value));
    }

    fn store_flag(&mut self, working: &mut WorkingConfig, key: &str, value: bool) {
        working.options.insert(key.to_owned(), Value::Bool(value));
        self.accept_flag(key, value);
        self.options = Some(working.options.clone());
    }
}

struct ConfigTarget {
    inner: Arc<AgentServiceInner>,
    agent_id: String,
    commands: Option<mpsc::Sender<SessionCommand>>,
}

impl ConfigTarget {
    /// Runs one step: its live actions, then its stored change and the agent upsert. With a
    /// live session the actor runs the whole step (see [`configure_live_session`]).
    async fn apply(
        &mut self,
        actions: Vec<LiveConfigAction>,
        change: RecordChange,
    ) -> Result<(), String> {
        if !actions.is_empty()
            && let Some(commands) = &self.commands
        {
            let (respond, response) = oneshot::channel();
            let command = SessionCommand::Configure {
                actions,
                change,
                respond,
            };
            commands
                .send(command)
                .await
                .map_err(|_| "Agent session stopped before applying config")?;
            return response
                .await
                .map_err(|_| "Agent session stopped while applying config")?;
        }
        persist_record_change(self.inner.clone(), &self.agent_id, change).await
    }
}

/// Returns true when persistence already published the updated snapshot.
pub(super) async fn sync_observed_mode(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    mode: Option<String>,
) -> Result<bool, String> {
    let Some(mode) = mode.filter(|id| parse_claude_permission_mode(id).is_ok()) else {
        return Ok(false);
    };
    let record = load_agent_record(&inner, agent_id).await?;
    let configured = record
        .config
        .as_option()
        .and_then(|config| config.mode_id.as_option());
    if configured == Some(&mode) && record.last_mode_id.as_option() == Some(&mode) {
        return Ok(false);
    }
    persist_record_change(
        inner,
        agent_id,
        RecordChange {
            mode: Some(mode),
            ..RecordChange::default()
        },
    )
    .await?;
    Ok(true)
}

/// Keeps what a provider reports about its session's settings on the record (upstream
/// `model_changed`, `thinking_option_changed` and `options_changed`).
pub(super) async fn sync_session_config(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    reported: paseo_protocol::ProviderSessionConfig,
) -> Result<(), String> {
    let record = load_agent_record(&inner, agent_id).await?;
    let config = record.config.as_option();
    let mut change = RecordChange::default();
    let mut changed = false;
    if let Some(model) = reported.model
        && config.and_then(|c| c.model.as_option()) != Some(&model)
    {
        change.model = Some(Some(model));
        changed = true;
    }
    if let Some(mode) = reported.mode_id
        && record.last_mode_id.as_option() != Some(&mode)
    {
        change.mode = Some(mode);
        changed = true;
    }
    if config.and_then(|c| c.thinking_option_id.as_option()) != reported.thinking_option_id.as_ref()
    {
        change.thinking = Some(reported.thinking_option_id);
        changed = true;
    }
    if !reported.options.is_empty() {
        let options = apply_options_patch(&stored_provider_options(&record), &reported.options);
        change.options = Some(options);
        if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
            live.effective_options =
                apply_options_patch(&live.effective_options, &reported.options);
        }
        changed = true;
    }
    if record_controls(&record, false).unwrap_or_default() != reported.controls {
        change.controls = Some(reported.controls);
        changed = true;
    }
    if changed {
        persist_record_change(inner, agent_id, change).await?;
    }
    Ok(())
}

async fn persist_record_change(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    change: RecordChange,
) -> Result<(), String> {
    let storage = inner.storage.clone();
    let update_id = agent_id.to_owned();
    let mode_changed = change.mode.is_some();
    let asleep = matches!(live_session(&inner, agent_id).await, LiveSession::Absent);
    let now = iso8601_utc_now();
    let (updated, model_changed) = tokio::task::spawn_blocking(move || {
        let mut model_changed = false;
        let updated = storage.update_with(&update_id, |record| {
            let config = match &mut record.config {
                StoredOptionalNullable::Value(config) => config,
                slot => {
                    *slot = StoredOptionalNullable::Value(SerializableAgentConfig::default());
                    match slot {
                        StoredOptionalNullable::Value(config) => config,
                        _ => unreachable!("the config was just set"),
                    }
                }
            };
            // No session reports what it runs with, so the change counts as that.
            if asleep && let Some(runtime) = &mut record.runtime_info {
                let nullable = |value: &Option<String>| match value {
                    Some(value) => StoredOptionalNullable::Value(value.clone()),
                    None => StoredOptionalNullable::Null,
                };
                if let Some(model) = &change.model {
                    runtime.model = nullable(model);
                }
                if change.mode.is_some() {
                    runtime.mode_id = nullable(&change.mode);
                }
                if let Some(thinking) = &change.thinking {
                    runtime.thinking_option_id = nullable(thinking);
                }
            }
            if let Some(model) = change.model {
                model_changed = config.model.as_option() != model.as_ref();
                if asleep && model_changed {
                    record.controls = None;
                }
                config.model = match model {
                    Some(model) => StoredOptionalNullable::Value(model),
                    None => StoredOptionalNullable::Missing,
                };
            }
            if let Some(mode) = change.mode {
                config.mode_id = StoredOptionalNullable::Value(mode.clone());
                record.last_mode_id = StoredOptionalNullable::Value(mode);
            }
            if let Some(thinking) = change.thinking {
                config.thinking_option_id = match thinking {
                    Some(thinking) => StoredOptionalNullable::Value(thinking),
                    None => StoredOptionalNullable::Missing,
                };
            }
            if let Some(options) = change.options {
                config.provider_options = if options.is_empty() {
                    StoredOptionalNullable::Missing
                } else {
                    StoredOptionalNullable::Value(options.into_iter().collect())
                };
            }
            if let Some(controls) = change.controls {
                record.controls = stored_controls(&controls);
            }
            record.updated_at = now.clone();
        });
        (updated, model_changed)
    })
    .await
    .map_err(|error| format!("agent storage task failed: {error}"))?;
    if let Some(record) = updated.map_err(io_error_message)? {
        if mode_changed || model_changed {
            let mut state = inner.state.lock().await;
            if mode_changed && let Some(live) = state.live.get_mut(agent_id) {
                live.mode = None;
            }
            if model_changed && let Some(usage) = state.last_usage.get_mut(agent_id) {
                usage.context_window_max_tokens = None;
            }
        }
        broadcast_agent_upsert(inner, record, None).await;
    }
    Ok(())
}

/// Upstream `applyAgentConfig`. Steps that already applied stay applied when a later one fails.
/// An agent without a session only stores the change, for when it starts.
async fn apply_agent_config(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    expected_provider: Option<String>,
    bundle: ConfigBundle,
) -> Result<Option<AgentProviderNotice>, String> {
    let records = load_agent_records(inner.clone()).await?;
    let resolution = resolve_agent_identifier(&records, agent_id);
    let Some(resolved_id) = resolution.resolved else {
        return Err(resolution.error);
    };
    if records
        .iter()
        .any(|record| record.id == resolved_id && record.archived_at.as_option().is_some())
    {
        return Err(format!("Agent is archived: {resolved_id}"));
    }
    let lifecycle = agent_lifecycle_lock(inner.clone(), &resolved_id).await;
    let guard = lifecycle.lock().await;
    let result = apply_agent_config_locked(
        inner.clone(),
        &resolved_id,
        expected_provider.as_deref(),
        bundle,
    )
    .await;
    drop(guard);
    release_agent_lifecycle_lock(inner, &resolved_id, &lifecycle).await;
    result
}

async fn apply_agent_config_locked(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    expected_provider: Option<&str>,
    mut bundle: ConfigBundle,
) -> Result<Option<AgentProviderNotice>, String> {
    let storage = inner.storage.clone();
    let lookup_id = agent_id.to_owned();
    let record = tokio::task::spawn_blocking(move || storage.get(&lookup_id))
        .await
        .map_err(|error| format!("agent storage task failed: {error}"))?
        .map_err(io_error_message)?
        .ok_or_else(|| format!("Agent not found: {agent_id}"))?;
    // An archive may have held the lifecycle lock first.
    if record.archived_at.as_option().is_some() {
        return Err(format!("Agent is archived: {agent_id}"));
    }
    if let Some(expected) = expected_provider
        && record.provider != expected
    {
        return Err(format!(
            "Cannot update settings for provider '{expected}' because agent {agent_id} is now using '{}'",
            record.provider
        ));
    }
    let Some(commands) = config_session(&inner, agent_id).await else {
        return apply_stored_config(inner, &record, bundle).await;
    };
    let provider = if record.provider == "claude" {
        claude_provider(&inner).await?
    } else {
        let resolved = super::resolve_provider(&inner, &record.provider)
            .await?
            .ok_or_else(|| {
                format!(
                    "Agent {agent_id} references unavailable provider '{}'",
                    record.provider
                )
            })?;
        if resolved.kind == ProviderKind::OpenCode {
            read_legacy_mode(&mut bundle.mode, &mut bundle.options);
        }
        if resolved.kind != ProviderKind::Claude {
            return apply_provider_config(inner, agent_id, &record, commands, bundle).await;
        }
        claude_provider_for(&inner, &resolved.id).await?
    };
    let launch = resolve_claude_launch(&inner, &provider, record.launch_env.as_ref())?;
    let version = claude_cli_version(&inner, &launch).await;
    let independent_ultracode = supports_independent_claude_ultracode(version.as_deref());
    let config = record.config.as_option();
    let mut working = WorkingConfig {
        provider,
        model: config.and_then(|config| config.model.as_option()).cloned(),
        thinking: config
            .and_then(|config| config.thinking_option_id.as_option())
            .cloned(),
        options: stored_provider_options(&record),
        independent_ultracode,
    };
    // Upstream checks `activeForegroundTurnId`, which is set when a turn is dispatched; the
    // record turns `running` at that point, before Claude reports the turn started.
    let in_turn = record.last_status == paseo_core::agent_storage::AgentStatus::Running
        || inner
            .state
            .lock()
            .await
            .live
            .get(agent_id)
            .is_some_and(|live| live.active_turn.is_some());
    let mut target = ConfigTarget {
        inner: inner.clone(),
        agent_id: agent_id.to_owned(),
        commands: Some(commands),
    };

    let mut notice = None;
    if let Some(model) = bundle.model {
        set_model(&mut target, &mut working, model).await?;
    }
    if let Some(mode) = bundle.mode {
        set_mode(&mut target, mode).await?;
    }
    if let Some(thinking) = bundle.thinking {
        let thinking_notice = set_thinking(&mut target, &mut working, thinking, in_turn).await?;
        notice = notice.or(thinking_notice);
    }
    if !bundle.options.is_empty() {
        set_options(&mut target, &mut working, bundle.options).await?;
    }
    Ok(notice)
}

/// The session that takes a config change. The caller holds the lifecycle lock, so none can
/// start meanwhile.
async fn config_session(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
) -> Option<mpsc::Sender<SessionCommand>> {
    loop {
        match live_session(inner, agent_id).await {
            LiveSession::Open(commands) => return Some(commands),
            LiveSession::Absent => return None,
            LiveSession::Closing {
                generation,
                torn_down,
            } => super::wait_for_session_teardown(inner, agent_id, generation, torn_down).await,
        }
    }
}

fn normalize_choice(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && value != "default")
}

/// Upstream `applyAsleepAgentConfigUnlocked`: the patch as it is, which the provider takes when
/// the agent next starts.
async fn apply_stored_config(
    inner: Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
    bundle: ConfigBundle,
) -> Result<Option<AgentProviderNotice>, String> {
    let mode = bundle.mode.map(|mode| mode.trim().to_owned());
    if mode.as_ref().is_some_and(String::is_empty) {
        return Err("Mode ID cannot be empty".to_owned());
    }
    let change = RecordChange {
        model: bundle.model.map(normalize_choice),
        mode,
        thinking: bundle.thinking.map(normalize_choice),
        options: (!bundle.options.is_empty())
            .then(|| apply_options_patch(&stored_provider_options(record), &bundle.options)),
        ..RecordChange::default()
    };
    persist_record_change(inner, &record.id, change).await?;
    Ok(None)
}

/// Upstream `applyBundle` for a non-Claude provider: each step goes to the provider session
/// as is, and is stored once the session took it.
async fn apply_provider_config(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    record: &StoredAgentRecord,
    commands: mpsc::Sender<SessionCommand>,
    bundle: ConfigBundle,
) -> Result<Option<AgentProviderNotice>, String> {
    let mut target = ConfigTarget {
        inner: inner.clone(),
        agent_id: agent_id.to_owned(),
        commands: Some(commands),
    };
    let normalize = normalize_choice;
    if let Some(model) = bundle.model {
        let model = normalize(model);
        target
            .apply(
                vec![LiveConfigAction::SetModel(model.clone())],
                RecordChange {
                    model: Some(model),
                    ..RecordChange::default()
                },
            )
            .await?;
    }
    if let Some(mode) = bundle.mode {
        let mode = mode.trim().to_owned();
        if mode.is_empty() {
            return Err("Mode is required".to_owned());
        }
        target
            .apply(
                vec![LiveConfigAction::SetProviderMode(mode.clone())],
                RecordChange {
                    mode: Some(mode),
                    ..RecordChange::default()
                },
            )
            .await?;
    }
    if let Some(thinking) = bundle.thinking {
        let thinking = normalize(thinking);
        target
            .apply(
                vec![LiveConfigAction::SetThinking(thinking.clone())],
                RecordChange {
                    thinking: Some(thinking),
                    ..RecordChange::default()
                },
            )
            .await?;
    }
    if !bundle.options.is_empty() {
        let next = apply_options_patch(&stored_provider_options(record), &bundle.options);
        target
            .apply(
                vec![LiveConfigAction::ApplyOptions(bundle.options)],
                RecordChange {
                    options: Some(next),
                    ..RecordChange::default()
                },
            )
            .await?;
    }
    Ok(None)
}

/// Upstream Claude `setModel` with `reconcileThinkingOptionForModel`.
async fn set_model(
    target: &mut ConfigTarget,
    working: &mut WorkingConfig,
    model: Option<String>,
) -> Result<(), String> {
    let model = model
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty());
    let previous_ultracode = working.settings().ultracode_setting();
    let mut actions = vec![LiveConfigAction::SetModel(model.clone())];
    let mut change = RecordChange {
        model: Some(model.clone()),
        ..RecordChange::default()
    };
    working.model = model;
    if working.thinking.as_deref() == Some(paseo_agent::CLAUDE_DISABLED_THINKING_OPTION_ID) {
        let (supported, fallback) =
            resolve_claude_disabled_thinking_for_model(working.model.as_deref());
        if !supported {
            working.thinking = fallback.map(|level| level.as_str().to_owned());
            change.thinking = Some(working.thinking.clone());
            actions.push(LiveConfigAction::RequireRestart);
        }
    }
    let ultracode = working.settings().ultracode_setting();
    if previous_ultracode != ultracode && working.effective().contains_key("ultracode") {
        let enabled = ultracode.unwrap_or(false);
        change.accept_flag("ultracode", enabled);
        actions.push(LiveConfigAction::ApplyFlags(ClaudeFlagSettings {
            ultracode: Some(enabled),
            ..ClaudeFlagSettings::default()
        }));
    }
    if option_bool(&working.effective(), "fast_mode") == Some(true) {
        let supported = claude_model_supports_fast_mode(working.model.as_deref());
        actions.push(LiveConfigAction::ApplyFlags(ClaudeFlagSettings {
            fast_mode: Some(supported),
            ..ClaudeFlagSettings::default()
        }));
        if !supported {
            // Off rather than removed, so a stored default cannot turn it back on.
            change.store_flag(working, "fast_mode", false);
        }
    }
    change.controls = Some(claude_option_controls(
        working.model.as_deref(),
        working.independent_ultracode,
    ));
    target.apply(actions, change).await
}

/// Upstream Claude `setMode`.
async fn set_mode(target: &mut ConfigTarget, mode: String) -> Result<(), String> {
    let (actions, change) = mode_change(mode)?;
    target.apply(actions, change).await
}

fn mode_change(mode: String) -> Result<(Vec<LiveConfigAction>, RecordChange), String> {
    let permission_mode = validate_claude_mode(&mode)?;
    Ok((
        vec![LiveConfigAction::SetMode(permission_mode)],
        RecordChange {
            mode: Some(mode),
            ..RecordChange::default()
        },
    ))
}

/// Already on the session actor, so apply the same step without sending a command to ourselves.
pub(super) async fn apply_message_mode(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    mode: Option<&str>,
) -> Result<(), String> {
    let Some(mode) = mode.filter(|mode| !mode.is_empty()) else {
        return Ok(());
    };
    if !session.is_claude() {
        let mut mode = Some(mode.to_owned());
        let mut patch = ProviderOptions::new();
        let opencode = matches!(
            session,
            ProviderSession::OpenCode(_) | ProviderSession::OpenCode2(_)
        );
        let mut actions = Vec::new();
        let mut options = None;
        if opencode && read_legacy_mode(&mut mode, &mut patch) {
            let record = load_agent_record(inner, agent_id).await?;
            let own = stored_provider_options(&record);
            options = Some(apply_options_patch(&own, &patch));
            actions.push(LiveConfigAction::ApplyOptions(patch));
        }
        actions.extend(mode.clone().map(LiveConfigAction::SetProviderMode));
        let change = RecordChange {
            mode,
            options,
            ..Default::default()
        };
        return configure_live_session(inner.clone(), agent_id, session, actions, change).await;
    }
    let (actions, change) = mode_change(mode.to_owned())?;
    configure_live_session(inner.clone(), agent_id, session, actions, change).await
}

/// Upstream Claude `setThinkingOption` with the manager's stored thinking option (the runtime
/// one where the two differ).
async fn set_thinking(
    target: &mut ConfigTarget,
    working: &mut WorkingConfig,
    thinking: Option<String>,
    in_turn: bool,
) -> Result<Option<AgentProviderNotice>, String> {
    let thinking = thinking.filter(|thinking| !thinking.trim().is_empty());
    let previous = working.thinking.clone();
    let mut actions = Vec::new();
    let mut change = RecordChange::default();
    match thinking.as_deref() {
        None | Some("default") => working.thinking = None,
        Some(option) => {
            let candidate = claude_settings(
                working.model.as_deref(),
                Some(option),
                &working.effective(),
                working.independent_ultracode,
            );
            candidate
                .validate_thinking_option()
                .map_err(|error| match error {
                    ClaudeError::Unsupported { reason, .. } => reason,
                    ClaudeError::InvalidState { actual, .. } => actual,
                    other => other.to_string(),
                })?;
            working.thinking = Some(option.to_owned());
            if option == CLAUDE_ULTRACODE_THINKING_OPTION_ID
                && option_bool(&working.effective(), "ultracode") != Some(true)
            {
                change.store_flag(working, "ultracode", true);
            }
        }
    }
    if !working.independent_ultracode
        && thinking.as_deref() != Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID)
        && option_bool(&working.effective(), "ultracode") == Some(true)
    {
        change.store_flag(working, "ultracode", false);
        actions.push(LiveConfigAction::RequireRestart);
    }
    match working
        .settings()
        .live_effort_flag_settings(previous.as_deref())
    {
        Some(flags) => actions.push(LiveConfigAction::ApplyFlagsOrRestart(flags)),
        None => actions.push(LiveConfigAction::RequireRestart),
    }
    // The manager stores what the runtime reports (upstream `getRuntimeInfo`).
    let stored = match working.thinking.as_deref() {
        Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID) if working.independent_ultracode => {
            Some("xhigh".to_owned())
        }
        Some("xhigh")
            if !working.independent_ultracode
                && option_bool(&working.effective(), "ultracode") == Some(true) =>
        {
            Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID.to_owned())
        }
        other => other.map(ToOwned::to_owned),
    };
    working.thinking = stored.clone();
    change.thinking = Some(stored);
    target.apply(actions, change).await?;
    Ok(in_turn.then(|| AgentProviderNotice::Warning {
        message: THINKING_APPLIES_NEXT_TURN.to_owned(),
    }))
}

/// Upstream `setAgentOptions` over Claude `applyOptions`: only `fast_mode` and `ultracode`
/// change, through flag settings when the session runs.
async fn set_options(
    target: &mut ConfigTarget,
    working: &mut WorkingConfig,
    patch: ProviderOptions,
) -> Result<(), String> {
    validate_claude_options(&patch, true)?;
    let next = apply_options_patch(&working.options, &patch);
    let effective = effective_options(&working.provider, Some(&next));
    validate_claude_options(&effective, false)?;
    // An inherited fast mode must not invalidate an unrelated patch on an
    // unsupported model. Still reject an explicit attempt to turn it on.
    let fast_mode = option_bool(&next, "fast_mode").or_else(|| {
        option_bool(&effective, "fast_mode")
            .map(|on| on && claude_model_supports_fast_mode(working.model.as_deref()))
    });
    let running = target.commands.is_some();
    let ultracode = option_bool(&effective, "ultracode");
    let mut settings = working.settings();
    // Fresh defaults may differ from the running process. Force explicit patches
    // through Claude's change detection and validation, including resets.
    if running && patch.contains_key("fast_mode") {
        settings.fast_mode = Some(fast_mode != Some(true));
    }
    if running && patch.contains_key("ultracode") {
        settings.ultracode = Some(ultracode != Some(true));
    }
    let flags = settings
        .live_option_flag_settings(fast_mode, ultracode, running)
        .map_err(|error| match error {
            ClaudeError::Unsupported { reason, .. } => reason,
            other => other.to_string(),
        })?;
    working.options = next;
    let actions = match flags {
        Some(flags) if running => vec![LiveConfigAction::ApplyFlags(flags)],
        _ => Vec::new(),
    };
    target
        .apply(
            actions,
            RecordChange {
                accepted_options: running.then(|| {
                    patch
                        .into_keys()
                        .map(|key| {
                            let value = effective.get(&key).cloned().unwrap_or(Value::Null);
                            (key, value)
                        })
                        .collect()
                }),
                options: Some(working.options.clone()),
                ..RecordChange::default()
            },
        )
        .await
}

impl AgentService {
    pub(crate) async fn configure_for_tool(
        &self,
        id: &str,
        config: AgentConfigApply,
    ) -> Result<(), String> {
        apply_agent_config(
            self.inner.clone(),
            id,
            None,
            ConfigBundle::from_apply(config),
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parity_archived_config_rejected_before_load_and_under_lock() {
        use super::super::tests::{counting_failed_resumer, test_inner};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let home = tempfile::tempdir().unwrap();
        let launches = Arc::new(AtomicUsize::new(0));
        let inner = test_inner(home.path(), counting_failed_resumer(launches.clone()));
        let id = "agent-archived";
        let mut record = StoredAgentRecord::minimal(id, "claude", "/tmp", iso8601_utc_now());
        record.archived_at = StoredOptionalNullable::Value(iso8601_utc_now());
        inner.storage.upsert(record).unwrap();
        let change = || ConfigBundle {
            model: Some(Some("haiku".into())),
            ..Default::default()
        };
        for result in [
            apply_agent_config(inner.clone(), id, None, change()).await,
            apply_agent_config_locked(inner.clone(), id, None, change()).await,
        ] {
            assert_eq!(result.unwrap_err(), format!("Agent is archived: {id}"));
        }
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        assert!(
            inner
                .storage
                .get(id)
                .unwrap()
                .unwrap()
                .config
                .as_option()
                .is_none()
        );
    }

    #[test]
    fn parity_legacy_ultracode_respects_explicit_false_on_old_cli() {
        let provider = serde_json::from_value(serde_json::json!({
            "options":{"ultracode":true}
        }))
        .unwrap();
        let thinking = Some("ultracode");
        let explicit = ProviderOptions::from([("ultracode".into(), Value::Bool(false))]);
        let options = normalize_create_options(None, thinking, Some(explicit.clone()), false);
        let effective = effective_options(&provider, options.as_ref());
        let mut record = StoredAgentRecord::minimal("legacy", "claude", "/tmp", iso8601_utc_now());
        record.config = StoredOptionalNullable::Value(SerializableAgentConfig {
            thinking_option_id: StoredOptionalNullable::Value("ultracode".into()),
            provider_options: StoredOptionalNullable::Value(explicit.into_iter().collect()),
            ..Default::default()
        });
        for settings in [
            model_settings(None, thinking, &effective, false),
            record_model_settings(&provider, &record, false),
        ] {
            assert_eq!(settings.thinking_option_id.as_deref(), Some("xhigh"));
            assert_eq!(settings.ultracode_setting(), Some(false));
        }
    }

    #[tokio::test]
    async fn model_change_only_invalidates_the_cached_window_limit() {
        use super::super::tests::{counting_failed_resumer, test_inner};
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Default::default()));
        let id = "agent-model-change";
        let mut record = StoredAgentRecord::minimal(id, "claude", "/tmp", iso8601_utc_now());
        record.config = StoredOptionalNullable::Value(SerializableAgentConfig {
            model: StoredOptionalNullable::Value("haiku".into()),
            ..Default::default()
        });
        inner.storage.upsert(record).unwrap();
        inner.state.lock().await.last_usage.insert(
            id.into(),
            serde_json::from_str(r#"{"contextWindowUsedTokens":9,"contextWindowMaxTokens":12345}"#)
                .unwrap(),
        );
        for (model, expected) in [("haiku", 12345.), ("sonnet[1m]", 1000000.)] {
            persist_record_change(
                inner.clone(),
                id,
                RecordChange {
                    model: Some(Some(model.into())),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let saved = load_agent_record(&inner, id).await.unwrap();
            let usage = snapshot_from_record_live(inner.clone(), &saved)
                .await
                .last_usage
                .unwrap();
            assert_eq!(usage.context_window_used_tokens, Some(9.));
            assert_eq!(usage.context_window_max_tokens, Some(expected));
        }
    }

    #[test]
    fn claude_launch_options_check_nested_schema_and_reserve_live_patches_for_flags() {
        use serde_json::json;
        let validate = |options: Value, patch| {
            validate_claude_options(&serde_json::from_value(options).unwrap(), patch)
        };
        let options = json!({
            "extraArgs":{"debug":null, "max-turns":"2"},
            "sandbox":{
                "ignoreViolations":{"*":["/tmp/*"]},
                "ripgrep":{"command":"rg", "args":["-L"]},
                "enableWeakerNestedSandbox":false,
                "network":{"httpProxyPort":8080, "allowUnixSockets":["/tmp/socket"]}
            },
            "settings":{
                "permissions":{"allow":["Read"], "ask":[], "deny":["Write"]},
                "sandbox":{
                    "network":{"tlsTerminate":{"caCertPath":"cert"}, "strictAllowlist":true},
                    "filesystem":{"allowWrite":["."], "disabled":false}
                }
            }
        });
        validate(options.clone(), false).unwrap();
        assert!(validate(options, true).is_err());
        validate(json!({"fast_mode":null, "ultracode":false}), true).unwrap();
        for (options, key) in [
            (json!({"sandbox":{"ripgrep":{}}}), "sandbox.ripgrep.command"),
            (
                json!({"sandbox":{"ignoreViolations":{"*":false}}}),
                "sandbox.ignoreViolations.*",
            ),
            (
                json!({"sandbox":{"network":{"httpProxyPort":0}}}),
                "sandbox.network.httpProxyPort",
            ),
            (
                json!({"settings":{"sandbox":{"network":{"socksProxyPort":1.5}}}}),
                "settings.sandbox.network.socksProxyPort",
            ),
            (
                json!({"settings":{"sandbox":{"ripgrep":{"command":"rg"}}}}),
                "settings.sandbox.ripgrep",
            ),
            (
                json!({"settings":{"permissions":{"allow":[null]}}}),
                "settings.permissions.allow",
            ),
            (json!({"extraArgs":{"resume":null}}), "extraArgs.resume"),
            (json!({"fast_mode":null}), "fast_mode"),
        ] {
            let error = validate(options, false).unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn configured_defaults_are_not_owned_and_resetting_an_override_restores_them() {
        let provider = serde_json::from_value(serde_json::json!({
            "params":{"ultracode":true}, "options":{"fast_mode":true}
        }))
        .unwrap();
        let mut working = WorkingConfig {
            provider,
            model: Some("claude-opus-5-5".into()),
            thinking: None,
            options: ProviderOptions::from([("fast_mode".into(), Value::Bool(false))]),
            independent_ultracode: true,
        };
        assert_eq!(working.settings().fast_mode, Some(false));
        assert_eq!(working.settings().ultracode, None);
        working.options = apply_options_patch(
            &working.options,
            &ProviderOptions::from([("fast_mode".into(), Value::Null)]),
        );
        assert_eq!(working.settings().fast_mode, Some(true));
        working.model = Some("claude-haiku-4-5".into());
        assert_eq!(working.settings().fast_mode, Some(false));
        assert!(working.options.is_empty());
    }
}
