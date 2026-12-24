//! Claude catalogue entries, availability, draft controls and legacy provider requests.
//!
//! Upstream: `session/provider/provider-catalog-session.ts`, `agent/provider-registry.ts` and
//! the Claude provider's `fetchCatalog` (`providers/claude/agent.ts`) with its model manifest
//! (`providers/claude/model-manifest.ts`). paseo-rs only runs Claude, so the snapshot has one
//! entry. Failed discovery leaves out models requiring verified access.

use super::*;
use paseo_agent::{
    ClaudeModelDefinition, claude_option_controls, supports_independent_claude_ultracode,
};
use paseo_core::config::{ProviderOverride, ProviderProfileModel};
use paseo_protocol::{
    AgentModelDefinition, AgentOptionControl, AgentSelectOption,
    ListAvailableProvidersRequestPayload, ListAvailableProvidersResponsePayload,
    ListProviderCatalogRequestPayload, ListProviderFeaturesRequestPayload,
    ListProviderFeaturesResponsePayload, ListProviderModelsResponsePayload,
    ListProviderModesResponsePayload, ProviderAvailability, ProviderControlsListRequestPayload,
    ProviderControlsListResponsePayload, ProviderDraftConfig, ProviderOptions,
    ProviderSnapshotEntry, ProviderStatus,
};

use super::config::{claude_default_mode_id, claude_modes, fold_feature_values};
use super::provider_snapshot::{CatalogRequest, Need, PluginEntry};
use crate::services::provider_installation::{PluginInstallation, ProviderCommand};

const CLAUDE_PROVIDER: &str = "claude";
const CLAUDE_LABEL: &str = "Claude";
const CLAUDE_DESCRIPTION: &str =
    "Anthropic's multi-tool assistant with MCP support, streaming, and deep reasoning";
const CLAUDE_DOCS_URL: &str = "https://paseo.sh/docs/supported-providers/claude-code";

fn unsupported_provider(provider: &str) -> String {
    format!("Provider '{provider}' is not supported by paseo-rs")
}

fn catalog_model(model: AgentModelDefinition) -> ClaudeModelDefinition {
    ClaudeModelDefinition {
        id: model.id,
        label: model.label,
        description: model.description.unwrap_or_default(),
        aliases: model.aliases.unwrap_or_default(),
        is_default: model.is_default.unwrap_or(false),
        is_selectable: model.is_selectable != Some(false),
        legacy: model.legacy.unwrap_or(false),
        context_window_max_tokens: model.context_window_max_tokens,
        thinking_options: model.thinking_options,
        default_thinking_option_id: model.default_thinking_option_id,
    }
}

fn wire_model(model: ClaudeModelDefinition) -> AgentModelDefinition {
    AgentModelDefinition {
        provider: CLAUDE_PROVIDER.to_owned(),
        id: model.id,
        aliases: (!model.aliases.is_empty()).then_some(model.aliases),
        is_selectable: (!model.is_selectable).then_some(false),
        label: model.label,
        description: Some(model.description),
        is_default: model.is_default.then_some(true),
        metadata: None,
        context_window_max_tokens: model.context_window_max_tokens,
        thinking_options: model.thinking_options,
        default_thinking_option_id: model.default_thinking_option_id,
        legacy: model.legacy.then_some(true),
    }
}

fn profile_thinking_options(model: &ProviderProfileModel) -> Option<Vec<AgentSelectOption>> {
    match &model.thinking_options {
        Some(options) => Some(
            options
                .iter()
                .map(|option| AgentSelectOption {
                    id: option.id.clone(),
                    label: option.label.clone(),
                    description: option.description.clone(),
                    is_default: option.is_default,
                    metadata: None,
                })
                .collect(),
        ),
        None => ClaudeModelDefinition::configured_thinking_options(&model.id),
    }
}

fn profile_model(model: &ProviderProfileModel) -> AgentModelDefinition {
    let thinking_options = profile_thinking_options(model);
    let default_thinking_option_id = marked_default(thinking_options.as_deref());
    AgentModelDefinition {
        provider: CLAUDE_PROVIDER.into(),
        id: model.id.clone(),
        label: model.label.clone(),
        description: model.description.clone(),
        is_default: model.is_default,
        thinking_options,
        aliases: None,
        is_selectable: None,
        metadata: None,
        context_window_max_tokens: None,
        default_thinking_option_id,
        legacy: None,
    }
}

fn marked_default(thinking_options: Option<&[AgentSelectOption]>) -> Option<String> {
    thinking_options.and_then(|options| {
        options
            .iter()
            .find(|option| option.is_default == Some(true))
            .filter(|option| !option.id.is_empty())
            .map(|option| option.id.clone())
    })
}

fn merge_models(
    provider: &ProviderOverride,
    runtime: Vec<AgentModelDefinition>,
) -> Vec<AgentModelDefinition> {
    let mut models = match provider.models.as_deref() {
        Some(rows) if !rows.is_empty() => rows.iter().map(profile_model).collect(),
        _ => runtime,
    };
    for model in &mut models {
        if model.default_thinking_option_id.is_none() {
            model.default_thinking_option_id = marked_default(model.thinking_options.as_deref());
        }
    }
    let mut defaults = BTreeSet::new();
    for row in provider.additional_models.iter().flatten() {
        if row.is_default == Some(true) {
            defaults.insert(&row.id);
        }
        let addition = profile_model(row);
        let Some(existing) = models.iter_mut().find(|m| m.id == row.id) else {
            models.push(addition);
            continue;
        };
        existing.label.clone_from(&row.label);
        if row.description.is_some() {
            existing.description.clone_from(&row.description);
        }
        existing.is_default = row.is_default.or(existing.is_default);
        if existing.is_selectable == Some(false) {
            existing.is_selectable = Some(true);
        }
        if addition.thinking_options.is_some() {
            existing.thinking_options = addition.thinking_options;
        }
        // Upstream spreads the normalized addition, which omits an unmarked default.
        if addition.default_thinking_option_id.is_some() {
            existing.default_thinking_option_id = addition.default_thinking_option_id;
        }
    }
    if !defaults.is_empty() {
        for model in &mut models {
            if !defaults.contains(&model.id) {
                model.is_default = Some(false);
            }
        }
    }
    models
}

struct CachedAvailability {
    config: Result<ProviderOverride, String>,
    result: ProviderAvailability,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct AvailabilityCache(Mutex<Option<CachedAvailability>>);

impl AvailabilityCache {
    pub(super) async fn invalidate(&self) {
        *self.0.lock().await = None;
    }

    async fn get(&self, inner: &AgentServiceInner) -> ProviderAvailability {
        let mut cache = self.0.lock().await;
        let config = claude_provider(inner).await;
        if let Some(cached) = cache.as_ref()
            && cached.config == config
            && Instant::now() < cached.expires
        {
            return cached.result.clone();
        }
        let check = match &config {
            Err(error) => Err(error.clone()),
            Ok(provider) if provider.enabled == Some(false) => Ok(false),
            Ok(provider) => resolve_claude_launch(inner, provider, None).and_then(|launch| {
                ClaudeCliLocator::with_executable(launch.executable)
                    .locate_with_env(&launch.env)
                    .map(|_| true)
                    .map_err(|error| error.to_string())
            }),
        };
        let (available, error, ttl) = match check {
            Ok(available) => (available, OptionalNullable::Null, 60),
            Err(error) => (false, OptionalNullable::Value(error), 10),
        };
        let result = ProviderAvailability {
            provider: CLAUDE_PROVIDER.to_owned(),
            available,
            error,
        };
        *cache = Some(CachedAvailability {
            config,
            result: result.clone(),
            expires: Instant::now() + Duration::from_secs(ttl),
        });
        result
    }
}

#[derive(Hash, PartialEq, Eq)]
pub(super) struct DiscoveryKey {
    executable: PathBuf,
    version: Option<String>,
    env: BTreeMap<String, String>,
    args: Vec<String>,
}

use std::time::{Duration, Instant};
pub(super) type Discovery = tokio::sync::OnceCell<Result<(BTreeSet<String>, Instant), Instant>>;

fn expired(cell: &Discovery, now: Instant) -> bool {
    match cell.get() {
        Some(Ok((_, at))) => now.duration_since(*at) >= Duration::from_secs(30 * 60),
        Some(Err(at)) => now.duration_since(*at) >= Duration::from_secs(60),
        None => false,
    }
}

#[test]
fn discovery_expires_after_one_minute_on_failure_or_thirty_on_success() {
    let now = Instant::now();
    let failed = Discovery::new_with(Some(Err(now)));
    assert!(!expired(&failed, now + Duration::from_secs(59)));
    assert!(expired(&failed, now + Duration::from_secs(60)));
    let success = Discovery::new_with(Some(Ok((BTreeSet::new(), now))));
    assert!(!expired(&success, now + Duration::from_secs(1799)));
    assert!(expired(&success, now + Duration::from_secs(1800)));
    assert!(!expired(&Discovery::new(), now));
}
pub(super) type DiscoveryCache = Mutex<HashMap<DiscoveryKey, Arc<Discovery>>>;

async fn discovered_ids(
    inner: &AgentServiceInner,
    executable: &Path,
    provider: &ProviderOverride,
    version: Option<&str>,
) -> BTreeSet<String> {
    let args = provider
        .command
        .as_deref()
        .and_then(|cmd| cmd.get(1..))
        .unwrap_or_default();
    let env = provider.env.clone().unwrap_or_default();
    let key = DiscoveryKey {
        executable: executable.to_owned(),
        version: version.map(str::to_owned),
        env: env.clone(),
        args: args.to_vec(),
    };
    let cell = {
        let mut cache = inner.claude_discovery.lock().await;
        let cell = cache.entry(key).or_default();
        if expired(cell, Instant::now()) {
            *cell = Arc::default();
        }
        cell.clone()
    };
    cell.get_or_init(|| async {
        let launcher = ClaudeCliLauncher::new(executable);
        paseo_agent::discover_claude_models(&launcher, args, &env)
            .await
            .map(|models| {
                (
                    models.into_iter().map(|model| model.id).collect(),
                    Instant::now(),
                )
            })
            .map_err(|_| Instant::now())
    })
    .await
    .as_ref()
    .map(|(ids, _)| ids.clone())
    .unwrap_or_default()
}

fn claude_settings_path(provider: &ProviderOverride) -> PathBuf {
    let env = provider.env.clone().unwrap_or_default();
    let dir = paseo_agent::login_shell::claude_config_dir(&env)
        .unwrap_or_else(|_| PathBuf::from(expand_tilde("~/.claude")));
    dir.join("settings.json")
}

fn read_settings_file(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
        .unwrap_or_default()
}

fn resolved_models_from_parts(
    provider: &ProviderOverride,
    version: Option<&str>,
    discovered: Option<&BTreeSet<String>>,
    settings: &Value,
) -> Vec<AgentModelDefinition> {
    if provider
        .models
        .as_ref()
        .is_some_and(|rows| !rows.is_empty())
    {
        return merge_models(provider, vec![]);
    }
    let runtime = ClaudeModelDefinition::with_settings(version, discovered, settings)
        .into_iter()
        .map(wire_model)
        .collect();
    merge_models(provider, runtime)
}

async fn resolved_models(
    inner: &AgentServiceInner,
    executable: &Path,
    provider: &ProviderOverride,
    version: Option<&str>,
) -> Vec<AgentModelDefinition> {
    if provider
        .models
        .as_ref()
        .is_some_and(|rows| !rows.is_empty())
    {
        return merge_models(provider, vec![]);
    }
    let path = claude_settings_path(provider);
    let settings = tokio::task::spawn_blocking(move || read_settings_file(&path))
        .await
        .ok()
        .unwrap_or_default();
    let discovered = discovered_ids(inner, executable, provider, version).await;
    resolved_models_from_parts(provider, version, Some(&discovered), &settings)
}

/// The provider snapshot's model catalogue for structured generation, using
/// the agent's cached CLI version and discovery results.
pub(super) async fn generation_models(
    inner: &AgentServiceInner,
    provider: &ProviderOverride,
) -> Vec<ClaudeModelDefinition> {
    let Ok(Some((launch, executable))) = available_launch(inner, provider) else {
        return Vec::new();
    };
    let version = config::claude_cli_version(inner, &launch).await;
    resolved_models(inner, &executable, provider, version.as_deref())
        .await
        .into_iter()
        .map(catalog_model)
        .collect()
}

/// The same catalogue for callers without an agent service (commit/PR text).
/// It reuses the shared CLI version cache when fresh and otherwise probes the
/// CLI itself; a failed probe leaves the version unknown (no minimum filter).
pub(crate) fn standalone_generation_models(
    provider: &ProviderOverride,
) -> Vec<ClaudeModelDefinition> {
    if provider.enabled == Some(false) {
        return Vec::new();
    }
    let args = provider
        .command
        .as_deref()
        .and_then(|command| command.get(1..))
        .unwrap_or_default()
        .to_vec();
    let env = provider.env.clone().unwrap_or_default();
    let executable = provider
        .command
        .as_deref()
        .and_then(|command| command.first())
        .map(|program| PathBuf::from(expand_tilde(program)))
        .unwrap_or_else(|| PathBuf::from("claude"));
    let version = config::probed_claude_version(&executable, &args, &env);
    let settings = read_settings_file(&claude_settings_path(provider));
    // Discovery has not run here; match the provider snapshot's failed-discovery
    // behaviour by leaving out models that require verified access.
    let discovered = BTreeSet::new();
    resolved_models_from_parts(provider, version.as_deref(), Some(&discovered), &settings)
        .into_iter()
        .map(catalog_model)
        .collect()
}

pub(super) async fn claude_default_model_id(
    inner: &AgentServiceInner,
    executable: &Path,
    provider: &ProviderOverride,
    version: Option<&str>,
) -> Option<String> {
    let models = resolved_models(inner, executable, provider, version).await;
    models
        .iter()
        .find(|model| model.is_default == Some(true))
        .or_else(|| models.first())
        .map(|model| model.id.clone())
}

fn available_launch(
    inner: &AgentServiceInner,
    provider: &ProviderOverride,
) -> Result<Option<(ClaudeLaunch, std::path::PathBuf)>, String> {
    if provider.enabled == Some(false) {
        return Ok(None);
    }
    let launch = resolve_claude_launch(inner, provider, None)?;
    let locator = ClaudeCliLocator::with_executable(launch.executable.clone());
    Ok(locator
        .locate_with_env(&launch.env)
        .ok()
        .map(|path| (launch, path)))
}

fn draft_options(provider: &ProviderOverride, draft: &ProviderDraftConfig) -> ProviderOptions {
    let (_, options) = config::normalize_legacy_ultracode(
        draft.thinking_option_id.as_deref(),
        fold_feature_values(
            draft.feature_values.as_ref(),
            draft.provider_options.as_ref(),
        ),
    );
    config::effective_options(provider, options.as_ref())
}

pub(super) struct CatalogTarget {
    pub(super) cwd: Option<String>,
}

impl CatalogTarget {
    pub(super) fn resolve(cwd: Option<&str>) -> Self {
        Self {
            cwd: cwd
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(|path| {
                    if let Some(rest) = path.strip_prefix("~/") {
                        let path = format!("~/{}", rest.trim_start_matches('/'));
                        normalize_path(&expand_tilde(&path))
                    } else {
                        normalize_path(&expand_tilde(path))
                    }
                }),
        }
    }

    // Claude's availability and manifest are host-wide, even for a workspace target.
    pub(super) async fn entry(
        &self,
        inner: &AgentServiceInner,
        fetched_at: &str,
        provider: Result<ProviderOverride, String>,
        force_version: bool,
    ) -> ProviderSnapshotEntry {
        let env = provider
            .as_ref()
            .ok()
            .and_then(|p| p.env.as_ref())
            .cloned()
            .unwrap_or_default();
        let mut entry = ProviderSnapshotEntry {
            provider: CLAUDE_PROVIDER.to_owned(),
            status: ProviderStatus::Ready,
            enabled: Some(true),
            source: Some("builtin".to_owned()),
            error: None,
            models: None,
            modes: None,
            fetched_at: Some(fetched_at.to_owned()),
            label: Some(CLAUDE_LABEL.to_owned()),
            description: Some(CLAUDE_DESCRIPTION.to_owned()),
            icon_svg: None,
            docs_url: Some(CLAUDE_DOCS_URL.to_owned()),
            default_mode_id: OptionalNullable::Value(claude_default_mode_id(&env).to_owned()),
            launch_wrap: None,
            shown_models: None,
            authentication: None,
            instance_settings: None,
        };
        let provider = match provider {
            Ok(provider) => provider,
            Err(error) => {
                entry.status = ProviderStatus::Error;
                entry.error = Some(error);
                return entry;
            }
        };
        if let Some(label) = &provider.label {
            entry.label = Some(label.clone());
        }
        if let Some(description) = &provider.description {
            entry.description = Some(description.clone());
        }
        if let Some(shown) = &provider.shown_models {
            let mut seen = BTreeSet::new();
            let unique: Vec<_> = shown
                .iter()
                .filter(|id| seen.insert(*id))
                .cloned()
                .collect();
            entry.shown_models = (!unique.is_empty()).then_some(unique);
        }
        let (launch, executable) = match available_launch(inner, &provider) {
            Ok(Some(launch)) => launch,
            Ok(None) => {
                entry.enabled = Some(provider.enabled != Some(false));
                entry.status = ProviderStatus::Unavailable;
                return entry;
            }
            Err(error) => {
                entry.status = ProviderStatus::Error;
                entry.error = Some(error);
                return entry;
            }
        };
        let version = config::probe_claude(inner, &launch, force_version).await;
        entry.models =
            Some(resolved_models(inner, &executable, &provider, version.as_deref()).await);
        entry.modes = Some(claude_modes());
        entry
    }

    async fn list(
        &self,
        inner: &AgentServiceInner,
        provider: &str,
        kind: &str,
        fetched_at: &str,
    ) -> Result<ProviderSnapshotEntry, String> {
        let registry = provider_registry(inner).await?;
        let Some(resolved) = registry.into_iter().find(|p| p.id == provider) else {
            let entries = super::plugin_provider_entries(
                inner,
                self.cwd.as_deref(),
                fetched_at,
                Need::now(),
                |known| known == provider,
            )
            .await;
            if let Some(PluginEntry { entry, .. }) = entries.into_iter().next() {
                if entry.enabled == Some(false) {
                    return Err(format!("Provider {provider} is disabled"));
                }
                if entry.status == ProviderStatus::Error {
                    return Err(entry
                        .error
                        .unwrap_or_else(|| format!("Failed to list {kind} for {provider}")));
                }
                return Ok(entry);
            }
            return Err(format!("Unknown provider: {provider}"));
        };
        let entry = self
            .entry_for(inner, &resolved, fetched_at, true, Need::now())
            .await;
        if entry.enabled == Some(false) {
            return Err(format!("Provider {provider} is disabled"));
        }
        match entry.status {
            ProviderStatus::Ready => Ok(entry),
            ProviderStatus::Error => Err(entry
                .error
                .unwrap_or_else(|| format!("Failed to list {kind} for {provider}"))),
            _ => Err(format!("Provider {provider} is not available")),
        }
    }

    pub(super) async fn entry_for(
        &self,
        inner: &AgentServiceInner,
        resolved: &ResolvedProviderConfig,
        fetched_at: &str,
        force_version: bool,
        need: Need,
    ) -> ProviderSnapshotEntry {
        if resolved.kind == ProviderKind::Claude {
            let mut entry = self
                .entry(
                    inner,
                    fetched_at,
                    claude_provider_for(inner, &resolved.id).await,
                    force_version,
                )
                .await;
            entry.provider = resolved.id.clone();
            entry.source = Some(resolved.source.to_owned());
            entry.label = Some(resolved.label.clone());
            entry.description = Some(resolved.description.clone());
            if let Some(docs) = &resolved.docs_url {
                entry.docs_url = Some(docs.clone());
            }
            if !resolved.shown_models.is_empty() {
                let mut seen = BTreeSet::new();
                let unique: Vec<_> = resolved
                    .shown_models
                    .iter()
                    .filter(|id| seen.insert(*id))
                    .cloned()
                    .collect();
                entry.shown_models = (!unique.is_empty()).then_some(unique);
            }
            if let Some(models) = &mut entry.models {
                for model in models {
                    model.provider = resolved.id.clone();
                }
            }
            return entry;
        }

        let shown_models = if resolved.shown_models.is_empty() {
            None
        } else {
            let mut seen = BTreeSet::new();
            let unique: Vec<_> = resolved
                .shown_models
                .iter()
                .filter(|id| seen.insert(*id))
                .cloned()
                .collect();
            (!unique.is_empty()).then_some(unique)
        };
        let default_mode_id = match &resolved.default_mode_id {
            Some(id) => OptionalNullable::Value(id.clone()),
            None => OptionalNullable::Null,
        };
        let mut entry = ProviderSnapshotEntry {
            provider: resolved.id.clone(),
            status: ProviderStatus::Unavailable,
            enabled: Some(resolved.enabled),
            source: Some(resolved.source.to_owned()),
            error: None,
            models: None,
            modes: (!resolved.default_modes.is_empty()).then(|| resolved.default_modes.clone()),
            fetched_at: Some(fetched_at.to_owned()),
            label: Some(resolved.label.clone()),
            description: Some(resolved.description.clone()),
            icon_svg: None,
            docs_url: resolved.docs_url.clone(),
            default_mode_id,
            launch_wrap: resolved.launch_wrap.then_some(true),
            shown_models,
            authentication: None,
            instance_settings: None,
        };

        if !resolved.enabled {
            return entry;
        }

        let Some(program) = resolved.program() else {
            entry.status = ProviderStatus::Error;
            entry.error = Some("Empty provider command".to_owned());
            return entry;
        };
        let Ok(executable) = locate_executable(Path::new(program), &resolved.env) else {
            entry.status = ProviderStatus::Unavailable;
            return entry;
        };

        let cwd_path = self.cwd.as_deref().map(Path::new);
        let discover = async {
            tokio::time::timeout(
                Duration::from_secs(20),
                paseo_agent::providers::discover_provider_catalog(resolved, cwd_path),
            )
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "Timed out discovering catalog for '{}'",
                    resolved.id
                ))
            })
        };
        let listed = if paseo_agent::providers::lists_models_on_demand(resolved.kind) {
            let key = serde_json::json!([
                "acp:global/1",
                executable,
                resolved.args(),
                resolved.env,
                resolved.options
            ]);
            let request = CatalogRequest {
                home: &inner.paseo_home,
                provider: &resolved.id,
                key: key.to_string(),
                on_demand: true,
                executable: Some(&executable),
                need,
            };
            inner
                .snapshots
                .catalogs()
                .list(request, discover)
                .await
                .map(|listed| {
                    entry.fetched_at = Some(listed.fetched_at);
                    listed.catalog
                })
        } else {
            discover.await
        };
        match listed {
            Ok(catalog) => {
                entry.status = ProviderStatus::Ready;
                super::add_catalog(&mut entry, resolved, catalog);
            }
            Err(_) if !resolved.models.is_empty() => {
                entry.status = ProviderStatus::Ready;
                super::add_catalog(&mut entry, resolved, Default::default());
            }
            Err(error) => {
                entry.status = ProviderStatus::Error;
                entry.error = Some(error);
            }
        }
        entry
    }
}

impl AgentService {
    /// What the plugin that contributes a provider can tell of its installation.
    pub(crate) async fn plugin_installation(
        &self,
        id: &str,
    ) -> Result<Option<PluginInstallation>, String> {
        let Some(service) = self.inner.plugin.get().and_then(std::sync::Weak::upgrade) else {
            return Ok(None);
        };
        let providers = super::plugin_providers(&self.inner).await?;
        let Some(mut provider) = providers.into_iter().find(|found| found.config.id == id) else {
            return Ok(None);
        };
        let Some(metadata) = provider.metadata.installation.take() else {
            return Ok(None);
        };
        // The links do not need a launch, so one that cannot happen only shows in the calls.
        let instance = provider.resolve_instance(&self.inner, &service).await;
        let launch = instance.map(|instance| {
            super::plugin_launch(&provider.config, &instance, |program, env| {
                let found = locate_executable(program, env);
                let resolved = found.is_ok();
                let command = found.unwrap_or_else(|_| program.into());
                Ok(serde_json::json!({"resolved": resolved, "command": command}))
            })
            .unwrap_or_default()
        });
        Ok(Some(PluginInstallation {
            service,
            plugin_id: provider.plugin_id,
            metadata,
            provider_id: provider.metadata.id,
            launch,
        }))
    }

    /// The CLI a configured provider runs. `None` for an unknown provider.
    pub(crate) async fn installation_command(
        &self,
        id: &str,
    ) -> Result<Option<ProviderCommand>, String> {
        let Some(resolved) = self.resolved_provider(id).await? else {
            return Ok(None);
        };
        if resolved.kind == ProviderKind::Claude {
            return Ok(Some(self.claude_installation_launch(id).await?.0));
        }
        // Arguments such as Codex's `app-server` start an agent. Other subcommands replace them.
        let base = resolved.derived_from.as_deref().unwrap_or(&resolved.id);
        let agent_args: Vec<String> = paseo_agent::providers::find_builtin_def(base)
            .and_then(|def| def.default_command.get(1..))
            .into_iter()
            .flatten()
            .map(|arg| (*arg).to_owned())
            .collect();
        let args = resolved.args();
        Ok(Some(ProviderCommand {
            kind: resolved.kind,
            executable: resolved.program().unwrap_or_default().into(),
            args: args.strip_suffix(&agent_args[..]).unwrap_or(args).to_vec(),
            env: resolved.env,
        }))
    }

    pub(crate) async fn claude_installation_launch(
        &self,
        id: &str,
    ) -> Result<(ProviderCommand, ProviderOverride), String> {
        let provider = claude_provider_for(&self.inner, id).await?;
        let launch = resolve_claude_launch(&self.inner, &provider, None)?;
        Ok((
            ProviderCommand {
                kind: ProviderKind::Claude,
                executable: launch.executable,
                args: launch.args,
                env: launch.env,
            },
            provider,
        ))
    }

    pub(crate) async fn diagnostic_model_count(
        &self,
        executable: &Path,
        provider: &ProviderOverride,
        version: Option<&str>,
    ) -> usize {
        resolved_models(&self.inner, executable, provider, version)
            .await
            .len()
    }

    pub(crate) async fn resolved_provider(
        &self,
        id: &str,
    ) -> Result<Option<ResolvedProviderConfig>, String> {
        let registry = provider_registry(&self.inner).await?;
        Ok(registry.into_iter().find(|entry| entry.id == id))
    }

    pub(crate) async fn status_providers(&self) -> Vec<paseo_protocol::DaemonStatusProvider> {
        let Ok(registry) = provider_registry(&self.inner).await else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(registry.len());
        for resolved in registry {
            if !resolved.enabled {
                out.push(paseo_protocol::DaemonStatusProvider {
                    provider: resolved.id,
                    available: false,
                    error: OptionalNullable::Null,
                });
                continue;
            }
            if resolved.kind == ProviderKind::Claude {
                let Ok(provider) = claude_provider_for(&self.inner, &resolved.id).await else {
                    out.push(paseo_protocol::DaemonStatusProvider {
                        provider: resolved.id,
                        available: false,
                        error: OptionalNullable::Null,
                    });
                    continue;
                };
                let (available, error) = match available_launch(&self.inner, &provider) {
                    Ok(Some((launch, _))) => {
                        match ClaudeCliLocator::with_executable(launch.executable.clone())
                            .probe_version_with(&launch.args, &launch.env)
                            .await
                        {
                            Ok(_) => (true, OptionalNullable::Null),
                            Err(error) => (false, OptionalNullable::Value(error.to_string())),
                        }
                    }
                    Ok(None) => (false, OptionalNullable::Null),
                    Err(error) => (false, OptionalNullable::Value(error)),
                };
                out.push(paseo_protocol::DaemonStatusProvider {
                    provider: resolved.id,
                    available,
                    error,
                });
            } else {
                let available = resolved
                    .program()
                    .is_some_and(|prog| locate_executable(Path::new(prog), &resolved.env).is_ok());
                out.push(paseo_protocol::DaemonStatusProvider {
                    provider: resolved.id,
                    available,
                    error: OptionalNullable::Null,
                });
            }
        }
        for entry in super::plugin_provider_availabilities(&self.inner, &iso8601_utc_now()).await {
            out.push(paseo_protocol::DaemonStatusProvider {
                provider: entry.provider,
                available: entry.status == ProviderStatus::Ready,
                error: entry
                    .error
                    .map_or(OptionalNullable::Null, OptionalNullable::Value),
            });
        }
        out
    }

    pub(crate) async fn provider_entries(&self) -> Vec<ProviderSnapshotEntry> {
        let Ok(registry) = provider_registry(&self.inner).await else {
            return self.plugin_entries().await;
        };
        let target = CatalogTarget::resolve(None);
        let fetched_at = iso8601_utc_now();
        let inner = &self.inner;
        let futures = registry
            .iter()
            .map(|resolved| target.entry_for(inner, resolved, &fetched_at, false, Need::now()));
        let mut entries = futures_util::future::join_all(futures).await;
        entries.extend(self.plugin_entries().await);
        entries
    }

    async fn plugin_entries(&self) -> Vec<ProviderSnapshotEntry> {
        let fetched_at = iso8601_utc_now();
        super::plugin_provider_entries(&self.inner, None, &fetched_at, Need::now(), |_| true)
            .await
            .into_iter()
            .map(|listed| listed.entry)
            .collect()
    }

    pub(crate) async fn provider_catalog(
        &self,
        provider: &str,
        cwd: Option<&str>,
    ) -> Result<ProviderSnapshotEntry, String> {
        CatalogTarget::resolve(cwd)
            .list(&self.inner, provider, "models", &iso8601_utc_now())
            .await
    }

    pub(crate) async fn draft_features(
        &self,
        draft: &ProviderDraftConfig,
    ) -> Result<Vec<paseo_protocol::AgentFeature>, String> {
        let (controls, options) = self.draft_controls(draft).await?;
        Ok(config::features_from_controls(&controls, Some(&options)))
    }

    async fn draft_controls(
        &self,
        draft: &ProviderDraftConfig,
    ) -> Result<(Vec<AgentOptionControl>, ProviderOptions), String> {
        let registry = provider_registry(&self.inner).await?;
        let Some(resolved) = registry.into_iter().find(|p| p.id == draft.provider) else {
            if let Some(plugin) = super::plugin_providers(&self.inner)
                .await?
                .into_iter()
                .find(|plugin| plugin.config.id == draft.provider)
            {
                let mut opts: ProviderOptions = plugin.config.options.into_iter().collect();
                for (k, v) in fold_feature_values(
                    draft.feature_values.as_ref(),
                    draft.provider_options.as_ref(),
                )
                .into_iter()
                .flatten()
                {
                    opts.insert(k, v);
                }
                return Ok((Vec::new(), opts));
            }
            return Err(unsupported_provider(&draft.provider));
        };
        if !resolved.enabled {
            return Err(format!("Provider {} is disabled", draft.provider));
        }
        match resolved.kind {
            ProviderKind::Claude => {
                let provider = claude_provider_for(&self.inner, &resolved.id).await?;
                let launch = resolve_claude_launch(&self.inner, &provider, None)?;
                let version = config::claude_cli_version(&self.inner, &launch).await;
                let independent = supports_independent_claude_ultracode(version.as_deref());
                Ok((
                    claude_option_controls(draft.model.as_deref(), independent),
                    draft_options(&provider, draft),
                ))
            }
            kind => {
                let mut opts: ProviderOptions = resolved.options.clone().into_iter().collect();
                for (k, v) in fold_feature_values(
                    draft.feature_values.as_ref(),
                    draft.provider_options.as_ref(),
                )
                .into_iter()
                .flatten()
                {
                    opts.insert(k, v);
                }
                let controls = match kind {
                    ProviderKind::Codex => paseo_agent::providers::codex_option_controls(),
                    ProviderKind::OpenCode => paseo_agent::providers::opencode_option_controls(),
                    ProviderKind::Copilot
                    | ProviderKind::Antigravity
                    | ProviderKind::GenericAcp => paseo_agent::providers::acp_option_controls(),
                    _ => Vec::new(),
                };
                Ok((controls, opts))
            }
        }
    }

    pub(super) async fn handle_provider_controls(
        &self,
        ctx: &SessionContext,
        request: ProviderControlsListRequestPayload,
    ) {
        let (controls, options, error) = match self.draft_controls(&request.draft_config).await {
            Ok((controls, options)) => (Some(controls), Some(options), OptionalNullable::Null),
            Err(error) => (None, None, OptionalNullable::Value(error)),
        };
        ctx.send_session(SessionOutboundMessage::ProviderControlsListResponse {
            payload: Box::new(ProviderControlsListResponsePayload {
                provider: request.draft_config.provider,
                controls,
                options,
                error,
                fetched_at: iso8601_utc_now(),
                request_id: request.request_id,
            }),
        })
        .await;
    }

    pub(super) async fn list_provider_features(
        &self,
        ctx: &SessionContext,
        request: ListProviderFeaturesRequestPayload,
    ) {
        let (features, error) = match self.draft_controls(&request.draft_config).await {
            Ok((controls, options)) => (
                Some(config::features_from_controls(&controls, Some(&options))),
                OptionalNullable::Null,
            ),
            Err(error) => (None, OptionalNullable::Value(error)),
        };
        ctx.send_session(SessionOutboundMessage::ListProviderFeaturesResponse {
            payload: Box::new(ListProviderFeaturesResponsePayload {
                provider: request.draft_config.provider,
                features,
                error,
                fetched_at: iso8601_utc_now(),
                request_id: request.request_id,
            }),
        })
        .await;
    }

    pub(super) async fn list_available_providers(
        &self,
        ctx: &SessionContext,
        request: ListAvailableProvidersRequestPayload,
    ) {
        let mut providers = Vec::new();
        let fetched_at = iso8601_utc_now();
        for entry in super::plugin_provider_availabilities(&self.inner, &fetched_at).await {
            providers.push(ProviderAvailability {
                provider: entry.provider,
                available: entry.status == ProviderStatus::Ready,
                error: match (entry.status == ProviderStatus::Ready, entry.error) {
                    (true, _) => OptionalNullable::Null,
                    (false, Some(error)) => OptionalNullable::Value(error),
                    (false, None) => OptionalNullable::Null,
                },
            });
        }
        if let Ok(registry) = provider_registry(&self.inner).await {
            for resolved in registry {
                if resolved.kind == ProviderKind::Claude && resolved.id == "claude" {
                    providers.push(self.inner.availability.get(&self.inner).await);
                } else {
                    let available = resolved.enabled
                        && resolved.program().is_some_and(|prog| {
                            locate_executable(Path::new(prog), &resolved.env).is_ok()
                        });
                    providers.push(ProviderAvailability {
                        provider: resolved.id,
                        available,
                        error: OptionalNullable::Null,
                    });
                }
            }
        } else {
            providers.push(self.inner.availability.get(&self.inner).await);
        }
        ctx.send_session(SessionOutboundMessage::ListAvailableProvidersResponse {
            payload: Box::new(ListAvailableProvidersResponsePayload {
                providers,
                error: OptionalNullable::Null,
                fetched_at: iso8601_utc_now(),
                request_id: request.request_id,
            }),
        })
        .await;
    }

    /// Upstream `handleListProviderModelsRequest`: the selectable models (COMPAT alias rows are
    /// left out).
    pub(super) async fn handle_list_provider_models(
        &self,
        ctx: &SessionContext,
        request: ListProviderCatalogRequestPayload,
    ) {
        let fetched_at = iso8601_utc_now();
        let target = CatalogTarget::resolve(request.cwd.as_deref());
        let (models, error) = match target
            .list(&self.inner, &request.provider, "models", &fetched_at)
            .await
        {
            Ok(entry) => (
                entry.models.map(|models| {
                    models
                        .into_iter()
                        .filter(|model| model.is_selectable != Some(false))
                        .collect()
                }),
                OptionalNullable::Null,
            ),
            Err(error) => (None, OptionalNullable::Value(error)),
        };
        ctx.send_session(SessionOutboundMessage::ListProviderModelsResponse {
            payload: Box::new(ListProviderModelsResponsePayload {
                provider: request.provider,
                models,
                error,
                fetched_at,
                request_id: request.request_id,
            }),
        })
        .await;
    }

    /// Upstream `handleListProviderModesRequest`.
    pub(super) async fn handle_list_provider_modes(
        &self,
        ctx: &SessionContext,
        request: ListProviderCatalogRequestPayload,
    ) {
        let fetched_at = iso8601_utc_now();
        let target = CatalogTarget::resolve(request.cwd.as_deref());
        let (modes, error) = match target
            .list(&self.inner, &request.provider, "modes", &fetched_at)
            .await
        {
            Ok(entry) => (entry.modes, OptionalNullable::Null),
            Err(error) => (None, OptionalNullable::Value(error)),
        };
        ctx.send_session(SessionOutboundMessage::ListProviderModesResponse {
            payload: Box::new(ListProviderModesResponsePayload {
                provider: request.provider,
                modes,
                error,
                fetched_at,
                request_id: request.request_id,
            }),
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parity_draft_legacy_ultracode_overrides_disabled_default() {
        let provider = serde_json::from_value(serde_json::json!({
            "options":{"ultracode":false}
        }))
        .unwrap();
        let draft = serde_json::from_value(serde_json::json!({
            "provider":"claude", "cwd":"/tmp", "thinkingOptionId":"ultracode"
        }))
        .unwrap();
        assert_eq!(
            draft_options(&provider, &draft)["ultracode"],
            Value::Bool(true)
        );
    }

    #[test]
    fn parity_catalog_preserves_home_with_extra_slashes() {
        assert_eq!(
            CatalogTarget::resolve(Some("~//repo")).cwd,
            Some(normalize_path(&expand_tilde("~/repo")))
        );
    }

    #[test]
    fn replacement_uses_first_marked_option_or_omits_default() {
        let provider: ProviderOverride = serde_json::from_value(json!({"models":[
            {"id":"a","label":"A","thinkingOptions":[
                {"id":"low","label":"Low","isDefault":false},
                {"id":"high","label":"High","isDefault":true},
                {"id":"medium","label":"Medium","isDefault":true}]},
            {"id":"b","label":"B","thinkingOptions":[{"id":"high","label":"High"}]}
        ]}))
        .unwrap();
        let models = merge_models(&provider, vec![]);
        assert_eq!(
            models[0].default_thinking_option_id.as_deref(),
            Some("high")
        );
        assert_eq!(models[1].default_thinking_option_id, None);
    }

    #[test]
    fn overlay_changes_default_only_when_marked() {
        for (marked, expected) in [(true, "high"), (false, "medium")] {
            let provider: ProviderOverride = serde_json::from_value(json!({
                "models":[{"id":"a","label":"A","thinkingOptions":[
                    {"id":"medium","label":"Medium","isDefault":true}]}],
                "additionalModels":[{"id":"a","label":"A","thinkingOptions":[
                    {"id":"high","label":"High","isDefault":marked}]}]
            }))
            .unwrap();
            let models = merge_models(&provider, vec![]);
            assert_eq!(models[0].thinking_options.as_ref().unwrap()[0].id, "high");
            assert_eq!(
                models[0].default_thinking_option_id.as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn runtime_default_survives_unmarked_overlay() {
        let provider: ProviderOverride = serde_json::from_value(json!({
            "additionalModels":[{"id":"custom","label":"Custom","thinkingOptions":[
                {"id":"low","label":"Low"},{"id":"high","label":"High"}]}]
        }))
        .unwrap();
        let mut runtime = profile_model(&provider.additional_models.as_ref().unwrap()[0]);
        runtime.thinking_options.as_mut().unwrap()[1].is_default = Some(true);
        for (explicit, expected) in [(None, "high"), (Some("low"), "low")] {
            runtime.default_thinking_option_id = explicit.map(str::to_owned);
            let models = merge_models(&provider, vec![runtime.clone()]);
            assert_eq!(
                models[0].default_thinking_option_id.as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn addition_reenables_compatibility_row_in_place() {
        let provider: ProviderOverride = serde_json::from_value(json!({
            "models":[], "additionalModels":[{"id":"claude-fable-5[1m]","label":"Fable alias"}]
        }))
        .unwrap();
        let runtime: Vec<_> = paseo_agent::claude_manifest_models(None, None)
            .into_iter()
            .map(wire_model)
            .collect();
        let index = runtime
            .iter()
            .position(|m| m.id == "claude-fable-5[1m]")
            .unwrap();
        let mut expected = runtime.clone();
        expected[index].label = "Fable alias".into();
        expected[index].is_selectable = Some(true);
        assert_eq!(merge_models(&provider, runtime), expected);
    }

    #[test]
    fn replacement_and_additions_preserve_metadata_and_move_default() {
        let provider: ProviderOverride = serde_json::from_value(json!({
            "models":[{"id":"a","label":"A","description":"keep","isDefault":true,
                "thinkingOptions":[{"id":"special","label":"Special"}]}],
            "additionalModels":[{"id":"a","label":"renamed"},{"id":"b","label":"B","isDefault":true}]
        })).unwrap();
        let runtime = paseo_agent::claude_manifest_models(None, None)
            .into_iter()
            .map(wire_model)
            .collect();
        let models = merge_models(&provider, runtime);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].label, "renamed");
        assert_eq!(models[0].description.as_deref(), Some("keep"));
        assert_eq!(
            models[0].thinking_options,
            ClaudeModelDefinition::configured_thinking_options("a")
        );
        assert_eq!(
            models[0].default_thinking_option_id.as_deref(),
            Some("high")
        );
        assert_eq!(models[0].is_default, Some(false));
        assert_eq!(models[1].id, "b");
        assert_eq!(models[1].is_default, Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn standalone_generation_models_probes_and_caches_unknown_cli_version() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("fake-claude-version");
        std::fs::write(
            &executable,
            "#!/bin/sh\n\
             [ \"$1\" = --version ] || exit 1\n\
             printf 'probe\\n' >> \"$FAKE_VERSION_LOG\"\n\
             echo '2.0.0 (Claude Code)'\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = temp.path().join("probes.log");
        let env = std::collections::BTreeMap::from([
            (
                "CLAUDE_CONFIG_DIR".to_string(),
                temp.path()
                    .join("claude-config")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "FAKE_VERSION_LOG".to_string(),
                log.to_string_lossy().into_owned(),
            ),
        ]);
        let provider = ProviderOverride {
            command: Some(vec![executable.to_string_lossy().into_owned()]),
            env: Some(env),
            ..ProviderOverride::default()
        };

        let ids = |models: &[ClaudeModelDefinition]| {
            models
                .iter()
                .map(|model| model.id.clone())
                .collect::<Vec<_>>()
        };
        let first = ids(&standalone_generation_models(&provider));
        assert!(!first.iter().any(|id| id == "claude-opus-5-5"), "{first:?}");
        assert!(first.iter().any(|id| id == "claude-opus-4-8"), "{first:?}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "probe\n");

        // A second call reuses the shared cache instead of probing again.
        let second = ids(&standalone_generation_models(&provider));
        assert_eq!(second, first);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "probe\n");
    }

    #[cfg(unix)]
    #[test]
    fn standalone_generation_models_skip_probe_when_claude_is_disabled() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("fake-claude-disabled");
        std::fs::write(
            &executable,
            "#!/bin/sh\n\
             printf 'called\\n' >> \"$FAKE_VERSION_LOG\"\n\
             echo '2.1.999 (Claude Code)'\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = temp.path().join("probes.log");
        let provider = ProviderOverride {
            enabled: Some(false),
            command: Some(vec![executable.to_string_lossy().into_owned()]),
            env: Some(std::collections::BTreeMap::from([(
                "FAKE_VERSION_LOG".to_string(),
                log.to_string_lossy().into_owned(),
            )])),
            ..ProviderOverride::default()
        };

        assert!(standalone_generation_models(&provider).is_empty());
        assert!(!log.exists(), "disabled Claude CLI must not be launched");
    }

    #[test]
    fn catalog_target_expands_home_and_omits_global_cwd() {
        assert_eq!(CatalogTarget::resolve(None).cwd, None);
        assert_eq!(CatalogTarget::resolve(Some("  ")).cwd, None);
        assert_eq!(
            CatalogTarget::resolve(Some(" ~/a/../b ")).cwd,
            Some(normalize_path(&expand_tilde("~/b")))
        );
    }
}
