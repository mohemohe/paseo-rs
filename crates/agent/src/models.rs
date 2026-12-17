//! Claude model catalogue and the option → launch/control mapping, ported from
//! upstream Paseo v0.20.3 (`providers/claude/model-manifest.ts`,
//! `feature-definitions.ts` and the option resolvers in `agent.ts`).

use crate::error::ClaudeError;
use crate::launch::{
    ClaudeEffortLevel, ClaudeFlagSettings, ClaudeSessionOptions, ClaudeThinkingConfig,
    ClaudeThinkingDisplay,
};
use paseo_protocol::{AgentOptionControl, AgentSelectOption};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Thinking option id that turns thinking off (`--thinking=disabled`).
pub const CLAUDE_DISABLED_THINKING_OPTION_ID: &str = "off";
/// Legacy (< Claude Code 2.1.284) thinking option meaning xhigh + ultracode.
pub const CLAUDE_ULTRACODE_THINKING_OPTION_ID: &str = "ultracode";
/// Default effort when a manifest entry names none.
pub const CLAUDE_DEFAULT_THINKING_OPTION_ID: ClaudeEffortLevel = ClaudeEffortLevel::High;
/// First Claude Code release with the independent `ultracode` setting.
pub const CLAUDE_INDEPENDENT_ULTRACODE_MIN_VERSION: &str = "2.1.284";

const STANDARD_EFFORTS: &[ClaudeEffortLevel] = &[
    ClaudeEffortLevel::Low,
    ClaudeEffortLevel::Medium,
    ClaudeEffortLevel::High,
    ClaudeEffortLevel::Max,
];
const XHIGH_EFFORTS: &[ClaudeEffortLevel] = &[
    ClaudeEffortLevel::Low,
    ClaudeEffortLevel::Medium,
    ClaudeEffortLevel::High,
    ClaudeEffortLevel::XHigh,
    ClaudeEffortLevel::Max,
];

fn effort_label(level: ClaudeEffortLevel) -> &'static str {
    match level {
        ClaudeEffortLevel::Low => "Low",
        ClaudeEffortLevel::Medium => "Medium",
        ClaudeEffortLevel::High => "High",
        ClaudeEffortLevel::XHigh => "Extra High",
        ClaudeEffortLevel::Max => "Max",
    }
}

/// One curated Claude model (upstream `ClaudeModelManifestEntry`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeModelManifestEntry {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub label: &'static str,
    pub description: &'static str,
    pub default_priority: u8,
    pub minimum_claude_code_version: Option<&'static str>,
    pub requires_discovery: bool,
    pub context_window_max_tokens: Option<u64>,
    pub effort_levels: Option<&'static [ClaudeEffortLevel]>,
    pub default_thinking_option_id: Option<ClaudeEffortLevel>,
    pub supports_thinking_disabled: bool,
    pub supports_fast_mode: bool,
    pub legacy: bool,
}

const fn entry(
    id: &'static str,
    label: &'static str,
    description: &'static str,
) -> ClaudeModelManifestEntry {
    ClaudeModelManifestEntry {
        id,
        aliases: &[],
        label,
        description,
        default_priority: 0,
        minimum_claude_code_version: None,
        requires_discovery: false,
        context_window_max_tokens: None,
        effort_levels: None,
        default_thinking_option_id: None,
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: false,
    }
}

const ONE_MILLION: Option<u64> = Some(1_000_000);
const TWO_HUNDRED_K: Option<u64> = Some(200_000);

/// Upstream `CLAUDE_MODEL_MANIFEST`, in upstream order.
pub const CLAUDE_MODEL_MANIFEST: &[ClaudeModelManifestEntry] = &[
    ClaudeModelManifestEntry {
        default_priority: 3,
        minimum_claude_code_version: Some("2.1.280"),
        default_thinking_option_id: Some(ClaudeEffortLevel::Medium),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_fast_mode: true,
        ..entry("claude-opus-5-5", "Opus 5.5", "Opus 5.5 · Latest release")
    },
    ClaudeModelManifestEntry {
        legacy: true,
        default_priority: 2,
        minimum_claude_code_version: Some("2.1.219"),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry("claude-opus-5", "Opus 5", "Opus 5 · Previous release")
    },
    ClaudeModelManifestEntry {
        requires_discovery: true,
        minimum_claude_code_version: Some("2.1.321"),
        default_thinking_option_id: Some(ClaudeEffortLevel::Medium),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_fast_mode: true,
        ..entry(
            "claude-mythos-5-2",
            "Mythos 5.2",
            "Mythos 5.2 · Requires verified access",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        requires_discovery: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        ..entry(
            "claude-mythos-5-1",
            "Mythos 5.1",
            "Mythos 5.1 · Requires verified access",
        )
    },
    ClaudeModelManifestEntry {
        minimum_claude_code_version: Some("2.1.321"),
        default_thinking_option_id: Some(ClaudeEffortLevel::Medium),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_fast_mode: true,
        ..entry(
            "claude-fable-5-2",
            "Fable 5.2",
            "Fable 5.2 · Most powerful model",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        ..entry(
            "claude-fable-5-1",
            "Fable 5.1",
            "Fable 5.1 · Previous release",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        aliases: &["claude-fable-5[1m]"],
        minimum_claude_code_version: Some("2.1.169"),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        ..entry("claude-fable-5", "Fable 5", "Fable 5 · Previous release")
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry(
            "claude-opus-4-8[1m]",
            "Opus 4.8 1M",
            "Opus 4.8 with 1M context window",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        default_priority: 1,
        context_window_max_tokens: TWO_HUNDRED_K,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry("claude-opus-4-8", "Opus 4.8", "Opus 4.8 · Previous release")
    },
    ClaudeModelManifestEntry {
        minimum_claude_code_version: Some("2.1.284"),
        default_thinking_option_id: Some(ClaudeEffortLevel::Medium),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        ..entry(
            "claude-sonnet-5-5",
            "Sonnet 5.5",
            "Sonnet 5.5 · Best for everyday tasks",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: TWO_HUNDRED_K,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        ..entry("claude-sonnet-5", "Sonnet 5", "Sonnet 5 · Previous release")
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        ..entry(
            "claude-sonnet-5[1m]",
            "Sonnet 5 1M",
            "Sonnet 5 with 1M context window",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry(
            "claude-opus-4-7[1m]",
            "Opus 4.7 1M",
            "Opus 4.7 with 1M context window",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: TWO_HUNDRED_K,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry("claude-opus-4-7", "Opus 4.7", "Opus 4.7 · Previous release")
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(STANDARD_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry(
            "claude-opus-4-6[1m]",
            "Opus 4.6 1M",
            "Opus 4.6 with 1M context window",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: TWO_HUNDRED_K,
        effort_levels: Some(STANDARD_EFFORTS),
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        ..entry(
            "claude-opus-4-6",
            "Opus 4.6",
            "Opus 4.6 · Most capable for complex work",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(STANDARD_EFFORTS),
        supports_thinking_disabled: true,
        ..entry(
            "claude-sonnet-4-6[1m]",
            "Sonnet 4.6 1M",
            "Sonnet 4.6 with 1M context window",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: TWO_HUNDRED_K,
        effort_levels: Some(STANDARD_EFFORTS),
        supports_thinking_disabled: true,
        ..entry(
            "claude-sonnet-4-6",
            "Sonnet 4.6",
            "Sonnet 4.6 · Best for everyday tasks",
        )
    },
    ClaudeModelManifestEntry {
        minimum_claude_code_version: Some("2.1.293"),
        default_thinking_option_id: Some(ClaudeEffortLevel::Medium),
        context_window_max_tokens: ONE_MILLION,
        effort_levels: Some(XHIGH_EFFORTS),
        supports_thinking_disabled: true,
        ..entry(
            "claude-haiku-5-5",
            "Haiku 5.5",
            "Haiku 5.5 · Fastest for quick answers",
        )
    },
    ClaudeModelManifestEntry {
        legacy: true,
        context_window_max_tokens: TWO_HUNDRED_K,
        ..entry(
            "claude-haiku-4-5",
            "Haiku 4.5",
            "Haiku 4.5 · Previous release",
        )
    },
];

impl ClaudeModelManifestEntry {
    fn default_thinking(&self) -> ClaudeEffortLevel {
        self.default_thinking_option_id
            .unwrap_or(CLAUDE_DEFAULT_THINKING_OPTION_ID)
    }

    fn supports_ultracode(&self) -> bool {
        self.effort_levels
            .is_some_and(|levels| levels.contains(&ClaudeEffortLevel::XHigh))
    }
}

/// A catalogue model as upstream's `AgentModelDefinition` (provider `claude`).
#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeModelDefinition {
    pub id: String,
    pub label: String,
    pub description: String,
    pub aliases: Vec<String>,
    pub is_default: bool,
    /// `false` only for COMPAT alias rows (upstream `isSelectable: false`).
    pub is_selectable: bool,
    pub legacy: bool,
    pub context_window_max_tokens: Option<u64>,
    pub thinking_options: Option<Vec<AgentSelectOption>>,
    pub default_thinking_option_id: Option<String>,
}

/// Upstream `getClaudeManifestModels(claudeCodeVersion, discoveredModelIds)`.
pub fn claude_manifest_models(
    claude_code_version: Option<&str>,
    discovered_model_ids: Option<&BTreeSet<String>>,
) -> Vec<ClaudeModelDefinition> {
    let available = CLAUDE_MODEL_MANIFEST
        .iter()
        .filter(|model| {
            is_model_available_in_claude_code(model, claude_code_version)
                && (discovered_model_ids.is_none()
                    || !model.requires_discovery
                    || discovered_model_ids.is_some_and(|ids| ids.contains(model.id)))
        })
        .collect::<Vec<_>>();
    let mut default_model: Option<&ClaudeModelManifestEntry> = None;
    for candidate in &available {
        if candidate.default_priority > default_model.map_or(0, |model| model.default_priority) {
            default_model = Some(candidate);
        }
    }
    let independent_ultracode = supports_independent_claude_ultracode(claude_code_version);

    let mut definitions = Vec::new();
    for model in available {
        let thinking_options = build_thinking_options(
            model.effort_levels,
            model.supports_thinking_disabled,
            model.default_thinking(),
            independent_ultracode,
        );
        let is_default = default_model.is_some_and(|default| default.id == model.id);
        let definition = ClaudeModelDefinition {
            id: model.id.to_string(),
            label: model.label.to_string(),
            description: model.description.to_string(),
            aliases: model
                .aliases
                .iter()
                .map(|alias| alias.to_string())
                .collect(),
            is_default,
            is_selectable: true,
            legacy: !is_default && model.legacy,
            context_window_max_tokens: model.context_window_max_tokens,
            default_thinking_option_id: thinking_options
                .as_ref()
                .map(|_| model.default_thinking().as_str().to_string()),
            thinking_options,
        };
        let aliases = definition.aliases.clone();
        definitions.push(definition.clone());
        for alias in aliases {
            definitions.push(ClaudeModelDefinition {
                id: alias,
                aliases: Vec::new(),
                is_default: false,
                is_selectable: false,
                ..definition.clone()
            });
        }
    }
    definitions
}

impl ClaudeModelDefinition {
    /// Resolve omitted thinking options for settings and provider profile models.
    pub fn configured_thinking_options(id: &str) -> Option<Vec<AgentSelectOption>> {
        if let Some(model) =
            normalize_claude_manifest_model_id(Some(id)).and_then(|id| manifest_entry(&id))
        {
            return build_thinking_options(
                model.effort_levels,
                model.supports_thinking_disabled,
                model.default_thinking(),
                supports_independent_claude_ultracode(None),
            );
        }
        build_thinking_options(
            Some(STANDARD_EFFORTS),
            false,
            CLAUDE_DEFAULT_THINKING_OPTION_ID,
            false,
        )
    }

    /// Upstream getClaudeModelsWithSettings, with file I/O handled by the caller.
    pub fn with_settings(
        version: Option<&str>,
        discovered: Option<&BTreeSet<String>>,
        settings: &Value,
    ) -> Vec<Self> {
        let mut models = claude_manifest_models(version, discovered);
        let mut manifest = None;
        for key in [
            "model",
            "env.ANTHROPIC_MODEL",
            "env.ANTHROPIC_SMALL_FAST_MODEL",
            "env.ANTHROPIC_DEFAULT_FABLE_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL",
        ] {
            let value = match key.strip_prefix("env.") {
                Some(name) => &settings["env"][name],
                None => &settings[key],
            };
            let Some(id) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let description = format!("From Claude settings.json {key}");
            if let Some(existing) = models.iter_mut().find(|m| m.id == id) {
                if !existing.is_selectable {
                    existing.is_selectable = true;
                    existing.label = id.into();
                    existing.description = description;
                }
                continue;
            }
            let known = manifest
                .get_or_insert_with(|| claude_manifest_models(version, None))
                .iter()
                .find(|m| m.id == id);
            let mut model = known.cloned().unwrap_or_else(|| Self {
                id: id.into(),
                label: String::new(),
                description: String::new(),
                aliases: vec![],
                is_default: false,
                is_selectable: true,
                legacy: false,
                context_window_max_tokens: None,
                thinking_options: Self::configured_thinking_options(id),
                default_thinking_option_id: None,
            });
            model.label = id.into();
            model.description = description;
            models.push(model);
        }
        models
    }
}

fn build_thinking_options(
    effort_levels: Option<&'static [ClaudeEffortLevel]>,
    supports_thinking_disabled: bool,
    default_thinking_option_id: ClaudeEffortLevel,
    independent_ultracode: bool,
) -> Option<Vec<AgentSelectOption>> {
    let effort_levels = effort_levels?;
    let mut options = Vec::new();
    if supports_thinking_disabled {
        options.push(select_option(CLAUDE_DISABLED_THINKING_OPTION_ID, "Off"));
    }
    for level in effort_levels {
        let mut option = select_option(level.as_str(), effort_label(*level));
        if *level == default_thinking_option_id {
            option.is_default = Some(true);
        }
        if independent_ultracode && *level == ClaudeEffortLevel::XHigh {
            option.metadata = Some(BTreeMap::from([(
                "replacesThinkingOptionId".to_string(),
                Value::String(CLAUDE_ULTRACODE_THINKING_OPTION_ID.to_string()),
            )]));
        }
        options.push(option);
    }
    if !independent_ultracode && effort_levels.contains(&ClaudeEffortLevel::XHigh) {
        options.push(select_option(
            CLAUDE_ULTRACODE_THINKING_OPTION_ID,
            "Ultra Code",
        ));
    }
    Some(options)
}

fn select_option(id: &str, label: &str) -> AgentSelectOption {
    AgentSelectOption {
        id: id.to_string(),
        label: label.to_string(),
        description: None,
        is_default: None,
        metadata: None,
    }
}

fn is_model_available_in_claude_code(
    model: &ClaudeModelManifestEntry,
    claude_code_version: Option<&str>,
) -> bool {
    match (model.minimum_claude_code_version, claude_code_version) {
        (Some(minimum), Some(version)) => compare_versions(version, minimum) >= 0,
        _ => true,
    }
}

/// Upstream `compareVersions`: an unparsable side compares as older (-1).
fn compare_versions(left: &str, right: &str) -> i64 {
    let (Some(left), Some(right)) = (
        parse_claude_code_version(left),
        parse_claude_code_version(right),
    ) else {
        return -1;
    };
    for index in 0..3 {
        let difference = i64::from(left[index]) - i64::from(right[index]);
        if difference != 0 {
            return difference;
        }
    }
    0
}

/// Upstream `parseClaudeCodeVersion`: the first `\b\d+.\d+.\d+` followed by
/// ` (Claude Code)`, else the first `\b\d+.\d+.\d+\b`.
pub fn parse_claude_code_version(value: &str) -> Option<[u32; 3]> {
    let lower = value.to_ascii_lowercase();
    let triples = version_triples(value);
    triples
        .iter()
        .find(|(_, end, _)| {
            let rest = &lower[*end..];
            rest.starts_with(char::is_whitespace) && rest.trim_start().starts_with("(claude code)")
        })
        .or_else(|| triples.iter().find(|(_, _, word_boundary)| *word_boundary))
        .map(|(triple, _, _)| *triple)
}

/// The `\b\d+.\d+.\d+` triple starting at each word-boundary digit, with the
/// byte offset where it ends and whether a word boundary follows it.
fn version_triples(value: &str) -> Vec<([u32; 3], usize, bool)> {
    let bytes = value.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut output = Vec::new();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() || (start > 0 && is_word(bytes[start - 1])) {
            continue;
        }
        let mut parts = [0_u32; 3];
        let mut cursor = start;
        let mut matched = true;
        for (index, part) in parts.iter_mut().enumerate() {
            let digits_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor == digits_start {
                matched = false;
                break;
            }
            *part = value[digits_start..cursor].parse().unwrap_or(u32::MAX);
            if index < 2 {
                if cursor < bytes.len() && bytes[cursor] == b'.' {
                    cursor += 1;
                } else {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            let word_boundary = cursor == bytes.len() || !is_word(bytes[cursor]);
            output.push((parts, cursor, word_boundary));
        }
    }
    output
}

/// Upstream `supportsIndependentClaudeUltracode`: unknown versions count as new.
pub fn supports_independent_claude_ultracode(claude_code_version: Option<&str>) -> bool {
    claude_code_version.is_none_or(|version| {
        compare_versions(version, CLAUDE_INDEPENDENT_ULTRACODE_MIN_VERSION) >= 0
    })
}

fn manifest_entry(id: &str) -> Option<&'static ClaudeModelManifestEntry> {
    CLAUDE_MODEL_MANIFEST.iter().find(|model| model.id == id)
}

/// Upstream `claudeManifestModelSupportsFastMode` / `claudeModelSupportsFastMode`.
pub fn claude_model_supports_fast_mode(model_id: Option<&str>) -> bool {
    normalize_claude_manifest_model_id(model_id)
        .and_then(|id| manifest_entry(&id))
        .is_some_and(|model| model.supports_fast_mode)
}

/// Upstream `claudeManifestModelSupportsUltracode`: the model's efforts include xhigh.
pub fn claude_model_supports_ultracode(model_id: Option<&str>) -> bool {
    normalize_claude_runtime_model_id(model_id)
        .and_then(|id| manifest_entry(&id))
        .is_some_and(ClaudeModelManifestEntry::supports_ultracode)
}

/// Upstream `resolveClaudeDisabledThinkingForModel`: whether `off` is
/// available, and the model's default effort to fall back to otherwise.
pub fn resolve_claude_disabled_thinking_for_model(
    model_id: Option<&str>,
) -> (bool, Option<ClaudeEffortLevel>) {
    let model = normalize_claude_manifest_model_id(model_id).and_then(|id| manifest_entry(&id));
    (
        model.is_some_and(|model| model.supports_thinking_disabled),
        model
            .filter(|model| model.effort_levels.is_some())
            .map(ClaudeModelManifestEntry::default_thinking),
    )
}

/// Upstream `getClaudeContextWindowMaxTokens`.
pub fn claude_context_window_max_tokens(model_id: Option<&str>) -> Option<u64> {
    if model_id.is_some_and(|id| id.trim().to_ascii_lowercase().ends_with("[1m]")) {
        return Some(1_000_000);
    }
    normalize_claude_runtime_model_id(model_id)
        .and_then(|id| manifest_entry(&id))
        .and_then(|model| model.context_window_max_tokens)
}

/// Upstream `buildClaudeControls(modelId, independentUltracode)`: the Fast
/// and Ultracode toggles the composer shows for this model.
pub fn claude_option_controls(
    model_id: Option<&str>,
    independent_ultracode: bool,
) -> Vec<AgentOptionControl> {
    let mut controls = Vec::new();
    if claude_model_supports_fast_mode(model_id) {
        controls.push(AgentOptionControl::Toggle {
            key: "fast_mode".to_string(),
            label: "Fast".to_string(),
            description: Some("Lower latency responses at higher token cost".to_string()),
            tooltip: Some("Toggle fast mode".to_string()),
            icon: Some("zap".to_string()),
            default_value: None,
        });
    }
    if independent_ultracode && claude_model_supports_ultracode(model_id) {
        controls.push(AgentOptionControl::Toggle {
            key: "ultracode".to_string(),
            label: "Ultracode".to_string(),
            description: Some("Let Claude plan workflows for substantive tasks".to_string()),
            tooltip: None,
            icon: Some("Workflow".to_string()),
            default_value: None,
        });
    }
    controls
}

const FAMILIES: [&str; 5] = ["mythos", "fable", "opus", "sonnet", "haiku"];

/// Upstream `normalizeClaudeManifestModelId`: a manifest id, or a
/// first-party spelling of one (`opus-4.8`, `claude-sonnet-4-6-20250101`,
/// `claude-opus-4-8[1m]` …).
pub fn normalize_claude_manifest_model_id(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if manifest_entry(trimmed).is_some() {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let one_million = lower.contains("[1m]");
    if let Some((family, major)) =
        match_anchored(&lower, false).map(|(family, major, _)| (family, major))
    {
        return candidate_id(family, &major, None, one_million);
    }
    let (family, major, minor) = match_anchored(&lower, true)?;
    candidate_id(family, &major, minor.as_deref(), one_million)
}

/// Upstream `normalizeClaudeRuntimeModelId`: also finds a `claude-<family>-…`
/// id inside a provider-prefixed runtime string (e.g. a Bedrock id).
pub fn normalize_claude_runtime_model_id(value: Option<&str>) -> Option<String> {
    if let Some(id) = normalize_claude_manifest_model_id(value) {
        return Some(id);
    }
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let one_million = lower.contains("[1m]");
    if let Some((family, major, minor)) = search_unanchored(&lower, true)
        && let Some(id) = candidate_id(family, &major, minor.as_deref(), one_million)
    {
        return Some(id);
    }
    let (family, major, _) = search_unanchored(&lower, false)?;
    candidate_id(family, &major, None, one_million)
}

fn candidate_id(
    family: &str,
    major: &str,
    minor: Option<&str>,
    one_million: bool,
) -> Option<String> {
    let base = match minor {
        Some(minor) => format!("claude-{family}-{major}-{minor}"),
        None => format!("claude-{family}-{major}"),
    };
    let suffixed = format!("{base}{}", if one_million { "[1m]" } else { "" });
    [suffixed, base]
        .into_iter()
        .find(|candidate| manifest_entry(candidate).is_some())
}

fn strip_separator(value: &str) -> Option<&str> {
    value
        .strip_prefix('-')
        .or_else(|| value.strip_prefix('_'))
        .or_else(|| value.strip_prefix(' '))
}

fn strip_separators(value: &str) -> Option<&str> {
    let stripped = value.trim_start_matches(['-', '_', ' ']);
    (stripped.len() < value.len()).then_some(stripped)
}

fn take_digits(value: &str) -> Option<(&str, &str)> {
    let end = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    (end > 0).then(|| value.split_at(end))
}

fn take_family(value: &str) -> Option<(&'static str, &str)> {
    FAMILIES
        .into_iter()
        .find_map(|family| value.strip_prefix(family).map(|rest| (family, rest)))
}

/// `<family>[-_ ]+<major>` and, when `with_minor`, `[-.]<minor>`.
fn take_family_version(
    value: &str,
    with_minor: bool,
) -> Option<(&'static str, String, Option<String>, &str)> {
    let (family, rest) = take_family(value)?;
    let rest = strip_separators(rest)?;
    let (major, rest) = take_digits(rest)?;
    if !with_minor {
        return Some((family, major.to_string(), None, rest));
    }
    let rest = rest.strip_prefix('-').or_else(|| rest.strip_prefix('.'))?;
    let (minor, rest) = take_digits(rest)?;
    Some((family, major.to_string(), Some(minor.to_string()), rest))
}

/// `(?:\[1m\])?(?:[-_ ]+\d{8})?(?:\[1m\])?$`, trying each optional group.
fn anchored_tail_matches(value: &str) -> bool {
    let first = [value.strip_prefix("[1m]"), Some(value)];
    first.into_iter().flatten().any(|rest| {
        let dated = strip_separators(rest)
            .and_then(take_digits)
            .filter(|(digits, _)| digits.len() == 8)
            .map(|(_, tail)| tail);
        [dated, Some(rest)]
            .into_iter()
            .flatten()
            .any(|rest| rest.is_empty() || rest == "[1m]")
    })
}

/// `^(?:claude[-_ ])?(family)[-_ ]+(\d+)([-.](\d+))?<tail>$` (case-folded input).
fn match_anchored(lower: &str, with_minor: bool) -> Option<(&'static str, String, Option<String>)> {
    let starts = [
        lower.strip_prefix("claude").and_then(strip_separator),
        Some(lower),
    ];
    starts.into_iter().flatten().find_map(|start| {
        let (family, major, minor, rest) = take_family_version(start, with_minor)?;
        anchored_tail_matches(rest).then_some((family, major, minor))
    })
}

/// Unanchored `claude[-_ ](family)[-_ ]+(\d+)([-.](\d+))?` (case-folded input).
fn search_unanchored(
    lower: &str,
    with_minor: bool,
) -> Option<(&'static str, String, Option<String>)> {
    lower.match_indices("claude").find_map(|(index, _)| {
        let rest = strip_separator(&lower[index + "claude".len()..])?;
        let (family, major, minor, _) = take_family_version(rest, with_minor)?;
        Some((family, major, minor))
    })
}

/// Upstream `resolveThinkingConfig` ignores thinking option ids it does not
/// recognize and launches without thinking or effort. Generation paths use
/// this to drop unknown ids before [`ClaudeModelSettings::apply_to_launch`].
/// `off` is kept so an unsupported model still fails validation as upstream.
pub fn normalize_generation_thinking_option_id(value: Option<&str>) -> Option<&str> {
    let value = value.filter(|id| !id.is_empty() && *id != "default")?;
    (value == CLAUDE_DISABLED_THINKING_OPTION_ID
        || value == CLAUDE_ULTRACODE_THINKING_OPTION_ID
        || ClaudeEffortLevel::parse(value).is_some())
    .then_some(value)
}

/// A Claude agent's model/thinking/option state, resolved to SDK launch
/// options and live flag settings the way upstream's Claude provider does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeModelSettings {
    pub model: Option<String>,
    /// Thinking option id: `off`, an effort level, legacy `ultracode`, or
    /// `default`/none for Claude Code's own default.
    pub thinking_option_id: Option<String>,
    /// `providerOptions.fast_mode`.
    pub fast_mode: Option<bool>,
    /// `providerOptions.ultracode` (`None` inherits Claude's default).
    pub ultracode: Option<bool>,
    /// Claude Code ≥ 2.1.284 (see [`supports_independent_claude_ultracode`]).
    pub independent_ultracode: bool,
}

impl ClaudeModelSettings {
    fn thinking_option(&self) -> Option<&str> {
        self.thinking_option_id
            .as_deref()
            .filter(|id| !id.is_empty() && *id != "default")
    }

    /// Upstream `assertClaudeThinkingOptionSupported` plus the
    /// `isClaudeThinkingOption` check of `setThinkingOption`.
    pub fn validate_thinking_option(&self) -> Result<(), ClaudeError> {
        let Some(option) = self.thinking_option() else {
            return Ok(());
        };
        if option == CLAUDE_DISABLED_THINKING_OPTION_ID {
            if !resolve_claude_disabled_thinking_for_model(self.model.as_deref()).0 {
                return Err(ClaudeError::Unsupported {
                    feature: "thinking.off",
                    reason: format!(
                        "Thinking option '{option}' is not available for model '{}'",
                        self.model.as_deref().unwrap_or("default")
                    ),
                });
            }
            return Ok(());
        }
        if option == CLAUDE_ULTRACODE_THINKING_OPTION_ID
            || ClaudeEffortLevel::parse(option).is_some()
        {
            return Ok(());
        }
        Err(ClaudeError::InvalidState {
            expected: "a Claude thinking option (off, low, medium, high, xhigh, max, ultracode)",
            actual: format!("Unknown thinking option: {option}"),
        })
    }

    /// Upstream `resolveThinkingConfig`: the SDK `thinking` and `effort` options.
    pub fn resolve_thinking(
        &self,
    ) -> Result<(Option<ClaudeThinkingConfig>, Option<ClaudeEffortLevel>), ClaudeError> {
        self.validate_thinking_option()?;
        let adaptive = ClaudeThinkingConfig::Adaptive {
            display: Some(ClaudeThinkingDisplay::Summarized),
        };
        Ok(match self.thinking_option() {
            Some(CLAUDE_DISABLED_THINKING_OPTION_ID) => {
                (Some(ClaudeThinkingConfig::Disabled), None)
            }
            Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID) => {
                (Some(adaptive), Some(ClaudeEffortLevel::XHigh))
            }
            Some(option) => match ClaudeEffortLevel::parse(option) {
                Some(level) => (Some(adaptive), Some(level)),
                None => (None, None),
            },
            None => (None, None),
        })
    }

    /// Upstream `resolveFastModeSetting`: `None` when the model has no fast mode.
    pub fn fast_mode_setting(&self) -> Option<bool> {
        claude_model_supports_fast_mode(self.model.as_deref())
            .then_some(self.fast_mode == Some(true))
    }

    /// Upstream `resolveUltracodeSetting`.
    pub fn ultracode_setting(&self) -> Option<bool> {
        let thinking = self.thinking_option();
        if !self.independent_ultracode {
            if thinking == Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID) {
                return Some(true);
            }
            return self
                .ultracode
                .map(|ultracode| ultracode && thinking == Some("xhigh"));
        }
        let ultracode = self.ultracode?;
        if thinking == Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID) {
            return Some(ultracode);
        }
        Some(ultracode && claude_model_supports_ultracode(self.model.as_deref()))
    }

    /// The `{fastMode?, ultracode?}` flag settings upstream folds into the
    /// SDK `settings` option at launch (`buildSettingsOptions`) and applies
    /// again with `apply_flag_settings` right after the query starts.
    pub fn launch_flag_settings(&self) -> ClaudeFlagSettings {
        ClaudeFlagSettings {
            effort_level: None,
            fast_mode: self.fast_mode_setting(),
            ultracode: self.ultracode_setting(),
        }
    }

    /// The post-launch `apply_flag_settings` upstream sends after starting a
    /// query (`ultracode` only with the independent setting). `None` when
    /// there is nothing to apply.
    pub fn post_launch_flag_settings(&self) -> Option<ClaudeFlagSettings> {
        let settings = ClaudeFlagSettings {
            effort_level: None,
            fast_mode: self.fast_mode_setting(),
            ultracode: if self.independent_ultracode {
                self.ultracode_setting()
            } else {
                None
            },
        };
        (!settings.is_empty()).then_some(settings)
    }

    /// Fill the model, thinking, effort and flag-settings launch options of
    /// `options` exactly as upstream's `buildOptions` passes them to the SDK.
    pub fn apply_to_launch(&self, options: &mut ClaudeSessionOptions) -> Result<(), ClaudeError> {
        let (thinking, effort) = self.resolve_thinking()?;
        options.model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToOwned::to_owned);
        options.thinking = thinking;
        options.effort = effort;
        options.settings = self.launch_flag_settings();
        Ok(())
    }

    /// Upstream `applyEffortToRunningQuery`: the `apply_flag_settings` that
    /// moves a running process from `previous_thinking_option_id` to this
    /// settings' thinking option, or `None` when the move needs a relaunch
    /// (to/from `off`, legacy `ultracode`, or the default).
    pub fn live_effort_flag_settings(
        &self,
        previous_thinking_option_id: Option<&str>,
    ) -> Option<ClaudeFlagSettings> {
        let previous = if self.independent_ultracode
            && previous_thinking_option_id == Some(CLAUDE_ULTRACODE_THINKING_OPTION_ID)
        {
            Some("xhigh")
        } else {
            previous_thinking_option_id
        };
        previous.and_then(ClaudeEffortLevel::parse)?;
        let effort = self
            .thinking_option_id
            .as_deref()
            .and_then(ClaudeEffortLevel::parse)?;
        Some(ClaudeFlagSettings {
            effort_level: Some(effort),
            fast_mode: None,
            ultracode: self.ultracode_setting(),
        })
    }

    /// Upstream `applyOptions` for the live keys `fast_mode` and `ultracode`:
    /// validates the change against `self` (the current state) and returns
    /// the `apply_flag_settings` to send, or `None` when nothing changes.
    /// `running` mirrors upstream's "a query is running" checks.
    pub fn live_option_flag_settings(
        &self,
        next_fast_mode: Option<bool>,
        next_ultracode: Option<bool>,
        running: bool,
    ) -> Result<Option<ClaudeFlagSettings>, ClaudeError> {
        let model = self.model.as_deref().unwrap_or("default");
        if next_fast_mode == Some(true) && !claude_model_supports_fast_mode(self.model.as_deref()) {
            return Err(ClaudeError::Unsupported {
                feature: "fast_mode",
                reason: format!("Claude fast mode is not available for model '{model}'"),
            });
        }
        let fast_mode_changed = (next_fast_mode == Some(true)) != (self.fast_mode == Some(true));
        let ultracode_changed = next_ultracode != self.ultracode;
        if ultracode_changed {
            if !self.independent_ultracode {
                return Err(ClaudeError::Unsupported {
                    feature: "ultracode",
                    reason: "The Ultracode toggle requires Claude Code 2.1.284 or later"
                        .to_string(),
                });
            }
            if running && next_ultracode.is_none() {
                return Err(ClaudeError::Unsupported {
                    feature: "ultracode",
                    reason: "Close the agent to reset Ultracode to Claude's default".to_string(),
                });
            }
            if next_ultracode == Some(true)
                && !claude_model_supports_ultracode(self.model.as_deref())
            {
                return Err(ClaudeError::Unsupported {
                    feature: "ultracode",
                    reason: format!("Claude Ultracode is not available for model '{model}'"),
                });
            }
        }
        if !fast_mode_changed && !ultracode_changed {
            return Ok(None);
        }
        Ok(Some(ClaudeFlagSettings {
            effort_level: None,
            fast_mode: fast_mode_changed.then_some(next_fast_mode == Some(true)),
            ultracode: ultracode_changed.then_some(next_ultracode.unwrap_or(false)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_models_preserve_order_metadata_and_first_source() {
        let ids = BTreeSet::new();
        let base = claude_manifest_models(None, Some(&ids));
        assert_eq!(
            ClaudeModelDefinition::with_settings(None, Some(&ids), &Value::Null),
            base
        );
        let settings = serde_json::json!({"model":" local ", "env":{
            "ANTHROPIC_MODEL":"local", "ANTHROPIC_SMALL_FAST_MODEL":false,
            "ANTHROPIC_DEFAULT_FABLE_MODEL":"claude-fable-5[1m]",
            "ANTHROPIC_DEFAULT_OPUS_MODEL":"claude-opus-5-5",
            "ANTHROPIC_DEFAULT_SONNET_MODEL":"claude-mythos-5-2",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL":"   "
        }});
        let models = ClaudeModelDefinition::with_settings(None, Some(&ids), &settings);
        assert_eq!(models.len(), base.len() + 2);
        assert_eq!(models[0], base[0]);
        let alias = models
            .iter()
            .find(|m| m.id == "claude-fable-5[1m]")
            .unwrap();
        assert!(alias.is_selectable && alias.legacy);
        assert_eq!(alias.label, alias.id);
        assert_eq!(
            alias.description,
            "From Claude settings.json env.ANTHROPIC_DEFAULT_FABLE_MODEL"
        );
        let local = &models[base.len()];
        assert_eq!(local.description, "From Claude settings.json model");
        assert_eq!(local.id, "local");
        assert_eq!(local.thinking_options.as_ref().unwrap().len(), 4);
        let mythos = models.last().unwrap();
        assert_eq!(mythos.id, "claude-mythos-5-2");
        assert_eq!(mythos.default_thinking_option_id.as_deref(), Some("medium"));
        assert_eq!(mythos.context_window_max_tokens, Some(1_000_000));
    }

    #[test]
    fn manifest_default_is_opus_5_5_and_alias_rows_are_not_selectable() {
        let models = claude_manifest_models(None, None);
        let defaults = models
            .iter()
            .filter(|model| model.is_default)
            .collect::<Vec<_>>();
        assert_eq!(defaults.len(), 1);
        assert_eq!(defaults[0].id, "claude-opus-5-5");
        assert_eq!(
            defaults[0].default_thinking_option_id.as_deref(),
            Some("medium")
        );
        let options = defaults[0]
            .thinking_options
            .as_ref()
            .expect("thinking options");
        assert_eq!(
            options
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>(),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(options[3].label, "Extra High");
        assert_eq!(
            options[3]
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("replacesThinkingOptionId")),
            Some(&Value::String("ultracode".to_string()))
        );
        let alias = models
            .iter()
            .find(|model| model.id == "claude-fable-5[1m]")
            .expect("alias row");
        assert!(!alias.is_selectable);
        assert!(alias.legacy);
        let haiku_45 = models
            .iter()
            .find(|model| model.id == "claude-haiku-4-5")
            .expect("haiku");
        assert!(haiku_45.thinking_options.is_none());
        let haiku = models
            .iter()
            .find(|model| model.id == "claude-haiku-5-5")
            .expect("haiku 5.5");
        assert_eq!(
            haiku.thinking_options.as_ref().expect("options")[0].id,
            "off"
        );
    }

    #[test]
    fn manifest_respects_versions_and_discovery() {
        let old = claude_manifest_models(Some("2.1.200"), None);
        assert!(!old.iter().any(|model| model.id == "claude-opus-5-5"));
        let default = old.iter().find(|model| model.is_default).expect("default");
        assert_eq!(default.id, "claude-opus-4-8");
        assert!(!default.legacy);
        let opus_legacy = old
            .iter()
            .find(|model| model.id == "claude-opus-4-8")
            .and_then(|model| model.thinking_options.as_ref())
            .expect("options");
        assert_eq!(
            opus_legacy.last().map(|option| option.id.as_str()),
            Some("ultracode")
        );

        let discovered = BTreeSet::new();
        let filtered = claude_manifest_models(Some("2.1.341"), Some(&discovered));
        assert!(!filtered.iter().any(|model| model.id == "claude-mythos-5-2"));
        let discovered = BTreeSet::from(["claude-mythos-5-2".to_string()]);
        let filtered = claude_manifest_models(Some("2.1.341"), Some(&discovered));
        assert!(filtered.iter().any(|model| model.id == "claude-mythos-5-2"));
    }

    #[test]
    fn version_parsing_matches_upstream() {
        assert_eq!(
            parse_claude_code_version("2.1.341 (Claude Code)"),
            Some([2, 1, 341])
        );
        assert_eq!(
            parse_claude_code_version("v1.2.3 then 4.5.6 (Claude Code)"),
            Some([4, 5, 6])
        );
        assert_eq!(parse_claude_code_version("x9.9.9 1.0.0"), Some([1, 0, 0]));
        assert_eq!(
            parse_claude_code_version("1.2.3.4 (Claude Code)"),
            Some([2, 3, 4])
        );
        assert_eq!(parse_claude_code_version("1.2.3a 4.5.6"), Some([4, 5, 6]));
        assert_eq!(parse_claude_code_version("nope"), None);
        assert!(supports_independent_claude_ultracode(None));
        assert!(supports_independent_claude_ultracode(Some("2.1.284")));
        assert!(!supports_independent_claude_ultracode(Some("2.1.283")));
        assert!(!supports_independent_claude_ultracode(Some("garbage")));
    }

    #[test]
    fn model_ids_normalize_like_upstream() {
        let manifest = |value: &str| normalize_claude_manifest_model_id(Some(value));
        let runtime = |value: &str| normalize_claude_runtime_model_id(Some(value));
        assert_eq!(
            manifest("claude-opus-5-5").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(manifest("opus-4.8").as_deref(), Some("claude-opus-4-8"));
        assert_eq!(
            manifest("Claude Sonnet 4-6").as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(
            manifest("claude-opus-4-8[1m]").as_deref(),
            Some("claude-opus-4-8[1m]")
        );
        assert_eq!(
            manifest("claude-sonnet-4-6-20250101").as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(
            manifest("claude-fable-5[1m]").as_deref(),
            Some("claude-fable-5")
        );
        assert_eq!(manifest("claude-opus-5").as_deref(), Some("claude-opus-5"));
        assert_eq!(
            manifest("opus-5-20250101").as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(manifest("claude-opus-4-20250101"), None);
        assert_eq!(manifest("gpt-5"), None);
        assert_eq!(manifest("  "), None);
        assert_eq!(
            runtime("us.anthropic.claude-opus-4-6-v1:0").as_deref(),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            runtime("bedrock/claude-opus-5-5[1m]").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            runtime("vertex/claude-opus-5@x").as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(runtime("glm-4.6"), None);
    }

    #[test]
    fn capabilities_and_controls_follow_manifest() {
        assert!(claude_model_supports_fast_mode(Some("claude-opus-5-5")));
        assert!(!claude_model_supports_fast_mode(Some("claude-sonnet-5-5")));
        assert!(!claude_model_supports_fast_mode(None));
        assert!(claude_model_supports_ultracode(Some("claude-sonnet-5-5")));
        assert!(!claude_model_supports_ultracode(Some("claude-opus-4-6")));
        assert_eq!(
            resolve_claude_disabled_thinking_for_model(Some("claude-opus-5-5")),
            (false, Some(ClaudeEffortLevel::Medium))
        );
        assert_eq!(
            resolve_claude_disabled_thinking_for_model(Some("claude-opus-4-8")),
            (true, Some(ClaudeEffortLevel::High))
        );
        assert_eq!(
            claude_context_window_max_tokens(Some("claude-opus-4-8")),
            Some(200_000)
        );
        assert_eq!(
            claude_context_window_max_tokens(Some("custom[1m]")),
            Some(1_000_000)
        );

        let keys = |controls: Vec<AgentOptionControl>| {
            controls
                .into_iter()
                .map(|control| match control {
                    AgentOptionControl::Toggle { key, .. }
                    | AgentOptionControl::Select { key, .. } => key,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(claude_option_controls(Some("claude-opus-5-5"), true)),
            ["fast_mode", "ultracode"]
        );
        assert_eq!(
            keys(claude_option_controls(Some("claude-opus-5-5"), false)),
            ["fast_mode"]
        );
        assert_eq!(
            keys(claude_option_controls(Some("claude-haiku-4-5"), true)),
            Vec::<String>::new()
        );
        let json = serde_json::to_value(claude_option_controls(Some("claude-opus-5-5"), true))
            .expect("json");
        assert_eq!(
            json[0],
            serde_json::json!({"type":"toggle","key":"fast_mode","label":"Fast","description":"Lower latency responses at higher token cost","tooltip":"Toggle fast mode","icon":"zap"})
        );
        assert_eq!(
            json[1],
            serde_json::json!({"type":"toggle","key":"ultracode","label":"Ultracode","description":"Let Claude plan workflows for substantive tasks","icon":"Workflow"})
        );
    }

    fn settings(model: &str, thinking: Option<&str>) -> ClaudeModelSettings {
        ClaudeModelSettings {
            model: Some(model.to_string()),
            thinking_option_id: thinking.map(ToOwned::to_owned),
            independent_ultracode: true,
            ..ClaudeModelSettings::default()
        }
    }

    #[test]
    fn thinking_resolution_matches_upstream_launch_mapping() {
        let adaptive = Some(ClaudeThinkingConfig::Adaptive {
            display: Some(ClaudeThinkingDisplay::Summarized),
        });
        assert_eq!(
            settings("claude-opus-5-5", Some("high"))
                .resolve_thinking()
                .expect("high"),
            (adaptive, Some(ClaudeEffortLevel::High))
        );
        assert_eq!(
            settings("claude-opus-5-5", Some("ultracode"))
                .resolve_thinking()
                .expect("ultracode"),
            (adaptive, Some(ClaudeEffortLevel::XHigh))
        );
        assert_eq!(
            settings("claude-opus-4-8", Some("off"))
                .resolve_thinking()
                .expect("off"),
            (Some(ClaudeThinkingConfig::Disabled), None)
        );
        assert_eq!(
            settings("claude-opus-5-5", Some("default"))
                .resolve_thinking()
                .expect("default"),
            (None, None)
        );
        assert!(matches!(
            settings("claude-opus-5-5", Some("off")).resolve_thinking(),
            Err(ClaudeError::Unsupported {
                feature: "thinking.off",
                ..
            })
        ));
        assert!(matches!(
            settings("claude-opus-5-5", Some("turbo")).resolve_thinking(),
            Err(ClaudeError::InvalidState { .. })
        ));
    }

    #[test]
    fn launch_options_fold_fast_and_ultracode_into_settings() {
        let mut model = settings("claude-opus-5-5", Some("max"));
        model.fast_mode = Some(true);
        model.ultracode = Some(true);
        let mut options = ClaudeSessionOptions::default();
        model.apply_to_launch(&mut options).expect("launch");
        assert_eq!(options.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(options.effort, Some(ClaudeEffortLevel::Max));
        assert_eq!(
            options.settings,
            ClaudeFlagSettings {
                effort_level: None,
                fast_mode: Some(true),
                ultracode: Some(true)
            }
        );
        assert_eq!(model.post_launch_flag_settings(), Some(options.settings));

        // No fast mode on Sonnet 5.5: the key is omitted, not sent as false.
        let mut sonnet = settings("claude-sonnet-5-5", None);
        sonnet.fast_mode = Some(true);
        assert_eq!(sonnet.launch_flag_settings(), ClaudeFlagSettings::default());
        assert_eq!(sonnet.post_launch_flag_settings(), None);

        // Fast-capable model with fast off still states fastMode:false.
        let opus = settings("claude-opus-5-5", None);
        assert_eq!(opus.launch_flag_settings().fast_mode, Some(false));

        // Ultracode on a model without xhigh resolves to false.
        let mut old_opus = settings("claude-opus-4-6", Some("high"));
        old_opus.ultracode = Some(true);
        assert_eq!(old_opus.ultracode_setting(), Some(false));

        // Legacy Claude Code: ultracode rides on the xhigh effort only.
        let mut legacy = settings("claude-opus-4-8", Some("xhigh"));
        legacy.independent_ultracode = false;
        legacy.ultracode = Some(true);
        assert_eq!(legacy.ultracode_setting(), Some(true));
        assert_eq!(
            legacy.post_launch_flag_settings().and_then(|s| s.ultracode),
            None
        );
        legacy.thinking_option_id = Some("ultracode".to_string());
        legacy.ultracode = None;
        assert_eq!(legacy.ultracode_setting(), Some(true));
    }

    #[test]
    fn live_effort_changes_only_between_effort_levels() {
        let mut next = settings("claude-opus-5-5", Some("high"));
        assert_eq!(
            next.live_effort_flag_settings(Some("medium")),
            Some(ClaudeFlagSettings {
                effort_level: Some(ClaudeEffortLevel::High),
                fast_mode: None,
                ultracode: None
            })
        );
        next.ultracode = Some(true);
        assert_eq!(
            next.live_effort_flag_settings(Some("ultracode"))
                .and_then(|s| s.ultracode),
            Some(true)
        );
        assert_eq!(next.live_effort_flag_settings(Some("off")), None);
        assert_eq!(next.live_effort_flag_settings(None), None);
        let off = settings("claude-opus-4-8", Some("off"));
        assert_eq!(off.live_effort_flag_settings(Some("high")), None);
    }

    #[test]
    fn live_option_changes_validate_like_upstream() {
        let current = settings("claude-opus-5-5", None);
        assert_eq!(
            current
                .live_option_flag_settings(Some(true), None, true)
                .expect("fast"),
            Some(ClaudeFlagSettings {
                effort_level: None,
                fast_mode: Some(true),
                ultracode: None
            })
        );
        assert_eq!(
            current
                .live_option_flag_settings(None, Some(true), true)
                .expect("ultracode"),
            Some(ClaudeFlagSettings {
                effort_level: None,
                fast_mode: None,
                ultracode: Some(true)
            })
        );
        assert_eq!(
            current
                .live_option_flag_settings(Some(false), None, true)
                .expect("noop"),
            None
        );
        let mut on = current.clone();
        on.ultracode = Some(true);
        assert!(matches!(
            on.live_option_flag_settings(None, None, true),
            Err(ClaudeError::Unsupported {
                feature: "ultracode",
                ..
            })
        ));
        assert_eq!(
            on.live_option_flag_settings(None, None, false)
                .expect("idle reset"),
            Some(ClaudeFlagSettings {
                effort_level: None,
                fast_mode: None,
                ultracode: Some(false)
            })
        );
        let sonnet = settings("claude-sonnet-5-5", None);
        assert!(matches!(
            sonnet.live_option_flag_settings(Some(true), None, true),
            Err(ClaudeError::Unsupported {
                feature: "fast_mode",
                ..
            })
        ));
        let old = settings("claude-opus-4-6", None);
        assert!(matches!(
            old.live_option_flag_settings(None, Some(true), true),
            Err(ClaudeError::Unsupported {
                feature: "ultracode",
                ..
            })
        ));
        let mut legacy = current;
        legacy.independent_ultracode = false;
        assert!(matches!(
            legacy.live_option_flag_settings(None, Some(true), true),
            Err(ClaudeError::Unsupported {
                feature: "ultracode",
                ..
            })
        ));
    }
}
