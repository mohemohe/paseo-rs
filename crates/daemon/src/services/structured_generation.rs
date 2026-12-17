//! Structured metadata generation candidate resolution, ported from upstream
//! `structured-generation-providers.ts` for the Claude-only daemon.
use paseo_agent::ClaudeModelDefinition;
use paseo_core::config::AgentsConfig;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GenerationCandidate {
    pub model: Option<String>,
    pub thinking_option_id: Option<String>,
}

/// Upstream `getFocusedAgentSelectionForCwd`: the provider, model and thinking
/// option of the connection's focused agent when it runs in the request's cwd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationSelection {
    pub provider: String,
    pub model: Option<String>,
    pub thinking_option_id: Option<String>,
}

impl GenerationSelection {
    /// The Automatic fallback candidate for this selection. The daemon runs
    /// Claude only, so a selection from another provider is ignored (upstream
    /// resolves the selection against the provider snapshot).
    pub(crate) fn candidate(&self) -> Option<GenerationCandidate> {
        (self.provider.trim() == "claude").then(|| GenerationCandidate {
            model: self.model.clone(),
            thinking_option_id: self.thinking_option_id.clone(),
        })
    }
}

/// Upstream `DEFAULT_STRUCTURED_GENERATION_PROVIDERS`. Only Claude models
/// exist here, so in practice only the `haiku` entry matches.
const DEFAULT_STRUCTURED_GENERATION_PROVIDERS: &[(&str, Option<&str>)] = &[
    ("haiku", None),
    ("gpt-5.4-mini", Some("low")),
    ("minimax-m3", None),
    ("nemotron-3-super", None),
];

/// Upstream `resolveStructuredGenerationProviders` for Claude.
///
/// A non-empty `metadataGeneration.providers` list is Manual: only those
/// entries are tried, in order. Empty or unset is Automatic: the built-in
/// defaults, then the current selection.
pub(crate) fn resolve_generation_candidates(
    agents: &AgentsConfig,
    models: &[ClaudeModelDefinition],
    selection: Option<&GenerationCandidate>,
) -> Vec<GenerationCandidate> {
    let claude_disabled = agents
        .providers
        .as_ref()
        .and_then(|providers| providers.get("claude"))
        .and_then(|provider| provider.enabled)
        == Some(false);
    if claude_disabled {
        return Vec::new();
    }
    let mut candidates = Vec::new();

    let configured = agents
        .metadata_generation
        .as_ref()
        .and_then(|metadata| metadata.providers.as_deref())
        .unwrap_or_default();
    if !configured.is_empty() {
        for entry in configured {
            if entry.provider.trim() != "claude" {
                continue;
            }
            let preferred = entry
                .thinking_option_id
                .as_deref()
                .filter(|id| !id.is_empty());
            let configured_model = entry
                .model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty());
            match configured_model {
                Some(model) => {
                    // Upstream keeps an explicitly configured model and thinking
                    // option verbatim: no existence check and no default thinking.
                    candidates.push(GenerationCandidate {
                        model: Some(model.to_owned()),
                        thinking_option_id: preferred.map(ToOwned::to_owned),
                    });
                }
                None => {
                    let definition = select_default_model(models);
                    candidates.push(GenerationCandidate {
                        model: definition.map(|model| model.id.clone()),
                        // An explicit thinking option is kept verbatim so
                        // launch-time normalization and validation see it;
                        // only an omitted option takes the default model's
                        // default (upstream `resolveThinkingConfig`).
                        thinking_option_id: match preferred {
                            Some(preferred) => Some(preferred.to_owned()),
                            None => resolve_thinking_option(definition, None),
                        },
                    });
                }
            }
        }
        return dedupe(candidates);
    }

    for (model_substring, thinking_option_id) in DEFAULT_STRUCTURED_GENERATION_PROVIDERS {
        if let Some(definition) = resolve_by_model_substring(models, model_substring) {
            candidates.push(GenerationCandidate {
                model: Some(definition.id.clone()),
                thinking_option_id: resolve_thinking_option(Some(definition), *thinking_option_id),
            });
        }
    }
    if let Some(selection) = selection {
        candidates.push(resolve_selection(models, selection));
    }
    dedupe(candidates)
}

/// Upstream `resolveCurrentSelection` for Claude. An explicit model is kept
/// verbatim; otherwise the provider's default model is selected.
fn resolve_selection(
    models: &[ClaudeModelDefinition],
    selection: &GenerationCandidate,
) -> GenerationCandidate {
    let preferred = selection
        .thinking_option_id
        .as_deref()
        .filter(|id| !id.is_empty());
    if let Some(model) = selection
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return GenerationCandidate {
            model: Some(model.to_owned()),
            thinking_option_id: preferred.map(ToOwned::to_owned),
        };
    }
    let definition = select_default_model(models);
    GenerationCandidate {
        model: definition.map(|model| model.id.clone()),
        thinking_option_id: resolve_thinking_option(definition, preferred),
    }
}

fn resolve_by_model_substring<'a>(
    models: &'a [ClaudeModelDefinition],
    model_substring: &str,
) -> Option<&'a ClaudeModelDefinition> {
    let needle = model_substring.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    models.iter().find(|model| {
        model.id.to_lowercase().contains(&needle) || model.label.to_lowercase().contains(&needle)
    })
}

fn select_default_model(models: &[ClaudeModelDefinition]) -> Option<&ClaudeModelDefinition> {
    models
        .iter()
        .find(|model| model.is_default)
        .or_else(|| models.first())
}

fn resolve_thinking_option(
    model: Option<&ClaudeModelDefinition>,
    preferred_thinking_option_id: Option<&str>,
) -> Option<String> {
    let model = model?;
    if let Some(preferred) = preferred_thinking_option_id
        && model
            .thinking_options
            .as_ref()
            .is_some_and(|options| options.iter().any(|option| option.id == preferred))
    {
        return Some(preferred.to_owned());
    }
    model.default_thinking_option_id.clone()
}

fn dedupe(candidates: Vec<GenerationCandidate>) -> Vec<GenerationCandidate> {
    let mut deduped = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if !deduped.contains(&candidate) {
            deduped.push(candidate);
        }
    }
    deduped
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_agent::claude_manifest_models;
    use paseo_core::config::{
        AgentMetadataGenerationConfig, ProviderOverride, StructuredGenerationProviderConfig,
    };
    use std::collections::BTreeMap;

    fn models(version: Option<&str>) -> Vec<ClaudeModelDefinition> {
        claude_manifest_models(version, None)
    }

    fn resolve(
        agents: &AgentsConfig,
        selection: Option<&GenerationCandidate>,
    ) -> Vec<GenerationCandidate> {
        resolve_generation_candidates(agents, &models(None), selection)
    }

    fn candidate(model: Option<&str>, thinking: Option<&str>) -> GenerationCandidate {
        GenerationCandidate {
            model: model.map(str::to_owned),
            thinking_option_id: thinking.map(str::to_owned),
        }
    }

    fn manual(entries: Vec<(&str, Option<&str>, Option<&str>)>) -> AgentsConfig {
        let providers = entries
            .into_iter()
            .map(
                |(provider, model, thinking_option_id)| StructuredGenerationProviderConfig {
                    provider: provider.to_owned(),
                    model: model.map(str::to_owned),
                    thinking_option_id: thinking_option_id.map(str::to_owned),
                },
            )
            .collect();
        AgentsConfig {
            metadata_generation: Some(AgentMetadataGenerationConfig {
                providers: Some(providers),
                instructions: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn automatic_resolves_haiku_with_its_default_thinking() {
        let candidates = resolve(&AgentsConfig::default(), None);
        assert_eq!(
            candidates,
            vec![candidate(Some("claude-haiku-5-5"), Some("medium"))]
        );
    }

    #[test]
    fn automatic_uses_the_available_models_for_an_older_cli() {
        let old = models(Some("2.1.290"));
        assert!(old.iter().any(|model| model.id == "claude-haiku-4-5"));
        assert!(!old.iter().any(|model| model.id == "claude-haiku-5-5"));
        assert_eq!(
            resolve_generation_candidates(&AgentsConfig::default(), &old, None),
            vec![candidate(Some("claude-haiku-4-5"), None)]
        );
    }

    #[test]
    fn automatic_appends_selection() {
        let selection = candidate(Some("claude-opus-5-5"), Some("high"));
        let candidates = resolve(&AgentsConfig::default(), Some(&selection));
        assert_eq!(
            candidates,
            vec![
                candidate(Some("claude-haiku-5-5"), Some("medium")),
                selection,
            ]
        );
    }

    #[test]
    fn manual_keeps_configured_model_and_thinking() {
        let agents = manual(vec![("claude", Some("claude-opus-5-5"), Some("low"))]);
        assert_eq!(
            resolve(&agents, None),
            vec![candidate(Some("claude-opus-5-5"), Some("low"))]
        );
    }

    #[test]
    fn manual_keeps_configured_thinking_verbatim_for_explicit_model() {
        let agents = manual(vec![
            ("claude", Some("claude-opus-5-5"), None),
            ("claude", Some("claude-opus-5-5"), Some("bogus")),
            ("claude", Some("claude-opus-5-5"), Some("")),
        ]);
        assert_eq!(
            resolve(&agents, None),
            vec![
                candidate(Some("claude-opus-5-5"), None),
                candidate(Some("claude-opus-5-5"), Some("bogus")),
            ]
        );
    }

    #[test]
    fn manual_without_model_uses_the_default_model() {
        let agents = manual(vec![("claude", None, Some("high"))]);
        assert_eq!(
            resolve(&agents, None),
            vec![candidate(Some("claude-opus-5-5"), Some("high"))]
        );
    }

    #[test]
    fn manual_without_model_keeps_explicit_thinking_option_verbatim() {
        let agents = manual(vec![
            ("claude", None, Some("off")),
            ("claude", None, Some("bogus")),
            ("claude", None, None),
        ]);
        assert_eq!(
            resolve(&agents, None),
            vec![
                candidate(Some("claude-opus-5-5"), Some("off")),
                candidate(Some("claude-opus-5-5"), Some("bogus")),
                candidate(Some("claude-opus-5-5"), Some("medium")),
            ]
        );
    }

    #[test]
    fn manual_without_model_or_thinking_uses_the_default_model_thinking() {
        let agents = manual(vec![("claude", None, None)]);
        assert_eq!(
            resolve(&agents, None),
            vec![candidate(Some("claude-opus-5-5"), Some("medium"))]
        );
    }

    #[test]
    fn unknown_model_is_kept_verbatim_with_the_configured_thinking() {
        let agents = manual(vec![
            ("claude", Some("my-custom-model"), Some("max")),
            ("claude", Some("  my-custom-model  "), None),
        ]);
        assert_eq!(
            resolve(&agents, None),
            vec![
                candidate(Some("my-custom-model"), Some("max")),
                candidate(Some("my-custom-model"), None),
            ]
        );
    }

    #[test]
    fn non_claude_entries_are_skipped() {
        let agents = manual(vec![
            ("codex", Some("gpt-x"), None),
            ("claude", Some("claude-opus-5-5"), Some("high")),
            ("  ", None, None),
        ]);
        assert_eq!(
            resolve(&agents, None),
            vec![candidate(Some("claude-opus-5-5"), Some("high"))]
        );
    }

    #[test]
    fn duplicate_model_and_thinking_pairs_are_removed() {
        let agents = manual(vec![
            ("claude", Some("claude-opus-5-5"), Some("low")),
            ("claude", Some("claude-opus-5-5"), Some("low")),
        ]);
        assert_eq!(
            resolve(&agents, None),
            vec![candidate(Some("claude-opus-5-5"), Some("low"))]
        );
    }

    #[test]
    fn generation_selection_ignores_other_providers() {
        let claude = GenerationSelection {
            provider: "claude".into(),
            model: Some("claude-opus-5-5".into()),
            thinking_option_id: None,
        };
        assert_eq!(
            claude.candidate(),
            Some(candidate(Some("claude-opus-5-5"), None))
        );
        let other = GenerationSelection {
            provider: "codex".into(),
            model: Some("gpt-x".into()),
            thinking_option_id: None,
        };
        assert!(other.candidate().is_none());
    }

    #[test]
    fn disabled_claude_produces_no_candidates() {
        let providers = BTreeMap::from([(
            "claude".to_owned(),
            ProviderOverride {
                enabled: Some(false),
                ..Default::default()
            },
        )]);
        let automatic = AgentsConfig {
            providers: Some(providers.clone()),
            ..Default::default()
        };
        assert!(resolve(&automatic, None).is_empty());

        let mut configured = manual(vec![("claude", Some("claude-opus-5-5"), Some("low"))]);
        configured.providers = Some(providers);
        assert!(resolve(&configured, None).is_empty());
    }
}
