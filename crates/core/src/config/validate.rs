use url::Url;

use super::model::{
    AgentMetadataGenerationConfig, AgentProfile, AgentsConfig, DaemonConfig,
    FeatureDictationConfig, FeatureVoiceModeConfig, FeaturesConfig, LogConfig, PersistedConfig,
    PluginSourceConfig, ProviderOverride, ProviderProfileModel, ServicePortAllocation,
    SpeechSttConfig, SpeechTtsConfig, TrueOrStringList, WorktreesConfig,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ConfigIssue {
    pub(crate) path: String,
    pub(crate) message: String,
}

impl ConfigIssue {
    pub(crate) fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

pub(crate) fn validate_persisted_config(config: &PersistedConfig) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    if config.version.is_some_and(|version| version != 1) {
        issues.push(ConfigIssue::new("version", "expected literal 1"));
    }
    if let Some(daemon) = &config.daemon {
        validate_daemon(daemon, "daemon", &mut issues);
    }
    if let Some(providers) = &config.providers
        && let Some(local) = &providers.local
    {
        require_nonempty(
            local.models_dir.as_deref(),
            "providers.local.modelsDir",
            &mut issues,
        );
    }
    if let Some(registries) = &config.plugin_registries {
        for (registry, value) in registries {
            if value.authorization.is_empty() {
                issues.push(ConfigIssue::new(
                    format!("pluginRegistries.{registry}.authorization"),
                    "expected a nonempty string",
                ));
            }
        }
    }
    if let Some(plugins) = &config.plugins {
        for (plugin_id, source) in plugins {
            if !is_lower_dashed_id(plugin_id) {
                issues.push(ConfigIssue::new(
                    format!("plugins.{plugin_id}"),
                    "invalid plugin ID",
                ));
            }
            validate_plugin_source(source, &format!("plugins.{plugin_id}"), &mut issues);
        }
    }
    if let Some(worktrees) = &config.worktrees {
        validate_worktrees(worktrees, &mut issues);
    }
    if let Some(agents) = &config.agents {
        validate_agents(agents, &mut issues);
    }
    if let Some(features) = &config.features {
        validate_features(features, &mut issues);
    }
    if let Some(log) = &config.log {
        validate_log(log, &mut issues);
    }
    issues
}

fn validate_daemon(daemon: &DaemonConfig, path: &str, issues: &mut Vec<ConfigIssue>) {
    validate_true_or_strings(
        daemon.hostnames.as_ref(),
        &format!("{path}.hostnames"),
        issues,
    );
    validate_true_or_strings(
        daemon.allowed_hosts.as_ref(),
        &format!("{path}.allowedHosts"),
        issues,
    );
    validate_true_or_strings(
        daemon.trusted_proxies.as_ref(),
        &format!("{path}.trustedProxies"),
        issues,
    );
    if let Some(git) = &daemon.git {
        if git.max_processes_per_second == Some(0) {
            issues.push(ConfigIssue::new(
                format!("{path}.git.maxProcessesPerSecond"),
                "expected a positive integer",
            ));
        }
        if git.max_process_concurrency == Some(0) {
            issues.push(ConfigIssue::new(
                format!("{path}.git.maxProcessConcurrency"),
                "expected a positive integer",
            ));
        }
    }
    if let Some(profiles) = &daemon.agent_profiles {
        for (index, profile) in profiles.iter().enumerate() {
            validate_agent_profile(profile, &format!("{path}.agentProfiles.{index}"), issues);
        }
    }
    if let Some(service_proxy) = &daemon.service_proxy
        && let Some(url) = &service_proxy.public_base_url
        && Url::parse(url).is_err()
    {
        issues.push(ConfigIssue::new(
            format!("{path}.serviceProxy.publicBaseUrl"),
            "expected a valid URL",
        ));
    }
    if let Some(auth) = &daemon.auth
        && let Some(password) = &auth.password
        && !is_bcrypt_hash(password)
    {
        issues.push(ConfigIssue::new(
            format!("{path}.auth.password"),
            "Expected a bcrypt hash",
        ));
    }
}

fn validate_true_or_strings(
    value: Option<&TrueOrStringList>,
    path: &str,
    issues: &mut Vec<ConfigIssue>,
) {
    if matches!(value, Some(TrueOrStringList::Bool(false))) {
        issues.push(ConfigIssue::new(
            path,
            "expected true or an array of strings",
        ));
    }
}

fn validate_agent_profile(_profile: &AgentProfile, _path: &str, _issues: &mut Vec<ConfigIssue>) {
    // Required profile fields are plain z.string() upstream, so empty strings
    // are valid. Arbitrary featureValues/options content is intentionally open.
}

fn is_bcrypt_hash(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 60 {
        return false;
    }
    if !value.starts_with("$2") || !matches!(bytes.get(2), Some(b'a' | b'b' | b'y')) {
        return false;
    }
    if bytes.get(3) != Some(&b'$') || bytes.get(6) != Some(&b'$') {
        return false;
    }
    if !bytes[4..6].iter().all(u8::is_ascii_digit) {
        return false;
    }
    bytes[7..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'/'))
}

fn validate_plugin_source(source: &PluginSourceConfig, path: &str, issues: &mut Vec<ConfigIssue>) {
    if source.source != "directory" {
        issues.push(ConfigIssue::new(
            format!("{path}.source"),
            "expected the literal \"directory\"",
        ));
    }
    if source.path.is_empty() {
        issues.push(ConfigIssue::new(
            format!("{path}.path"),
            "expected a nonempty string",
        ));
    }
}

fn validate_worktrees(worktrees: &WorktreesConfig, issues: &mut Vec<ConfigIssue>) {
    require_nonempty(worktrees.root.as_deref(), "worktrees.root", issues);
    if let Some(service_ports) = &worktrees.service_ports {
        validate_service_ports(service_ports, issues);
    }
}

fn validate_service_ports(service_ports: &ServicePortAllocation, issues: &mut Vec<ConfigIssue>) {
    if service_ports.range.is_none() && service_ports.port_script.is_none() {
        issues.push(ConfigIssue::new(
            "worktrees.servicePorts",
            "Expected range or portScript",
        ));
    }
    if let Some(range) = &service_ports.range
        && !valid_tcp_port_range(range)
    {
        issues.push(ConfigIssue::new(
            "worktrees.servicePorts.range",
            "Expected an inclusive TCP port range from 1-65535",
        ));
    }
    require_nonempty(
        service_ports.port_script.as_deref(),
        "worktrees.servicePorts.portScript",
        issues,
    );
}

fn valid_tcp_port_range(range: &str) -> bool {
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    if start.is_empty()
        || end.is_empty()
        || start.len() > 5
        || end.len() > 5
        || !start.bytes().all(|byte| byte.is_ascii_digit())
        || !end.bytes().all(|byte| byte.is_ascii_digit())
        || end.contains('-')
    {
        return false;
    }
    let Ok(start) = start.parse::<u32>() else {
        return false;
    };
    let Ok(end) = end.parse::<u32>() else {
        return false;
    };
    start >= 1 && end <= 65_535 && start <= end
}

fn validate_agents(agents: &AgentsConfig, issues: &mut Vec<ConfigIssue>) {
    if let Some(timeout) = agents.catalog_refresh_timeout_ms
        && (timeout == 0 || timeout > 2_147_483_647)
    {
        issues.push(ConfigIssue::new(
            "agents.catalogRefreshTimeoutMs",
            "expected an integer from 1 to 2147483647",
        ));
    }
    if let Some(metadata) = &agents.metadata_generation {
        validate_metadata_generation(metadata, issues);
    }
    if let Some(providers) = &agents.providers {
        for (provider_id, provider) in providers {
            validate_provider_override(provider_id, provider, issues);
        }
    }
}

fn validate_metadata_generation(
    metadata: &AgentMetadataGenerationConfig,
    issues: &mut Vec<ConfigIssue>,
) {
    if let Some(providers) = &metadata.providers {
        for (index, provider) in providers.iter().enumerate() {
            if provider.provider.is_empty() {
                issues.push(ConfigIssue::new(
                    format!("agents.metadataGeneration.providers.{index}.provider"),
                    "expected a nonempty string",
                ));
            }
            require_nonempty(
                provider.model.as_deref(),
                &format!("agents.metadataGeneration.providers.{index}.model"),
                issues,
            );
            require_nonempty(
                provider.thinking_option_id.as_deref(),
                &format!("agents.metadataGeneration.providers.{index}.thinkingOptionId"),
                issues,
            );
        }
    }
}

fn validate_provider_override(
    provider_id: &str,
    provider: &ProviderOverride,
    issues: &mut Vec<ConfigIssue>,
) {
    let base = format!("agents.providers.{provider_id}");
    if !is_lower_dashed_id(provider_id) {
        issues.push(ConfigIssue::new(
            base.clone(),
            format!("Provider ID \"{provider_id}\" must match ^[a-z][a-z0-9-]*$."),
        ));
    }

    if let Some(command) = &provider.command
        && (command.is_empty() || command.iter().any(|part| part.is_empty()))
    {
        issues.push(ConfigIssue::new(
            format!("{base}.command"),
            "expected a nonempty argv array of nonempty strings",
        ));
    }
    if let Some(models) = &provider.models {
        validate_provider_models(models, &format!("{base}.models"), issues);
    }
    if let Some(models) = &provider.additional_models {
        validate_provider_models(models, &format!("{base}.additionalModels"), issues);
    }

    // Upstream `ProviderOverridesSchema`: only the built-in agents and `acp` can be extended.
    // Bundled plugin providers (antigravity, muse, fx, ...) are configurable by ID, not bases.
    const BUILTINS: [&str; 6] = ["claude", "codex", "copilot", "opencode", "pi", "omp"];
    if !BUILTINS.contains(&provider_id)
        && provider.extends.is_some()
        && provider.label.as_deref().is_none_or(str::is_empty)
    {
        issues.push(ConfigIssue::new(
            format!("{base}.label"),
            format!("Custom provider \"{provider_id}\" must declare label."),
        ));
    }
    if let Some(extends) = &provider.extends {
        if !BUILTINS.contains(&extends.as_str()) && extends != "acp" {
            issues.push(ConfigIssue::new(
                format!("{base}.extends"),
                format!("Provider \"{provider_id}\" extends unknown provider \"{extends}\"."),
            ));
        }
        if extends == "acp" && provider.command.is_none() {
            issues.push(ConfigIssue::new(
                format!("{base}.command"),
                format!("Provider \"{provider_id}\" extending \"acp\" must declare command."),
            ));
        }
    }
}

fn validate_provider_models(
    models: &[ProviderProfileModel],
    path: &str,
    issues: &mut Vec<ConfigIssue>,
) {
    for (index, model) in models.iter().enumerate() {
        if model.id.is_empty() {
            issues.push(ConfigIssue::new(
                format!("{path}.{index}.id"),
                "expected a nonempty string",
            ));
        }
        if model.label.is_empty() {
            issues.push(ConfigIssue::new(
                format!("{path}.{index}.label"),
                "expected a nonempty string",
            ));
        }
    }
}

fn validate_features(features: &FeaturesConfig, issues: &mut Vec<ConfigIssue>) {
    if let Some(dictation) = &features.dictation {
        validate_dictation(dictation, issues);
    }
    if let Some(voice_mode) = &features.voice_mode {
        validate_voice_mode(voice_mode, issues);
    }
    if let Some(web_ui) = &features.web_ui {
        require_nonempty(web_ui.dist_dir.as_deref(), "features.webUi.distDir", issues);
    }
}

fn validate_dictation(dictation: &FeatureDictationConfig, issues: &mut Vec<ConfigIssue>) {
    if let Some(stt) = &dictation.stt {
        validate_stt(stt, "features.dictation.stt", issues);
    }
}

fn validate_voice_mode(voice_mode: &FeatureVoiceModeConfig, issues: &mut Vec<ConfigIssue>) {
    if let Some(llm) = &voice_mode.llm {
        require_nonempty(llm.model.as_deref(), "features.voiceMode.llm.model", issues);
    }
    if let Some(stt) = &voice_mode.stt {
        validate_stt(stt, "features.voiceMode.stt", issues);
    }
    if let Some(tts) = &voice_mode.tts {
        validate_tts(tts, "features.voiceMode.tts", issues);
    }
}

fn validate_stt(config: &SpeechSttConfig, path: &str, issues: &mut Vec<ConfigIssue>) {
    match config {
        SpeechSttConfig::Local { model, language } => {
            require_nonempty(model.as_deref(), &format!("{path}.model"), issues);
            require_nonempty(language.as_deref(), &format!("{path}.language"), issues);
        }
        SpeechSttConfig::Openai {
            api_key,
            base_url,
            model,
            language,
            ..
        } => {
            require_nonempty(api_key.as_deref(), &format!("{path}.apiKey"), issues);
            require_nonempty(base_url.as_deref(), &format!("{path}.baseUrl"), issues);
            require_nonempty(model.as_deref(), &format!("{path}.model"), issues);
            require_nonempty(language.as_deref(), &format!("{path}.language"), issues);
        }
    }
}

fn validate_tts(config: &SpeechTtsConfig, path: &str, issues: &mut Vec<ConfigIssue>) {
    match config {
        SpeechTtsConfig::Local { model, .. } => {
            require_nonempty(model.as_deref(), &format!("{path}.model"), issues);
        }
        SpeechTtsConfig::Openai {
            api_key,
            base_url,
            model,
            voice,
        } => {
            require_nonempty(api_key.as_deref(), &format!("{path}.apiKey"), issues);
            require_nonempty(base_url.as_deref(), &format!("{path}.baseUrl"), issues);
            require_nonempty(model.as_deref(), &format!("{path}.model"), issues);
            require_nonempty(voice.as_deref(), &format!("{path}.voice"), issues);
        }
    }
}

fn validate_log(log: &LogConfig, issues: &mut Vec<ConfigIssue>) {
    if let Some(file) = &log.file {
        require_nonempty(file.path.as_deref(), "log.file.path", issues);
        if let Some(rotate) = &file.rotate {
            require_nonempty(
                rotate.max_size.as_deref(),
                "log.file.rotate.maxSize",
                issues,
            );
            if rotate.max_files == Some(0) {
                issues.push(ConfigIssue::new(
                    "log.file.rotate.maxFiles",
                    "expected a positive integer",
                ));
            }
        }
    }
}

fn require_nonempty(value: Option<&str>, path: &str, issues: &mut Vec<ConfigIssue>) {
    if value.is_some_and(str::is_empty) {
        issues.push(ConfigIssue::new(path, "expected a nonempty string"));
    }
}

fn is_lower_dashed_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
