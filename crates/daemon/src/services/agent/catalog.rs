//! The provider catalogue: `get_providers_snapshot_request`, `provider.controls.list.request`,
//! `list_provider_models_request` and `list_provider_modes_request`.
//!
//! Upstream: `session/provider/provider-catalog-session.ts`, `agent/provider-registry.ts` and
//! the Claude provider's `fetchCatalog` (`providers/claude/agent.ts`) with its model manifest
//! (`providers/claude/model-manifest.ts`). paseo-rs only runs Claude, so the snapshot has one
//! entry. Claude's model discovery is not run: like upstream when discovery fails, models that
//! need discovery are left out. Snapshots are always sent in full (no compact form), which
//! upstream clients accept from any daemon.

use super::*;
use paseo_agent::{
    ClaudeModelDefinition, claude_manifest_models, claude_option_controls,
    supports_independent_claude_ultracode,
};
use paseo_protocol::{
    AgentModelDefinition, GetProvidersSnapshotRequestPayload, GetProvidersSnapshotResponsePayload,
    ListProviderCatalogRequestPayload, ListProviderModelsResponsePayload,
    ListProviderModesResponsePayload, ProviderControlsListRequestPayload,
    ProviderControlsListResponsePayload, ProviderSnapshotEntry, ProviderStatus,
};

use super::config::{claude_default_mode_id, claude_modes, fold_feature_values};

const CLAUDE_PROVIDER: &str = "claude";
const CLAUDE_LABEL: &str = "Claude";
const CLAUDE_DESCRIPTION: &str =
    "Anthropic's multi-tool assistant with MCP support, streaming, and deep reasoning";
const CLAUDE_DOCS_URL: &str = "https://paseo.sh/docs/supported-providers/claude-code";

fn unsupported_provider(provider: &str) -> String {
    format!("Provider '{provider}' is not supported by paseo-rs")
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

/// Upstream `resolveDefaultModelId`: the catalogue's default model, else its first one.
pub(super) fn claude_default_model_id(version: Option<&str>) -> Option<String> {
    let models = claude_manifest_models(version, Some(&BTreeSet::new()));
    models
        .iter()
        .find(|model| model.is_default)
        .or_else(|| models.first())
        .map(|model| model.id.clone())
}

/// What the catalogue knows about the configured Claude CLI.
struct ClaudeCatalog {
    available: Result<Option<String>, String>,
    env: BTreeMap<String, String>,
}

impl ClaudeCatalog {
    async fn load(inner: Arc<AgentServiceInner>) -> Self {
        let launch = match resolve_claude_launch(inner.clone(), None).await {
            Ok(launch) => launch,
            Err(error) => {
                return Self {
                    available: Err(error),
                    env: BTreeMap::new(),
                };
            }
        };
        let available = match ClaudeCliLocator::with_executable(launch.executable.clone())
            .probe_version()
            .await
        {
            Ok(probe) => {
                config::remember_claude_version(&inner, &launch.executable, probe.version.clone());
                Ok(probe.version)
            }
            Err(error) => Err(format!("Claude Code CLI is not available: {error}")),
        };
        Self {
            available,
            env: launch.env,
        }
    }

    fn version(&self) -> Option<&str> {
        self.available.as_ref().ok().and_then(Option::as_deref)
    }

    fn models(&self) -> Vec<AgentModelDefinition> {
        claude_manifest_models(self.version(), Some(&BTreeSet::new()))
            .into_iter()
            .map(wire_model)
            .collect()
    }

    fn entry(&self, fetched_at: &str) -> ProviderSnapshotEntry {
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
            default_mode_id: OptionalNullable::Value(claude_default_mode_id(&self.env).to_owned()),
            launch_wrap: None,
            shown_models: None,
        };
        match &self.available {
            Ok(_) => {
                entry.models = Some(self.models());
                entry.modes = Some(claude_modes());
            }
            Err(error) => {
                entry.status = ProviderStatus::Unavailable;
                entry.error = Some(error.clone());
            }
        }
        entry
    }
}

impl AgentService {
    pub(super) async fn handle_providers_snapshot(
        &self,
        ctx: &SessionContext,
        request: GetProvidersSnapshotRequestPayload,
    ) {
        let catalog = ClaudeCatalog::load(self.inner.clone()).await;
        let generated_at = iso8601_utc_now();
        let entry = catalog.entry(&generated_at);
        ctx.send_session(SessionOutboundMessage::GetProvidersSnapshotResponse {
            payload: Box::new(GetProvidersSnapshotResponsePayload {
                cwd: request.cwd,
                entries: vec![entry],
                compact_snapshot: None,
                snapshot_hash: None,
                fetched_at: Some(BTreeMap::from([(
                    CLAUDE_PROVIDER.to_owned(),
                    generated_at.clone(),
                )])),
                not_modified: None,
                generated_at,
                request_id: request.request_id,
            }),
        })
        .await;
    }

    /// Upstream `handleProviderControlsListRequest`: the option controls for the composer's
    /// draft model and the options the draft runs with.
    pub(super) async fn handle_provider_controls(
        &self,
        ctx: &SessionContext,
        request: ProviderControlsListRequestPayload,
    ) {
        let draft = request.draft_config;
        let fetched_at = iso8601_utc_now();
        let payload = if draft.provider == CLAUDE_PROVIDER {
            let version = config::claude_cli_version(self.inner.clone(), None).await;
            let independent = supports_independent_claude_ultracode(version.as_deref());
            let options = fold_feature_values(
                draft.feature_values.as_ref(),
                draft.provider_options.as_ref(),
            )
            .unwrap_or_default();
            ProviderControlsListResponsePayload {
                provider: draft.provider,
                controls: Some(claude_option_controls(draft.model.as_deref(), independent)),
                options: Some(options),
                error: OptionalNullable::Null,
                fetched_at,
                request_id: request.request_id,
            }
        } else {
            ProviderControlsListResponsePayload {
                error: OptionalNullable::Value(unsupported_provider(&draft.provider)),
                provider: draft.provider,
                controls: None,
                options: None,
                fetched_at,
                request_id: request.request_id,
            }
        };
        ctx.send_session(SessionOutboundMessage::ProviderControlsListResponse {
            payload: Box::new(payload),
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
        let (models, error) = if request.provider == CLAUDE_PROVIDER {
            let catalog = ClaudeCatalog::load(self.inner.clone()).await;
            match &catalog.available {
                Ok(_) => (
                    Some(
                        catalog
                            .models()
                            .into_iter()
                            .filter(|model| model.is_selectable != Some(false))
                            .collect(),
                    ),
                    OptionalNullable::Null,
                ),
                Err(error) => (None, OptionalNullable::Value(error.clone())),
            }
        } else {
            (
                None,
                OptionalNullable::Value(unsupported_provider(&request.provider)),
            )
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
        let (modes, error) = if request.provider == CLAUDE_PROVIDER {
            (Some(claude_modes()), OptionalNullable::Null)
        } else {
            (
                None,
                OptionalNullable::Value(unsupported_provider(&request.provider)),
            )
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
