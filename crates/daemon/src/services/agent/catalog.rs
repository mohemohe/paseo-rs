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

struct CatalogTarget {
    cwd: Option<String>,
}

impl CatalogTarget {
    fn resolve(cwd: Option<&str>) -> Self {
        Self {
            cwd: cwd
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(|path| normalize_path(&expand_tilde(path))),
        }
    }

    // Claude's availability and manifest are host-wide, even for a workspace target.
    async fn entry(&self, inner: &AgentServiceInner, fetched_at: &str) -> ProviderSnapshotEntry {
        let provider = claude_provider(inner).await;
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
        };
        let launch = provider.and_then(|provider| {
            if provider.enabled == Some(false) {
                entry.enabled = Some(false);
                entry.status = ProviderStatus::Unavailable;
                return Ok(None);
            }
            resolve_claude_launch(inner, &provider, None).map(Some)
        });
        let launch = match launch {
            Ok(Some(launch)) => launch,
            Ok(None) => return entry,
            Err(error) => {
                entry.status = ProviderStatus::Error;
                entry.error = Some(error);
                return entry;
            }
        };
        let locator = ClaudeCliLocator::with_executable(launch.executable.clone());
        if locator.locate().is_err() {
            entry.status = ProviderStatus::Unavailable;
            return entry;
        }
        // An in-place CLI upgrade keeps the same path. Refresh on every catalog request.
        let version = locator.probe_version().await.ok().and_then(|probe| {
            config::remember_claude_version(inner, &launch.executable, probe.version.clone());
            probe.version
        });
        entry.models = Some(
            claude_manifest_models(version.as_deref(), Some(&BTreeSet::new()))
                .into_iter()
                .map(wire_model)
                .collect(),
        );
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
        if provider != CLAUDE_PROVIDER {
            return Err(format!("Unknown provider: {provider}"));
        }
        let entry = self.entry(inner, fetched_at).await;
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
}

impl AgentService {
    pub(super) async fn handle_providers_snapshot(
        &self,
        ctx: &SessionContext,
        request: GetProvidersSnapshotRequestPayload,
    ) {
        let target = CatalogTarget::resolve(request.cwd.as_deref());
        let generated_at = iso8601_utc_now();
        let entry = target.entry(&self.inner, &generated_at).await;
        ctx.send_session(SessionOutboundMessage::GetProvidersSnapshotResponse {
            payload: Box::new(GetProvidersSnapshotResponsePayload {
                cwd: target.cwd,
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
            let provider = claude_provider(&self.inner).await.unwrap_or_default();
            let version = match resolve_claude_launch(&self.inner, &provider, None) {
                Ok(launch) if provider.enabled != Some(false) => {
                    config::claude_cli_version(&self.inner, &launch).await
                }
                _ => None,
            };
            let independent = supports_independent_claude_ultracode(version.as_deref());
            let options = fold_feature_values(
                draft.feature_values.as_ref(),
                draft.provider_options.as_ref(),
            );
            ProviderControlsListResponsePayload {
                provider: draft.provider,
                controls: Some(claude_option_controls(draft.model.as_deref(), independent)),
                options: Some(config::effective_options(&provider, options.as_ref())),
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
    fn catalog_target_expands_home_and_omits_global_cwd() {
        assert_eq!(CatalogTarget::resolve(None).cwd, None);
        assert_eq!(CatalogTarget::resolve(Some("  ")).cwd, None);
        assert_eq!(
            CatalogTarget::resolve(Some(" ~/a/../b ")).cwd,
            Some(normalize_path(&expand_tilde("~/b")))
        );
    }
}
